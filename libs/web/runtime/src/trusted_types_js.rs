//! Trusted Types (W3C): `window.trustedTypes`, `TrustedTypePolicy`, `TrustedHTML`,
//! `TrustedScript`, `TrustedScriptURL`, and the sink checks the DOM bindings call.
//!
//! A trusted value is a host object of a lane class, so its brand cannot be forged from script
//! (prototype or `Symbol.toStringTag` tricks give an ordinary object). Without
//! `require-trusted-types-for 'script'` in the document's CSP the sinks take strings as before
//! and unwrap trusted values; with it, a string goes through the `default` policy or is refused
//! with a `TypeError`. Every window has policies of its own, its `default` one too: the documents
//! of one page share the host, and may be of different origins.
//!
//! Cost: a sink check without enforcement is one lookup of the document's policies; with
//! enforcement, one brand lookup and at most one call into the default policy.
#![forbid(unsafe_code)]
use crate::csp::Compile;
use crate::js_host::{accessor, arg, method, prop, host_parts, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, GcTracer, HostClassId, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::{Namespace, NodeId};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustedKind { Html, Script, ScriptUrl }

impl TrustedKind {
    fn name(self) -> &'static str {
        match self { Self::Html => "TrustedHTML", Self::Script => "TrustedScript", Self::ScriptUrl => "TrustedScriptURL" }
    }
}

/// The Trusted Types policies a document has made.
#[derive(Default)]
pub(crate) struct DocumentPolicies { names: HashSet<String>, default: Option<u64> }

pub(crate) struct LiveTrustedPolicy {
    name: String,
    /// The policy's own object, which the document's `default` one is reached by.
    obj: ObjId,
    create_html: Option<ObjId>,
    create_script: Option<ObjId>,
    create_script_url: Option<ObjId>,
}

impl LiveTrustedPolicy {
    fn callback(&self, kind: TrustedKind) -> Option<ObjId> {
        match kind { TrustedKind::Html => self.create_html, TrustedKind::Script => self.create_script, TrustedKind::ScriptUrl => self.create_script_url }
    }
    fn trace(&self, tr: &mut GcTracer<'_>) {
        for f in [self.create_html, self.create_script, self.create_script_url].into_iter().flatten() { tr.mark_obj(f); }
    }
}

crate::js_host::class_group!(Classes {
    factory: "TrustedTypePolicyFactory", policy: "TrustedTypePolicy",
    html: "TrustedHTML", script: "TrustedScript",
    script_url: "TrustedScriptURL",
});

#[derive(Default)]
pub(crate) struct TrustedTypesState {
    classes: Classes,
    policies: HashMap<u64, LiveTrustedPolicy>,
    documents: HashMap<NodeId, DocumentPolicies>,
    values: HashMap<u64, (TrustedKind, String)>,
}

impl TrustedTypesState {
    fn class_of(&self, kind: TrustedKind) -> HostClassId {
        match kind { TrustedKind::Html => self.classes.html, TrustedKind::Script => self.classes.script, TrustedKind::ScriptUrl => self.classes.script_url }
    }

    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.classes.contains(class)
    }

    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for p in self.documents.values().filter_map(|d| self.policies.get(&d.default?)) {
            tr.mark_obj(p.obj);
            p.trace(tr);
        }
    }

    fn default_policy(&self, doc: NodeId) -> Option<&LiveTrustedPolicy> { self.policies.get(&self.documents.get(&doc)?.default?) }

    pub(crate) fn trace_object(&self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if class == self.classes.policy { if let Some(p) = self.policies.get(&id) { p.trace(tr); } }
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if class == self.classes.policy { self.policies.remove(&id); } else { self.values.remove(&id); }
    }

    /// The string of `v` when it is a trusted value of `kind`.
    fn unwrap(&self, vm: &Vm, v: JsValue, kind: TrustedKind) -> Option<String> {
        let id = dyn_id(vm, v, self.class_of(kind))?;
        self.values.get(&id).map(|(_, s)| s.clone())
    }
}

fn new_trusted(vm: &mut Vm, h: &mut WebHost, kind: TrustedKind, s: String) -> JsValue {
    let id = h.fresh_id();
    let t = &mut h.sub.wiz.tt;
    t.values.insert(id, (kind, s));
    let class_id = t.class_of(kind);
    let proto = h.proto(vm, kind.name());
    JsValue::from_obj(vm.alloc_host_object(Some(proto), class_id, id, vec![]))
}

/// The document whose window the running native belongs to.
fn own_doc(vm: &Vm, h: &WebHost) -> NodeId { crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc) }

/// What `eval`, `Function` and their like compile (CSP3 "EnsureCSPDoesNotBlockStringCompilation"):
/// `None` for an `eval` argument that is no code.
pub(crate) fn compile_strings_hook(
    cx: &mut JsContext<'_>, compilation: makepad_js::vm::StringCompilation<'_>,
) -> JsResult<Option<makepad_js::StrId>> {
    use makepad_js::vm::StringCompilation;
    if let StringCompilation::FunctionArgument(value) = compilation {
        return with_host(cx, |vm, h| Ok(h.sub.wiz.tt.unwrap(vm, value, TrustedKind::Script)
            .and_then(|code| vm.new_string(&code).as_str_id())));
    }
    let (code, sink, trusted) = with_host(cx, |vm, h| {
        if !crate::frame_proxy::may_compile_strings(vm, h) {
            return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked compiling code in a window of another origin"));
        }
        let script = |v| h.sub.wiz.tt.unwrap(vm, v, TrustedKind::Script);
        Ok(match compilation {
            StringCompilation::Eval(value) => match script(value) {
                Some(code) => (Some(code), "eval", true),
                None => (value.as_str_id().map(|id| vm.heap.str(id).to_string()), "eval", false),
            },
            StringCompilation::Function { trusted, source } => (Some(source.to_owned()), "Function", trusted),
            StringCompilation::FunctionArgument(_) => unreachable!(),
        })
    })?;
    let Some(code) = code else { return Ok(None) };
    if !trusted && required(cx)? {
        let text = cx.vm.new_string(&code);
        // The default policy must approve the complete source unchanged.
        if verify_trusted_sink(cx, TrustedKind::Script, text, sink).ok().as_ref() != Some(&code) {
            return Err(cx.vm.throw_error(ErrorKind::EvalError, &format!("{sink} requires 'TrustedScript' assignment")));
        }
    }
    let allowed = with_host(cx, |vm, h| {
        let doc = own_doc(vm, h);
        let typed = enforced(h, doc);
        Ok(h.csp_allows_compile(vm, doc, Compile::JavaScript { typed }, &code))
    })?;
    if !allowed { return Err(cx.vm.throw_error(ErrorKind::EvalError, "Content-Security-Policy refused to compile a string as JavaScript")); }
    Ok(if sink == "eval" { cx.vm.new_string(&code).as_str_id() } else { None })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.sub.wiz.tt.classes = Classes::register(vm);
    for kind in [TrustedKind::Html, TrustedKind::Script, TrustedKind::ScriptUrl] {
        let proto = define_interface(vm, h, kind.name(), "", illegal);
        for name in ["toString", "toJSON"] { method(vm, proto, name, 0, value_string); }
        let ctor = crate::js_host::own(vm, proto, "constructor").as_obj().unwrap();
        method(vm, ctor, "fromLiteral", 1, match kind {
            TrustedKind::Html => |cx, _, a| from_literal(cx, a, TrustedKind::Html),
            TrustedKind::Script => |cx, _, a| from_literal(cx, a, TrustedKind::Script),
            TrustedKind::ScriptUrl => |cx, _, a| from_literal(cx, a, TrustedKind::ScriptUrl),
        });
    }
    let policy = define_interface(vm, h, "TrustedTypePolicy", "", illegal);
    accessor(vm, policy, "name", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = dyn_id(vm, t, h.sub.wiz.tt.classes.policy).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let name = h.sub.wiz.tt.policies.get(&id).map(|p| p.name.clone()).unwrap_or_default();
        Ok(vm.new_string(&name))
    })), None);
    method(vm, policy, "createHTML", 1, |cx, t, a| policy_create(cx, t, a, TrustedKind::Html));
    method(vm, policy, "createScript", 1, |cx, t, a| policy_create(cx, t, a, TrustedKind::Script));
    method(vm, policy, "createScriptURL", 1, |cx, t, a| policy_create(cx, t, a, TrustedKind::ScriptUrl));
    let factory = define_interface(vm, h, "TrustedTypePolicyFactory", "", illegal);
    method(vm, factory, "createPolicy", 1, create_policy);
    method(vm, factory, "isHTML", 1, |cx, t, a| is_kind(cx, t, a, TrustedKind::Html));
    method(vm, factory, "isScript", 1, |cx, t, a| is_kind(cx, t, a, TrustedKind::Script));
    method(vm, factory, "isScriptURL", 1, |cx, t, a| is_kind(cx, t, a, TrustedKind::ScriptUrl));
    method(vm, factory, "getAttributeType", 2, |cx, t, a| {
        factory_call(cx, t, a, 2)?;
        let (tag, attr) = (cx.to_string(a[0])?.to_ascii_lowercase(), cx.to_string(a[1])?.to_ascii_lowercase());
        let (ns, attr_ns) = (namespace_arg(cx, arg(a, 2))?, namespace_arg(cx, arg(a, 3))?);
        let ns = if ns.is_empty() { HTML_NS } else { &ns };
        let kind = attribute_sink(ns, &tag, &attr_ns, &attr);
        Ok(kind.map_or(JsValue::NULL, |(k, _)| cx.vm.new_string(k.name())))
    });
    method(vm, factory, "getPropertyType", 2, |cx, t, a| {
        factory_call(cx, t, a, 2)?;
        let (tag, name) = (cx.to_string(a[0])?.to_ascii_lowercase(), cx.to_string(a[1])?.to_string());
        let ns = namespace_arg(cx, arg(a, 2))?;
        let html = ns.is_empty() || ns == HTML_NS;
        let ty = match (tag.as_str(), name.as_str()) {
            (_, "innerHTML" | "outerHTML") => Some(TrustedKind::Html),
            ("iframe", "srcdoc") if html => Some(TrustedKind::Html),
            ("script", "text" | "innerText" | "textContent") if html => Some(TrustedKind::Script),
            ("script", "src") if html => Some(TrustedKind::ScriptUrl),
            _ => None,
        };
        Ok(ty.map_or(JsValue::NULL, |k| cx.vm.new_string(k.name())))
    });
    accessor(vm, factory, "emptyHTML", Some(|cx, t, _| empty(cx, t, "emptyHTML", TrustedKind::Html)), None);
    accessor(vm, factory, "emptyScript", Some(|cx, t, _| empty(cx, t, "emptyScript", TrustedKind::Script)), None);
    accessor(vm, factory, "defaultPolicy", Some(|cx, t, _| {
        factory_call(cx, t, &[], 0)?;
        let (vm, h) = host_parts(cx)?;
        let doc = own_doc(vm, h);
        Ok(h.sub.wiz.tt.default_policy(doc).map_or(JsValue::NULL, |p| JsValue::from_obj(p.obj)))
    }), None);
    let id = h.fresh_id();
    let class_id = h.sub.wiz.tt.classes.factory;
    let obj = vm.alloc_host_object(Some(factory), class_id, id, vec![]);
    let key = vm.atoms.intern("trustedTypes");
    vm.define_value(vm.global, key, JsValue::from_obj(obj), PropFlags::HIDDEN);
    h.frames.intrinsic_keys.push(key);
}

/// The checks of every operation of `trustedTypes`: that `t` is one, and that it got `count` arguments.
fn factory_call(cx: &mut JsContext, t: JsValue, a: &[JsValue], count: usize) -> JsResult<()> {
    with_host(cx, |vm, h| dyn_id(vm, t, h.sub.wiz.tt.classes.factory).ok_or_else(|| vm.type_error("Illegal invocation")))?;
    crate::dom_bindings::require_args(cx, a, count)
}

/// The window's trusted empty string of `kind`.
fn empty(cx: &mut JsContext, t: JsValue, name: &'static str, kind: TrustedKind) -> JsResult<JsValue> {
    factory_call(cx, t, &[], 0)?;
    with_host(cx, |vm, h| Ok(JsValue::from_obj(crate::frames_nav::window_object(vm, h, name,
        |vm, h| new_trusted(vm, h, kind, String::new()).as_obj().expect("an object")))))
}

use makepad_web_dom::{
    HTML_NAMESPACE as HTML_NS, MATHML_NAMESPACE as MATHML_NS, SVG_NAMESPACE as SVG_NS, XLINK_NAMESPACE as XLINK_NS,
};

/// A namespace argument, empty when it is null or left out.
fn namespace_arg(cx: &mut JsContext, v: JsValue) -> JsResult<String> {
    if v.is_nullish() { Ok(String::new()) } else { Ok(cx.to_string(v)?.to_string()) }
}

/// What attribute `attr` takes on element `tag` of namespace `ns`, and the name of that sink
/// (Trusted Types §3.7 "Get Trusted Type data for attribute").
fn attribute_sink(ns: &str, tag: &str, attr_ns: &str, attr: &str) -> Option<(TrustedKind, String)> {
    let (kind, sink) = match (ns, tag, attr_ns, attr) {
        (HTML_NS, "iframe", "", "srcdoc") => (TrustedKind::Html, "HTMLIFrameElement srcdoc"),
        (HTML_NS, "script", "", "src") => (TrustedKind::ScriptUrl, "HTMLScriptElement src"),
        (SVG_NS, "script", "" | XLINK_NS, "href") => (TrustedKind::ScriptUrl, "SVGScriptElement href"),
        (HTML_NS | SVG_NS | MATHML_NS, _, "", attr) if attr.strip_prefix("on").is_some_and(crate::events_js::handler_content_name) => return Some((TrustedKind::Script, format!("Element {attr}"))),
        _ => return None,
    };
    Some((kind, sink.to_owned()))
}

fn from_literal(cx: &mut JsContext, a: &[JsValue], kind: TrustedKind) -> JsResult<JsValue> {
    let literal = arg(a, 0);
    // Only the engine's own frozen template objects carry literal provenance.
    if !cx.vm.template_cache.values().any(|&obj| Some(obj) == literal.as_obj())
        || prop(cx, literal, "length")?.as_number() != Some(1.) {
        return Err(cx.vm.type_error("Expected a template literal without substitutions"));
    }
    let cooked = cx.get_index(literal, 0)?;
    let Some(value) = cooked.as_str_id() else { return Err(cx.vm.type_error("Invalid template escape")); };
    let (vm, h) = host_parts(cx)?;
    let mut text = vm.heap.str(value).to_string();
    if kind == TrustedKind::Html {
        let (mut dom, _) = makepad_web_dom::Dom::new_document();
        let fragment = makepad_web_dom::HtmlParser::parse_fragment_bounded(
            &mut dom, "template", Namespace::Html, &text, h.config.max_dom_nodes,
        ).ok_or_else(|| vm.range_error("DOM node limit exceeded"))?;
        text = dom.serialize_children(fragment);
    }
    Ok(new_trusted(vm, h, kind, text))
}

fn value_string(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let tt = &h.sub.wiz.tt;
    let s = [TrustedKind::Html, TrustedKind::Script, TrustedKind::ScriptUrl].into_iter().find_map(|k| tt.unwrap(vm, t, k));
    let s = s.ok_or_else(|| vm.type_error("Illegal invocation"))?;
    Ok(vm.new_string(&s))
}

fn is_kind(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: TrustedKind) -> JsResult<JsValue> {
    factory_call(cx, t, a, 1)?;
    with_host(cx, |vm, h| Ok(JsValue::from_bool(h.sub.wiz.tt.unwrap(vm, a[0], kind).is_some())))
}

fn create_policy(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    factory_call(cx, t, a, 1)?;
    let name = cx.to_string(arg(a, 0))?.to_string();
    let options = arg(a, 1);
    if !options.is_nullish() && !options.is_object() { return Err(cx.vm.type_error("Policy options must be an object")); }
    let mut callbacks = [None; 3];
    for (slot, key) in callbacks.iter_mut().zip(["createHTML", "createScript", "createScriptURL"]) {
        let f = if options.is_object() { prop(cx, options, key)? } else { JsValue::UNDEFINED };
        if !f.is_undefined() && !cx.vm.is_callable(f) { return Err(cx.vm.type_error(&format!("{key} is not a function"))); }
        *slot = f.as_obj();
        if let Some(f) = f.as_obj() { cx.root(JsValue::from_obj(f)); }
    }
    let (vm, h) = host_parts(cx)?;
    let doc = own_doc(vm, h);
    let made = h.sub.wiz.tt.documents.get(&doc);
    let (exists, has_default) = made.map_or((false, false), |d| (d.names.contains(&name), d.default.is_some()));
    if !h.csp_allows_trusted_policy(vm, doc, &name, exists) {
        return Err(vm.type_error(&format!("Policy \"{name}\" is not allowed by the Content Security Policy")));
    }
    if name == "default" && has_default { return Err(vm.type_error("Policy \"default\" already exists: there is one default policy")); }
    let id = h.fresh_id();
    let (proto, class) = (h.proto(vm, "TrustedTypePolicy"), h.sub.wiz.tt.classes.policy);
    let obj = vm.alloc_host_object(Some(proto), class, id, vec![]);
    let [create_html, create_script, create_script_url] = callbacks;
    // Documents that are gone left their policies here.
    let mut documents = std::mem::take(&mut h.sub.wiz.tt.documents);
    documents.retain(|&d, _| d == doc || h.is_active_doc(d));
    let made = documents.entry(doc).or_default();
    if name == "default" { made.default = Some(id); }
    made.names.insert(name.clone());
    let t = &mut h.sub.wiz.tt;
    t.documents = documents;
    t.policies.insert(id, LiveTrustedPolicy { name, obj, create_html, create_script, create_script_url });
    Ok(JsValue::from_obj(obj))
}

/// `policy.createHTML(input, ...args)` and its siblings ("Create a Trusted Type").
fn policy_create(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: TrustedKind) -> JsResult<JsValue> {
    let callback = with_host(cx, |vm, h| {
        let tt = &h.sub.wiz.tt;
        let id = dyn_id(vm, t, tt.classes.policy).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        Ok(tt.policies.get(&id).and_then(|p| p.callback(kind)))
    })?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let Some(callback) = callback else { return Err(cx.vm.type_error(&format!("Policy has no create function for {}", kind.name()))) };
    let input = cx.to_string(arg(a, 0))?.to_string();
    let s = call_policy(cx, callback, &input, a.get(1..).unwrap_or_default())?.unwrap_or_default();
    with_host(cx, |vm, h| Ok(new_trusted(vm, h, kind, s)))
}

/// Calls a policy callback; `None` when it answers null or undefined.
fn call_policy(cx: &mut JsContext, callback: ObjId, input: &str, rest: &[JsValue]) -> JsResult<Option<String>> {
    let mark = cx.root_mark();
    let s = cx.vm.new_string(input);
    cx.root(s);
    let args: Vec<JsValue> = std::iter::once(s).chain(rest.iter().copied()).collect();
    let result = cx.call(JsValue::from_obj(callback), JsValue::UNDEFINED, &args)
        .and_then(|r| if r.is_nullish() { Ok(None) } else { cx.to_string(r).map(|s| Some(s.to_string())) });
    cx.root_reset(mark);
    result
}

/// W3C Trusted Types §4.3.3 "Get Trusted Type compliant string".
pub(crate) fn verify_trusted_sink(cx: &mut JsContext<'_>, kind: TrustedKind, input: JsValue, sink_name: &str) -> JsResult<String> {
    let doc = with_host(cx, |vm, h| Ok(own_doc(vm, h)))?;
    verify_for(cx, doc, kind, input, sink_name)
}

/// [`verify_trusted_sink`] for a sink of `doc`.
fn verify_for(cx: &mut JsContext<'_>, doc: NodeId, kind: TrustedKind, input: JsValue, sink_name: &str) -> JsResult<String> {
    if let Some(s) = with_host(cx, |vm, h| Ok(h.sub.wiz.tt.unwrap(vm, input, kind)))? { return Ok(s); }
    let s = cx.to_string(input)?.to_string();
    if !with_host(cx, |_, h| Ok(requires(h, doc)))? { return Ok(s); }
    if let Some(made) = ask_default_policy(cx, doc, kind, &s, sink_name)? { return Ok(made); }
    // A document without an enforced policy only hears of it.
    if with_host(cx, |vm, h| Ok(h.csp_allows_untrusted(Some(vm), doc, sink_name, &s)))? { return Ok(s); }
    Err(cx.vm.type_error(&format!("{sink_name} requires '{}' assignment", kind.name())))
}

/// What the default policy of `doc` makes of `s`; `None` without one, or when it declines.
fn ask_default_policy(cx: &mut JsContext<'_>, doc: NodeId, kind: TrustedKind, s: &str, sink_name: &str) -> JsResult<Option<String>> {
    let callback = with_host(cx, |_, h| Ok(h.sub.wiz.tt.default_policy(doc).and_then(|p| p.callback(kind))))?;
    let Some(callback) = callback else { return Ok(None) };
    let mark = cx.root_mark();
    let (type_name, sink) = (cx.vm.new_string(kind.name()), cx.vm.new_string(sink_name));
    cx.root(type_name);
    cx.root(sink);
    let result = call_policy(cx, callback, s, &[type_name, sink]);
    cx.root_reset(mark);
    result
}

pub(crate) fn verify_html(cx: &mut JsContext<'_>, v: JsValue, sink: &str) -> JsResult<String> {
    verify_trusted_sink(cx, TrustedKind::Html, v, sink)
}

/// The text `document.write(...args)` writes (HTML "document write steps"): TrustedHTML
/// arguments alone pass as they are; with any string among them the whole concatenation goes
/// through the sink check once.
pub(crate) fn verify_html_list(cx: &mut JsContext<'_>, args: &[JsValue], sink: &str) -> JsResult<String> {
    let (mut text, mut trusted) = (String::new(), true);
    for &v in args {
        match with_host(cx, |vm, h| Ok(h.sub.wiz.tt.unwrap(vm, v, TrustedKind::Html)))? {
            Some(s) => text.push_str(&s),
            None => { trusted = false; text.push_str(&cx.to_string(v)?.to_string()); }
        }
    }
    if trusted { return Ok(text); }
    let text = cx.vm.new_string(&text);
    verify_html(cx, text, sink)
}

/// The code of `setTimeout` and `setInterval`; what the document's policies do not let script
/// compile runs as nothing.
pub(crate) fn verify_script(cx: &mut JsContext<'_>, v: JsValue, sink: &str) -> JsResult<String> {
    let code = verify_trusted_sink(cx, TrustedKind::Script, v, sink)?;
    let (vm, h) = host_parts(cx)?;
    let doc = own_doc(vm, h);
    let typed = enforced(h, doc);
    Ok(if h.csp_allows_compile(vm, doc, Compile::JavaScript { typed }, &code) { code } else { String::new() })
}

/// Whether a policy of `doc`, enforced or not, has `require-trusted-types-for 'script'`.
fn requires(h: &mut WebHost, doc: NodeId) -> bool {
    h.settle_written_metas();
    h.csp(doc).is_some_and(|csp| csp.policies().iter().any(|p| p.requires_trusted_types()))
        && h.config.wire_profile != crate::WireProfile::SafariMacOs
}

/// Whether a policy that is enforced has it.
fn enforced(h: &mut WebHost, doc: NodeId) -> bool {
    requires(h, doc) && h.csp(doc).is_some_and(|csp| csp.policies().iter().any(|p| !p.report_only && p.requires_trusted_types()))
}

fn required(cx: &mut JsContext) -> JsResult<bool> { with_host(cx, |vm, h| Ok(requires(h, own_doc(vm, h)))) }

fn node_of(vm: &Vm, h: &WebHost, t: JsValue) -> Option<NodeId> {
    h.try_id(vm, t, crate::js_host::HostClass::Node).and_then(|id| std::num::NonZeroU32::new(id as u32)).map(NodeId)
}

/// The document whose policies hold for node `t`: its own, or, when no window shows that one,
/// that of the running native.
fn sink_doc(vm: &Vm, h: &WebHost, t: JsValue) -> NodeId {
    node_of(vm, h, t).map(|n| h.owner_document(n)).filter(|doc| h.documents.policies.contains_key(doc)).unwrap_or_else(|| own_doc(vm, h))
}

/// The namespace and local name of element `t`, when it is an HTML, SVG or MathML element.
fn known_element<'h>(vm: &Vm, h: &'h WebHost, t: JsValue) -> Option<(Namespace, &'h str)> {
    let n = node_of(vm, h, t)?;
    let e = h.page.dom.element_data(n)?;
    h.known_namespace(n, e.ns).then_some((e.ns, e.tag.as_str()))
}

fn is_shadow_root(cx: &mut JsContext, t: JsValue) -> JsResult<bool> {
    with_host(cx, |vm, h| Ok(node_of(vm, h, t).and_then(|n| h.page.dom.node(n)).is_some_and(|n| n.is_shadow_root())))
}

pub(crate) fn verify_script_text(cx: &mut JsContext, t: JsValue, n: NodeId, name: &str, value: JsValue) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| Ok(sink_doc(vm, h, t)))?;
    let sink = match name {
        "innerText" => "HTMLScriptElement innerText",
        "textContent" => "HTMLScriptElement textContent",
        _ => "HTMLScriptElement text",
    };
    let text = verify_for(cx, doc, TrustedKind::Script, value, sink)?;
    with_host(cx, |vm, h| {
        let checked = vm.new_string(&text);
        if requires(h, doc) || dyn_id(vm, value, h.sub.wiz.tt.classes.script).is_some() {
            h.frames.reporting.script_texts.insert(n, text);
        } else {
            // A plain string set before adoption must still face the target's policy.
            h.frames.reporting.script_texts.remove(&n);
        }
        Ok(checked)
    })
}

/// The value a DOM binding setter `key` of `t` takes: unchanged unless the CSP enforces Trusted
/// Types for that sink, else the compliant string.
pub(crate) fn verify_sink(cx: &mut JsContext<'_>, t: JsValue, key: &str, v: JsValue) -> JsResult<JsValue> {
    if matches!(key, "nodeValue" | "textContent")
        && with_host(cx, |vm, h| Ok(node_of(vm, h, t).is_some_and(|n| h.attrs.nodes.contains_key(&n))))? {
        let v = if v.is_nullish() { cx.vm.new_string("") } else { v };
        return verify_attr_node(cx, t, v);
    }
    if !matches!(key, "innerHTML" | "outerHTML" | "setHTMLUnsafe") { return Ok(v); }
    let Some(doc) = with_host(cx, |vm, h| { let doc = sink_doc(vm, h, t); Ok(requires(h, doc).then_some(doc)) })? else { return Ok(v) };
    let (kind, sink) = match key {
        "innerHTML" if is_shadow_root(cx, t)? => (TrustedKind::Html, "ShadowRoot innerHTML"),
        "innerHTML" => (TrustedKind::Html, "Element innerHTML"),
        "outerHTML" => (TrustedKind::Html, "Element outerHTML"),
        "setHTMLUnsafe" if is_shadow_root(cx, t)? => (TrustedKind::Html, "ShadowRoot setHTMLUnsafe"),
        "setHTMLUnsafe" => (TrustedKind::Html, "Element setHTMLUnsafe"),
        _ => return Ok(v),
    };
    let v = if v.is_null() && matches!(key, "innerHTML" | "outerHTML") { cx.vm.new_string("") } else { v };
    let s = verify_for(cx, doc, kind, v, sink)?;
    Ok(cx.vm.new_string(&s))
}

/// The code script element `n`, which script put in its document, runs when its text is `code`:
/// that itself when a checked sink gave it, else what the default policy makes of it, and nothing
/// when that refuses.
pub(crate) fn connected_script_code(cx: &mut JsContext<'_>, n: NodeId, code: String) -> Option<String> {
    let doc = with_host(cx, |_, h| {
        let doc = h.owner_document(n);
        let sink = if h.page.dom.element_data(n).is_some_and(|e| e.ns == Namespace::Svg) { "SVGScriptElement text" } else { "HTMLScriptElement text" };
        let known = h.frames.reporting.script_texts.get(&n).map_or("", String::as_str);
        Ok((known != code && requires(h, doc)).then_some((doc, sink)))
    });
    let Some((doc, sink)) = doc.ok()? else { return Some(code) };
    let text = cx.vm.new_string(&code);
    verify_for(cx, doc, TrustedKind::Script, text, sink).ok()
}

/// `el.setAttribute(attr, v)` and the setter that reflects `attr`: `v` unchanged unless the CSP
/// enforces Trusted Types and the attribute is a sink, else the compliant string. Without
/// enforcement a trusted value reaches the caller as it is and gives its string through `toString`.
pub(crate) fn verify_attr(cx: &mut JsContext<'_>, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    verify_attr_of(cx, t, None, attr, v)
}

/// The value a write to attribute node `t` gives its element.
pub(crate) fn verify_attr_node(cx: &mut JsContext<'_>, t: JsValue, v: JsValue) -> JsResult<JsValue> {
    // Attr.value and Node's nullable strings perform IDL conversion before
    // checking the attribute's current owner, even for a Trusted Type.
    let v = if v.is_object() {
        let s = cx.to_string(v)?;
        cx.vm.new_string(&s)
    } else { v };
    let held = with_host(cx, |vm, h| {
        let attr = node_of(vm, h, t).and_then(|n| h.attrs.nodes.get(&n));
        Ok(attr.and_then(|a| Some((a.element?, a.ns.clone().unwrap_or_default(), a.local_name.clone()))).map(|(element, ns, name)| (h.wrap_node(vm, element), ns, name)))
    })?;
    match held { Some((element, ns, name)) => verify_attr_of(cx, element, Some(&ns), &name, v), None => Ok(v) }
}

/// [`verify_attr`] for the attribute of exactly that namespace and name, when there is an `ns`.
pub(crate) fn verify_attr_of(cx: &mut JsContext<'_>, t: JsValue, ns: Option<&str>, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let asked = with_host(cx, |vm, h| {
        let doc = sink_doc(vm, h, t);
        if !requires(h, doc) { return Ok(None); }
        let Some((element, tag)) = known_element(vm, h, t) else { return Ok(None) };
        let sink = match element {
            // `setAttribute` stores the names of HTML elements in lower case.
            Namespace::Html if ns.is_none() => attribute_sink(HTML_NS, tag, "", &attr.to_ascii_lowercase()),
            Namespace::Html => attribute_sink(HTML_NS, tag, ns.unwrap_or_default(), attr),
            element => attribute_sink(element.uri(), tag, ns.unwrap_or_default(), attr.strip_prefix("xlink:").unwrap_or(attr)),
        };
        Ok(sink.map(|(kind, name)| (doc, kind, name)))
    })?;
    let Some((doc, kind, sink)) = asked else { return Ok(v) };
    let s = verify_for(cx, doc, kind, v, &sink)?;
    Ok(cx.vm.new_string(&s))
}

/// `script.src = v` and `script.setAttribute("src", v)`: the earlier name of `verify_attr`.
pub(crate) fn verify_script_src(cx: &mut JsContext<'_>, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    verify_attr(cx, t, attr, v)
}

impl crate::PageSession {
    /// The code a `javascript:` URL runs when the policies of `doc`, which asked for it through
    /// `element` or by itself, allow that: what the default policy made of `code`, or `code`
    /// (Trusted Types §4.1.1 "pre-navigation check", then CSP3 §4.2.5).
    pub(crate) fn allowed_navigation_code(&mut self, doc: NodeId, element: Option<NodeId>, code: String) -> Option<String> {
        const SINK: &str = "Location href";
        self.host.settle_meta_policies(doc);
        let mut code = code;
        if requires(&mut self.host, doc) {
            let frame = Some(self.host.frames.frame_of_doc(doc));
            self.set_fuel(self.config.script_ops_budget);
            let js = self.js.as_mut()?;
            let made = js.with_context(Some(&mut self.host), |cx| crate::frames::with_frame(cx, frame, |cx| ask_default_policy(cx, doc, TrustedKind::Script, &code, SINK)));
            self.record_ops();
            match made {
                Ok(Some(made)) if makepad_web_net::Url::parse(&format!("javascript:{made}")).is_ok() => code = made,
                // An exception of the policy counts as a refusal.
                _ => if !self.host.csp_allows_untrusted(None, doc, SINK, &code) { return None; }
            }
        }
        self.host.csp_allows_inline(None, doc, element, crate::csp::Inline::Navigation, &format!("javascript:{code}")).then_some(code)
    }
}
