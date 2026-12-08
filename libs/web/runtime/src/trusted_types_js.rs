//! Trusted Types (W3C): `window.trustedTypes`, `TrustedTypePolicy`, `TrustedHTML`,
//! `TrustedScript`, `TrustedScriptURL`, and the sink checks the DOM bindings call.
//!
//! A trusted value is a host object of a lane class, so its brand cannot be forged from script
//! (prototype or `Symbol.toStringTag` tricks give an ordinary object). Without
//! `require-trusted-types-for 'script'` in the document's CSP the sinks take strings as before
//! and unwrap trusted values; with it, a string goes through the `default` policy or is refused
//! with a `TypeError`.
//!
//! Cost: a sink check without enforcement is one flag read; with enforcement, one brand lookup
//! and at most one call into the default policy.
#![forbid(unsafe_code)]
use crate::js_host::{accessor, arg, method, prop, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, NO_CLASS};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_dom::Namespace;
use std::collections::{HashMap, HashSet};

/// Policies one document may create.
const MAX_POLICIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustedKind { Html, Script, ScriptUrl }

impl TrustedKind {
    fn name(self) -> &'static str {
        match self { Self::Html => "TrustedHTML", Self::Script => "TrustedScript", Self::ScriptUrl => "TrustedScriptURL" }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TrustedTypesCsp {
    pub require_for_script: bool,
    pub allowed_policies: Option<Vec<String>>, // None => unrestricted; Some([]) => 'none'
    pub allow_duplicates: bool,
    pub allow_wildcard: bool,
}

/// The Trusted Types part of the response's `Content-Security-Policy` headers.
pub(crate) fn parse_csp(headers: &[(String, String)]) -> TrustedTypesCsp {
    let mut csp = TrustedTypesCsp::default();
    let policies = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-security-policy")).flat_map(|(_, v)| v.split(','));
    for directive in policies.flat_map(|p| p.split(';')) {
        let mut words = directive.split_ascii_whitespace();
        match words.next().map(str::to_ascii_lowercase).as_deref() {
            Some("require-trusted-types-for") => csp.require_for_script |= words.any(|w| w == "'script'"),
            Some("trusted-types") => {
                let names = csp.allowed_policies.get_or_insert_with(Vec::new);
                for w in words {
                    match w {
                        "'allow-duplicates'" => csp.allow_duplicates = true,
                        "*" => csp.allow_wildcard = true,
                        "'none'" => {}
                        name => names.push(name.to_string()),
                    }
                }
            }
            _ => {}
        }
    }
    csp
}

pub(crate) struct LiveTrustedPolicy {
    name: String,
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

pub(crate) struct TrustedTypesState {
    pub csp: TrustedTypesCsp,
    pub class_factory: HostClassId,
    pub class_policy: HostClassId,
    pub class_html: HostClassId,
    pub class_script: HostClassId,
    pub class_script_url: HostClassId,
    pub policies: HashMap<u64, LiveTrustedPolicy>,
    pub policy_names: HashSet<String>,
    pub default_policy_id: Option<u64>,
    pub values: HashMap<u64, (TrustedKind, String)>,
    pub empty_html: Option<ObjId>,
    pub empty_script: Option<ObjId>,
    created: usize,
}

impl Default for TrustedTypesState {
    fn default() -> Self {
        Self { csp: TrustedTypesCsp::default(), class_factory: NO_CLASS, class_policy: NO_CLASS, class_html: NO_CLASS,
            class_script: NO_CLASS, class_script_url: NO_CLASS, policies: HashMap::new(), policy_names: HashSet::new(),
            default_policy_id: None, values: HashMap::new(), empty_html: None, empty_script: None, created: 0 }
    }
}

impl TrustedTypesState {
    fn class_of(&self, kind: TrustedKind) -> HostClassId {
        match kind { TrustedKind::Html => self.class_html, TrustedKind::Script => self.class_script, TrustedKind::ScriptUrl => self.class_script_url }
    }

    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        class != NO_CLASS && [self.class_factory, self.class_policy, self.class_html, self.class_script, self.class_script_url].contains(&class)
    }

    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for obj in [self.empty_html, self.empty_script].into_iter().flatten() { tr.mark_obj(obj); }
        if let Some(p) = self.default_policy_id.and_then(|id| self.policies.get(&id)) {
            tr.mark_obj(p.obj);
            p.trace(tr);
        }
    }

    pub(crate) fn trace_object(&self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if class == self.class_policy { if let Some(p) = self.policies.get(&id) { p.trace(tr); } }
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if class == self.class_policy { self.policies.remove(&id); } else { self.values.remove(&id); }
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
    let proto = h.protos[kind.name()];
    JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id: id, internal: vec![] }))
}

fn compile_strings_hook(
    cx: &mut JsContext<'_>, value: JsValue, sink: &'static str, is_eval: bool,
) -> JsResult<Option<makepad_js::StrId>> {
    let (trusted, require) = with_host(cx, |vm, h| {
        let tt = &h.sub.wiz.tt;
        Ok((tt.unwrap(vm, value, TrustedKind::Script), is_enforced(h)))
    })?;
    if let Some(source) = trusted { return Ok(cx.vm.new_string(&source).as_str_id()); }
    if is_eval && value.as_str_id().is_none() { return Ok(None); }
    if !require { return Ok(Some(cx.to_str_id(value)?)); }
    let source = verify_trusted_sink(cx, TrustedKind::Script, value, sink)?;
    Ok(cx.vm.new_string(&source).as_str_id())
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    vm.compile_strings_hook = Some(compile_strings_hook);
    let reg = |vm: &mut Vm, name| WebHost::register_dynamic_class(vm, name);
    let t = &mut h.sub.wiz.tt;
    (t.class_factory, t.class_policy) = (reg(vm, "TrustedTypePolicyFactory"), reg(vm, "TrustedTypePolicy"));
    (t.class_html, t.class_script, t.class_script_url) = (reg(vm, "TrustedHTML"), reg(vm, "TrustedScript"), reg(vm, "TrustedScriptURL"));
    for kind in [TrustedKind::Html, TrustedKind::Script, TrustedKind::ScriptUrl] {
        let proto = define_interface(vm, h, kind.name(), "", illegal);
        for name in ["toString", "toJSON"] { method(vm, proto, name, 0, value_string); }
    }
    let policy = define_interface(vm, h, "TrustedTypePolicy", "", illegal);
    accessor(vm, policy, "name", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = dyn_id(vm, t, h.sub.wiz.tt.class_policy).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let name = h.sub.wiz.tt.policies.get(&id).map(|p| p.name.clone()).unwrap_or_default();
        Ok(vm.new_string(&name))
    })), None);
    method(vm, policy, "createHTML", 1, |cx, t, a| policy_create(cx, t, a, TrustedKind::Html));
    method(vm, policy, "createScript", 1, |cx, t, a| policy_create(cx, t, a, TrustedKind::Script));
    method(vm, policy, "createScriptURL", 1, |cx, t, a| policy_create(cx, t, a, TrustedKind::ScriptUrl));
    let factory = define_interface(vm, h, "TrustedTypePolicyFactory", "", illegal);
    method(vm, factory, "createPolicy", 2, create_policy);
    method(vm, factory, "isHTML", 1, |cx, _, a| is_kind(cx, arg(a, 0), TrustedKind::Html));
    method(vm, factory, "isScript", 1, |cx, _, a| is_kind(cx, arg(a, 0), TrustedKind::Script));
    method(vm, factory, "isScriptURL", 1, |cx, _, a| is_kind(cx, arg(a, 0), TrustedKind::ScriptUrl));
    method(vm, factory, "getAttributeType", 2, |cx, _, a| {
        let (tag, attr) = (cx.to_string(arg(a, 0))?.to_ascii_lowercase(), cx.to_string(arg(a, 1))?.to_ascii_lowercase());
        let ty = match (tag.as_str(), attr.as_str()) {
            (_, a) if a.starts_with("on") => Some(TrustedKind::Script),
            ("iframe", "srcdoc") => Some(TrustedKind::Html),
            ("script", "src") => Some(TrustedKind::ScriptUrl),
            _ => None,
        };
        Ok(ty.map_or(JsValue::NULL, |k| cx.vm.new_string(k.name())))
    });
    method(vm, factory, "getPropertyType", 2, |cx, _, a| {
        let (tag, name) = (cx.to_string(arg(a, 0))?.to_ascii_lowercase(), cx.to_string(arg(a, 1))?.to_string());
        let ty = match (tag.as_str(), name.as_str()) {
            (_, "innerHTML" | "outerHTML") | ("iframe", "srcdoc") => Some(TrustedKind::Html),
            ("script", "text" | "innerText" | "textContent") => Some(TrustedKind::Script),
            ("script", "src") => Some(TrustedKind::ScriptUrl),
            _ => None,
        };
        Ok(ty.map_or(JsValue::NULL, |k| cx.vm.new_string(k.name())))
    });
    for (name, kind) in [("emptyHTML", TrustedKind::Html), ("emptyScript", TrustedKind::Script)] {
        let empty = new_trusted(vm, h, kind, String::new()).as_obj();
        if kind == TrustedKind::Html { h.sub.wiz.tt.empty_html = empty; } else { h.sub.wiz.tt.empty_script = empty; }
        let key = vm.atoms.intern(name);
        let get: makepad_js::NativeCallback = if kind == TrustedKind::Html {
            |cx, _, _| with_host(cx, |_, h| Ok(h.sub.wiz.tt.empty_html.map_or(JsValue::NULL, JsValue::from_obj)))
        } else {
            |cx, _, _| with_host(cx, |_, h| Ok(h.sub.wiz.tt.empty_script.map_or(JsValue::NULL, JsValue::from_obj)))
        };
        let get = vm.new_native_fn(name, 0, get, false);
        vm.define_accessor(factory, key, get, true, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
    }
    accessor(vm, factory, "defaultPolicy", Some(|cx, _, _| with_host(cx, |_, h| {
        let t = &h.sub.wiz.tt;
        Ok(t.default_policy_id.and_then(|id| t.policies.get(&id)).map_or(JsValue::NULL, |p| JsValue::from_obj(p.obj)))
    })), None);
    let id = h.fresh_id();
    let class_id = h.sub.wiz.tt.class_factory;
    let obj = vm.alloc_object(Some(factory), ObjectKind::Host { class_id, data_id: id, internal: vec![] });
    let key = vm.atoms.intern("trustedTypes");
    vm.define_value(vm.global, key, JsValue::from_obj(obj), PropFlags::HIDDEN);
    h.frames.intrinsic_keys.push(key);
}

fn value_string(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let tt = &h.sub.wiz.tt;
        let s = [TrustedKind::Html, TrustedKind::Script, TrustedKind::ScriptUrl].into_iter().find_map(|k| tt.unwrap(vm, t, k));
        let s = s.ok_or_else(|| vm.type_error("Illegal invocation"))?;
        Ok(vm.new_string(&s))
    })
}

fn is_kind(cx: &mut JsContext, v: JsValue, kind: TrustedKind) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Ok(JsValue::from_bool(h.sub.wiz.tt.unwrap(vm, v, kind).is_some())))
}

fn create_policy(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(a, 0))?.to_string();
    let refused = with_host(cx, |_, h| {
        let t = &h.sub.wiz.tt;
        let csp = &t.csp;
        Ok(if csp.allowed_policies.as_ref().is_some_and(|list| !csp.allow_wildcard && !list.contains(&name)) {
            Some("is not allowed by the Content Security Policy")
        } else if name == "default" && t.default_policy_id.is_some() {
            Some("already exists: there is one default policy")
        } else if csp.allowed_policies.is_some() && !csp.allow_duplicates && t.policy_names.contains(&name) {
            Some("already exists")
        } else if t.created >= MAX_POLICIES {
            Some("exceeds the policy limit of this document")
        } else { None })
    })?;
    if let Some(why) = refused { return Err(cx.vm.type_error(&format!("Policy \"{name}\" {why}"))); }
    let options = arg(a, 1);
    let mut callbacks = [None; 3];
    for (slot, key) in callbacks.iter_mut().zip(["createHTML", "createScript", "createScriptURL"]) {
        let f = if options.is_object() { prop(cx, options, key)? } else { JsValue::UNDEFINED };
        if !f.is_nullish() && !cx.vm.is_callable(f) { return Err(cx.vm.type_error(&format!("{key} is not a function"))); }
        *slot = f.as_obj();
        if let Some(f) = f.as_obj() { cx.root(JsValue::from_obj(f)); }
    }
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let (proto, t) = (h.protos["TrustedTypePolicy"], &mut h.sub.wiz.tt);
        let obj = vm.alloc_object(Some(proto), ObjectKind::Host { class_id: t.class_policy, data_id: id, internal: vec![] });
        let [create_html, create_script, create_script_url] = callbacks;
        t.policies.insert(id, LiveTrustedPolicy { name: name.clone(), obj, create_html, create_script, create_script_url });
        t.created += 1;
        if name == "default" { t.default_policy_id = Some(id); }
        t.policy_names.insert(name);
        Ok(JsValue::from_obj(obj))
    })
}

/// `policy.createHTML(input, ...args)` and its siblings ("Create a Trusted Type").
fn policy_create(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: TrustedKind) -> JsResult<JsValue> {
    let callback = with_host(cx, |vm, h| {
        let tt = &h.sub.wiz.tt;
        let id = dyn_id(vm, t, tt.class_policy).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        Ok(tt.policies.get(&id).and_then(|p| p.callback(kind)))
    })?;
    let Some(callback) = callback else { return Err(cx.vm.type_error(&format!("Policy has no create function for {}", kind.name()))) };
    let input = cx.to_string(arg(a, 0))?.to_string();
    let s = call_policy(cx, callback, &input, a.get(1..).unwrap_or_default())?.unwrap_or_default();
    with_host(cx, |vm, h| Ok(new_trusted(vm, h, kind, s)))
}

/// Calls a policy callback with `this` null; `None` when it answers null or undefined.
fn call_policy(cx: &mut JsContext, callback: ObjId, input: &str, rest: &[JsValue]) -> JsResult<Option<String>> {
    let mark = cx.root_mark();
    let s = cx.vm.new_string(input);
    cx.root(s);
    let args: Vec<JsValue> = std::iter::once(s).chain(rest.iter().copied()).collect();
    let result = cx.call(JsValue::from_obj(callback), JsValue::NULL, &args)
        .and_then(|r| if r.is_nullish() { Ok(None) } else { cx.to_string(r).map(|s| Some(s.to_string())) });
    cx.root_reset(mark);
    result
}

/// W3C Trusted Types §4.3.3 "Get Trusted Type compliant string".
pub(crate) fn verify_trusted_sink(cx: &mut JsContext<'_>, kind: TrustedKind, input: JsValue, sink_name: &str) -> JsResult<String> {
    let (require, trusted) = with_host(cx, |vm, h| Ok((is_enforced(h), h.sub.wiz.tt.unwrap(vm, input, kind))))?;
    if let Some(s) = trusted { return Ok(s); }
    let s = cx.to_string(input)?.to_string();
    if !require { return Ok(s); }
    let callback = with_host(cx, |_, h| {
        let t = &h.sub.wiz.tt;
        Ok(t.default_policy_id.and_then(|id| t.policies.get(&id)).and_then(|p| p.callback(kind)))
    })?;
    let refused = || format!("{sink_name} requires '{}' assignment", kind.name());
    let Some(callback) = callback else { return Err(cx.vm.type_error(&refused())) };
    let (type_name, sink) = (cx.vm.new_string(kind.name()), cx.vm.new_string(sink_name));
    let mark = cx.root_mark();
    cx.root(type_name);
    cx.root(sink);
    let result = call_policy(cx, callback, &s, &[type_name, sink]);
    cx.root_reset(mark);
    result?.ok_or_else(|| cx.vm.type_error(&refused()))
}

pub(crate) fn verify_html(cx: &mut JsContext<'_>, v: JsValue, sink: &str) -> JsResult<String> {
    verify_trusted_sink(cx, TrustedKind::Html, v, sink)
}

pub(crate) fn verify_script(cx: &mut JsContext<'_>, v: JsValue, sink: &str) -> JsResult<String> {
    verify_trusted_sink(cx, TrustedKind::Script, v, sink)
}

fn is_enforced(h: &WebHost) -> bool {
    h.config.wire_profile != crate::WireProfile::SafariMacOs && h.sub.wiz.tt.csp.require_for_script
}

fn enforced(cx: &mut JsContext) -> JsResult<bool> { with_host(cx, |_, h| Ok(is_enforced(h))) }

/// Whether `t` is an HTML element: any (`None`), or the one named `tag`.
fn is_html(cx: &mut JsContext, t: JsValue, tag: Option<&str>) -> JsResult<bool> {
    with_host(cx, |vm, h| Ok(h.try_id(vm, t, crate::js_host::HostClass::Node)
        .and_then(|id| std::num::NonZeroU32::new(id as u32)).map(makepad_web_dom::NodeId)
        .and_then(|n| h.page.dom.element_data(n))
        .is_some_and(|e| e.ns == Namespace::Html && tag.is_none_or(|tag| e.tag == tag))))
}

fn is_script(cx: &mut JsContext, t: JsValue) -> JsResult<bool> { is_html(cx, t, Some("script")) }

/// The value a DOM binding setter `key` of `t` takes: unchanged unless the CSP enforces Trusted
/// Types for that sink, else the compliant string.
pub(crate) fn verify_sink(cx: &mut JsContext<'_>, t: JsValue, key: &str, v: JsValue) -> JsResult<JsValue> {
    if !enforced(cx)? { return Ok(v); }
    let (kind, sink) = match key {
        "innerHTML" => (TrustedKind::Html, "Element innerHTML"),
        "outerHTML" => (TrustedKind::Html, "Element outerHTML"),
        "setHTMLUnsafe" => (TrustedKind::Html, "Element setHTMLUnsafe"),
        "scriptText" => (TrustedKind::Script, "HTMLScriptElement text"),
        "textContent" if is_script(cx, t)? => (TrustedKind::Script, "HTMLScriptElement textContent"),
        _ => return Ok(v),
    };
    let v = if v.is_null() && kind == TrustedKind::Html { cx.vm.new_string("") } else { v };
    let s = verify_trusted_sink(cx, kind, v, sink)?;
    Ok(cx.vm.new_string(&s))
}

/// `el.setAttribute(attr, v)` and the setter that reflects `attr`: `v` unchanged unless the CSP
/// enforces Trusted Types and the attribute is a sink, else the compliant string. The sinks are
/// `<script src>` (a script URL), `<iframe srcdoc>` (HTML) and every `on*` attribute of an HTML
/// element (a script). Without enforcement a trusted value reaches the caller as it is and
/// gives its string through `toString`.
pub(crate) fn verify_attr(cx: &mut JsContext<'_>, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    if !enforced(cx)? { return Ok(v); }
    let handler = attr.len() > 2 && attr.as_bytes()[..2].eq_ignore_ascii_case(b"on");
    let (kind, sink) = if attr.eq_ignore_ascii_case("src") && is_script(cx, t)? {
        (TrustedKind::ScriptUrl, "HTMLScriptElement src".to_string())
    } else if attr.eq_ignore_ascii_case("srcdoc") && is_html(cx, t, Some("iframe"))? {
        (TrustedKind::Html, "HTMLIFrameElement srcdoc".to_string())
    } else if handler && is_html(cx, t, None)? {
        (TrustedKind::Script, format!("Element {}", attr.to_ascii_lowercase()))
    } else {
        return Ok(v);
    };
    let s = verify_trusted_sink(cx, kind, v, &sink)?;
    Ok(cx.vm.new_string(&s))
}

/// `script.src = v` and `script.setAttribute("src", v)`: the earlier name of `verify_attr`.
pub(crate) fn verify_script_src(cx: &mut JsContext<'_>, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    verify_attr(cx, t, attr, v)
}
