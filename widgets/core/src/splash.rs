//! Guest source must enter the VM with an empty cargo manifest directory. Add
//! each new source entry point to `guest_funnels::GUEST_FUNNELS` below.

use crate::{
    gauss_view::CaptureGauss,
    makepad_derive_widget::*,
    makepad_draw::*,
    view::View,
    widget::*,
    widget_async::{
        splash_theme, splash_theme_generation, splash_theme_script, CxSplashVmExt, HostGrants, SplashTheme,
        SplashThemeScript, SplashVmConfig, SplashVmId, MAIN_SPLASH_VM_ID,
    },
    widget_tree::CxWidgetExt,
    IsolateWidgets,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.SplashBase = #(Splash::register_widget(vm))

    mod.widgets.Splash = set_type_default() do mod.widgets.SplashBase{
        width: Fill height: Fit
    }
}

/// Where the last body evaluation spent its time, in milliseconds: running the source (tokenize,
/// parse and the interpreter) and building or reapplying its widget tree from the result.
#[derive(Clone, Copy, Default, Debug)]
pub struct SplashEvalTimes {
    pub source_ms: f64,
    pub instantiate_ms: f64,
}

#[derive(Script, WidgetRef, WidgetRegister)]
pub struct Splash {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    /// The slot the host gives the body (`Splash{width: Fill height: Fill}`): the host's
    /// promise about the space the Splash takes, kept whatever the body's root view says.
    #[walk]
    walk: Walk,
    /// The body's root view. Once the body has run, the isolate made it and everything in it,
    /// in its own heap, and applies it in its own VM; the host's applies (a live edit walks
    /// the host's tree in the host's VM) reach only the fields around it. Before a body runs,
    /// and after [`Self::stop`], an empty view of the host's.
    #[new]
    pub view: View,
    #[live]
    body: ArcStringMut,
    #[live]
    allow_net: bool,
    /// Host-only grant override, taking precedence over `allow_net`.
    #[rust]
    host_grants: Option<HostGrants>,
    /// Widget modules the host selects before creating the isolate.
    #[rust]
    isolate_widgets: IsolateWidgets,
    /// Effective persistent grants after intersection with the enclosing VM.
    #[rust(HostGrants::NONE)]
    granted: HostGrants,
    /// The app's private storage directory — the root of its jailed `fs`
    /// module (see splash_storage.rs). None (the default) = every storage
    /// call errors, which is right for previews/validation-less contexts.
    #[rust]
    sandbox_dir: Option<std::path::PathBuf>,
    #[rust]
    vm_id: SplashVmId,
    /// A child may return a DrawStep with its turtles still open. Keep the
    /// mark from before its first step until the whole walk has finished.
    #[rust]
    draw_start: Option<SplashDrawStart>,
    /// Index of this Splash's script body in its isolate's bodies list, cached
    /// at eval time so host->script calls don't depend on re-deriving the
    /// pointer-based ScriptMod identity (the struct could in principle move
    /// between eval and a later call).
    #[rust]
    body_id: Option<u16>,
    /// The embedder's identity tag for this host client. With no tag,
    /// `host.request` returns a script error.
    #[rust]
    host_tag: Option<String>,
    /// Granted-capability names `host.capabilities()` reports. Informational
    /// for the script's UI; enforcement is the host's per-request decision.
    #[rust]
    host_caps: Vec<String>,
    /// Whether this isolate's surface may raise user prompts (true for a
    /// foreground app host, false for background surfaces like home-screen
    /// widget tiles). Rides on every host.request as `may_prompt`.
    #[rust(true)]
    host_prompts: bool,
    /// Whole-jail byte cap when the host has granted this app extra room.
    /// None leaves the storage default.
    #[rust]
    storage_quota: Option<u64>,
    /// What to call this script in error messages. Set by the host to the
    /// mini-app's id; empty for previews and one-off evals.
    ///
    /// Script errors are logged as `{file}:{line}:{col} - {message}` with
    /// nothing else to go on, and every Splash app used to report an empty
    /// file — so an error from a generated app named neither the app nor a
    /// usable line, and finding the culprit meant grepping every installed
    /// script by hand.
    #[rust]
    debug_name: String,
    #[rust]
    stylesheet: Option<crate::desktop_style::StyleSheet>,
    #[rust]
    style_pending: bool,
    /// Script timers the body's top-level statements registered at its last
    /// run. A style reapply runs those statements again, so these are stopped
    /// first; timers a handler started later are left alone.
    #[rust]
    startup_timers: Vec<LiveId>,
    /// What the last evaluation of the body reported (also logged): a host shows them instead
    /// of evaluating the body a second time in a throwaway isolate to find out.
    #[rust]
    last_errors: Vec<String>,
    /// The located errors of the last evaluation of the body, kept when it stopped the isolate,
    /// each at its line in the body (from 1): a host shows the body's own line and message.
    #[rust]
    last_error_records: Vec<makepad_script::ScriptErrorRecord>,
    #[rust]
    last_eval_times: SplashEvalTimes,
    /// Whether the view has already been replaced with the host's stop label.
    /// The reason and the decision to allow execution belong to the VM.
    #[rust]
    showing_stop: bool,
    #[rust]
    checked_stop_generation: u64,
    /// `mod.*` entries the body introduced (its persistent models, e.g.
    /// `mod.state`). A style reapply restores them after the body's re-run, as
    /// `!vm.is_reload()`-guarded application state survives a style reload.
    #[rust]
    body_modules: Vec<LiveId>,
    /// The stock theme this isolate is pinned to; None follows the host's.
    #[rust]
    theme: Option<SplashTheme>,
    #[rust]
    styled: StyledTheme,
    /// The live-edit reload pass (`Cx::reload_generation`) the body last ran after: a later
    /// one runs it again on the isolate's registration as the pass left it.
    #[rust]
    reloaded_at: u64,
}

/// What an isolate was last styled with, and the host-theme generation it last checked.
#[derive(Clone, Default)]
struct StyledTheme {
    theme: SplashTheme,
    script: Option<std::rc::Rc<SplashThemeScript>>,
    pin: Option<SplashTheme>,
    generation: u64,
}

struct SplashDrawStart {
    redraw_id: u64,
    draw: cx_2d::DrawUnwindMark,
    captures: usize,
    dispatch: SplashDispatchMark,
}

struct SplashDispatchMark {
    accessibility: Option<makepad_platform::a11y::A11yUnwindMark>,
    scroll: [u32; 2],
    ime_scope: u64,
}

impl SplashDispatchMark {
    fn new(cx: &Cx) -> Self {
        Self {
            accessibility: cx.a11y.on.then(|| cx.a11y.unwind_mark()),
            scroll: cx.scroll_container_depth(),
            ime_scope: cx.ime_scope,
        }
    }

    fn unwind(self, cx: &mut Cx) {
        if let Some(mark) = self.accessibility {
            cx.a11y.unwind_to(mark);
        }
        cx.unwind_scroll_containers_to(self.scroll);
        cx.ime_scope = self.ime_scope;
    }
}

impl ScriptHook for Splash {
    fn on_after_apply(&mut self,vm:&mut ScriptVm,_apply:&Apply,_scope:&mut Scope,_value:ScriptValue) {
        let sheet=crate::desktop_style::current(vm);
        if sheet!=self.stylesheet {self.stylesheet=sheet;self.style_pending=true;}
    }
}

// `let fs = mod.fs` puts the jailed storage module (splash_storage.rs) in
// scope as a bare name — app scripts say `fs.read("/x")`, not `mod.fs.read`.
// A script reassigning `fs` only sabotages its own binding; the jail itself
// lives host-side.
/// Lines the no-net prefix occupies, which is the amount every reported
/// script line is ahead of the app's own file. Subtract it to get the line in
/// the `.splash` source; net-enabled apps carry one extra line
/// ([`SPLASH_NET_PREFIX_LINES`]).
///
/// It cannot be zero: the prefix would then have to share line 1 with the
/// app's first line, and a generated app's first line is its `// name:`
/// header — a comment, which would swallow the rest of the prefix.
pub const SPLASH_PREFIX_LINES: u32 = 3;
/// Line offset for net-enabled apps (their prefix adds `use mod.net`).
pub const SPLASH_NET_PREFIX_LINES: u32 = 4;

/// The prefix a body is evaluated under: the UI domain's default `use`s
/// (`makepad_script::domain::UI`), `use mod.net` for a net-enabled app, the
/// jailed storage and host bridge as bare names, and the root view it opens.
fn splash_prefix(allow_net: bool) -> String {
    let mut prefix = crate::makepad_script::domain::UI.use_prefix();
    if allow_net {
        prefix.push_str("use mod.net\n");
    }
    prefix.push_str("let fs = mod.fs\nlet host = mod.host\nView{height:Fit, ");
    prefix
}


impl Splash {
    /// Stable identity for the streaming script body, based on pointer address.
    fn self_id(&self) -> usize {
        self as *const Self as usize
    }

    /// Names this script for error reporting — see [`Self::debug_name`].
    pub fn set_debug_name(&mut self, name: &str) {
        self.debug_name = name.to_string();
    }

    /// Host-selected presentation for an embedded surface with its own isolate.
    /// The host's surrounding chrome can retain its own widget theme.
    pub fn set_stylesheet(&mut self, cx: &mut Cx, sheet: crate::desktop_style::StyleSheet) {
        if self.stylesheet.as_ref() != Some(&sheet) {
            self.stylesheet = Some(sheet);
            self.style_pending = true;
            self.view.redraw(cx);
        }
    }

    /// Pins this Splash's isolate to one of makepad's stock themes, without
    /// the host's [`SplashThemeScript`](crate::SplashThemeScript), e.g., for
    /// an app written before the host had a theme of its own. `None` follows
    /// the host's theme again. A running isolate restyles on its next draw.
    pub fn set_theme(&mut self, cx: &mut Cx, theme: Option<SplashTheme>) {
        if self.theme != theme {
            self.theme = theme;
            self.view.redraw(cx);
        }
    }

    /// The theme and host script this isolate should be styled with. A pinned
    /// theme takes none of the host's script.
    fn wanted_style(&self) -> (SplashTheme, Option<std::rc::Rc<SplashThemeScript>>) {
        match self.theme {
            Some(theme) => (theme, None),
            None => (splash_theme(), splash_theme_script()),
        }
    }

    fn current_style(&self) -> StyledTheme {
        let (theme, script) = self.wanted_style();
        StyledTheme { theme, script, pin: self.theme, generation: splash_theme_generation() }
    }

    /// Whether the theme moved off what the isolate was styled with. A switch
    /// away and back again doesn't count.
    fn needs_restyle(&mut self) -> bool {
        let generation = splash_theme_generation();
        if self.styled.generation == generation && self.styled.pin == self.theme {
            return false;
        }
        self.styled.generation = generation;
        self.styled.pin = self.theme;
        let (theme, script) = self.wanted_style();
        theme != self.styled.theme || script.as_deref() != self.styled.script.as_deref()
    }

    /// Restyles a running isolate onto the theme it should now have, then runs
    /// the body again on it, as a stylesheet change does. That run starts the
    /// app over, so the timers and pending host requests of the previous run
    /// are dropped first rather than left to write over the new one.
    fn restyle_theme(&mut self, cx: &mut Cx) {
        self.styled = self.current_style();
        let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
        stop_script_timers(cx, &isolate_timer_ids(cx, heap_key));
        self.startup_timers.clear();
        crate::splash_host::forget_requests(heap_key);

        let (theme, script) = (self.styled.theme, self.styled.script.clone());
        let vm_id = self.vm_id;
        let loader = crate::widget_async::isolate_loader(cx, vm_id);
        crate::widget_async::contain_isolate_panic("theme restyle", || {
            cx.with_script_vm_id(vm_id, |vm| {
                crate::widget_async::restyle_isolate(vm, theme, script, loader.as_ref());
            });
        });
        self.eval_styled_body(cx, true);
    }

    /// The body's identity within its isolate, carried in `ScriptMod`'s
    /// `module_path`.
    ///
    /// It used to live in `line`, which the VM adds to a script's real line
    /// when it reports an error (`ScriptCode::ip_to_loc`) — so every location
    /// came out as `real_line + a_pointer_address`, i.e. numbers like
    /// 1804943384. `module_path` is a free-form string nobody else reads for
    /// these bodies, so identity and line no longer fight over one field.
    fn body_key(&self) -> String {
        format!("splash#{}", self.self_id())
    }

    /// The name a script error reports. Falls back to something searchable
    /// rather than the empty string that made these untraceable.
    ///
    /// Errors read `splash:<name>:<line>:<col>`, where `<line>` is ahead of
    /// the app's own file by [`SPLASH_PREFIX_LINES`].
    fn source_label(&self) -> String {
        if self.debug_name.is_empty() {
            format!("splash:{}", self.self_id())
        } else {
            format!("splash:{}", self.debug_name)
        }
    }

    fn eval_body(&mut self, cx: &mut Cx) {self.eval_styled_body(cx,false);}

    fn ensure_isolate(&mut self, cx: &mut Cx) {
        if self.vm_id == MAIN_SPLASH_VM_ID {
            self.showing_stop = false;
            let requested = self.host_grants.unwrap_or(if self.allow_net {
                HostGrants::NETWORK
            } else {
                HostGrants::NONE
            });
            self.styled = self.current_style();
            self.vm_id = cx.alloc_splash_vm_with_config(SplashVmConfig {
                grants: requested,
                widgets: self.isolate_widgets,
                theme: self.theme,
                ..SplashVmConfig::default()
            });
            // GC needs the owner even if preparation is cancelled or body evaluation fails.
            crate::widget_async::bind_splash_isolate_root(cx, self.vm_id, self.uid);
            self.granted = cx.with_script_vm_id(self.vm_id, |vm| vm.cx().script_data.std.grants());
        }
    }

    /// Choose the widget modules this isolate carries, before allocating it.
    pub fn set_isolate_widgets(&mut self, widgets: IsolateWidgets) {
        assert!(self.vm_id == MAIN_SPLASH_VM_ID, "set_isolate_widgets must precede isolate allocation");
        self.isolate_widgets = widgets;
    }

    /// Allocate the isolate once with its selected grants, widgets and theme. The first
    /// allocation of a registration shape learns its module keys eagerly. Later allocations
    /// leave UI registration to [`Self::step_isolate_ui`] or the first use of those modules.
    pub fn prepare_isolate(&mut self, cx: &mut Cx) {
        self.ensure_isolate(cx);
    }

    /// Run one unit of lazy UI registration. Returns true while more units remain.
    pub fn step_isolate_ui(&mut self, cx: &mut Cx) -> bool {
        self.vm_id != MAIN_SPLASH_VM_ID && cx.step_isolate_ui(self.vm_id)
    }

    /// Stop and release the isolate, including one prepared before any body was set.
    pub fn retire(&mut self, cx: &mut Cx) {
        if self.vm_id != MAIN_SPLASH_VM_ID || self.showing_stop {
            self.body.set("");
            self.stop(cx);
            self.redraw(cx);
        }
    }

    /// Read the original reason and counters, including after the stop label is visible.
    pub fn vm_policy<'a>(&self, cx: &'a Cx) -> Option<&'a makepad_script::ScriptVmPolicy> {
        if self.vm_id == MAIN_SPLASH_VM_ID { return None; }
        Some(crate::widget_async::splash_vm_base(cx, self.vm_id)?.policy())
    }

    /// Install the host policy before loading the guest body. This creates the isolate
    /// if necessary so the configuration and counters have a single owner.
    pub fn set_vm_policy(&mut self, cx: &mut Cx, policy: makepad_script::ScriptVmPolicy) -> Result<(), makepad_script::Poison> {
        self.ensure_isolate(cx);
        cx.with_script_vm_id(self.vm_id, |vm| {
            if !vm.bx.is_poisoned() { crate::widget_async::finish_isolate_ui(vm); }
            vm.bx.set_policy(policy).map_err(Clone::clone)
        })
    }

    /// Guest source on initial load, live reload and restyle. Keep every entry in
    /// the `guest_funnels::GUEST_FUNNELS` provenance test below.
    fn eval_styled_body(&mut self,cx:&mut Cx,preserve:bool) {
        if self.show_poison(cx) || self.body.as_ref().is_empty() {
            return;
        }
        self.ensure_isolate(cx);
        let body = self.body.as_ref();
        self.reloaded_at = cx.reload_generation;

        // (Re)bind this isolate's storage jail and host-bridge identity.
        // Keyed by heap so the script can neither read nor retarget them.
        let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
        crate::splash_storage::set_root_for_heap(heap_key, self.sandbox_dir.clone());
        crate::splash_host::set_tag_for_heap(heap_key, self.host_tag.clone());
        crate::splash_host::set_caps_for_heap(heap_key, self.host_caps.clone());
        crate::splash_host::set_prompts_for_heap(heap_key, self.host_prompts);
        crate::splash_storage::set_quota_for_heap(heap_key, self.storage_quota);

        let body_key = self.body_key();
        // Full code string: prefix + body (no closing - parser auto-closes)
        let prefix = splash_prefix(self.granted.contains(HostGrants::NETWORK));
        let code = format!("{}{}", prefix, body);

        // Identity is stable (same module_path each call) AND the location
        // fields are left alone, so `ip_to_loc` reports the script's own line
        // instead of one offset by a pointer address.
        let script_mod = ScriptMod::new("", &self.body_key(), &self.source_label(), 0, 0, "", &[]);

        let vm_id = self.vm_id;
        let sheet = self.stylesheet.clone();
        let loader=if sheet.is_some() {crate::widget_async::isolate_loader(cx,vm_id)} else {None};
        let (theme, script) = (self.styled.theme, self.styled.script.clone());
        self.style_pending=false;
        // A style reapply runs the body's top-level statements again: only the
        // body defines the widget tree, and that tree has to be rebuilt on the
        // restyled `mod.widgets` protos (reload mode allocates a fresh widgets
        // module, so the existing instances' protos are stale). The re-run's
        // side effects are contained here, not repeated:
        // - timers the previous run registered are stopped first, so a
        //   top-level `start_interval` is re-armed rather than stacked;
        // - `mod.*` entries the body introduced (`mod.state`) are restored
        //   after the run, so the app's data survives the way
        //   `!vm.is_reload()`-guarded application state does.
        // Timers a handler started later and `let` bindings are not touched.
        if preserve {
            stop_script_timers(cx, &std::mem::take(&mut self.startup_timers));
        }
        let timers_before = isolate_timer_ids(cx, heap_key);
        let body_modules = std::mem::take(&mut self.body_modules);
        let mut new_view = None;
        let mut body_modules_out = Vec::new();
        let mut errors_out = vec!["the script crashed its isolate".to_string()];
        let mut records_out = Vec::new();
        let mut times = SplashEvalTimes::default();
        crate::widget_async::contain_isolate_panic("app source eval", || {
            // An isolate whose library is not registered yet takes the sheet into the
            // registration itself: once, styled, instead of the stock library and then this.
            let sheet = sheet.filter(|sheet| !crate::widget_async::restyle_lazy_isolate(cx, vm_id, sheet));
            if let Some(sheet)=sheet {
                cx.with_script_vm_id(vm_id, |vm| {
                    if crate::desktop_style::current(vm).as_ref()!=Some(&sheet) {
                        crate::desktop_style::install(vm,sheet);
                        // Keep the isolate's existing prelude/resource handles and jail.
                        // The sheet's fonts load through the resource loader the
                        // isolate was stripped of, so the restyle has it while it runs.
                        crate::widget_async::restyle_isolate(vm, theme, script, loader.as_ref());
                    }
                });
            }
            let (view, body_modules, errors, records) = cx.with_script_vm_id(vm_id, |vm| {
                // Everything on `mod` that is not the body's own; whatever the run
                // adds beyond this is the body's.
                let mut known = module_keys(vm);
                known.retain(|key| !body_modules.contains(key));
                let saved = if preserve { snapshot_modules(vm, &body_modules) } else { Vec::new() };
                vm.capture_errors();
                let source_start = crate::makepad_platform::monotonic_seconds();
                let value = vm.with_callback_fuel(|vm| {
                    if preserve {
                        vm.with_reload(|vm| vm.eval_with_append_source(script_mod, &code, NIL.into()))
                    } else {
                        vm.eval_with_append_source(script_mod, &code, NIL.into())
                    }
                });
                times.source_ms = (crate::makepad_platform::monotonic_seconds() - source_start) * 1000.;
                if vm.bx.is_poisoned() { return (None, Vec::new(), Vec::new(), vm.take_error_records()); }
                if preserve {
                    restore_modules(vm, saved);
                }
                let body_modules: Vec<LiveId> = module_keys(vm)
                    .into_iter()
                    .filter(|key| !known.contains(key))
                    .collect();
                let records = vm.take_error_records();
                let mut errors: Vec<String> = records.iter().map(|record| record.text().to_owned()).collect();
                for e in &errors {
                    log!("splash: {}", e);
                }
                if errors.is_empty() && !value.is_err() && value.as_object().is_none() {
                    errors.push("script has no root widget (e.g. View{...}) as its final expression".to_string());
                }
                let view = if !value.is_err() && !value.is_nil() {
                    let instantiate_start = crate::makepad_platform::monotonic_seconds();
                    let view = if preserve {
                        self.view.script_apply(vm,&Apply::ScriptReapply,&mut Scope::empty(),value);
                        None
                    } else {Some(View::script_from_value(vm, value))};
                    times.instantiate_ms = (crate::makepad_platform::monotonic_seconds() - instantiate_start) * 1000.;
                    view
                } else {
                    // A body that fails to evaluate leaves the Splash showing
                    // its previous view — or nothing at all. Say so: a silent
                    // blank widget is the hardest bug in this file to find.
                    if value.is_err() {
                        if errors.is_empty() {
                            errors.push("script evaluated to an error".to_string());
                        }
                    } else {
                        log!("splash: script body evaluated to nothing (no root view)");
                    }
                    None
                };
                (view, body_modules, errors, records)
            });
            new_view = view;
            body_modules_out = body_modules;
            errors_out = errors;
            records_out = records;
        });
        self.last_eval_times = times;
        // Kept through a stop: the stop's reason has no location, these do. Their lines
        // become the body's own, counted from 1, past the prefix's.
        let prefix_lines = if self.granted.contains(HostGrants::NETWORK) { SPLASH_NET_PREFIX_LINES } else { SPLASH_PREFIX_LINES };
        // A record is the provided crate's: it is read through its view and rebuilt, never
        // reached into.
        self.last_error_records = records_out.iter().map(|record| {
            let view = record.view();
            if !view.has_loc { return record.clone() }
            let at = makepad_script::vm_api::ScriptLineCol { line: (view.line + 1).saturating_sub(prefix_lines).max(1), col: view.col };
            makepad_script::ScriptErrorRecord::from_parts(Some(view.file), &at, view.message, view.text)
        }).collect();
        if self.show_poison(cx) { return; }
        self.last_errors = errors_out;
        self.body_modules = body_modules_out;
        self.startup_timers = isolate_timer_ids(cx, heap_key)
            .into_iter()
            .filter(|id| !timers_before.contains(id))
            .collect();

        if let Some(view) = new_view {
            // Cache the body index for host->script calls (call_script_fn etc).
            self.body_id = cx.with_script_vm_id(vm_id, |vm| vm.body_by_module_path(&body_key));
            // Redraw where the OLD view was drawn: the new view has no area yet,
            // so a redraw after the swap reaches nothing, and a body re-evaluated
            // with no other redraw pending (a settled edit, a timer) kept
            // showing the old draw calls -- a time-reading shader animated on
            // with its old code.
            self.view.redraw(cx);
            self.view = view;
            // Make `ui` a global in this splash's VM so helper `fn`s inside the block can use
            // `ui.<id>.set_text(...)`, not just inline handlers. It points at the Splash widget
            // itself (not the wrapper view, which never becomes a widget-tree node since
            // `children()` forwards through it), so confined subtree lookups resolve.
            crate::widget_async::inject_splash_ui_handle(cx, self.vm_id, self.uid);
            cx.widget_tree_mark_dirty(self.uid);
        }
    }

    /// Tears down this Splash's isolate (if any), returning it to the empty
    /// state a freshly-created Splash has. The isolate-minted view holds refs
    /// into the isolate heap, so it is REPLACED with a fresh empty view built
    /// in the main VM BEFORE the isolate is reclaimed; the reclamation then
    /// stops the isolate's timers and drops its storage-jail binding. A later
    /// non-empty `set_text` allocates a fresh isolate as usual.
    fn stop(&mut self, cx: &mut Cx) {
        if self.showing_stop || self.vm_id == MAIN_SPLASH_VM_ID {
            self.last_errors.clear(); // clear the stopped box along with its message
            self.last_error_records.clear();
        }
        self.showing_stop = false;
        self.view = cx.with_vm(|vm| View::script_from_value(vm, NIL.into()));
        self.release_isolate(cx);
    }

    fn stop_after_panic(&mut self, cx: &mut Cx) {
        self.show_stopped_view(cx, None);
        self.release_isolate(cx);
    }

    fn pending_stop(&mut self, cx: &Cx) -> Option<(usize, String)> {
        let generation = crate::widget_async::splash_stop_generation();
        if generation == self.checked_stop_generation || self.vm_id == MAIN_SPLASH_VM_ID {
            return None;
        }
        if !crate::widget_async::splash_stop_notified(cx, self.vm_id) {
            self.checked_stop_generation = generation;
            return None;
        }
        let vm = crate::widget_async::splash_vm_base(cx, self.vm_id)?;
        self.checked_stop_generation = generation;
        vm.poisoned().map(|reason| (vm.heap_ref().heap_key(), reason.to_string()))
    }

    fn show_poison(&mut self, cx: &mut Cx) -> bool {
        if self.showing_stop { return self.vm_id != MAIN_SPLASH_VM_ID; }
        let Some(stopped) = self.pending_stop(cx) else { return false };
        self.stop_after_poison(cx, stopped);
        true
    }

    fn stop_after_poison(&mut self, cx: &mut Cx, (heap, message): (usize, String)) {
        stop_script_timers(cx, &isolate_timer_ids(cx, heap));
        crate::widget_async::discard_stopped_work(cx, self.vm_id);
        self.show_stopped_view(cx, Some(message));
    }

    fn show_stopped_view(&mut self, cx: &mut Cx, reason: Option<String>) {
        self.last_errors = vec!["this app stopped".to_owned()];
        self.last_errors.extend(reason);
        // Build the replacement in the host VM. The reason is label data.
        self.view = cx.with_vm(|vm| {
            let value = vm.eval(makepad_script::script! {
                use mod.prelude.widgets.*
                View{
                    show_bg: true
                    draw_bg.color: theme.color_bg_app
                    align: Align{x: 0.5 y: 0.5}
                    Label{text: "this app stopped"}
                }
            });
            View::script_from_value(vm, value)
        });
        if self.last_errors.len() == 2 {
            self.view.children[0].1.set_text(cx, &self.last_errors.join("\n"));
        }
        self.showing_stop = true;
        cx.widget_tree_mark_dirty(self.uid);
        cx.redraw_all();
    }

    fn release_isolate(&mut self, cx: &mut Cx) {
        self.draw_start = None;
        self.body_id = None;
        self.startup_timers.clear();
        self.body_modules.clear();
        crate::widget_async::mark_splash_isolate_dead(self.vm_id);
        self.vm_id = MAIN_SPLASH_VM_ID;
        self.granted = HostGrants::NONE;
        // Reclaim now (Cx is in hand and nothing runs in the isolate) so the
        // timers stop immediately rather than lingering to the next pump.
        crate::widget_async::gc_dead_splash_isolates(cx);
        cx.widget_tree_mark_dirty(self.uid);
    }
}

/// The script timers whose callbacks live in the isolate heap `heap_key`.
fn isolate_timer_ids(cx: &Cx, heap_key: usize) -> Vec<LiveId> {
    cx.script_data
        .timers
        .timers
        .iter()
        .filter(|t| t.callback.heap_key() == heap_key)
        .map(|t| t.id)
        .collect()
}

/// Stops and drops the script timers with these ids.
fn stop_script_timers(cx: &mut Cx, ids: &[LiveId]) {
    if ids.is_empty() {
        return;
    }
    let stale: Vec<_> = cx
        .script_data
        .timers
        .timers
        .iter()
        .filter(|t| ids.contains(&t.id))
        .map(|t| (t.id, t.timer))
        .collect();
    for (id, timer) in stale {
        cx.stop_timer(timer);
        cx.script_data.timers.timers.retain(|t| t.id != id);
    }
}

/// The entries of the isolate's `mod` namespace.
fn module_keys(vm: &mut ScriptVm) -> Vec<LiveId> {
    let modules = vm.modules();
    vm.heap().map_entries(modules).into_iter().filter_map(|e| e.key.as_id()).collect()
}

/// The current values of these `mod` entries. Objects are rooted so a
/// collection during the body's re-run cannot free one only the snapshot
/// still refers to.
fn snapshot_modules(
    vm: &mut ScriptVm,
    keys: &[LiveId],
) -> Vec<(LiveId, ScriptValue, Option<ScriptObjectRef>)> {
    let modules = vm.modules();
    keys.iter()
        .map(|key| {
            let value = vm.value(modules, *key);
            let root = value.as_object().map(|obj| vm.new_object_ref(obj));
            (*key, value, root)
        })
        .collect()
}

fn restore_modules(vm: &mut ScriptVm, saved: Vec<(LiveId, ScriptValue, Option<ScriptObjectRef>)>) {
    let modules = vm.modules();
    for (key, value, _root) in saved {
        vm.set_value_def(modules, key, value);
    }
}

/// Evaluates a Splash body in a throwaway isolate — the same prelude prefix,
/// instruction limit, and network gating the `Splash` widget itself uses — and
/// returns the formatted script errors, freeing the isolate afterwards. An
/// empty result means the body parses and its root expression evaluates to a
/// widget tree; runtime errors inside handlers can of course still occur later.
///
/// This is the widget's `eval_body` as a checked dry run: hosts that install
/// script source from outside (downloads, AI generation, user input) can
/// validate it — with real errors to show or feed back — before committing it
/// to a live `Splash`, whose own eval silently keeps the old view on failure.
///
/// Caveats (identical to installing the same source in a real `Splash`, so
/// validation adds no NEW exposure): the instruction limit bounds compute but
/// not heap growth, so a hostile script can still allocate aggressively within
/// its instruction limit; and top-level side effects (e.g. `start_interval`) run and live
/// until the marked-dead isolate is reclaimed by `gc_dead_splash_isolates`.
///
/// This guest entry is exercised by `guest_funnels::GUEST_FUNNELS`.
pub fn validate_splash_body(cx: &mut Cx, body: &str, allow_net: bool) -> Vec<String> {
    let requested = if allow_net { HostGrants::NETWORK } else { HostGrants::NONE };
    let vm_id = cx.alloc_splash_vm_with_grants(requested, None);
    // Boot-time storage checks see a fresh jail; validation never opens the
    // app's retained files. Only an exclusively created directory is owned.
    let scratch = ValidationScratch::new(vm_id);
    #[cfg(test)]
    LAST_VALIDATION_JAIL.with_borrow_mut(|jail| *jail = scratch.as_ref().map(|scratch| scratch.0.clone()));
    let (heap_key, granted) = cx.with_script_vm_id(vm_id, |vm| (vm.heap_key(), vm.cx().script_data.std.grants()));
    crate::splash_host::set_tag_for_heap(heap_key, Some("validation".into()));
    if let Some(scratch) = &scratch {
        crate::splash_storage::set_root_for_heap(heap_key, Some(scratch.0.clone()));
    }
    let prefix = splash_prefix(granted.contains(HostGrants::NETWORK));
    let code = format!("{}{}", prefix, body);
    let script_mod = ScriptMod::new("", &format!("splash-validate#{}", vm_id.0), "splash:validating", 0, 0, "", &[]);
    let mut errors_out = vec!["the script crashed its isolate during validation".to_string()];
    crate::widget_async::contain_isolate_panic("validation eval", || {
    errors_out = cx.with_script_vm_id(vm_id, |vm| {
        // Capture instead of logging: mid-eval errors otherwise go straight to
        // the error log (see `ScriptVm::take_errors`) and can't be returned.
        vm.capture_errors();
        let value = vm.with_callback_fuel(|vm| {
            vm.eval_with_append_source(script_mod, &code, NIL.into())
        });
        let mut errors = vm.take_errors();
        if errors.is_empty() {
            if value.is_err() {
                errors.push("script evaluated to an error".to_string());
            } else if value.as_object().is_none() {
                errors.push(
                    "script has no root widget (e.g. View{...}) as its final expression"
                        .to_string(),
                );
            }
        }
        errors
    });
    });
    crate::widget_async::mark_splash_isolate_dead(vm_id);
    // Reclaim NOW (stops the isolate's top-level timers and drops its sandbox
    // root binding) so nothing can re-create the scratch dir after we remove
    // it; then delete last, and it stays deleted.
    crate::widget_async::gc_dead_splash_isolates(cx);
    drop(scratch);
    errors_out
}

/// A validation-only jail; a collision never opens or deletes an existing path.
struct ValidationScratch(std::path::PathBuf);

#[cfg(test)]
thread_local! {
    /// The jail of this thread's last validation, so tests can check that it's gone.
    static LAST_VALIDATION_JAIL: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

impl ValidationScratch {
    fn new(vm_id: SplashVmId) -> Option<Self> {
        // The web has no temp directory, so validation runs there without a jail.
        if cfg!(target_arch = "wasm32") {
            return None;
        }
        // Unique within this process, and hard to guess from outside it.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let salt = {
            use std::hash::{BuildHasher, Hasher};
            std::collections::hash_map::RandomState::new().build_hasher().finish()
        };
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for attempt in 0..16 {
            let path = std::env::temp_dir().join(format!(
                "splash_validate_{}_{}_{count}_{salt:x}_{attempt}", std::process::id(), vm_id.0,
            ));
            match builder.create(&path) {
                Ok(()) => return Some(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for ValidationScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl WidgetNode for Splash {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }

    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }

    fn area(&self) -> Area {
        self.view.area()
    }

    fn redraw(&mut self, cx: &mut Cx) {
        self.view.redraw(cx);
    }

    fn children(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) {
        self.view.children(visit);
    }

    fn cancel_children_impl(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        self.view.visit_cancel(visit)
    }

    /// The body is another program: its widgets were made by the isolate, in the isolate's
    /// heap, and their names are the body's own. A lookup by name from the host's tree stops
    /// here, so a host name never answers with a body widget -- whose script objects the
    /// host's VM cannot use -- in place of the host's own or of nothing. The host reaches the
    /// body by a path through the Splash (`ids!(splash.label)`) or from the Splash itself, and
    /// the body's `ui.` handles search from the Splash, as before.
    fn search_scope(&self) -> bool {
        true
    }
}

impl Drop for Splash {
    fn drop(&mut self) {
        // A Splash owns an isolate script VM. `Drop` has no `Cx`, so it can't free
        // the VM here; it just marks the id for reclamation. The isolate is torn
        // down later by `gc_dead_splash_isolates` (on the next isolate alloc, async
        // pump, or Splash event) while a `Cx` is available and nothing runs in it.
        crate::widget_async::mark_splash_isolate_dead(self.vm_id);
    }
}

impl Widget for Splash {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        let _ = cx;
        node.role = a11y_tree::Role::Generic;
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if self.show_poison(cx) { return; }
        if self.vm_id == MAIN_SPLASH_VM_ID {
            return self.view.handle_event(cx, event, scope);
        }
        if !self.granted.contains(HostGrants::CLIPBOARD) && matches!(event, Event::TextCopy(_) | Event::TextCut(_)) {
            return;
        }
        let mark = SplashDispatchMark::new(cx);
        // A panicking child's capture_actions can drop the buffer it swapped out.
        let pending = (!cx.new_actions.is_empty()).then(|| std::mem::take(&mut cx.new_actions));
        let mut stopped = None;
        let ok = crate::widget_async::contain_isolate_panic("widget event", || {
            if self.granted.contains(HostGrants::NETWORK) {
                if let Event::NetworkResponses(responses) = event {
                    crate::widget_async::handle_splash_network_responses(cx, self.vm_id, responses);
                    stopped = self.pending_stop(cx);
                    if stopped.is_some() { return; }
                }
            }
            crate::widget_async::with_isolate(cx, self.vm_id, |cx| {
                self.view.handle_event(cx, event, scope);
            });
        });
        let stopped = stopped.or_else(|| self.pending_stop(cx));
        if !ok || stopped.is_some() {
            cx.new_actions.clear();
        }
        if let Some(mut pending) = pending {
            pending.append(&mut cx.new_actions);
            cx.new_actions = pending;
        }
        if !ok || stopped.is_some() {
            mark.unwind(cx);
            if let Some(reason) = stopped { self.stop_after_poison(cx, reason); } else { self.stop_after_panic(cx); }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.show_poison(cx) {
            if let Some(start) = self.draw_start.take().filter(|s| s.redraw_id == cx.redraw_id()) {
                cx.unwind_to(start.draw);
                CaptureGauss::unwind_scope_to(cx, start.captures);
                start.dispatch.unwind(cx);
            }
            return self.view.draw_walk(cx, scope, walk);
        }
        if self.vm_id != MAIN_SPLASH_VM_ID && self.needs_restyle() {
            self.restyle_theme(cx);
        }
        if self.style_pending && self.vm_id != MAIN_SPLASH_VM_ID {
            self.eval_styled_body(cx, true);
        }
        // A live edit: the isolate registers its UI again (its reload pass, on this first entry)
        // and the body runs again on it, as a restyle runs it, so the edited widgets draw.
        if self.vm_id != MAIN_SPLASH_VM_ID && self.reloaded_at != cx.reload_generation {
            self.eval_styled_body(cx, true);
        }
        if self.vm_id == MAIN_SPLASH_VM_ID || self.show_poison(cx) {
            return self.view.draw_walk(cx, scope, walk);
        }
        let start = self.draw_start.take()
            .filter(|start| start.redraw_id == cx.redraw_id())
            .unwrap_or_else(|| SplashDrawStart {
                redraw_id: cx.redraw_id(),
                draw: cx.unwind_mark(),
                captures: CaptureGauss::scope_depth(cx),
                dispatch: SplashDispatchMark::new(cx),
            });
        let text_owner = cx.text_runs.as_ref().map_or(0, |runs| runs.owner);
        let draw_owner = cx.draw_owners.as_ref().map_or(0, |owners| owners.current);
        let mut step = DrawStep::done();
        let ok = crate::widget_async::contain_isolate_panic("widget draw", || {
            step = crate::widget_async::with_isolate(cx, self.vm_id, |cx| {
                self.view.draw_walk(cx, scope, walk)
            });
        });
        let stopped = self.pending_stop(cx);
        if ok && stopped.is_none() {
            if step.is_step() {
                self.draw_start = Some(start);
            }
            step
        } else {
            cx.unwind_to(start.draw);
            CaptureGauss::unwind_scope_to(cx, start.captures);
            cx.exit_text_owner(text_owner);
            cx.exit_draw_owner(draw_owner);
            start.dispatch.unwind(cx);
            if let Some(reason) = stopped { self.stop_after_poison(cx, reason); } else { self.stop_after_panic(cx); }
            self.view.draw_walk(cx, scope, walk)
        }
    }

    fn text(&self) -> String {
        self.body.as_ref().to_string()
    }

    /// Receives guest text from widget hosts, including Markdown's `runsplash`
    /// fence. Keep new handoffs in `guest_funnels::GUEST_FUNNELS`.
    fn set_text(&mut self, cx: &mut Cx, v: &str) {
        if self.body.as_ref() != v {
            self.body.set(v);
            // Empty body = tear down the app: reclaim its isolate (stopping its
            // timers and dropping its storage jail) rather than leaving it
            // running behind a blank view. A reused Splash (e.g. a live-preview
            // widget) that goes back to empty must not leak its old isolate.
            if v.is_empty() {
                self.stop(cx);
            } else {
                self.eval_body(cx);
            }
            self.redraw(cx);
        }
    }
}

impl Splash {
    /// Calls a top-level `fn` defined in this Splash's script body, if the script
    /// defines one by that name. Runs inside the isolate under the standard
    /// instruction limit. Returns whether the fn was found: hosts
    /// broadcasting optional hooks (e.g. size changes) can ignore it, while
    /// callers expecting the fn to exist can log a missing-hook diagnostic
    /// (distinguishing "script has no hook" from a typo'd name).
    pub fn call_script_fn(&mut self, cx: &mut Cx, name: LiveId, args: &[ScriptValue]) -> bool {
        let Some(scope) = self.body_scope(cx) else {
            return false;
        };
        let mut called = false;
        crate::widget_async::contain_isolate_panic("script hook call", || {
        called = cx.with_script_vm_id(self.vm_id, |vm| {
            // NoTrap: this is an existence probe for an OPTIONAL hook. A
            // trapping lookup queues a NotFound into the error log even though
            // the miss is handled right here — every host broadcast (e.g.
            // on_app_resize) then spams "variable <raw id> not found" for
            // every script that simply doesn't define the hook.
            let fnval = vm.heap().scope_value(scope, name, NoTrap);
            if fnval.is_nil() || fnval.is_err() {
                return false;
            }
            vm.with_callback_fuel(|vm| {
                vm.call(fnval, args)
            });
            true
        });
        });
        called
    }

    /// Like [`Self::call_script_fn`], but with string arguments — those are
    /// heap values, so they must be minted inside this isolate's own heap
    /// right before the call (a cross-heap ScriptValue would resolve in the
    /// wrong arena). Used for host->script deliveries like IPC messages.
    pub fn call_script_fn_with_strings(&mut self, cx: &mut Cx, name: LiveId, args: &[&str]) -> bool {
        let Some(scope) = self.body_scope(cx) else {
            return false;
        };
        let mut called = false;
        crate::widget_async::contain_isolate_panic("script hook call", || {
        called = cx.with_script_vm_id(self.vm_id, |vm| {
            let fnval = vm.heap().scope_value(scope, name, NoTrap);
            if fnval.is_nil() || fnval.is_err() {
                return false;
            }
            vm.with_callback_fuel(|vm| {
                let vals: Vec<ScriptValue> = args.iter().map(|s| vm.new_string(s)).collect();
                vm.call(fnval, &vals)
            });
            true
        });
        });
        called
    }

    /// Set the persistent capabilities requested for this isolate, overriding `allow_net`.
    /// Set them before `set_text` or `set_vm_policy`. Repeating the same request is safe.
    /// The enclosing VM's persistent grants limit the capabilities the isolate receives.
    pub fn set_grants(&mut self, grants: HostGrants) {
        if self.host_grants == Some(grants) {
            return;
        }
        assert!(self.vm_id == MAIN_SPLASH_VM_ID, "set_grants must precede isolate allocation");
        self.host_grants = Some(grants);
    }

    /// Sets whether this Splash's isolate gets the networking runtime. Must be
    /// called before the body is first evaluated (i.e. before `set_text`) — the
    /// VM is allocated with or without network on that first eval and isn't
    /// re-allocated afterwards.
    pub fn set_allow_net(&mut self, allow: bool) {
        self.allow_net = allow;
    }

    /// Assigns this app's private storage directory — the root its jailed
    /// `fs` module resolves against. Takes effect immediately when the
    /// isolate is live, and on the next eval otherwise; call BEFORE set_text
    /// so top-level `fs.read` boot loads see it.
    pub fn set_sandbox_dir(&mut self, cx: &mut Cx, dir: Option<std::path::PathBuf>) {
        self.sandbox_dir = dir.clone();
        if self.vm_id != MAIN_SPLASH_VM_ID {
            let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
            crate::splash_storage::set_root_for_heap(heap_key, dir);
        }
    }

    /// Registers this Splash as a host client. Pass a tag before `set_text`
    /// to allow boot-time requests. Passing `None` disables further requests.
    pub fn set_host_tag(&mut self, cx: &mut Cx, tag: Option<String>) {
        self.host_tag = tag.clone();
        if self.vm_id != MAIN_SPLASH_VM_ID {
            let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
            crate::splash_host::set_tag_for_heap(heap_key, tag);
        }
    }

    /// Replaces the capability list `host.capabilities()` reports to this
    /// app. Informational (the host still decides every request); push it
    /// again whenever grants change so the script's UI can adapt.
    pub fn set_host_caps(&mut self, cx: &mut Cx, caps: Vec<String>) {
        self.host_caps = caps.clone();
        if self.vm_id != MAIN_SPLASH_VM_ID {
            let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
            crate::splash_host::set_caps_for_heap(heap_key, caps);
        }
    }

    /// Raises this app's whole-jail storage cap (None = the default). Takes
    /// effect immediately; a lowered cap refuses further growth rather than
    /// deleting anything the app already wrote.
    pub fn set_storage_quota(&mut self, cx: &mut Cx, total_bytes: Option<u64>) {
        self.storage_quota = total_bytes;
        if self.vm_id != MAIN_SPLASH_VM_ID {
            let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
            crate::splash_storage::set_quota_for_heap(heap_key, total_bytes);
        }
    }

    /// Marks whether this isolate's surface may raise user prompts; see
    /// `SplashHostRequest::may_prompt`. Defaults true.
    pub fn set_host_prompts(&mut self, cx: &mut Cx, may_prompt: bool) {
        self.host_prompts = may_prompt;
        if self.vm_id != MAIN_SPLASH_VM_ID {
            let heap_key = cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key());
            crate::splash_host::set_prompts_for_heap(heap_key, may_prompt);
        }
    }

    /// This Splash's live isolate heap identity (None while stopped) — the
    /// same key `SplashHostRequest::heap_key` carries, so hosts can relate a
    /// request to a specific widget (e.g. to skip an IPC sender's own isolate
    /// when fanning a message out).
    pub fn isolate_heap_key(&mut self, cx: &mut Cx) -> Option<usize> {
        if self.vm_id == MAIN_SPLASH_VM_ID || crate::widget_async::splash_poisoned(cx, self.vm_id) {
            return None;
        }
        Some(cx.with_script_vm_id(self.vm_id, |vm| vm.heap_key()))
    }

    /// Sets (or replaces) a global visible to this Splash's script, like the
    /// injected `ui` handle. Useful for handing scripts host-provided context
    /// (configuration, sizes, capabilities) without re-evaluating the body.
    pub fn set_script_global(&mut self, cx: &mut Cx, key: LiveId, value: ScriptValue) {
        if self.vm_id == MAIN_SPLASH_VM_ID {
            return;
        }
        if crate::widget_async::splash_poisoned(cx, self.vm_id) { return; }
        cx.with_script_vm_id(self.vm_id, |vm| {
            vm.set_injected_global(key, value);
        });
    }

    /// The scope object holding this Splash body's top-level definitions, via
    /// the body id cached at eval time (with a pointer-identity fallback for
    /// robustness).
    /// The scope the script's top-level names live in: the one its body
    /// ended in, since a `let`/`fn` that shadows a prelude name opens a
    /// child scope the module scope cannot see into.
    fn body_scope(&mut self, cx: &mut Cx) -> Option<ScriptObject> {
        if self.vm_id == MAIN_SPLASH_VM_ID || crate::widget_async::splash_poisoned(cx, self.vm_id) {
            return None;
        }
        let body_key = self.body_key();
        let body_id = self.body_id;
        cx.with_script_vm_id(self.vm_id, |vm| {
            if let Some(scope) = body_id.and_then(|i| vm.body_end_scope(i)) {
                return Some(scope);
            }
            vm.body_by_module_path(&body_key).and_then(|i| vm.body_end_scope(i))
        })
    }
}

impl SplashRef {
    /// See [`Splash::set_isolate_widgets`].
    pub fn set_isolate_widgets(&self, widgets: IsolateWidgets) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_isolate_widgets(widgets);
        }
    }

    /// See [`Splash::prepare_isolate`].
    pub fn prepare_isolate(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.prepare_isolate(cx);
        }
    }

    /// See [`Splash::step_isolate_ui`].
    pub fn step_isolate_ui(&self, cx: &mut Cx) -> bool {
        self.borrow_mut().is_some_and(|mut inner| inner.step_isolate_ui(cx))
    }

    /// See [`Splash::retire`].
    pub fn retire(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.retire(cx);
        }
    }

    /// See [`Splash::set_grants`].
    pub fn set_grants(&self, grants: HostGrants) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_grants(grants);
        }
    }

    pub fn set_text(&self, cx: &mut Cx, v: &str) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_text(cx, v);
        }
    }

    /// Errors from the last body evaluation, or the reason its widget tree stopped.
    pub fn last_errors(&self) -> Vec<String> {
        self.borrow().map(|inner| inner.last_errors.clone()).unwrap_or_default()
    }

    /// Where the last body evaluation spent its time.
    pub fn last_eval_times(&self) -> SplashEvalTimes {
        self.borrow().map(|inner| inner.last_eval_times).unwrap_or_default()
    }

    /// The located errors of the last evaluation of the body, kept through a stop, each at its
    /// line in the body, counted from 1.
    pub fn last_error_records(&self) -> Vec<makepad_script::ScriptErrorRecord> {
        self.borrow().map(|inner| inner.last_error_records.clone()).unwrap_or_default()
    }

    /// See [`Splash::set_theme`].
    pub fn set_theme(&self, cx: &mut Cx, theme: Option<SplashTheme>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_theme(cx, theme);
        }
    }

    /// See [`Splash::set_sandbox_dir`].
    pub fn set_sandbox_dir(&self, cx: &mut Cx, dir: Option<std::path::PathBuf>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_sandbox_dir(cx, dir);
        }
    }

    /// See [`Splash::set_host_tag`].
    pub fn set_host_tag(&self, cx: &mut Cx, tag: Option<String>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_host_tag(cx, tag);
        }
    }

    /// See [`Splash::set_host_caps`].
    pub fn set_host_caps(&self, cx: &mut Cx, caps: Vec<String>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_host_caps(cx, caps);
        }
    }

    /// See [`Splash::set_storage_quota`].
    pub fn set_storage_quota(&self, cx: &mut Cx, total_bytes: Option<u64>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_storage_quota(cx, total_bytes);
        }
    }

    /// See [`Splash::set_host_prompts`].
    pub fn set_host_prompts(&self, cx: &mut Cx, may_prompt: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_host_prompts(cx, may_prompt);
        }
    }

    /// See [`Splash::isolate_heap_key`].
    pub fn isolate_heap_key(&self, cx: &mut Cx) -> Option<usize> {
        if let Some(mut inner) = self.borrow_mut() {
            inner.isolate_heap_key(cx)
        } else {
            None
        }
    }

    /// See [`Splash::call_script_fn`].
    pub fn call_script_fn(&self, cx: &mut Cx, name: LiveId, args: &[ScriptValue]) -> bool {
        if let Some(mut inner) = self.borrow_mut() {
            inner.call_script_fn(cx, name, args)
        } else {
            false
        }
    }

    /// See [`Splash::call_script_fn_with_strings`].
    pub fn call_script_fn_with_strings(&self, cx: &mut Cx, name: LiveId, args: &[&str]) -> bool {
        if let Some(mut inner) = self.borrow_mut() {
            inner.call_script_fn_with_strings(cx, name, args)
        } else {
            false
        }
    }

    /// See [`Splash::set_script_global`].
    pub fn set_script_global(&self, cx: &mut Cx, key: LiveId, value: ScriptValue) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_script_global(cx, key, value);
        }
    }
}

#[cfg(test)]
mod prepared_isolate_tests {
    use super::*;
    use crate::IsolateWidgets;
    use std::time::{Duration, Instant};

    #[test]
    fn a_prepared_isolate_registers_in_steps_then_runs_a_base_body() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let surface = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            WidgetRef::script_from_value(vm, value)
        });
        let splash = surface.as_splash();
        splash.set_isolate_widgets(IsolateWidgets::Base);
        splash.set_grants(HostGrants::NONE);
        assert!(!splash.step_isolate_ui(&mut cx), "no isolate to register yet");

        let retire = |cx: &mut Cx, heap| {
            let id = splash.borrow().unwrap().vm_id;
            splash.retire(cx);
            splash.retire(cx);
            assert!(splash.isolate_heap_key(cx).is_none(), "the Splash released its heap");
            assert!(crate::widget_async::splash_vm_base(cx, id).is_none(), "the VM was reclaimed");
            assert!(!cx.with_vm_of_heap(heap, &mut |_| panic!("a retired heap ran a callback")));
            assert!(!splash.step_isolate_ui(cx), "a retired Splash has no more units");
        };

        let start = Instant::now();
        splash.prepare_isolate(&mut cx);
        let cold = start.elapsed();
        assert!(!splash.step_isolate_ui(&mut cx), "the first allocation registered Base eagerly");
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        retire(&mut cx, heap);

        let start = Instant::now();
        splash.prepare_isolate(&mut cx);
        let warm = start.elapsed();
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        splash.prepare_isolate(&mut cx);
        assert_eq!(splash.isolate_heap_key(&mut cx), Some(heap), "preparing twice keeps one isolate");
        let mut steps = 0;
        let mut slowest = (Duration::ZERO, 0);
        loop {
            let start = Instant::now();
            let more = splash.step_isolate_ui(&mut cx);
            let elapsed = start.elapsed();
            steps += 1;
            if elapsed > slowest.0 {
                slowest = (elapsed, steps);
            }
            if !more {
                break;
            }
        }
        eprintln!("Base isolate cold allocation {cold:?}, warm allocation {warm:?}, slowest warm step {} of {steps} took {:?}", slowest.1, slowest.0);
        assert!(steps > 1, "warm registration yielded between units");
        assert!(!splash.step_isolate_ui(&mut cx), "finished registration stays finished");

        splash.borrow_mut().unwrap().set_vm_policy(&mut cx, makepad_script::ScriptVmPolicy::untrusted()).unwrap();
        splash.set_text(&mut cx, r#"SolidView{ H1{text: "x"} }"#);
        let errors = splash.last_errors();
        assert!(errors.is_empty(), "the Base body must build: {errors:?}");
        {
            let inner = splash.borrow().unwrap();
            assert_eq!(inner.granted, HostGrants::NONE);
            let solid = inner.view.children[0].1.borrow::<View>().expect("the SolidView child");
            assert_eq!(solid.children[0].1.text(), "x", "the heading was built");
        }
        splash.set_text(&mut cx, "Markdown{}");
        assert!(!splash.last_errors().is_empty(), "Markdown is outside Base");
        retire(&mut cx, heap);
    }
}

#[cfg(test)]
mod panic_tests {
    use super::*;
    use makepad_platform::event::{ScrollEvent, ScrollPhase};
    use crate::widget_async::current_splash_vm_id;

    #[derive(Default)]
    struct ObservedDispatch {
        scroll_depth: Option<[u32; 2]>,
        event_grants: Option<HostGrants>,
        draw_grants: Option<HostGrants>,
    }

    #[derive(Script, ScriptHook, Widget)]
    struct PanicChild {
        #[uid] uid: WidgetUid,
        #[source] source: ScriptObjectRef,
        #[walk] walk: Walk,
        #[redraw] #[rust] area: Area,
        #[rust] on_event: bool,
        #[rust] yielded: bool,
    }

    impl Widget for PanicChild {
        fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
            if self.on_event && matches!(event, Event::Scroll(_)) {
                cx.global::<ObservedDispatch>().scroll_depth = Some(cx.scroll_container_depth());
                cx.global::<ObservedDispatch>().event_grants = Some(cx.script_data.std.grants());
                cx.capture_actions(|_| panic!("child event"));
            }
        }

        fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
            if self.on_event {
                cx.walk_turtle_with_area(&mut self.area, walk);
                return DrawStep::done();
            }
            if self.yielded {
                cx.global::<ObservedDispatch>().draw_grants = Some(cx.script_data.std.grants());
                cx.add_begin_scroll();
                cx.sploded_scene = Some(cx.current_pass_id());
                cx.push_clip_rect(Rect::default());
                panic!("child draw");
            }
            self.yielded = true;
            cx.begin_turtle(walk, Layout::default());
            DrawStep::make_step()
        }
    }

    #[test]
    fn a_panicking_child_stops_only_its_splash() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let new_splash = |cx: &mut Cx, grants, body: &str| {
            let mut splash = cx.with_vm(|vm| Splash::script_new_with_default(vm));
            if let Some(grants) = grants {
                splash.set_grants(grants);
            }
            splash.set_text(cx, body);
            assert!(splash.last_errors.is_empty(), "the test body must load: {:?}", splash.last_errors);
            splash
        };
        let mut on_event = new_splash(&mut cx, None, r#"
            flow: Down
            scroll_bars: mod.widgets.ScrollBars{show_scroll_x: false show_scroll_y: true}
            spacer := View{width: 20 height: 160}
        "#);
        let mut on_draw = new_splash(&mut cx, Some(HostGrants::CLIPBOARD), "body := View{}");
        let mut sibling = new_splash(&mut cx, None, r#"body := Label{text: "host sibling"}"#);
        let sibling_node = a11y_tree::NodeId::widget(sibling.view.children[0].1.widget_uid().0);
        for (splash, fail_event) in [(&mut on_event, true), (&mut on_draw, false)] {
            let child = cx.with_script_vm_id(splash.vm_id, |vm| {
                let mut child = PanicChild::script_new(vm);
                child.on_event = fail_event;
                child.walk = Walk::fixed(20., 20.);
                WidgetRef::new_with_inner(Box::new(child))
            });
            splash.view.children.push((id!(probe), child));
        }

        let main = cx.with_vm(|vm| vm.heap_key());
        let (event_id, draw_id) = (on_event.vm_id, on_draw.vm_id);
        let mut scope = Scope::empty();
        let window = WindowId(0, 1);
        let parent = WidgetUid::new();
        cx.a11y.on = true;
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(120., 120.));
        let mut list = DrawList2d::new(&mut cx);
        let mut stop_labels = Vec::new();
        for frame in 0..2 {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, None);
            list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(120., 120.), Layout::flow_down());
            cx.a11y.begin_frame();
            let token = cx.a11y.begin_node(parent.0, Some(list.id()));
            cx.a11y.begin_window(window);
            let mark = cx.unwind_mark();
            let walk = Walk::fixed(120., 40.);
            if frame == 0 {
                assert!(on_draw.draw_walk(&mut cx, &mut scope, walk).is_step(), "a healthy step reaches the host");
            }
            on_draw.draw_walk_all(&mut cx, &mut scope, walk);
            on_event.draw_walk_all(&mut cx, &mut scope, walk);
            sibling.draw_walk_all(&mut cx, &mut scope, walk);
            assert!(mark.is_balanced_with(&cx.unwind_mark()), "frame {frame} kept the host draw stacks");
            let area = sibling.area();
            cx.add_nav_stop(area, NavRole::TextInput, Inset::default());
            let (_, scroll_path) = CxDraw::iterate_nav_stops(&mut cx, list.id(), |_, stop| {
                (stop.area == area).then_some(area)
            }).expect("the sibling's navigation stop is reachable");
            assert_eq!(scroll_path, [area], "keyboard navigation reaches the sibling outside the failed scroller");
            assert!(cx.a11y.is_current_node(parent.0), "the sibling returned to the host accessibility parent");
            cx.a11y.end_window();
            cx.a11y.end_node(token, a11y_tree::Node {
                role: a11y_tree::Role::Window, ..Default::default()
            }, Area::Empty);
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
            assert_eq!(sibling.area().rect(&cx).pos.y, 80., "both stopped boxes and the sibling occupied their slots");
            let mut host_children = None;
            cx.a11y.finish_frame(Area::Empty, |_| Some(1), |_| None, |_| None, |_, bytes| {
                let update = a11y_tree::wire::decode_update(&bytes).expect("valid semantic update");
                if let Some(root) = update.nodes.iter().find(|node| node.id == update.root) {
                    host_children = Some(root.children.clone());
                }
            });
            if frame == 0 {
                assert!(host_children.expect("the accessibility window was published").contains(&sibling_node),
                    "the next sibling was published under the host accessibility parent");
                cx.begin_scroll_container([true, true]);
                let depth = cx.scroll_container_depth();
                cx.action(id!(host_action));
                let actions = cx.new_actions.len();
                on_event.handle_event(&mut cx, &Event::Scroll(ScrollEvent {
                    window_id: window,
                    scroll: dvec2(0., 6.),
                    abs: dvec2(5., 45.),
                    modifiers: Default::default(),
                    handled_x: Default::default(),
                    handled_y: Default::default(),
                    is_mouse: true,
                    time: 0.,
                    phase: ScrollPhase::None,
                }), &mut scope);
                assert_eq!(cx.global::<ObservedDispatch>().event_grants, Some(HostGrants::NONE),
                    "the default Splash dispatched its event without host grants");
                assert_eq!(cx.global::<ObservedDispatch>().draw_grants, Some(HostGrants::CLIPBOARD),
                    "the resumed draw ran with the granted Splash's capabilities");
                assert_eq!(cx.global::<ObservedDispatch>().scroll_depth, Some([depth[0], depth[1] + 1]),
                    "the scrolling View opened its vertical event scope before the child panicked");
                assert_eq!(cx.scroll_container_depth(), depth, "the host kept its enclosing scroll scopes");
                cx.end_scroll_container([true, true]);
                assert_eq!(cx.new_actions.len(), actions, "the host kept its pending actions");
                assert!(!crate::widget_async::splash_vm_is_live(&mut cx, event_id), "the event stopped its isolate");
            }
            assert_eq!(current_splash_vm_id(&mut cx), MAIN_SPLASH_VM_ID, "dispatch returned to the host VM");
            assert_eq!(cx.with_vm(|vm| vm.heap_key()), main, "the host VM survived");
            assert!(!crate::widget_async::splash_vm_is_live(&mut cx, draw_id), "the draw stopped its isolate");
            for (i, stopped) in [&mut on_draw, &mut on_event].into_iter().enumerate() {
                stopped.handle_event(&mut cx, &Event::Signal, &mut scope);
                assert_eq!(stopped.last_errors, ["this app stopped"], "each box reports one stop");
                let label = &stopped.view.children[0].1;
                assert_eq!(label.text(), "this app stopped", "the stopped box shows its error");
                if frame == 0 {
                    stop_labels.push(label.widget_uid());
                } else {
                    assert_eq!(label.widget_uid(), stop_labels[i], "the stop was handled once");
                }
            }
        }
        on_draw.set_text(&mut cx, "");
        assert!(on_draw.view.children.is_empty(), "clearing a stopped body clears the message");
        sibling.stop(&mut cx);
    }
}

#[cfg(test)]
mod style_tests {
    use super::*;
    use crate::desktop_style::{self, DesktopStyle, StyleSheet};
    #[test]
    fn embedded_splash_restyles_its_isolate_without_replacing_edits() {
        let mut cx=Cx::new(Box::new(|_,_|{}));
        let mut splash=cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value=vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            Splash::script_from_value(vm,value)
        });
        splash.set_text(&mut cx,"field := TextInput{text: \"original\"}");
        let field=splash.view.children.iter().find(|(id,_)|*id==id!(field)).unwrap().1.clone();
        let uid=field.widget_uid();
        field.clone().set_text(&mut cx,"edited document");
        cx.with_vm(|vm| {
            desktop_style::install(vm,StyleSheet::load(DesktopStyle::Macos.sheet(true)));
            let source=splash.script_source();
            splash.script_apply(vm,&Apply::ScriptReapply,&mut Scope::empty(),source.into());
        });
        splash.eval_styled_body(&mut cx,true);
        let field=splash.view.children.iter().find(|(id,_)|*id==id!(field)).unwrap().1.clone();
        assert_eq!(field.widget_uid(),uid);
        assert_eq!(field.text(),"edited document");
        cx.with_script_vm_id(splash.vm_id,|vm| {
            let theme=vm.module(id!(theme));
            assert_eq!(vm.value(theme,id!(color_bg_app)).as_color(),Some(0x28282aff));
        });
        splash.stop(&mut cx);
    }

    fn new_splash(cx: &mut Cx) -> Splash {
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            Splash::script_from_value(vm, value)
        })
    }

    /// What a host does on a style change: install the sheet, reapply the
    /// Splash (which notices the new sheet), then let it restyle its isolate.
    fn restyle(cx: &mut Cx, splash: &mut Splash, style: DesktopStyle, dark: bool) {
        cx.with_vm(|vm| {
            desktop_style::install(vm, StyleSheet::load(style.sheet(dark)));
            let source = splash.script_source();
            splash.script_apply(vm, &Apply::ScriptReapply, &mut Scope::empty(), source.into());
        });
        splash.eval_styled_body(cx, true);
    }

    /// A sheet's theme half loads its fonts through `crate_resource`, and an
    /// isolate is stripped of the resource loader before its body first runs.
    /// Without the loader the font member is left without a file and the
    /// isolate's text falls through to the next member of the family.
    #[test]
    fn a_restyle_loads_the_fonts_its_sheet_names_and_leaves_the_body_no_loader() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, "label := Label{text: \"under a sheet\"}");
        restyle(&mut cx, &mut splash, DesktopStyle::Ios, false);
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let theme = vm.module(id!(theme));
            let font = vm.value(theme, id!(font_regular)).as_object().unwrap();
            let family = vm.value(font, id!(font_family)).as_object().unwrap();
            let member = vm.value(family, id!(latin)).as_object().unwrap();
            let res = vm.value(member, id!(res));
            assert!(res.as_handle().is_some(), "the sheet's font member has no file: {:?}", res);
            let modules = vm.modules();
            assert!(vm.value(modules, id!(res)).is_nil(), "the body can reach the resource loader");
        });
        splash.stop(&mut cx);
    }

    #[test]
    fn style_reapply_does_not_stack_startup_timers() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(
            &mut cx,
            "mod.std.start_interval(60.0, || {})\nlabel := Label{text: \"tick\"}",
        );
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        let timers = |cx: &Cx| {
            cx.script_data
                .timers
                .timers
                .iter()
                .filter(|t| t.callback.heap_key() == heap)
                .count()
        };
        assert_eq!(timers(&cx), 1);
        assert_eq!(splash.startup_timers.len(), 1);
        restyle(&mut cx, &mut splash, DesktopStyle::Macos, true);
        assert_eq!(
            timers(&cx),
            1,
            "a style change re-arms the body's interval instead of stacking a second one"
        );
        restyle(&mut cx, &mut splash, DesktopStyle::Windows, false);
        assert_eq!(timers(&cx), 1);
        assert_eq!(splash.startup_timers.len(), 1);
        splash.stop(&mut cx);
        assert_eq!(timers(&cx), 0);
    }

    #[test]
    fn style_reapply_keeps_body_module_state() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(
            &mut cx,
            "mod.state = {count: 0}\nfn bump() { mod.state.count += 1 }\nlabel := Label{text: \"x\"}",
        );
        let count = |cx: &mut Cx, splash: &mut Splash| {
            cx.with_script_vm_id(splash.vm_id, |vm| {
                let state = vm.module(id!(state));
                vm.value(state, id!(count)).as_f64()
            })
        };
        assert!(splash.call_script_fn(&mut cx, id!(bump), &[]));
        assert_eq!(count(&mut cx, &mut splash), Some(1.0));
        assert!(splash.body_modules.contains(&id!(state)), "{:?}", splash.body_modules);
        restyle(&mut cx, &mut splash, DesktopStyle::Macos, true);
        assert_eq!(
            count(&mut cx, &mut splash),
            Some(1.0),
            "the body's `mod.state` must survive a style change, not restart at its literal"
        );
        // The re-run's redefined `fn` works against the restored state.
        assert!(splash.call_script_fn(&mut cx, id!(bump), &[]));
        assert_eq!(count(&mut cx, &mut splash), Some(2.0));
        splash.stop(&mut cx);
    }
}

#[cfg(test)]
mod live_edit_tests {
    use super::*;

    /// The host's live edit, as `app_main` makes it: the edited source evaluated again in
    /// reload mode and applied to the tree with `Apply::Reload`, in the host's VM.
    fn live_edit(cx: &mut Cx, host: &WidgetRef, value: fn(&mut ScriptVm) -> ScriptValue) {
        cx.reload_generation += 1;
        cx.with_vm(|vm| {
            let value = vm.with_reload(value);
            host.clone().script_apply(vm, &Apply::Reload, &mut Scope::empty(), value);
        });
    }

    fn child(view: &View, id: LiveId) -> WidgetRef {
        view.children.iter().find(|(child, _)| *child == id).unwrap().1.clone()
    }

    /// A live edit walks the host's tree in the host's VM. A Splash in it holds a tree its
    /// isolate made, in the isolate's heap: the walk updates the Splash's own fields (the
    /// slot its host gives it), and the isolate takes the edit in its own VM, running its
    /// body again on its next draw.
    #[test]
    fn a_live_edit_stops_at_the_splash_and_the_isolate_takes_it_in_its_own_vm() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let host = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {
                use mod.prelude.widgets.* View{surface := Splash{width: Fill height: Fit}}
            });
            WidgetRef::script_from_value(vm, value)
        });
        let surface = child(&host.borrow::<View>().unwrap(), id!(surface));
        surface.set_text(&mut cx, "field := TextInput{text: \"original\"}");
        let field = child(&surface.borrow::<Splash>().unwrap().view, id!(field));
        let uid = field.widget_uid();
        field.clone().set_text(&mut cx, "edited");
        let isolate_heap = surface.borrow_mut::<Splash>().unwrap().isolate_heap_key(&mut cx).unwrap();
        assert_eq!(field.script_source_heap_key(), isolate_heap, "premise: the isolate made the body's widgets");

        live_edit(&mut cx, &host, |vm| {
            vm.eval(makepad_script::script! {
                use mod.prelude.widgets.* View{surface := Splash{width: Fill height: Fill}}
            })
        });
        let mut splash = surface.borrow_mut::<Splash>().unwrap();
        assert_eq!(splash.walk(&mut cx).height, Size::fill(), "the edit reaches the Splash's own fields");
        assert_ne!(splash.reloaded_at, cx.reload_generation, "its next draw runs the body again");

        // What its draw does after the pass.
        splash.eval_styled_body(&mut cx, true);
        assert_eq!(splash.walk(&mut cx).height, Size::fill(), "the body's run keeps the host's slot");
        let field = child(&splash.view, id!(field));
        assert_eq!(field.widget_uid(), uid, "the isolate's tree is the one it had");
        assert_eq!(field.text(), "edited", "runtime state survives the edit");
        assert_eq!(field.script_source_heap_key(), isolate_heap, "and the isolate applied it");
        splash.stop(&mut cx);
    }
}

#[cfg(test)]
pub(crate) mod guest_funnels {
    use super::*;

    /// Every path that gives guest source to a Splash VM belongs here. A nonempty
    /// cargo manifest would make that source eligible for scoped host grants.
    pub(crate) const GUEST_FUNNELS: &[(&str, fn(&mut Cx, &str) -> Vec<String>)] = &[
        ("Splash body", |cx, source| {
            let mut splash = cx.with_vm(Splash::script_new_with_default);
            splash.set_text(cx, source);
            splash.last_errors.clone()
        }),
        ("Splash reload/restyle body", |cx, source| {
            let mut splash = cx.with_vm(Splash::script_new_with_default);
            splash.set_text(cx, "View{}");
            // A fresh file forces reload to create a body with its own metadata.
            splash.set_debug_name("restyled-funnel");
            splash.body.set(source);
            splash.restyle_theme(cx);
            splash.last_errors.clone()
        }),
        ("validate_splash_body", |cx, source| validate_splash_body(cx, source, false)),
        ("Markdown fenced Splash (AI Chat)", |cx, source| {
            // The rich-text widget delivers the extracted fence through this
            // WidgetRef. Flow's test also runs the actual Markdown parser.
            let item = cx.with_vm(|vm| {
                let value = vm.eval(makepad_script::script! {
                    use mod.widgets.* View{splash_view := Splash{allow_net: true}}
                });
                WidgetRef::script_from_value(vm, value)
            });
            let target = item.widget(cx, ids!(splash_view));
            target.set_text(cx, source);
            target.as_splash().last_errors()
        }),
    ];

    #[derive(Default)]
    struct GuestBodies(Vec<(u16, Option<(String, String)>)>);

    const PROBE_CALL: &str = "mod.guest_funnel_probe.record()";

    // Read provenance in the executing guest so validation can free its VM as usual.
    fn install_probe(vm: &mut ScriptVm) {
        let probe = vm.new_module(id!(guest_funnel_probe));
        vm.add_method(probe, id!(record), &[], |vm, _| {
            for index in 0..vm.body_count() {
                let body = u16::try_from(index).unwrap();
                if vm.body_text(ScriptIp { body, index: 0 }).is_some_and(|(_, text)| text.contains(PROBE_CALL)) {
                    let module = vm.body_module(body);
                    vm.cx_mut().global::<GuestBodies>().0.push((body, module));
                }
            }
            NIL
        });
    }

    #[test]
    fn guest_funnels_evaluate_source_with_an_empty_manifest() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(install_probe);
        let source = format!("let observed = {PROBE_CALL}");
        for &(funnel, run) in GUEST_FUNNELS {
            let errors = run(&mut cx, &source);
            assert!(errors.is_empty(), "{funnel}: {errors:?}");
            let bodies = std::mem::take(&mut cx.global::<GuestBodies>().0);
            assert!(!bodies.is_empty(), "{funnel} did not execute the guest source");
            for (body, module) in bodies {
                let (manifest, path) = module.unwrap_or_else(|| panic!("{funnel}: missing module for body {body}"));
                assert!(manifest.is_empty(), "{funnel}: guest body {body} ({path}) has manifest {manifest:?}");
            }
        }
        crate::widget_async::gc_dead_splash_isolates(&mut cx);
    }
}

#[cfg(test)]
mod host_io_validation_tests {
    use super::*;

    #[test]
    fn validation_scratch_is_removed_on_drop() {
        let scratch = ValidationScratch::new(MAIN_SPLASH_VM_ID).unwrap();
        let path = scratch.0.clone();
        std::fs::write(path.join("private.json"), "private").unwrap();
        assert!(path.join("private.json").exists());
        drop(scratch);
        assert!(!path.exists());
    }

    #[test]
    fn host_io_validation_blocks_resources_and_has_only_empty_storage() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        assert!(validate_splash_body(&mut cx, "Label{text: \"safe\"}", false).is_empty(), "a safe widget validates");
        assert!(!validate_splash_body(&mut cx, "let resource = http_resource(\"http://127.0.0.1:9/private\")", false).is_empty(), "offline validation refuses HTTP resources");
        assert!(!validate_splash_body(&mut cx, "let resource = file_resource(\"/private\")", false).is_empty(), "offline validation refuses file resources");
        let source = r#"use mod.std.assert
            assert(!fs.exists("/items.json"))
            fs.write("/items.json", "validation only")
            assert(fs.read("/items.json") == "validation only")
            Label{text: "safe"}
        "#;
        let errors = validate_splash_body(&mut cx, source, false);
        assert!(errors.is_empty(), "{errors:?}");
        let errors = validate_splash_body(&mut cx, source, false);
        assert!(errors.is_empty(), "a second validation must have fresh storage: {errors:?}");
    }

    #[test]
    fn host_io_validation_removes_its_storage_and_host_requests() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let source = r#"fs.write("/items.json", "validation only")
            mod.host.request("network.http", {url: "https://example.invalid/"}, fn(result) {
                mod.observed = result.is_ok
            })
            Label{text: "safe"}
        "#;
        let errors = validate_splash_body(&mut cx, source, false);
        assert!(errors.is_empty(), "the hosted body must validate with its storage write and request: {errors:?}");
        let jail = LAST_VALIDATION_JAIL.with_borrow_mut(Option::take).expect("validation had a jail");
        assert!(!jail.exists(), "validation left its jail behind");
        assert!(crate::splash_host::take_splash_host_requests().is_empty(), "validation leaked a host request");
        assert!(crate::splash_host::callbacks_are_empty(), "validation left a host callback in the bridge");
    }
}

#[cfg(test)]
mod prefix_tests {
    /// The reported-line offsets match the prefix the UI domain makes.
    #[test]
    fn the_prefix_line_counts_match_the_domain_prefix() {
        assert_eq!(super::splash_prefix(false).matches('\n').count() as u32, super::SPLASH_PREFIX_LINES);
        assert_eq!(super::splash_prefix(true).matches('\n').count() as u32, super::SPLASH_NET_PREFIX_LINES);
    }
}

#[cfg(test)]
mod theme_tests {
    use super::*;
    use crate::splash_host::{splash_host_respond, take_splash_host_requests, SplashRespondOutcome};
    use crate::widget_async::{set_splash_theme, set_splash_theme_script, SplashThemeScript};

    fn host_script(title: &str) -> SplashThemeScript {
        SplashThemeScript {
            theme: format!("mod.theme.test_title = {title}"),
            widgets: String::new(),
        }
    }

    fn new_splash(cx: &mut Cx) -> Splash {
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(makepad_script::script! {use mod.widgets.* Splash{}});
            Splash::script_from_value(vm, value)
        })
    }

    fn module_value(cx: &mut Cx, splash: &Splash, module: LiveId, key: LiveId) -> ScriptValue {
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let module = vm.module(module);
            vm.value(module, key)
        })
    }

    /// The isolate's `theme.test_title`, once its theme proves intact.
    fn theme_token(cx: &mut Cx, splash: &Splash) -> Option<u32> {
        assert!(module_value(cx, splash, id!(theme), id!(beveling)).as_f64().is_some(), "the host script lost the theme's own values");
        module_value(cx, splash, id!(theme), id!(test_title)).as_color()
    }

    /// The token as the body's own functions see it.
    fn seen_token(cx: &mut Cx, splash: &mut Splash) -> Option<u32> {
        assert!(splash.call_script_fn(cx, id!(record), &[]));
        module_value(cx, splash, id!(state), id!(seen)).as_color()
    }

    fn is_on_theme(cx: &mut Cx, splash: &Splash, theme: LiveId) -> bool {
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let themes = vm.module(id!(themes));
            vm.value(themes, theme).as_object() == Some(vm.module(id!(theme)))
        })
    }

    fn timers(cx: &Cx, heap: usize) -> usize {
        cx.script_data.timers.timers.iter().filter(|t| t.callback.heap_key() == heap).count()
    }

    /// Restyles an isolate the host's change left stale, returning the script errors that raised.
    fn restyle(cx: &mut Cx, splash: &mut Splash) -> Vec<String> {
        assert!(splash.needs_restyle(), "the host's change must restyle the isolate");
        cx.with_script_vm_id(splash.vm_id, |vm| vm.capture_errors());
        splash.restyle_theme(cx);
        cx.with_script_vm_id(splash.vm_id, |vm| {
            let mut errors = vm.take_errors();
            // Every eval of a body raises this as the parser auto-closes the prefix's
            // open `View{`; outside a capture, Splash silences it.
            errors.retain(|error| !error.contains("pop_stack_value on empty stack"));
            errors
        })
    }

    const BODY: &str = "mod.state = {seen: nil, count: 0}\n\
        fn record() { mod.state.seen = theme.test_title; }\n\
        fn bump() { mod.state.count += 1 }\n\
        field := TextInput{text: \"original\"}\n\
        label := Label{text: \"x\" draw_text +: {color: theme.test_title}}";

    #[test]
    fn running_isolate_restyles_to_a_new_host_script() {
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, BODY);
        assert_eq!(theme_token(&mut cx, &splash), Some(0x112233ff));
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x112233ff));
        assert!(!splash.needs_restyle());

        assert!(splash.call_script_fn(&mut cx, id!(bump), &[]));
        let field = splash.view.children.iter().find(|(id, _)| *id == id!(field)).unwrap().1.clone();
        let uid = field.widget_uid();
        field.clone().set_text(&mut cx, "edited");

        set_splash_theme_script(host_script("#x445566"));
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert!(!splash.needs_restyle());
        assert_eq!(theme_token(&mut cx, &splash), Some(0x445566ff));
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x445566ff), "the body must run again on the new theme");
        assert_eq!(module_value(&mut cx, &splash, id!(state), id!(count)).as_f64(), Some(1.0), "`mod.state` must survive");
        let field = splash.view.children.iter().find(|(id, _)| *id == id!(field)).unwrap().1.clone();
        assert_eq!(field.widget_uid(), uid);
        assert_eq!(field.text(), "edited");
        splash.stop(&mut cx);
    }

    #[test]
    fn switching_away_and_back_restyles_nothing() {
        set_splash_theme(SplashTheme::Light);
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, BODY);

        set_splash_theme(SplashTheme::Dark);
        set_splash_theme(SplashTheme::Light);
        set_splash_theme_script(host_script("#x445566"));
        set_splash_theme_script(host_script("#x112233"));
        assert!(!splash.needs_restyle(), "the same theme and script as before need no restyle");

        set_splash_theme(SplashTheme::Dark);
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert!(is_on_theme(&mut cx, &splash, id!(dark)));
        splash.stop(&mut cx);
    }

    #[test]
    fn restyle_drops_the_previous_runs_timers_and_requests() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_host_tag(&mut cx, Some("restyle-test".into()));
        splash.set_text(
            &mut cx,
            "fn later() { mod.std.start_timeout(60.0, || {}) }\n\
             host.request(\"test.boot\", {}, fn(r) {})\n\
             label := Label{text: \"x\"}",
        );
        let heap = splash.isolate_heap_key(&mut cx).unwrap();
        assert!(splash.call_script_fn(&mut cx, id!(later), &[]));
        assert_eq!(timers(&cx, heap), 1);
        let boot: Vec<_> = take_splash_host_requests().into_iter().filter(|r| r.heap_key == heap).collect();
        assert_eq!(boot.len(), 1);

        set_splash_theme_script(host_script("#x010203"));
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert_eq!(timers(&cx, heap), 0, "a handler's timer from the last run must not outlive it");
        assert!(matches!(
            splash_host_respond(&mut cx, heap, boot[0].req_id, Ok("null")),
            SplashRespondOutcome::NoCallback
        ), "the last run's pending request must not call back into the new one");
        let rerun: Vec<_> = take_splash_host_requests().into_iter().filter(|r| r.heap_key == heap).collect();
        assert_eq!(rerun.len(), 1, "the body's boot request is made again");
        splash.stop(&mut cx);
    }

    #[test]
    fn pinned_isolate_keeps_its_stock_theme() {
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_theme(&mut cx, Some(SplashTheme::Light));
        splash.set_text(&mut cx, "label := Label{text: \"x\"}");
        assert_eq!(theme_token(&mut cx, &splash), None, "a pinned isolate gets no host script");
        assert!(is_on_theme(&mut cx, &splash, id!(light)));

        set_splash_theme_script(host_script("#x445566"));
        assert!(!splash.needs_restyle(), "the host's changes leave a pinned isolate alone");

        splash.set_theme(&mut cx, None);
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert!(is_on_theme(&mut cx, &splash, id!(dark)), "unpinned, it takes the host's theme");
        assert_eq!(theme_token(&mut cx, &splash), Some(0x445566ff));
        splash.stop(&mut cx);
    }

    #[test]
    fn restricted_isolate_restyles_too() {
        set_splash_theme_script(host_script("#x112233"));
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut splash = new_splash(&mut cx);
        splash.set_text(&mut cx, BODY);
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x112233ff));

        set_splash_theme_script(host_script("#x445566"));
        // Registering the widgets again needs the resources the trusted boot loaded.
        assert_eq!(restyle(&mut cx, &mut splash), Vec::<String>::new());
        assert_eq!(seen_token(&mut cx, &mut splash), Some(0x445566ff));
        splash.stop(&mut cx);
    }
}

#[cfg(test)]
mod g1_guard_tests {
    use super::*;
    use crate::makepad_draw::text::selection::{Cursor, Selection};
    use crate::makepad_platform::event::TextClipboardEvent;
    use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};
    use crate::text_input::TextInput;
    use crate::widget_async::with_isolate;

    fn mount(cx: &mut Cx, grants: Option<HostGrants>, body: &str) -> Splash {
        let mut splash = cx.with_vm(Splash::script_new_with_default);
        if let Some(grants) = grants {
            splash.set_grants(grants);
        }
        splash.set_text(cx, body);
        assert!(splash.last_errors.is_empty(), "guest body must load: {:?}", splash.last_errors);
        splash
    }

    #[test]
    fn default_splash_blocks_link_label_copy_button_and_text_clipboard_while_granted_allows_them() {
        const URL: &str = "https://example.invalid/";
        const BODY: &str = r#"
            flow: Down
            link := LinkLabel{ width: 80 height: 30 text: "go" url: "https://example.invalid/" }
            copy := Button{ width: 80 height: 30 text: "copy" text_to_copy: "secret" }
            input := TextInput{ width: 100 height: 30 text: "hello world" }
        "#;

        #[derive(Default)]
        struct Mounted(WidgetRef);
        let mut cx = Cx::new(Box::new(|cx, event| {
            let root = cx.global::<Mounted>().0.clone();
            root.handle_event(cx, event, &mut Scope::empty());
        }));
        cx.with_vm(crate::script_mod);
        let window = WindowHandle::new(&mut cx);
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(120., 100.);
        pass.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);

        for grants in [None, Some(HostGrants::OPEN_URL.union(HostGrants::CLIPBOARD))] {
            let splash = mount(&mut cx, grants, BODY);
            let root = WidgetRef::new_with_inner(Box::new(splash));
            cx.global::<Mounted>().0 = root.clone();
            {
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(&mut cx, &event);
                let mut cx = Cx2d::new(&mut draw);
                cx.begin_pass(&pass, None);
                list.begin_always(&mut cx);
                cx.begin_root_turtle(size, Layout::flow_down());
                root.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fixed(size.x, size.y));
                cx.end_pass_sized_turtle();
                list.end(&mut cx);
                cx.end_pass(&pass);
            }

            let click = |cx: &mut Cx, child: &WidgetRef| {
                let area = child.area();
                let rect = area.clipped_rect(cx);
                assert!(area.is_valid(cx) && rect.size.x > 0. && rect.size.y > 0., "click target must be drawn");
                let at = rect.center();
                for msg in [
                    StudioToApp::MouseDown(RemoteMouseDown { x: at.x, y: at.y, button_raw_bits: 1, time: 1., ..Default::default() }),
                    StudioToApp::MouseUp(RemoteMouseUp { x: at.x, y: at.y, button_raw_bits: 1, time: 1.1, ..Default::default() }),
                ] {
                    cx.dispatch_studio_msg(msg, window.window_id(), dvec2(0., 0.));
                }
            };
            let link = root.child(id!(link));
            let copy = root.child(id!(copy));
            let input = root.child(id!(input));
            let _ = cx.take_platform_ops();
            click(&mut cx, &link);
            let urls: Vec<_> = cx.take_platform_ops().into_iter().filter_map(|op| match op {
                CxOsOp::OpenUrl { url, in_place } => Some((url, in_place)),
                _ => None,
            }).collect();
            assert_eq!(urls, grants.map(|_| (URL.to_owned(), OpenUrlInPlace::No)).into_iter().collect::<Vec<_>>(),
                "link click opens its exact URL only with OPEN_URL");

            let copies = |cx: &mut Cx| cx.take_platform_ops().into_iter().filter_map(|op| match op {
                CxOsOp::CopyToClipboard(write) => Some(write.text),
                _ => None,
            }).collect::<Vec<_>>();
            let expected = grants.map(|_| "secret".to_owned()).into_iter().collect::<Vec<_>>();
            click(&mut cx, &copy);
            assert_eq!(copies(&mut cx), expected, "pointer press copies exactly once only with CLIPBOARD");
            root.handle_event(&mut cx, &Event::A11yAction(a11y_tree::ActionRequest {
                req: 1, node: a11y_tree::NodeId::widget(copy.widget_uid().0),
                action: a11y_tree::Actions::PRESS, arg: a11y_tree::ActionArg::None,
            }), &mut Scope::empty());
            assert_eq!(copies(&mut cx), expected, "accessibility press copies exactly once only with CLIPBOARD");

            {
                let mut field = input.borrow_mut::<TextInput>().expect("input is a TextInput");
                field.take_key_focus(&mut cx);
                field.set_selection(&mut cx, Selection { anchor: Cursor::default(), cursor: Cursor { index: 5, ..Default::default() } });
            }
            cx.handle_actions(); // Deliver the queued button action and commit the field's focus.
            assert!(cx.has_key_focus(input.area()), "clipboard events must reach the focused field");
            let selected = grants.map(|_| "hello".to_owned());
            let copy_event = TextClipboardEvent::default();
            root.handle_event(&mut cx, &Event::TextCopy(copy_event.clone()), &mut Scope::empty());
            assert_eq!(copy_event.written().map(|w| w.text), selected, "copy returns the selection only with CLIPBOARD");
            assert_eq!(input.text(), "hello world", "copy preserves the selection's text");
            let cut_event = TextClipboardEvent::default();
            root.handle_event(&mut cx, &Event::TextCut(cut_event.clone()), &mut Scope::empty());
            assert_eq!(cut_event.written().map(|w| w.text), selected, "cut returns the selection only with CLIPBOARD");
            assert_eq!(input.text(), if grants.is_some() { " world" } else { "hello world" },
                "only a granted cut removes the selection");
            root.borrow_mut::<Splash>().unwrap().stop(&mut cx);
        }
    }

    #[test]
    fn nested_splash_cannot_escalate_allow_net_or_desktop_grants() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut outer = mount(&mut cx, None, "online := Splash{ allow_net: true }\ndesktop := Splash{}");
        let outer_id = outer.vm_id;
        assert_eq!(outer.granted, HostGrants::NONE, "outer Splash must have default grants");
        with_isolate(&mut cx, outer_id, |cx| {
            for (name, widget) in &outer.view.children {
                let mut inner = widget.borrow_mut::<Splash>().expect("nested Splash");
                if *name == id!(desktop) {
                    inner.set_grants(HostGrants::DESKTOP_ALL);
                } else {
                    assert!(inner.allow_net, "the nested DSL must request NETWORK");
                }
                inner.set_text(cx, r#"lbl := Label{ text: "hi" }"#);
                assert!(inner.last_errors.is_empty(), "nested body must load: {:?}", inner.last_errors);
                assert_ne!(inner.vm_id, MAIN_SPLASH_VM_ID, "nested Splash allocated an isolate");
                assert_ne!(inner.vm_id, outer_id, "nested Splash has its own isolate");
                assert_eq!(inner.granted, HostGrants::NONE, "parent restricts the nested grant request");
                cx.with_script_vm_id(inner.vm_id, |vm| {
                    assert_eq!(vm.cx().script_data.std.grants(), HostGrants::NONE, "nested VM has no persistent grants");
                    assert!(vm.cx().script_data.std.net.is_none(), "nested VM has no network runtime");
                });
                inner.stop(cx);
            }
        });
        assert_eq!(outer.view.children.len(), 2, "both nested requests were exercised");
        outer.stop(&mut cx);
    }

    #[test]
    fn splash_set_grants_none_overrides_dsl_allow_net() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut splash = cx.with_vm(Splash::script_new_with_default);
        splash.set_allow_net(true);
        splash.set_grants(HostGrants::NONE);
        splash.set_text(&mut cx, "lbl := Label{}");
        assert!(splash.last_errors.is_empty(), "offline body must load");
        assert_ne!(splash.vm_id, MAIN_SPLASH_VM_ID, "the host override was applied to an allocated isolate");
        assert_eq!(splash.granted, HostGrants::NONE, "the override wins over allow_net");
        cx.with_script_vm_id(splash.vm_id, |vm| {
            assert_eq!(vm.cx().script_data.std.grants(), HostGrants::NONE, "guest sees the override");
            assert!(vm.cx().script_data.std.net.is_none(), "offline VM has no network runtime");
            vm.capture_errors();
            let result = vm.eval(makepad_script::script! {
                mod.net.http_request(mod.net.HttpRequest{url: "about:blank"}, mod.net.HttpEvents{})
            });
            let errors = vm.take_errors();
            assert!(result.is_err() && errors.iter().any(|e| e.contains("host request")),
                "guest HTTP calls must be denied by the grant: {errors:?}");
            for read in [
                makepad_script::script! { mod.theme.font_label.font_family[0].res.path },
                makepad_script::script! { mod.theme.font_label.font_family[0].res.data },
            ] {
                vm.capture_errors();
                let result = vm.eval(read);
                let errors = vm.take_errors();
                assert!(result.is_err() && errors.iter().any(|e| e.contains("local resource access")),
                    "an offline guest cannot read a theme resource's path or bytes: {result:?} {errors:?}");
            }
        });
        let path = cx.with_vm(|vm| {
            let path = vm.eval(makepad_script::script! { mod.theme.font_label.font_family[0].res.path });
            vm.string_with(path, |_, s| s.to_owned()).unwrap_or_default()
        });
        assert!(path.ends_with("IBMPlexSans-Text.ttf"), "the host still reads its own resource's path: {path:?}");
        splash.stop(&mut cx);
    }
}
