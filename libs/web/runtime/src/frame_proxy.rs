#![forbid(unsafe_code)]
//! Cross-origin `WindowProxy` / `Location` security membrane (HTML §7.2.3.1, §7.4)
//! and isolated ECMAScript and WebIDL realms for child documents.

use crate::collections_js::parse_col_index;
use crate::html_interfaces::{child_iframes, make_window_properties_proxy};
use crate::js_host::{accessor, arg, field, method, own, host_parts, with_host, HostClass, Intrinsics, WebHost};
use crate::messaging_js::{define_interface, dyn_id, new_proto};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectClass, PropFlags, RealmId};
use makepad_web_dom::{Dom, Namespace, NodeHandle, NodeId};
use makepad_web_net::{Origin, Url};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Immutable snapshot of a pristine Realm-0 WebIDL prototype/constructor/namespace
/// captured right after `install_realm` (before any page script runs), so parent
/// script mutations/overwrites/deletions on `Document.prototype` etc. can never
/// taint subsequently created iframe realms.
pub(crate) struct PristineObj {
    pub proto: Option<ObjId>,
    pub props: Vec<(Atom, SlotValue, PropFlags)>,
    pub array_elems: Option<Vec<JsValue>>,
    pub host_internal: Option<Vec<JsValue>>,
}

pub(crate) fn trace_properties(tr: &mut GcTracer<'_>, props: &[(Atom, SlotValue, PropFlags)]) {
    for &(key, slot, _) in props {
        tr.mark_atom(key);
        match slot {
            SlotValue::Data(v) => tr.mark_value(v),
            SlotValue::Accessor { get, set } => {
                if let Some(g) = get { tr.mark_obj(g); }
                if let Some(s) = set { tr.mark_obj(s); }
            }
        }
    }
}

impl PristineObj {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(p) = self.proto {
            tr.mark_obj(p);
        }
        trace_properties(tr, &self.props);
        if let Some(elems) = &self.array_elems {
            for &v in elems { tr.mark_value(v); }
        }
        if let Some(slots) = &self.host_internal {
            for &v in slots { tr.mark_value(v); }
        }
    }
}

/// Captures a snapshot of all pristine Realm-0 WebIDL prototypes, constructors,
/// and global namespaces before any page script executes.
pub(crate) fn snapshot_pristine_webidl(vm: &mut Vm, h: &mut WebHost) {
    let root_global = h.frames.root_global_or(vm);
    let stop: HashSet<ObjId> = [
        root_global,
        vm.realm.object_proto,
        vm.realm.function_proto,
        vm.realm.error_protos[0],
        vm.realm.iterator_proto,
        vm.realm.async_iterator_proto,
    ]
    .into_iter()
    .chain(vm.object_proto(h.bootstrap_root_proto("Window")))
    .collect();

    let mut objs: HashMap<ObjId, PristineObj> = HashMap::new();
    let mut stack: Vec<(ObjId, usize)> = Vec::new();
    stack.extend(h.bootstrap_root_protos().map(|(_, p)| (p, 0)));

    stack.extend(h.nav_slots.iter().filter_map(|v| v.as_obj()).map(|o| (o, 0)));

    let mut root_props = Vec::new();
    for &key in &h.frames.intrinsic_keys {
        if let Some((slot, flags)) = vm.get_own(root_global, key) {
            root_props.push((key, slot, flags));
            match slot {
                SlotValue::Data(v) => {
                    if let Some(o) = v.as_obj() { stack.push((o, 0)); }
                }
                SlotValue::Accessor { get, set } => {
                    if let Some(g) = get { stack.push((g, 0)); }
                    if let Some(s) = set { stack.push((s, 0)); }
                }
            }
        }
    }

    while let Some((src, depth)) = stack.pop() {
        if depth > 12 || stop.contains(&src) || objs.contains_key(&src) {
            continue;
        }
        let is_native = vm.object_class(src) == ObjectClass::NativeFn;
        let is_host = vm.host_data(src).is_some();
        let is_array = vm.is_array(JsValue::from_obj(src));
        let is_ordinary = vm.object_class(src) == ObjectClass::Ordinary;
        if !is_native && !is_host && !is_array && !is_ordinary {
            continue;
        }
        let proto = vm.object_proto(src);
        if let Some(p) = proto {
            stack.push((p, depth + 1));
        }
        let mut props = Vec::new();
        for key in vm.own_keys(src) {
            if let Some((slot, flags)) = vm.get_own(src, key) {
                props.push((key, slot, flags));
                match slot {
                    SlotValue::Data(v) => {
                        if let Some(o) = v.as_obj() { stack.push((o, depth + 1)); }
                    }
                    SlotValue::Accessor { get, set } => {
                        if let Some(g) = get { stack.push((g, depth + 1)); }
                        if let Some(s) = set { stack.push((s, depth + 1)); }
                    }
                }
            }
        }
        let array_elems = if is_array {
            let elems = vm.dense_elements(src).cloned();
            if let Some(es) = &elems {
                for &v in es {
                    if let Some(o) = v.as_obj() { stack.push((o, depth + 1)); }
                }
            }
            elems
        } else {
            None
        };
        let host_internal = if is_host {
            let slots = vm.host_internal(src).map(|s| s.to_vec());
            if let Some(ss) = &slots {
                for &v in ss {
                    if let Some(o) = v.as_obj() { stack.push((o, depth + 1)); }
                }
            }
            slots
        } else {
            None
        };
        objs.insert(src, PristineObj { proto, props, array_elems, host_internal });
    }
    h.frames.pristine_objs = objs;
    h.frames.pristine_root_props = root_props;
}

/// Native functions use their own realm's document even when called from another window.
pub(crate) struct IsolatedRealm {
    /// Captured at installation so host tasks can check identity outside VM entries.
    pub realm_incarnation: u64,
    pub base_global: ObjId,
    /// This window's copy of each root interface prototype; read through [`Self::proto`].
    protos: Rc<HashMap<&'static str, ObjId>>,
    pub intrinsics: Intrinsics,
    pub raf_wrap_factory: Option<ObjId>,
    pub window_props_proxy: ObjId,
    pub intrinsic_keys: Vec<Atom>,
    pub iframe: NodeId,
    pub doc: NodeId,
    /// This window's `navigator` values and `screen.orientation`.
    pub nav_slots: Vec<JsValue>,
    pub screen_orientation: Option<ObjId>,
    /// The page's WebGL prototypes, each with this realm's copy.
    #[cfg(feature = "webgl")]
    pub webgl_protos: Vec<(ObjId, ObjId)>,
}

impl IsolatedRealm {
    /// This window's copy of the root interface prototype `name`.
    #[inline]
    pub(crate) fn proto(&self, name: &str) -> Option<ObjId> {
        self.protos.get(name).copied()
    }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.base_global);
        for &p in self.protos.values() {
            tr.mark_obj(p);
        }
        self.intrinsics.trace(tr);
        tr.mark_obj(self.window_props_proxy);
        if let Some(f) = self.raf_wrap_factory {
            tr.mark_obj(f);
        }
        for &atom in &self.intrinsic_keys {
            tr.mark_atom(atom);
        }
        for &v in &self.nav_slots {
            tr.mark_value(v);
        }
        if let Some(o) = self.screen_orientation {
            tr.mark_obj(o);
        }
        #[cfg(feature = "webgl")]
        for &(_, copy) in &self.webgl_protos {
            tr.mark_obj(copy);
        }
    }
}

/// The relevant global of a native operation, independent of its caller or receiver.
pub(crate) fn current_frame_realm<'a>(vm: &Vm, h: &'a WebHost) -> Option<&'a IsolatedRealm> {
    let rid = vm.current_realm();
    if rid.0 == 0 { return None; }
    h.frames.isolated_realms.get(&rid)
}

/// Identifies the currently executing JS browsing context (`None` = top-level, `Some(iframe)` = child).
pub(crate) fn caller_context(vm: &Vm, h: &WebHost) -> Option<NodeId> {
    script_context(vm, h, false)
}

/// The browsing context of the entry settings object: of the innermost running script, else of
/// the function the host called.
pub(crate) fn entry_context(vm: &Vm, h: &WebHost) -> Option<NodeId> {
    script_context(vm, h, true)
}

fn script_context(vm: &Vm, h: &WebHost, entry: bool) -> Option<NodeId> {
    let running = if entry {
        vm.frames.iter().rev().find(|f| vm.is_script_func(f.func)).or_else(|| vm.frames.first())
    } else {
        vm.frames.last()
    };
    if let Some(frame) = running {
        if let Some(&(doc, _)) = h.frames.func_realms.get(&frame.func) { return doc_context(h, doc); }
        return realm_context(h, vm.fn_realm_of(frame.closure));
    }
    // A native that a promise job calls has no script below it and speaks for its own window, not
    // for the one whose task ran the job. The traps of a window proxy are of realm 0: their caller.
    let realm = vm.native_caller_realm.and_then(|caller| [vm.current_realm(), caller].into_iter().find(|r| r.0 != 0));
    realm.map_or(h.frames.active_frame, |realm| realm_context(h, realm))
}

/// The context that shows `doc`. Script of a document that another one replaced is in no context
/// any more and keeps the origin it had: the document itself stands for it, which is the context
/// of no window.
fn doc_context(h: &WebHost, doc: NodeId) -> Option<NodeId> {
    if doc == h.page.doc { return None; }
    Some(h.frames.by_doc.get(&doc).copied().unwrap_or(doc))
}

/// The context of the functions of `realm`, as [`doc_context`] has it.
fn realm_context(h: &WebHost, realm: RealmId) -> Option<NodeId> {
    h.frames.isolated_realms.get(&realm).and_then(|r| doc_context(h, r.doc))
}

/// The document a context stands for, shown or last shown.
fn latest_doc(h: &WebHost, ctx: Option<NodeId>) -> Option<NodeId> {
    let Some(id) = ctx else { return Some(h.page.doc) };
    match h.frames.by_iframe.get(&id) {
        Some(frame) => Some(frame.doc),
        None => h.page.dom.node(id).is_some_and(|n| n.is_document()).then_some(id),
    }
}

/// The calling realm (`RealmId`) for error/wrapper allocation per HTML §7.2.3.1.
pub(crate) fn caller_realm_id(vm: &Vm, h: &WebHost) -> RealmId {
    if let Some(rid) = vm.native_caller_realm {
        // What a promise job calls is of the realm of the script that queued it.
        return if vm.frames.is_empty() && vm.current_realm().0 != 0 { vm.current_realm() } else { rid };
    }
    if let Some(ctx) = caller_context(vm, h) {
        if let Some(rid) = h.frames.by_iframe.get(&ctx).and_then(|f| f.js).map(|r| r.realm_id) {
            return rid;
        }
    }
    vm.current_realm()
}

/// The API base URL of the entry settings object, which `Location` resolves against.
pub(crate) fn entry_base(vm: &Vm, h: &WebHost) -> makepad_web_net::Url {
    let doc = context_doc(h, entry_context(vm, h)).unwrap_or(h.page.doc);
    if doc == h.page.doc { h.page.base.clone() } else { h.document_base(doc) }
}

/// The active `Document` node of browsing context `ctx`, if active.
pub(crate) fn context_doc(h: &WebHost, ctx: Option<NodeId>) -> Option<NodeId> {
    latest_doc(h, ctx).filter(|_| ctx.and_then(|id| h.frames.by_iframe.get(&id)).is_none_or(|f| f.active))
}

/// The active or last `Window` object of browsing context `ctx`, if initialized.
pub(crate) fn context_window(vm: &Vm, h: &WebHost, ctx: Option<NodeId>) -> Option<ObjId> {
    match ctx {
        None => Some(h.frames.root_global_or(vm)),
        Some(iframe) => h.frames.by_iframe.get(&iframe).and_then(|f| f.window()),
    }
}

/// The active or last `Location` object of browsing context `ctx`.
pub(crate) fn context_location(h: &WebHost, ctx: Option<NodeId>) -> Option<ObjId> {
    match ctx {
        None => h.location,
        Some(iframe) => h.frames.by_iframe.get(&iframe).and_then(|f| f.location()),
    }
}

/// The `RealmId` of browsing context `ctx`.
pub(crate) fn context_realm(h: &WebHost, ctx: Option<NodeId>) -> RealmId {
    match ctx {
        None => RealmId(0),
        Some(iframe) => h.frames.by_iframe.get(&iframe).and_then(|f| f.js).map_or(RealmId(0), |r| r.realm_id),
    }
}

/// `ctx`'s `parent` as `caller` sees it: `null` once the frame lost its container.
pub(crate) fn parent_value(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>, caller: Option<NodeId>) -> JsValue {
    if ctx.is_some_and(|iframe| !h.frames.popups.contains_key(&iframe) && !h.is_in_active_doc(iframe)) {
        return JsValue::NULL;
    }
    let parent = parent_context_of(h, ctx);
    window_ref_for(vm, h, parent, caller).map_or(JsValue::NULL, JsValue::from_obj)
}

/// `ctx`'s `top` as `caller` sees it: `null` once a frame above it lost its container.
pub(crate) fn top_value(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>, caller: Option<NodeId>) -> JsValue {
    if ctx.is_some_and(|iframe| !h.frames.popups.contains_key(&iframe) && !h.is_in_active_doc(iframe)) {
        return JsValue::NULL;
    }
    let top = top_context_of(h, ctx);
    window_ref_for(vm, h, top, caller).map_or(JsValue::NULL, JsValue::from_obj)
}

/// Parent browsing context of `ctx` (`None` for root or direct children of root).
pub(crate) fn parent_context_of(h: &WebHost, ctx: Option<NodeId>) -> Option<NodeId> {
    let iframe = ctx?;
    // A window `window.open` made is its own parent.
    if h.frames.popups.contains_key(&iframe) { return ctx; }
    let parent_doc = h.owner_document(iframe);
    h.frames.frame_of_doc(parent_doc)
}

/// The top-level browsing context above `ctx`: the page, or a window `window.open` made.
pub(crate) fn top_context_of(h: &WebHost, mut ctx: Option<NodeId>) -> Option<NodeId> {
    while let Some(iframe) = ctx {
        if h.frames.popups.contains_key(&iframe) { break; }
        ctx = parent_context_of(h, ctx);
    }
    ctx
}

/// The latched origin of browsing context `ctx` (preserved across detach for same-origin/cross-origin checks).
pub(crate) fn context_origin(h: &WebHost, ctx: Option<NodeId>) -> Option<Origin> {
    match ctx {
        None => Some(h.page.origin.clone()),
        Some(iframe) => match h.frames.by_iframe.get(&iframe) {
            Some(f) if !f.active => Some(f.origin.clone()),
            _ => latest_doc(h, ctx).map(|doc| h.document_origin(doc)),
        },
    }
}

/// Whether browsing contexts `a` and `b` are currently same-origin.
pub(crate) fn contexts_same_origin(h: &WebHost, a: Option<NodeId>, b: Option<NodeId>) -> bool {
    if a == b {
        return true;
    }
    let (Some(oa), Some(ob)) = (context_origin(h, a), context_origin(h, b)) else {
        return false;
    };
    oa.same_origin(&ob)
}

/// Whether script of `a` may reach into `b`: same origin-domain (HTML §7.1.1), which
/// `document.domain` changes.
pub(crate) fn contexts_same_origin_domain(h: &WebHost, a: Option<NodeId>, b: Option<NodeId>) -> bool {
    if a == b { return true; }
    let (Some(oa), Some(ob)) = (context_origin(h, a), context_origin(h, b)) else { return false };
    let domain = |ctx: Option<NodeId>| h.documents.policies.get(&latest_doc(h, ctx)?)?.domain();
    crate::doc_policy::same_origin_domain((&oa, domain(a)), (&ob, domain(b)))
}

/// The security check of every `Window` member that HTML does not let other origins use: the
/// context and the window `t` names, the running function's own when `t` is null or undefined. A
/// `TypeError` when `t` is no window, a `SecurityError` when its origin is not the one of the
/// function's realm. Who called the function tells nothing: script of another origin, or the
/// host, may be what is below it on the stack.
pub(crate) fn require_same_origin_window(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(Option<NodeId>, ObjId)> {
    let realm = vm.current_realm();
    let own = own_context(vm, h);
    if t.is_nullish() { return Ok((own, own_window(vm, h))); }
    let Some(ctx) = resolve_window_ctx(vm, h, t) else { return Err(vm.type_error("Illegal invocation")) };
    if !contexts_same_origin_domain(h, own, ctx) {
        return Err(h.dom_exception_in_realm(vm, realm, "SecurityError", "Blocked a frame from accessing a cross-origin Window."));
    }
    // A window proxy names the window its context shows now.
    match t.as_obj().filter(|o| !h.frames.proxy_to_ctx.contains_key(o)).or_else(|| context_window(vm, h, ctx)) {
        Some(window) => Ok((ctx, window)),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

/// The context of the running native itself, whoever called it.
pub(crate) fn own_context(vm: &Vm, h: &WebHost) -> Option<NodeId> { realm_context(h, vm.current_realm()) }

/// The window of the current realm, whatever its frame shows by now.
pub(crate) fn own_window(vm: &Vm, h: &WebHost) -> ObjId {
    if vm.current_realm().0 == 0 { return h.frames.root_global_or(vm); }
    h.frames.obj_realms.get(&vm.realm.object_proto).map_or(vm.global, |owner| owner.1)
}

/// Whether the script that asks may compile code in the current realm. Any object leads to the
/// `Function` of its realm, so one of another origin's window must not be enough to run code
/// there. With no script on the stack, as when a promise job calls `Function` itself, nothing
/// tells whose string it is: no while another origin shares the page.
pub(crate) fn may_compile_strings(vm: &Vm, h: &WebHost) -> bool {
    let own = own_context(vm, h);
    if !vm.frames.is_empty() { return contexts_same_origin_domain(h, caller_context(vm, h), own); }
    std::iter::once(None).chain(h.frames.by_iframe.keys().copied().map(Some)).all(|ctx| contexts_same_origin_domain(h, ctx, own))
}

/// The context of the Window `t`, if it is one that the running function may use.
pub(crate) fn own_window_ctx(vm: &Vm, h: &WebHost, t: JsValue) -> Option<Option<NodeId>> {
    resolve_window_ctx(vm, h, t).filter(|&ctx| contexts_same_origin_domain(h, own_context(vm, h), ctx))
}

/// Whether script of `caller` may send the context `target` elsewhere. The top of its tree takes
/// what the sandboxing above the frame grants; an unsandboxed frame of another origin needs a
/// user activation, unless `destination` is of the top's origin. Another ancestor of another
/// origin needs an ancestor of its own that has the caller's origin. Nothing else is limited.
pub(crate) fn may_navigate(h: &WebHost, caller: Option<NodeId>, target: Option<NodeId>,
    destination: Option<&makepad_web_net::Url>) -> bool {
    let top = top_context_of(h, caller);
    if top != top_context_of(h, target) { return true; }
    if target == top && caller != top {
        return match sandboxed_top_navigation(h, caller, top) {
            Some(TopNavigation::Allowed) => true,
            Some(TopNavigation::Blocked) => false,
            Some(TopNavigation::OnActivation) => h.has_user_activation(),
            None => contexts_same_origin(h, caller, target) || h.has_user_activation()
                || destination.zip(context_origin(h, top)).is_some_and(|(url, origin)| url.origin().same_origin(&origin)),
        };
    }
    let mut at = caller;
    while at != target && at != top { at = parent_context_of(h, at); }
    if at != target || contexts_same_origin(h, caller, target) { return true; }
    while at != top {
        at = parent_context_of(h, at);
        if contexts_same_origin(h, caller, at) { return true; }
    }
    false
}

/// What `<iframe sandbox>` lets a frame do to its top, strictest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TopNavigation { Blocked, OnActivation, Allowed }

/// The strictest grant of the sandboxed iframes from `ctx` up to `top`; `None` without one.
fn sandboxed_top_navigation(h: &WebHost, mut ctx: Option<NodeId>, top: Option<NodeId>) -> Option<TopNavigation> {
    let mut strictest: Option<TopNavigation> = None;
    while ctx != top {
        let Some(iframe) = ctx else { break };
        for tokens in h.sandbox_lists(iframe) {
            let has = |name: &str| crate::doc_policy::has_token(tokens, name);
            let grant = if has("allow-top-navigation") { TopNavigation::Allowed }
                else if has("allow-top-navigation-by-user-activation") { TopNavigation::OnActivation }
                else { TopNavigation::Blocked };
            strictest = Some(strictest.map_or(grant, |s| s.min(grant)));
        }
        ctx = parent_context_of(h, ctx);
    }
    strictest
}

/// Throws a `SecurityError` `DOMException` allocated in the caller's realm.
pub(crate) fn security_error_in_caller(vm: &mut Vm, h: &WebHost, msg: &str) -> JsException {
    let rid = caller_realm_id(vm, h);
    h.dom_exception_in_realm(vm, rid, "SecurityError", msg)
}

/// Resolves a receiver value that may be either a real `Window` or a `WindowProxy`.
pub(crate) fn resolve_window_ctx(vm: &Vm, h: &WebHost, t: JsValue) -> Option<Option<NodeId>> {
    let obj = t.as_obj()?;
    if let Some(&ctx) = h.frames.proxy_to_ctx.get(&obj) {
        return Some(ctx);
    }
    if let Some(&iframe) = h.frames.by_window.get(&obj) {
        return Some(Some(iframe));
    }
    if obj == h.frames.root_global_or(vm) {
        return Some(None);
    }
    None
}

/// Resolves a receiver value that may be either a `HostClass::Location` or a `LocationProxy`.
pub(crate) fn resolve_location_ctx(vm: &Vm, h: &WebHost, t: JsValue) -> Option<Option<NodeId>> {
    if let Some(obj) = t.as_obj() {
        if let Some(&ctx) = h.frames.loc_proxy_to_ctx.get(&obj) {
            return Some(ctx);
        }
    }
    h.try_id(vm, t, crate::js_host::HostClass::Location)
        .map(|id| (id != 0).then(|| node_id(id)))
}

/// Returns the JS object representing `target_ctx` when observed from `caller_ctx`:
/// the target's own active `Window` when `target_ctx == caller_ctx`, else `target_ctx`'s
/// persistent `WindowProxy`.
pub(crate) fn window_ref_for(
    vm: &mut Vm,
    h: &mut WebHost,
    target_ctx: Option<NodeId>,
    caller_ctx: Option<NodeId>,
) -> Option<ObjId> {
    if target_ctx == caller_ctx {
        return context_window(vm, h, target_ctx);
    }
    Some(ensure_window_proxy(vm, h, target_ctx))
}

/// Returns or creates the persistent `WindowProxy` for `ctx`.
pub(crate) fn ensure_window_proxy(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>) -> ObjId {
    if let Some(&existing) = h.frames.window_proxies.get(&ctx) {
        return existing;
    }
    let proxy = make_proxy(vm, h, ctx, ProxyKind::Window);
    h.frames.window_proxies.insert(ctx, proxy);
    h.frames.proxy_to_ctx.insert(proxy, ctx);
    proxy
}

/// `target_ctx`'s `Location` as script of `caller_ctx` gets it: its own, else the persistent
/// `LocationProxy`, which stays the same object when either document's origin changes.
pub(crate) fn location_ref_for(vm: &mut Vm, h: &mut WebHost, target_ctx: Option<NodeId>, caller_ctx: Option<NodeId>) -> Option<ObjId> {
    if target_ctx == caller_ctx { return context_location(h, target_ctx); }
    Some(ensure_location_proxy(vm, h, target_ctx))
}

/// Returns or creates the persistent `LocationProxy` for `ctx`.
pub(crate) fn ensure_location_proxy(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>) -> ObjId {
    if let Some(existing) = match ctx {
        None => h.frames.root_location_proxy,
        Some(iframe) => h.frames.by_iframe.get(&iframe).and_then(|f| f.location_proxy),
    } {
        return existing;
    }
    let proxy = make_proxy(vm, h, ctx, ProxyKind::Location);
    match ctx {
        None => h.frames.root_location_proxy = Some(proxy),
        Some(iframe) => {
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                frame.location_proxy = Some(proxy);
            }
        }
    }
    h.frames.loc_proxy_to_ctx.insert(proxy, ctx);
    proxy
}

/// Makes the proxies that script holds of the window `from` those of the window `to`.
pub(crate) fn hand_over_proxies(vm: &mut Vm, h: &mut WebHost, from: NodeId, to: NodeId) {
    let frames = &mut h.frames;
    if let Some(proxy) = frames.window_proxies.remove(&Some(from)) { frames.window_proxies.insert(Some(to), proxy); }
    if let Some(frame) = frames.by_iframe.get_mut(&from) { frame.location_proxy = None; }
    for (&proxy, ctx) in frames.proxy_to_ctx.iter_mut().chain(&mut frames.loc_proxy_to_ctx).filter(|(_, ctx)| **ctx == Some(from)) {
        *ctx = Some(to);
        let handler = vm.proxy_info(proxy).and_then(|p| p.handler).expect("a proxy has its handler");
        set_handler_ctx(vm, handler, &h.page.dom, *ctx);
    }
}

/// Handler fields are private to the proxy. Each number is one exact u32.
/// Only an explicit zero slot denotes the top window.
fn set_handler_ctx(vm: &mut Vm, handler: ObjId, dom: &Dom, ctx: Option<NodeId>) {
    let mut put = |name, word: u32| {
        let key = vm.atoms.intern(name);
        vm.define_value(handler, key, JsValue::number(f64::from(word)), PropFlags::HIDDEN);
    };
    put("__ctxId", ctx.map_or(0, |id| id.0.get()));
    if let Some(id) = ctx {
        let handle = dom.handle(id);
        let doc = handle.map_or(0, |h| h.doc_incarnation);
        put("__ctxDocHi", (doc >> 32) as u32);
        put("__ctxDocLo", doc as u32);
        put("__ctxGen", handle.map_or(0, |h| h.gen));
    }
}

fn handler_ctx(vm: &mut Vm, dom: &Dom, handler: JsValue) -> JsResult<Option<NodeId>> {
    let obj = handler.as_obj().ok_or_else(|| vm.type_error("Invalid frame proxy"))?;
    let mut word = |name| {
        own(vm, obj, name).as_number().filter(|&n| f64::from(n as u32) == n)
            .map(|n| n as u32).ok_or_else(|| vm.type_error("Invalid frame proxy"))
    };
    let slot = word("__ctxId")?;
    if slot == 0 { return Ok(None); }
    let handle = NodeHandle {
        doc_incarnation: (u64::from(word("__ctxDocHi")?) << 32) | u64::from(word("__ctxDocLo")?),
        id: node_id(u64::from(slot)),
        gen: word("__ctxGen")?,
    };
    dom.resolve(handle).map(Some).ok_or_else(|| vm.type_error("Stale frame proxy"))
}

#[test]
fn frame_handler_distinguishes_root_detached_recycled_and_foreign_slots() {
    let mut vm = Vm::new(Default::default());
    let (mut dom, doc) = Dom::new_document();
    let handler = vm.new_object();
    let value = JsValue::from_obj(handler);
    set_handler_ctx(&mut vm, handler, &dom, None);
    assert!(matches!(handler_ctx(&mut vm, &dom, value), Ok(None)));
    let frame = dom.create_element(Namespace::Html, "iframe");
    dom.append_child(doc, frame).unwrap();
    set_handler_ctx(&mut vm, handler, &dom, Some(frame));
    dom.detach(frame);
    assert!(matches!(handler_ctx(&mut vm, &dom, value), Ok(Some(id)) if id == frame));
    let (mut other, _) = Dom::new_document();
    assert_eq!(other.create_element(Namespace::Html, "iframe"), frame);
    assert!(handler_ctx(&mut vm, &other, value).is_err());
    dom.free_subtree(frame);
    assert_eq!(dom.create_element(Namespace::Html, "iframe"), frame);
    assert!(handler_ctx(&mut vm, &dom, value).is_err());
}

/// Returns or creates a cached transparent realm-switching `Proxy` around JS closure
/// `target_fn` so calls/constructions from another browsing context execute in
/// `target_ctx` while preserving `.prototype`, static properties, `instanceof`,
/// `name`, `length`, and identity without mutating the target window's properties.
pub(crate) fn ensure_frame_fn_proxy(
    vm: &mut Vm,
    h: &mut WebHost,
    target_ctx: Option<NodeId>,
    target_fn: ObjId,
) -> ObjId {
    if let Some(&existing) = h.frames.frame_fn_proxies.get(&(target_ctx, target_fn)) {
        return existing;
    }
    let handler = if let Some(&existing_h) = h.frames.frame_fn_handlers.get(&target_ctx) {
        existing_h
    } else {
        let obj = vm.in_realm(RealmId(0), |vm| {
            let mark = vm.temp_roots.len();
            let obj = vm.new_object();
            vm.temp_roots.push(JsValue::from_obj(obj));
            set_handler_ctx(vm, obj, &h.page.dom, target_ctx);
            method(vm, obj, "apply", 3, frame_fn_proxy_apply);
            method(vm, obj, "construct", 3, frame_fn_proxy_construct);
            if let Some(frame) = target_ctx { crate::frames::anchor_frame(vm, h, obj, frame); }
            vm.temp_roots.truncate(mark);
            obj
        });
        h.frames.frame_fn_handlers.insert(target_ctx, obj);
        obj
    };
    let constructable = vm.is_constructor(JsValue::from_obj(target_fn));
    let proxy = vm.in_realm(RealmId(0), |vm| vm.alloc_proxy(Some(target_fn), Some(handler), true, constructable));
    h.frames.frame_fn_proxies.insert((target_ctx, target_fn), proxy);
    proxy
}

/// A new event target of the window showing `doc`: its listeners are that window's alone.
fn window_event_target(vm: &mut Vm, h: &mut WebHost, proto: ObjId, doc: NodeId) -> (u64, JsValue) {
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    h.events.target_owner_frame.insert(id, doc);
    (id, h.alloc_with_proto(vm, crate::js_host::HostClass::EventTargetObj, proto, id, vec![]))
}

fn frame_fn_proxy_apply(cx: &mut JsContext<'_>, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(a, 0);
    let mut this_arg = arg(a, 1);
    let args_obj = arg(a, 2);
    let argc = if args_obj.is_object() { cx.length_of(args_obj)? } else { 0 };
    let mark = cx.root_mark();
    cx.root(target);
    cx.root(this_arg);
    let mut call_args = Vec::with_capacity(argc);
    for i in 0..argc {
        let v = cx.get_index(args_obj, i)?;
        cx.root(v);
        call_args.push(v);
    }
    let (prev, target_ctx, caller_ctx) = with_host(cx, |vm, h| {
        let target_ctx = handler_ctx(vm, &h.page.dom, handler)?;
        let caller_ctx = caller_context(vm, h);
        if let Some(obj) = this_arg.as_obj() {
            if h.frames.proxy_to_ctx.get(&obj) == Some(&target_ctx) {
                if let Some(win) = context_window(vm, h, target_ctx) {
                    this_arg = JsValue::from_obj(win);
                }
            }
        }
        Ok((crate::frames::switch_frame(vm, h, target_ctx), target_ctx, caller_ctx))
    })?;
    cx.root(this_arg);
    let result = cx.call(target, this_arg, &call_args);
    let _ = with_host(cx, |vm, h| {
        crate::frames::switch_frame(vm, h, prev);
        Ok(())
    });
    cx.root_reset(mark);
    // A window handed to another window is its `WindowProxy` (`w.eval('this') === w`).
    let result = result?;
    let (vm, h) = host_parts(cx)?;
    if caller_ctx != target_ctx && result.as_obj().is_some() && result.as_obj() == context_window(vm, h, target_ctx) {
        return Ok(JsValue::from_obj(ensure_window_proxy(vm, h, target_ctx)));
    }
    Ok(result)
}

fn frame_fn_proxy_construct(cx: &mut JsContext<'_>, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(a, 0);
    let args_obj = arg(a, 1);
    let new_target = arg(a, 2);
    let argc = if args_obj.is_object() { cx.length_of(args_obj)? } else { 0 };
    let mark = cx.root_mark();
    cx.root(target);
    cx.root(new_target);
    let mut call_args = Vec::with_capacity(argc);
    for i in 0..argc {
        let v = cx.get_index(args_obj, i)?;
        cx.root(v);
        call_args.push(v);
    }
    let prev = with_host(cx, |vm, h| {
        let target_ctx = handler_ctx(vm, &h.page.dom, handler)?;
        Ok(crate::frames::switch_frame(vm, h, target_ctx))
    })?;
    let result = cx.construct(target, &call_args, new_target);
    let _ = with_host(cx, |vm, h| {
        crate::frames::switch_frame(vm, h, prev);
        Ok(())
    });
    cx.root_reset(mark);
    result
}

const FALLBACK_SYMBOLS: [Atom; 3] = [Atom::SYM_TO_STRING_TAG, Atom::SYM_HAS_INSTANCE, Atom::SYM_IS_CONCAT_SPREADABLE];

fn is_cross_origin_fallback_key(vm: &Vm, key_val: JsValue) -> bool {
    if let Some(sym) = key_val.as_sym() { return FALLBACK_SYMBOLS.contains(&Atom(sym.0)); }
    key_val.as_str_id().is_some_and(|s| vm.str_of(s) == "then")
}

/// Allocates or retrieves a cached cross-origin method function in `caller_realm`
/// so cross-origin `postMessage`/`focus`/`blur`/`close`/`replace` never expose
/// the target realm's `Function.prototype`.
fn cross_origin_fn(
    vm: &mut Vm,
    h: &mut WebHost,
    caller_realm: RealmId,
    name: &'static str,
    length: u16,
    cb: makepad_js::NativeCallback,
) -> ObjId {
    if let Some(&f) = h.frames.cross_origin_fns.get(&(caller_realm, name)) {
        return f;
    }
    let f = vm.in_realm(caller_realm, |vm| vm.new_native_fn(name, length, cb, false));
    h.frames.cross_origin_fns.insert((caller_realm, name), f);
    f
}

/// `document.location`, an attribute of each document itself ([LegacyUnforgeable]) whose functions
/// the documents of a realm share.
pub(crate) fn install_document_location(vm: &mut Vm, h: &mut WebHost, document: ObjId, realm: RealmId) {
    fn shown(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Option<Option<NodeId>>> {
        let doc = h.document_receiver(vm, t)?;
        Ok(if doc == h.page.doc { Some(None) } else { h.frames.frame_of_doc(doc).map(Some) })
    }
    let saved = vm.current_realm();
    vm.switch_realm(realm);
    let key = vm.atoms.intern("location");
    let functions: [(&'static str, makepad_js::NativeCallback); 2] = [
        ("get location of a document", |cx, t, _| with_host(cx, |vm, h| {
            let Some(ctx) = shown(vm, h, t)? else { return Ok(JsValue::NULL) };
            let caller = caller_context(vm, h);
            Ok(location_ref_for(vm, h, ctx, caller).map_or(JsValue::NULL, JsValue::from_obj))
        })),
        ("set location of a document", |cx, t, a| {
            let location = with_host(cx, |vm, h| Ok(match shown(vm, h, t)? {
                Some(ctx) => Some(ensure_location_proxy(vm, h, ctx)),
                None => None,
            }))?;
            let Some(location) = location else { return Ok(JsValue::UNDEFINED) };
            crate::web_apis::set_location(cx, JsValue::from_obj(location), arg(a, 0), "href", false)
        }),
    ];
    for (i, (name, callback)) in functions.into_iter().enumerate() {
        let function = match h.frames.cross_origin_fns.get(&(realm, name)) {
            Some(&f) => f,
            None => {
                let f = vm.new_native_fn(&name[..12], i as u16, callback, false);
                h.frames.cross_origin_fns.insert((realm, name), f);
                f
            }
        };
        vm.define_accessor(document, key, function, i == 0, PropFlags(PropFlags::ENUMERABLE));
    }
    vm.switch_realm(saved);
}

fn cross_origin_noop(_: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::UNDEFINED)
}

fn cross_origin_location_replace(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    crate::web_apis::set_location(cx, t, arg(a, 0), "href", true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProxyKind { Window, Location }

/// Re-resolve the active object and its origin on every trap. A proxy
/// survives navigation, while permission to forward to the object can change.
struct ProxyTarget {
    ctx: Option<NodeId>,
    caller: Option<NodeId>,
    local: Option<(ObjId, RealmId)>,
}

impl ProxyKind {
    fn target(self, cx: &mut JsContext, handler: JsValue) -> JsResult<ProxyTarget> {
        let (vm, h) = host_parts(cx)?;
        let ctx = handler_ctx(vm, &h.page.dom, handler)?;
        let caller = caller_context(vm, h);
        let local = if contexts_same_origin_domain(h, caller, ctx) {
            let object = match self {
                Self::Window => context_window(vm, h, ctx),
                Self::Location => context_location(h, ctx),
            };
            object.map(|obj| (obj, context_realm(h, ctx)))
        } else { None };
        Ok(ProxyTarget { ctx, caller, local })
    }
}

fn make_proxy(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>, kind: ProxyKind) -> ObjId {
    vm.in_realm(RealmId(0), |vm| {
        let mark = vm.temp_roots.len();
        let target = vm.new_object();
        vm.temp_roots.push(JsValue::from_obj(target));
        let handler = vm.new_object();
        vm.temp_roots.push(JsValue::from_obj(handler));
        set_handler_ctx(vm, handler, &h.page.dom, ctx);
        macro_rules! trap {
            ($name:literal, $arity:literal, $op:ident) => {
                method(vm, handler, $name, $arity, match kind {
                    ProxyKind::Window => |cx, t, a| $op(cx, ProxyKind::Window, t, a),
                    ProxyKind::Location => |cx, t, a| $op(cx, ProxyKind::Location, t, a),
                })
            };
        }
        trap!("get", 3, proxy_get);
        trap!("set", 4, proxy_set);
        trap!("has", 2, proxy_has);
        trap!("deleteProperty", 2, proxy_delete);
        trap!("getOwnPropertyDescriptor", 2, proxy_gopd);
        trap!("defineProperty", 3, proxy_define);
        trap!("ownKeys", 1, proxy_own_keys);
        trap!("getPrototypeOf", 1, proxy_get_proto);
        trap!("setPrototypeOf", 2, proxy_set_proto);
        method(vm, handler, "isExtensible", 1, |_, _, _| Ok(JsValue::TRUE));
        method(vm, handler, "preventExtensions", 1, |_, _, _| Ok(JsValue::FALSE));
        if let Some(frame) = ctx { crate::frames::anchor_frame(vm, h, handler, frame); }
        let proxy = vm.alloc_proxy(Some(target), Some(handler), false, false);
        vm.temp_roots.truncate(mark);
        proxy
    })
}

/// The child window of `ctx` that `name`, an index or a name, reads across origins. A name only
/// finds a child that shares the origin of `ctx`.
fn cross_origin_child(h: &WebHost, ctx: Option<NodeId>, name: &str) -> Option<NodeId> {
    let doc = context_doc(h, ctx)?;
    parse_col_index(name).and_then(|i| child_iframes(h, doc).get(i).copied())
        .or_else(|| crate::html_interfaces::named_child(h, doc, name))
}

const CROSS_ORIGIN_WINDOW_KEYS: &[&str] = &[
    "window", "self", "location", "close", "closed", "focus", "blur",
    "frames", "length", "top", "opener", "parent", "postMessage",
];

/// Whether `receiver` is an object other than a reference to the window of `ctx`.
fn is_foreign_receiver(vm: &Vm, h: &WebHost, receiver: JsValue, ctx: Option<NodeId>) -> bool {
    receiver.is_object() && resolve_window_ctx(vm, h, receiver) != Some(ctx)
}

fn proxy_get(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let key_val = arg(a, 1);
    let key_atom = cx.to_property_key(key_val)?;
    let ProxyTarget { ctx: target_ctx, caller: caller_ctx, local } = kind.target(cx, handler)?;
    if let Some((obj, realm)) = local {
        if kind == ProxyKind::Location {
            return cx.in_realm(realm, |cx| cx.get_prop(obj, key_atom, JsValue::from_obj(obj)));
        }
        let win = obj;
        let receiver = arg(a, 2);
        if with_host(cx, |vm, h| Ok(is_foreign_receiver(vm, h, receiver, target_ctx)))? {
            return cx.in_realm(realm, |cx| cx.get_prop(win, key_atom, receiver));
        }
        // A data property is a `[Replaceable]` attribute that was assigned to.
        let replaced = matches!(cx.vm.get_own(win, key_atom), Some((SlotValue::Data(_), _)));
        if !key_val.is_symbol() && !replaced {
            let name = cx.to_string(key_val)?;
            let (vm, h) = host_parts(cx)?;
            if let Some(value) = window_reference(vm, h, target_ctx, caller_ctx, &name) { return Ok(value); }
        }
        let val = cx.in_realm(realm, |cx| cx.get_prop(win, key_atom, JsValue::from_obj(win)))?;
        if caller_ctx != target_ctx {
            if val.as_obj() == Some(win) {
                return with_host(cx, |vm, h| Ok(JsValue::from_obj(ensure_window_proxy(vm, h, target_ctx))));
            }
            if let Some(obj) = val.as_obj() {
                // `eval` answers with the frame's values, so it is wrapped as its functions are.
                if key_val.as_str_id().is_some_and(|s| cx.vm.str_of(s) == "eval") && cx.vm.is_callable(val) && cx.vm.closure_func(obj).is_none() {
                    return with_host(cx, |vm, h| Ok(JsValue::from_obj(ensure_frame_fn_proxy(vm, h, target_ctx, obj))));
                }
                if let Some(fid) = cx.vm.closure_func(obj) {
                    return with_host(cx, |vm, h| {
                        let fn_ctx = h.frames.func_realms.get(&fid)
                            .and_then(|&(doc, _)| h.frames.by_doc.get(&doc).copied())
                            .or(target_ctx);
                        if fn_ctx != caller_ctx {
                            return Ok(JsValue::from_obj(ensure_frame_fn_proxy(vm, h, fn_ctx, obj)));
                        }
                        Ok(val)
                    });
                }
            }
        }
        return Ok(val);
    }
    let (vm, h) = host_parts(cx)?;
    let caller_realm = caller_realm_id(vm, h);
    if kind == ProxyKind::Location {
        if is_cross_origin_fallback_key(vm, key_val) { return Ok(JsValue::UNDEFINED); }
        if !key_val.is_symbol() && cx.to_string(key_val)?.as_ref() == "replace" {
            let (vm, h) = host_parts(cx)?;
            let f = cross_origin_fn(vm, h, caller_realm, "replace", 1, cross_origin_location_replace);
            return Ok(JsValue::from_obj(f));
        }
        return blocked(cx, "Blocked reading a cross-origin Location property");
    }
    // Cross-origin access (or closed/detached target browsing context): HTML §7.2.3.1.
    if key_val.is_symbol() {
        if is_cross_origin_fallback_key(cx.vm, key_val) { return Ok(JsValue::UNDEFINED); }
        return blocked(cx, "Blocked a cross-origin Window property access");
    }
    let name = cx.to_string(key_val)?;
    let (vm, h) = host_parts(cx)?;
    if let Some(value) = window_reference(vm, h, target_ctx, caller_ctx, &name) { return Ok(value); }
    match name.as_ref() {
        "opener" => Ok(crate::frames_nav::opener_of(vm, h, target_ctx, caller_ctx)),
        "closed" => {
            let closed = match target_ctx {
                None => false,
                Some(iframe) => h.frames.popups.get(&iframe).is_some_and(|p| p.is_closed())
                    || !h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active) || !h.is_in_active_doc(iframe),
            };
            Ok(JsValue::from_bool(closed))
        }
        "length" => {
            let count = context_doc(h, target_ctx).map_or(0, |doc| child_iframes(h, doc).len());
            Ok(JsValue::number(count as f64))
        }
        "location" => {
            Ok(JsValue::from_obj(ensure_location_proxy(vm, h, target_ctx)))
        }
        "postMessage" => {
            let f = cross_origin_fn(vm, h, caller_realm, "postMessage", 1, crate::platform_js::post_message);
            Ok(JsValue::from_obj(f))
        }
        "blur" => Ok(JsValue::from_obj(cross_origin_fn(vm, h, caller_realm, "blur", 0, cross_origin_noop))),
        "close" => Ok(JsValue::from_obj(cross_origin_fn(vm, h, caller_realm, "close", 0, crate::frames_nav::window_close))),
        "focus" => Ok(JsValue::from_obj(cross_origin_fn(vm, h, caller_realm, "focus", 0, cross_origin_noop))),
        _ => {
            if let Some(child) = cross_origin_child(h, target_ctx, &name) {
                return Ok(window_ref_for(vm, h, Some(child), caller_ctx).map_or(JsValue::UNDEFINED, JsValue::from_obj));
            }
            if name.as_ref() == "then" { return Ok(JsValue::UNDEFINED); }
            Err(security_error_in_caller(vm, h, &format!("Blocked a frame from accessing cross-origin Window property '{name}'")))
        }
    }
}

fn window_reference(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>, caller: Option<NodeId>, name: &str) -> Option<JsValue> {
    Some(match name {
        "window" | "self" | "frames" => window_ref_for(vm, h, ctx, caller).map_or(JsValue::NULL, JsValue::from_obj),
        "parent" => parent_value(vm, h, ctx, caller),
        "top" => top_value(vm, h, ctx, caller),
        _ => return None,
    })
}

fn blocked(cx: &mut JsContext, message: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    Err(security_error_in_caller(vm, h, message))
}

fn proxy_set(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let key_val = arg(a, 1);
    let val = arg(a, 2);
    let key = cx.to_property_key(key_val)?;
    let target = kind.target(cx, handler)?;
    if let Some((obj, realm)) = target.local {
        return cx.in_realm(realm, |cx| {
            let r = arg(a, 3);
            let receiver = if kind == ProxyKind::Window && r.is_object()
                && with_host(cx, |vm, h| Ok(is_foreign_receiver(vm, h, r, target.ctx)))? {
                r
            } else { JsValue::from_obj(obj) };
            cx.set_prop(obj, key, val, receiver).map(JsValue::from_bool)
        });
    }
    let (writable, message) = match kind {
        ProxyKind::Window => ("location", "Blocked a frame from setting a cross-origin Window property"),
        ProxyKind::Location => ("href", "Blocked writing a cross-origin Location property"),
    };
    if !key_val.is_symbol() && cx.to_string(key_val)?.as_ref() == writable {
        let proxy = with_host(cx, |vm, h| Ok(ensure_location_proxy(vm, h, target.ctx)))?;
        crate::web_apis::set_location(cx, JsValue::from_obj(proxy), val, "href", false)?;
        return Ok(JsValue::TRUE);
    }
    blocked(cx, message)
}

fn proxy_has(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let key_val = arg(a, 1);
    let key = cx.to_property_key(key_val)?;
    let target = kind.target(cx, handler)?;
    if let Some((obj, realm)) = target.local {
        return cx.in_realm(realm, |cx| cx.mop_has(obj, key)).map(JsValue::from_bool);
    }
    if !key_val.is_symbol() {
        let name = cx.to_string(key_val)?;
        let present = match kind {
            ProxyKind::Window => CROSS_ORIGIN_WINDOW_KEYS.contains(&name.as_ref())
                || cross_origin_child(host_parts(cx)?.1, target.ctx, &name).is_some(),
            ProxyKind::Location => matches!(name.as_ref(), "href" | "replace"),
        };
        if present { return Ok(JsValue::TRUE); }
    }
    if is_cross_origin_fallback_key(cx.vm, key_val) { return Ok(JsValue::FALSE); }
    blocked(cx, match kind {
        ProxyKind::Window => "Blocked a cross-origin Window property check",
        ProxyKind::Location => "Blocked cross-origin Location property check",
    })
}

fn proxy_delete(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some((obj, realm)) = kind.target(cx, handler)?.local else {
        return blocked(cx, match kind {
            ProxyKind::Window => "Blocked deleting a cross-origin Window property",
            ProxyKind::Location => "Blocked cross-origin Location modification",
        });
    };
    let key = cx.to_property_key(arg(a, 1))?;
    cx.in_realm(realm, |cx| cx.mop_delete(obj, key)).map(JsValue::from_bool)
}

fn reflect_in(cx: &mut JsContext, realm: RealmId, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
    cx.in_realm(realm, |cx| {
        let reflect = own(cx.vm, cx.vm.global, "Reflect");
        let f = reflect.as_obj().map(|o| own(cx.vm, o, name)).unwrap_or(JsValue::UNDEFINED);
        cx.call(f, reflect, args)
    })
}

fn proxy_define(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some((obj, realm)) = kind.target(cx, handler)?.local else {
        return blocked(cx, match kind {
            ProxyKind::Window => "Blocked defining a cross-origin Window property",
            ProxyKind::Location => "Blocked cross-origin Location modification",
        });
    };
    reflect_in(cx, realm, "defineProperty", &[JsValue::from_obj(obj), arg(a, 1), arg(a, 2)])
}

fn proxy_gopd(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let key_val = arg(a, 1);
    let target = kind.target(cx, handler)?;
    if let Some((obj, realm)) = target.local {
        let desc = reflect_in(cx, realm, "getOwnPropertyDescriptor", &[JsValue::from_obj(obj), key_val])?;
        // HTML §7.4.3: descriptors must fit the dummy extensible proxy target.
        if let Some(d) = desc.as_obj() {
            field(cx.vm, d, "configurable", JsValue::TRUE);
            // `window`, `self` and the like name the WindowProxy to another window.
            if kind == ProxyKind::Window && own(cx.vm, d, "value").as_obj() == Some(obj) {
                let (vm, h) = host_parts(cx)?;
                let caller = caller_context(vm, h);
                if let Some(proxy) = window_ref_for(vm, h, target.ctx, caller) {
                    field(vm, d, "value", JsValue::from_obj(proxy));
                }
            }
        }
        return Ok(desc);
    }
    let (vm, h) = host_parts(cx)?;
    let caller_realm = caller_realm_id(vm, h);
    if kind == ProxyKind::Location {
        return location_descriptor(cx, caller_realm, key_val);
    }
    if key_val.is_symbol() {
        if is_cross_origin_fallback_key(cx.vm, key_val) { return Ok(value_descriptor(cx, caller_realm, JsValue::UNDEFINED, false)); }
        return blocked(cx, "Blocked cross-origin Window descriptor access");
    }
    let name = cx.to_string(key_val)?;
    let allowed = name.as_ref() == "then" || CROSS_ORIGIN_WINDOW_KEYS.contains(&name.as_ref())
        || with_host(cx, |_, h| Ok(cross_origin_child(h, target.ctx, &name).is_some()))?;
    if !allowed {
        return blocked(cx, "Blocked cross-origin Window descriptor access");
    }
    // Attributes are reported as accessors, methods and child windows as read-only values.
    if let Some((getter, callback)) = cross_origin_getter(&name) {
        let (get, set) = with_host(cx, |vm, h| {
            let get = cross_origin_fn(vm, h, caller_realm, getter, 0, callback);
            let set = (name.as_ref() == "location")
                .then(|| cross_origin_fn(vm, h, caller_realm, "set location", 1, cross_origin_set_location));
            Ok((JsValue::from_obj(get), set.map_or(JsValue::UNDEFINED, JsValue::from_obj)))
        })?;
        return Ok(accessor_descriptor(cx, caller_realm, get, set));
    }
    let val = proxy_get(cx, kind, handler, &[arg(a, 0), key_val, JsValue::UNDEFINED])?;
    Ok(value_descriptor(cx, caller_realm, val, parse_col_index(&name).is_some()))
}

fn location_descriptor(cx: &mut JsContext, caller_realm: RealmId, key_val: JsValue) -> JsResult<JsValue> {
    if is_cross_origin_fallback_key(cx.vm, key_val) {
        return Ok(value_descriptor(cx, caller_realm, JsValue::UNDEFINED, false));
    }
    if !key_val.is_symbol() {
        let name = cx.to_string(key_val)?;
        if name.as_ref() == "replace" {
            let f = with_host(cx, |vm, h| Ok(JsValue::from_obj(cross_origin_fn(vm, h, caller_realm, "replace", 1, cross_origin_location_replace))))?;
            return Ok(value_descriptor(cx, caller_realm, f, false));
        }
        if name.as_ref() == "href" {
            let setter = with_host(cx, |vm, h| {
                Ok(JsValue::from_obj(cross_origin_fn(vm, h, caller_realm, "set href", 1, |cx, t, a| {
                    crate::web_apis::set_location(cx, t, arg(a, 0), "href", false)
                })))
            })?;
            return Ok(accessor_descriptor(cx, caller_realm, JsValue::UNDEFINED, setter));
        }
    }
    blocked(cx, "Blocked cross-origin Location descriptor access")
}

/// A cross-origin `get name` function: the attribute of whichever window it is called on.
fn cross_origin_getter(name: &str) -> Option<(&'static str, makepad_js::NativeCallback)> {
    macro_rules! getters {
        ($($key:literal),*) => {
            match name {
                $($key => Some((concat!("get ", $key), (|cx, t, _| cross_origin_attribute(cx, t, $key)) as makepad_js::NativeCallback)),)*
                _ => None,
            }
        };
    }
    getters!("window", "self", "location", "closed", "frames", "length", "top", "opener", "parent")
}

fn cross_origin_attribute(cx: &mut JsContext<'_>, t: JsValue, name: &str) -> JsResult<JsValue> {
    let window = with_host(cx, |vm, h| match resolve_window_ctx(vm, h, t) {
        Some(ctx) => Ok(ensure_window_proxy(vm, h, ctx)),
        None => Err(vm.type_error("Illegal invocation")),
    })?;
    let handler = cx.vm.proxy_info(window).and_then(|p| p.handler).map_or(JsValue::UNDEFINED, JsValue::from_obj);
    let key = cx.vm.new_string(name);
    proxy_get(cx, ProxyKind::Window, handler, &[JsValue::UNDEFINED, key, t])
}

fn cross_origin_set_location(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let location = with_host(cx, |vm, h| match resolve_window_ctx(vm, h, t) {
        Some(ctx) => Ok(JsValue::from_obj(ensure_location_proxy(vm, h, ctx))),
        None => Err(vm.type_error("Illegal invocation")),
    })?;
    crate::web_apis::set_location(cx, location, arg(a, 0), "href", false)
}

/// `{ value, writable: false, enumerable, configurable: true }` in `realm`.
fn value_descriptor(cx: &mut JsContext, realm: RealmId, value: JsValue, enumerable: bool) -> JsValue {
    cx.with_temp_roots(|cx| {
        cx.root(value);
        cx.vm.in_realm(realm, |vm| {
            let desc = vm.new_object();
            field(vm, desc, "value", value);
            field(vm, desc, "writable", JsValue::FALSE);
            field(vm, desc, "enumerable", JsValue::from_bool(enumerable));
            field(vm, desc, "configurable", JsValue::TRUE);
            JsValue::from_obj(desc)
        })
    })
}

/// `{ get, set, enumerable: false, configurable: true }` in `realm`.
fn accessor_descriptor(cx: &mut JsContext, realm: RealmId, get: JsValue, set: JsValue) -> JsValue {
    cx.vm.in_realm(realm, |vm| {
        let desc = vm.new_object();
        field(vm, desc, "get", get);
        field(vm, desc, "set", set);
        field(vm, desc, "enumerable", JsValue::FALSE);
        field(vm, desc, "configurable", JsValue::TRUE);
        JsValue::from_obj(desc)
    })
}

fn proxy_own_keys(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let target = kind.target(cx, handler)?;
    let (vm, h) = host_parts(cx)?;
    let caller = caller_realm_id(vm, h);
    if let Some((obj, realm)) = target.local {
        return cx.in_realm(realm, |cx| {
            let keys = cx.mop_own_keys(obj)?;
            cx.vm.switch_realm(caller);
            let values = keys.into_iter().map(|key| cx.vm.atom_to_value(key)).collect();
            Ok(JsValue::from_obj(cx.vm.new_array(values)))
        });
    }
    let (count, names): (usize, &[&str]) = match kind {
        ProxyKind::Window => {
            let children = context_doc(h, target.ctx).map_or(0, |doc| child_iframes(h, doc).len());
            (children, CROSS_ORIGIN_WINDOW_KEYS)
        }
        ProxyKind::Location => (0, &["href", "replace"]),
    };
    vm.in_realm(caller, |vm| {
        let mut keys = Vec::with_capacity(count + names.len() + 1 + FALLBACK_SYMBOLS.len());
        for i in 0..count { keys.push(vm.new_string(&i.to_string())); }
        for &name in names { keys.push(vm.new_string(name)); }
        keys.push(vm.new_string("then"));
        for symbol in FALLBACK_SYMBOLS { keys.push(vm.atom_to_value(symbol)); }
        Ok(JsValue::from_obj(vm.new_array(keys)))
    })
}

fn proxy_get_proto(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let local = kind.target(cx, handler)?.local;
    Ok(local.and_then(|(obj, _)| cx.vm.object_proto(obj)).map_or(JsValue::NULL, JsValue::from_obj))
}

fn proxy_set_proto(cx: &mut JsContext, kind: ProxyKind, handler: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    // An immutable prototype: only setting the one it already has succeeds (HTML §7.4.2).
    Ok(JsValue::from_bool(proxy_get_proto(cx, kind, handler, &[])? == arg(a, 1)))
}

// ---------------------------------------------------------------------------
// location.ancestorOrigins (HTML §7.2.4)
// ---------------------------------------------------------------------------

/// The origins above the document `iframe` is about to hold, nearest first, `None` where the
/// frame's `referrerpolicy` hides one. Latched when the document is made.
pub(crate) fn ancestor_origins_of(h: &WebHost, iframe: NodeId) -> Vec<Option<Origin>> {
    if h.frames.popups.contains_key(&iframe) { return Vec::new(); }
    let parent_doc = h.owner_document(iframe);
    let parent = h.document_origin(parent_doc);
    let own = h.document_origin(context_doc(h, Some(iframe)).unwrap_or(parent_doc));
    let policy = h.page.dom.element_data(iframe).filter(|e| e.is_html("iframe"))
        .and_then(|_| h.page.dom.get_attr(iframe, "referrerpolicy")).unwrap_or("");
    let mut masked = policy.eq_ignore_ascii_case("no-referrer")
        || (policy.eq_ignore_ascii_case("same-origin") && !parent.same_origin(&own));
    let mut list = vec![(!masked).then(|| parent.clone())];
    let above = h.frames.frame_of_doc(parent_doc).and_then(|f| h.frames.by_iframe.get(&f));
    for origin in above.map_or(&[][..], |f| &f.ancestor_origins) {
        masked &= origin.as_ref() == Some(&parent);
        list.push(origin.clone().filter(|_| !masked));
    }
    list
}

pub(crate) fn get_ancestor_origins(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let Some(ctx) = resolve_location_ctx(vm, h, t) else { return Err(vm.type_error("Illegal invocation")) };
    let caller = caller_context(vm, h);
    if !contexts_same_origin_domain(h, caller, ctx) {
        return Err(security_error_in_caller(vm, h, "Blocked reading a cross-origin Location property"));
    }
    // One list per document, and another (empty) one once the frame is gone.
    let doc = context_doc(h, ctx).filter(|&d| h.is_active_doc(d));
    if let Some(&(_, list)) = h.frames.ancestor_lists.get(&ctx).filter(|(of, _)| *of == doc) {
        return Ok(JsValue::from_obj(list));
    }
    let origins: Vec<String> = doc.and(ctx).and_then(|f| h.frames.by_iframe.get(&f))
        .map_or_else(Vec::new, |f| f.ancestor_origins.iter()
            .map(|o| o.as_ref().map_or_else(|| "null".to_owned(), Origin::to_string)).collect());
    let values: Vec<JsValue> = origins.iter().map(|o| vm.new_string(o)).collect();
    // `name_list` sorts, and this list is ordered nearest first: borrow only its class.
    let class = crate::idb_js::name_list(vm, h, Vec::new()).as_obj().and_then(|o| vm.host_data(o))
        .map(|(class, _)| class).ok_or_else(|| vm.type_error("DOMStringList is unavailable"))?;
    let proto = h.proto_for_realm(context_realm(h, ctx), "DOMStringList");
    let list = vm.alloc_host_object(Some(proto), class, 0, values.clone());
    vm.define_value(list, Atom::LENGTH, JsValue::number(values.len() as f64), PropFlags::NONE);
    for (i, value) in values.into_iter().enumerate() {
        let key = vm.atoms.intern(&i.to_string());
        vm.define_value(list, key, value, PropFlags(PropFlags::ENUMERABLE));
    }
    h.frames.ancestor_lists.insert(ctx, (doc, list));
    Ok(JsValue::from_obj(list))
}

// ---------------------------------------------------------------------------
// The `Origin` interface (HTML §7.1.1)
// ---------------------------------------------------------------------------

/// The origins behind the `Origin` objects of a realm, by host data id.
pub(crate) struct OriginState {
    pub(crate) class: HostClassId,
    pub(crate) values: HashMap<u64, Origin>,
}

impl Default for OriginState {
    fn default() -> Self { Self { class: crate::js_host::NO_CLASS, values: HashMap::new() } }
}

pub(crate) fn install_origin(vm: &mut Vm, h: &mut WebHost) {
    h.sub.wiz.origins.class = vm.register_host_class("Origin");
    let proto = define_interface(vm, h, "Origin", "", |cx, _, _| {
        let proto = new_proto(cx, "Origin")?;
        with_host(cx, |vm, h| Ok(new_origin(vm, h, proto, Origin::opaque())))
    });
    accessor(vm, proto, "opaque", Some(|cx, t, _| {
        let origin = with_host(cx, |vm, h| this_origin(vm, h, t))?;
        Ok(JsValue::from_bool(matches!(origin, Origin::Opaque(_))))
    }), None);
    method(vm, proto, "isSameOrigin", 1, |cx, t, a| with_host(cx, |vm, h| {
        Ok(JsValue::from_bool(this_origin(vm, h, t)?.same_origin(&this_origin(vm, h, arg(a, 0))?)))
    }));
    method(vm, proto, "isSameSite", 1, |cx, t, a| with_host(cx, |vm, h| {
        Ok(JsValue::from_bool(this_origin(vm, h, t)?.same_site(&this_origin(vm, h, arg(a, 0))?)))
    }));
    if let Some(ctor) = own(vm, proto, "constructor").as_obj() {
        method(vm, ctor, "from", 1, origin_from);
    }
}

fn new_origin(vm: &mut Vm, h: &mut WebHost, proto: ObjId, origin: Origin) -> JsValue {
    let id = h.fresh_id();
    let class = h.sub.wiz.origins.class;
    h.sub.wiz.origins.values.insert(id, origin);
    JsValue::from_obj(vm.alloc_host_object(Some(proto), class, id, vec![]))
}

fn this_origin(vm: &mut Vm, h: &WebHost, v: JsValue) -> JsResult<Origin> {
    dyn_id(vm, v, h.sub.wiz.origins.class)
        .and_then(|id| h.sub.wiz.origins.values.get(&id).cloned())
        .ok_or_else(|| vm.type_error("Expected an Origin"))
}

/// The origin `value` stands for: a URL string or object, another `Origin`, a same-origin
/// window, a delivered message, or an HTML link.
fn origin_of(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Option<Origin>> {
    let parse = |text: &str, base: Option<&Url>| match base {
        Some(base) => Url::parse_with_base(text, base).ok().map(|u| u.origin()),
        None => Url::parse(text).ok().map(|u| u.origin()),
    };
    if let Some(text) = value.as_str_id() {
        return Ok(parse(cx.vm.str_of(text), None));
    }
    let Some(obj) = value.as_obj() else { return Ok(None) };
    let message = with_host(cx, |vm, h| {
        if let Ok(origin) = this_origin(vm, h, value) { return Ok(Err(Some(origin))); }
        if let Some(ctx) = resolve_window_ctx(vm, h, value) {
            let caller = caller_context(vm, h);
            return Ok(Err(context_origin(h, ctx).filter(|_| contexts_same_origin_domain(h, caller, ctx))));
        }
        if let Some(id) = h.try_id(vm, value, HostClass::Url) {
            return Ok(Err(h.host_urls.get(&id).map(Url::origin)));
        }
        if let Some(id) = h.try_id(vm, value, HostClass::Event) {
            return Ok(Ok(h.live_events.get(&id).is_some_and(|e| e.trusted && e.event.event_type == "message")));
        }
        if let Ok(node) = h.node(vm, value, HostClass::Node) {
            let dom = &h.page.dom;
            // Every hyperlink element: HTML's two, and `<a>` in SVG and MathML.
            let link = [(Namespace::Html, "a"), (Namespace::Html, "area"), (Namespace::Svg, "a"), (Namespace::MathMl, "a")]
                .into_iter().any(|(ns, name)| dom.is_element(node, ns, name));
            let href = link.then(|| crate::web_apis::svg_link(h, node)
                .or_else(|| dom.get_attr(node, "xlink:href").map(str::to_owned))).flatten();
            let base = h.document_base(h.owner_document(node));
            return Ok(Err(href.and_then(|href| parse(&href, Some(&base)))));
        }
        Ok(Err(None))
    })?;
    match message {
        Err(origin) => Ok(origin),
        Ok(false) => Ok(None),
        // A delivered `MessageEvent` carries its sender's serialized origin.
        Ok(true) => {
            let origin = own(cx.vm, obj, "origin");
            Ok(match origin.as_str_id().map(|s| cx.vm.str_of(s)) {
                Some("null") => Some(Origin::opaque()),
                Some(text) => parse(text, None),
                None => None,
            })
        }
    }
}

fn origin_from(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(origin) = origin_of(cx, arg(a, 0))? else {
        return Err(cx.vm.type_error("This value has no origin"));
    };
    let (vm, h) = host_parts(cx)?;
    let proto = h.proto(vm, "Origin");
    Ok(new_origin(vm, h, proto, origin))
}

// ---------------------------------------------------------------------------
// Isolated child JS realm creation & WebIDL prototype cloning
// ---------------------------------------------------------------------------

struct RealmCloner<'a> {
    realm0_obj_proto: ObjId,
    realm0_fn_proto: ObjId,
    realm0_err_proto: ObjId,
    realm0_iter_proto: ObjId,
    realm0_async_iter_proto: ObjId,
    realm0_win_props_proxy: Option<ObjId>,
    new_win_props_proxy: ObjId,
    root_global: ObjId,
    pristine: &'a HashMap<ObjId, PristineObj>,
    wrapped_natives: &'a HashMap<ObjId, ObjId>,
    memo: HashMap<ObjId, ObjId>,
}

impl RealmCloner<'_> {
    fn clone_value(&mut self, vm: &mut Vm, v: JsValue, depth: usize) -> JsValue {
        match v.as_obj() {
            Some(obj) => JsValue::from_obj(self.clone_obj(vm, obj, depth)),
            None => v,
        }
    }

    fn clone_proto(&mut self, vm: &mut Vm, proto: Option<ObjId>, depth: usize) -> Option<ObjId> {
        let p = proto?;
        Some(self.clone_obj(vm, p, depth + 1))
    }

    fn clone_own_props(&mut self, vm: &mut Vm, src: ObjId, dst: ObjId, skip_fn_meta: bool, depth: usize) {
        let skip = |key| skip_fn_meta && (key == Atom::LENGTH || key == Atom::NAME);
        if let Some(snap) = self.pristine.get(&src) {
            for &(key, slot, flags) in &snap.props {
                if !skip(key) { self.clone_property(vm, dst, key, slot, flags, depth + 1); }
            }
        } else {
            for key in vm.own_keys(src) {
                if skip(key) { continue; }
                if let Some((slot, flags)) = vm.get_own(src, key) {
                    self.clone_property(vm, dst, key, slot, flags, depth + 1);
                }
            }
        }
    }

    fn clone_property(&mut self, vm: &mut Vm, dst: ObjId, key: Atom, slot: SlotValue, flags: PropFlags, depth: usize) {
        match slot {
            SlotValue::Data(v) => {
                let cloned = self.clone_value(vm, v, depth);
                vm.define_value(dst, key, cloned, flags);
            }
            SlotValue::Accessor { get, set } => {
                for (callback, getter) in [(get, true), (set, false)] {
                    if let Some(f) = callback {
                        let cloned = self.clone_obj(vm, f, depth);
                        vm.define_accessor(dst, key, cloned, getter, flags);
                    }
                }
            }
        }
    }

    fn src_proto(&self, vm: &Vm, src: ObjId) -> Option<ObjId> {
        if let Some(snap) = self.pristine.get(&src) {
            snap.proto
        } else {
            vm.object_proto(src)
        }
    }

    fn clone_obj(&mut self, vm: &mut Vm, src: ObjId, depth: usize) -> ObjId {
        if let Some(&dst) = self.memo.get(&src) {
            return dst;
        }
        if src == self.realm0_obj_proto {
            return vm.realm.object_proto;
        }
        if src == self.realm0_fn_proto {
            return vm.realm.function_proto;
        }
        if src == self.realm0_err_proto {
            return vm.realm.error_protos[0];
        }
        if src == self.realm0_iter_proto {
            return vm.realm.iterator_proto;
        }
        if src == self.realm0_async_iter_proto {
            return vm.realm.async_iterator_proto;
        }
        if Some(src) == self.realm0_win_props_proxy {
            return self.new_win_props_proxy;
        }
        if src == self.root_global {
            return vm.global;
        }
        if depth > 24 {
            return vm.new_object();
        }
        if let Some(&native) = self.wrapped_natives.get(&src) {
            let dst = self.clone_obj(vm, native, depth);
            self.memo.insert(src, dst);
            return dst;
        }

        if let Some(dst) = vm.clone_native_fn_in_current_realm(src) {
            vm.temp_roots.push(JsValue::from_obj(dst));
            self.memo.insert(src, dst);
            let src_proto = self.src_proto(vm, src);
            if src_proto != Some(self.realm0_fn_proto) {
                let p = self.clone_proto(vm, src_proto, depth);
                vm.set_object_proto(dst, p);
            }
            self.clone_own_props(vm, src, dst, true, depth);
            return dst;
        }

        if let Some((class_id, data_id)) = vm.host_data(src) {
            let dst = vm.alloc_host_object(Some(vm.realm.object_proto), class_id, data_id, vec![]);
            vm.temp_roots.push(JsValue::from_obj(dst));
            self.memo.insert(src, dst);
            let src_proto = self.src_proto(vm, src);
            let p = self.clone_proto(vm, src_proto, depth);
            vm.set_object_proto(dst, p);
            let internal = self
                .pristine
                .get(&src)
                .and_then(|s| s.host_internal.clone())
                .or_else(|| vm.host_internal(src).map(|s| s.to_vec()));
            if let Some(internal) = internal {
                if !internal.is_empty() {
                    let cloned_int: Vec<JsValue> = internal.into_iter().map(|v| self.clone_value(vm, v, depth + 1)).collect();
                    if let Some(slots) = vm.host_internal_mut(dst) {
                        *slots = cloned_int;
                    }
                }
            }
            self.clone_own_props(vm, src, dst, false, depth);
            return dst;
        }

        if vm.is_array(JsValue::from_obj(src)) {
            let dst = vm.new_array(Vec::new());
            vm.temp_roots.push(JsValue::from_obj(dst));
            self.memo.insert(src, dst);
            let elems = self
                .pristine
                .get(&src)
                .and_then(|s| s.array_elems.clone())
                .or_else(|| vm.dense_elements(src).cloned());
            if let Some(elems) = elems {
                let cloned: Vec<JsValue> = elems.into_iter().map(|v| self.clone_value(vm, v, depth + 1)).collect();
                if let Some(dst_elems) = vm.dense_elements_mut(dst) {
                    *dst_elems = cloned;
                }
                vm.sync_array_len(dst);
            }
            return dst;
        }

        if vm.object_class(src) == ObjectClass::Ordinary {
            let dst = vm.alloc_ordinary(Some(vm.realm.object_proto));
            vm.temp_roots.push(JsValue::from_obj(dst));
            self.memo.insert(src, dst);
            let src_proto = self.src_proto(vm, src);
            let p = self.clone_proto(vm, src_proto, depth);
            vm.set_object_proto(dst, p);
            self.clone_own_props(vm, src, dst, false, depth);
            return dst;
        }

        // Non-ordinary realm-0 intrinsic object (e.g. a built-in prototype not directly mapped).
        vm.new_object()
    }
}

/// The WebGL prototypes of `realm`: the copy `copy_of` has of each of the page's, else that one.
#[cfg(feature = "webgl")]
pub(crate) fn set_webgl_protos(h: &mut WebHost, realm: RealmId, copy_of: impl Fn(ObjId) -> Option<ObjId>) {
    if let Some(webgl) = h.gpu3d.extension(std::any::TypeId::of::<makepad_web_webgl::WebGlHostState>())
        .and_then(|a| a.downcast_mut::<makepad_web_webgl::WebGlHostState>())
    {
        webgl.install_realm(realm, copy_of);
    }
}

/// HTML's initial about:blank inherits an origin, never its creator's intrinsics.
/// The WindowProxy persists across navigation, while each new document gets its own realm.
pub(crate) fn ensure_isolated_realm(cx: &mut JsContext<'_>, origin: &Origin, iframe: NodeId) -> JsResult<RealmId> {
    // Fail in the caller's realm, before switching its global or lexical environment.
    cx.reserve_realm()?;
    // Switch back to root in Realm 0 so `create_realm_id()` snapshots Realm 0's canonical global.
    let (prev_frame, saved_realm, realm_id) =
        with_host(cx, |vm, h| {
            let saved_realm = vm.current_realm();
            let prev_frame = crate::frames::switch_frame(vm, h, None);
            let root_global = h.frames.root_global_or(vm);
            let realm0_obj_proto = vm.realm.object_proto;
            let realm0_fn_proto = vm.realm.function_proto;
            let realm0_err_proto = vm.realm.error_protos[0];
            let realm0_iter_proto = vm.realm.iterator_proto;
            let realm0_async_iter_proto = vm.realm.async_iterator_proto;
            let realm0_win_props_proxy = vm.object_proto(h.bootstrap_root_proto("Window"));
            let r0_intrinsics = h.intrinsics.unwrap();

            let (realm_id, base_global) = vm.create_realm_id();
            vm.switch_realm(realm_id);
            let mark = vm.temp_roots.len();

            // Pre-build EventTarget and WindowProperties proxy in the new realm.
            let src_et = h.bootstrap_root_proto("EventTarget");
            let new_et = vm.alloc_ordinary(Some(vm.realm.object_proto));
            vm.temp_roots.push(JsValue::from_obj(new_et));
            let new_win_props_proxy = make_window_properties_proxy(vm, new_et);
            vm.temp_roots.push(JsValue::from_obj(new_win_props_proxy));

            let mut cloner = RealmCloner {
                realm0_obj_proto,
                realm0_fn_proto,
                realm0_err_proto,
                realm0_iter_proto,
                realm0_async_iter_proto,
                realm0_win_props_proxy,
                new_win_props_proxy,
                root_global,
                pristine: &h.frames.pristine_objs,
                wrapped_natives: &h.frames.wrapped_natives,
                memo: HashMap::new(),
            };
            cloner.memo.insert(src_et, new_et);
            cloner.clone_own_props(vm, src_et, new_et, false, 0);

            // Clone every root WebIDL prototype.
            let src_protos: Vec<(&'static str, ObjId)> = h.bootstrap_root_protos().collect();
            vm.set_realm_interface_proto(realm_id, src_et, new_et);
            let mut new_protos = HashMap::with_capacity(src_protos.len());
            new_protos.insert("EventTarget", new_et);
            for (name, src_proto) in src_protos {
                let dst_proto = cloner.clone_obj(vm, src_proto, 0);
                new_protos.insert(name, dst_proto);
                vm.set_realm_interface_proto(realm_id, src_proto, dst_proto);
            }

            // Populate `base_global` with cloned pristine WebIDL constructors/methods/namespaces,
            // preserving this realm's own fresh ES standard-library intrinsics.
            for &(key, slot, flags) in &h.frames.pristine_root_props {
                if vm.get_own(base_global, key).is_some() {
                    continue;
                }
                // A script-implemented global (a closure the cloner cannot carry over) stays out
                // of the frame rather than arriving as an uncallable object.
                let objs = match slot { SlotValue::Data(v) => [v.as_obj(), None], SlotValue::Accessor { get, set } => [get, set] };
                if objs.into_iter().flatten().any(|o| vm.object_class(o) == ObjectClass::Closure && !h.frames.wrapped_natives.contains_key(&o)) {
                    continue;
                }
                match slot {
                    SlotValue::Data(v) => {
                        let cloned = cloner.clone_value(vm, v, 0);
                        vm.define_value(base_global, key, cloned, flags);
                    }
                    SlotValue::Accessor { get, set } => {
                        if let Some(g) = get {
                            let cg = cloner.clone_obj(vm, g, 0);
                            vm.define_accessor(base_global, key, cg, true, flags);
                        }
                        if let Some(s) = set {
                            let cs = cloner.clone_obj(vm, s, 0);
                            vm.define_accessor(base_global, key, cs, false, flags);
                        }
                    }
                }
            }

            // A `console` of this window's own, in the place of the engine's.
            crate::console_js::install(vm);

            let new_intrinsics = Intrinsics::capture(vm, base_global, Some(&r0_intrinsics));

            let skip: HashSet<Atom> = crate::frames::SKIP_INTRINSICS_LIST.iter().map(|s| vm.atoms.intern(s)).collect();
            let intrinsic_keys: Vec<Atom> = vm.own_keys(base_global).into_iter().filter(|k| !skip.contains(k)).collect();
            let doc = h.frames.by_iframe[&iframe].doc;
            let mut nav_slots = h.nav_slots.clone();
            // Every window has its own of each object; host state behind them stays shared.
            let own_slots: Vec<usize> = (0..nav_slots.len()).filter(|&i| nav_slots[i].is_object()).collect();
            for &i in &own_slots {
                let source = h.nav_slots[i];
                nav_slots[i] = if vm.is_array(source) {
                    // `languages`: frozen, so made anew rather than cloned.
                    JsValue::from_obj(crate::navigator_js::language_array(vm, &h.config.accept_language))
                } else {
                    cloner.clone_value(vm, source, 0)
                };
                vm.temp_roots.push(nav_slots[i]);
            }
            let orientation_proto = h.screen_orientation.and_then(|o| vm.object_proto(o))
                .map(|p| cloner.clone_obj(vm, p, 0));
            let cloned = cloner.memo;

            // A cloned event target would share its source's listeners.
            for i in own_slots {
                if h.try_id(vm, h.nav_slots[i], crate::js_host::HostClass::EventTargetObj).is_none() { continue; }
                if let Some(proto) = nav_slots[i].as_obj().and_then(|o| vm.object_proto(o)) {
                    nav_slots[i] = window_event_target(vm, h, proto, doc).1;
                    vm.temp_roots.push(nav_slots[i]);
                }
            }

            // This window's own `performance`, its time origin now.
            if let Some(&proto) = new_protos.get("Performance") {
                let (id, performance) = window_event_target(vm, h, proto, doc);
                field(vm, base_global, "performance", performance);
                // Its navigation started before this window existed: one clock step at least.
                let offset = h.clock.coarsened_now() - 0.125;
                h.sub.wiz.perf.add_window(id, realm_id, offset);
            }

            // Root the cloned bindings before running any script, including the rAF factory.
            h.frames.isolated_realms.insert(realm_id, IsolatedRealm {
                realm_incarnation: vm.current_realm_incarnation(),
                base_global,
                protos: Rc::new(new_protos),
                intrinsics: new_intrinsics,
                raf_wrap_factory: None,
                window_props_proxy: new_win_props_proxy,
                intrinsic_keys,
                iframe,
                doc,
                nav_slots,
                screen_orientation: None,
                #[cfg(feature = "webgl")]
                webgl_protos: Vec::new(),
            });
            for proto in [vm.realm.object_proto, vm.realm.function_proto] { crate::frames::anchor_realm(vm, h, proto, realm_id); }
            if let Some(proto) = orientation_proto {
                let orientation = window_event_target(vm, h, proto, doc).1;
                h.frames.isolated_realms.get_mut(&realm_id).unwrap().screen_orientation = orientation.as_obj();
            }
            crate::subtle_js::install_realm(vm, h, |o| cloned.get(&o).copied());
            #[cfg(feature = "wasm")]
            h.sub.wasm.install_realm(realm_id, |o| cloned.get(&o).copied());
            #[cfg(feature = "webgl")]
            {
                let copies = std::cell::RefCell::new(Vec::new());
                set_webgl_protos(h, realm_id, |o| {
                    let copy = cloned.get(&o).copied()?;
                    copies.borrow_mut().push((o, copy));
                    Some(copy)
                });
                h.frames.isolated_realms.get_mut(&realm_id).unwrap().webgl_protos = copies.into_inner();
            }
            vm.temp_roots.truncate(mark);
            Ok((prev_frame, saved_realm, realm_id))
        })?;

    // Build the wrapper in the child realm so it inherits the child's Function.prototype.
    let mark = cx.root_mark();
    let raf_invoke = cx.vm.new_native_fn("__rafInvoke", 4, crate::frames::raf_trampoline, false);
    cx.root(JsValue::from_obj(raf_invoke));
    let factory = crate::cache_js::compile_function(cx, crate::frames::RAF_FACTORY, "<raf-factory>").and_then(|install| {
        cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[JsValue::from_obj(raf_invoke)])
    });
    cx.root_reset(mark);

    let (vm, h) = host_parts(cx)?;
    vm.switch_realm(RealmId(0));
    crate::frames::switch_frame(vm, h, prev_frame);
    vm.switch_realm(saved_realm);
    h.frames.isolated_realms.get_mut(&realm_id).unwrap().raf_wrap_factory = factory?.as_obj();
    h.frames.origin_realms.insert(origin.clone(), realm_id);
    Ok(realm_id)
}
