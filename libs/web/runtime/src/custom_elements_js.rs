//! Custom Elements v1: `customElements`, the `HTMLElement` constructor that
//! custom element classes reach through `super()`, upgrades, and the queue
//! of lifecycle callbacks run before a [CEReactions] binding returns.
//!
//! Cost: with no definitions every hook returns at once. With definitions,
//! an insertion or removal walks the moved subtree (shadow trees included);
//! the checkpoint after a turn scans the document once per DOM generation
//! for elements a definition can upgrade.
use crate::fetch_js::Capability;
use crate::js_host::{method, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind};
use makepad_web_dom::{Dom, Namespace, NodeId};
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_CE_REACTIONS_PER_TURN: usize = 4096;

/// HTML's "valid custom element name" (§4.13.3): a lowercase ASCII letter,
/// then PCENChars with at least one hyphen, and none of the reserved names.
pub(crate) fn is_valid_custom_element_name(name: &str) -> bool {
    let mut chars = name.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_lowercase()) || !name.contains('-') { return false; }
    let reserved = matches!(name, "annotation-xml" | "color-profile" | "font-face" | "font-face-src"
        | "font-face-uri" | "font-face-format" | "font-face-name" | "missing-glyph");
    !reserved && chars.all(|c| matches!(c, '-' | '.' | '0'..='9' | '_' | 'a'..='z' | '\u{B7}' | '\u{C0}'..='\u{D6}'
        | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{203F}'..='\u{2040}' | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}'))
}

/// `IsConstructor(v)`, through bound functions.
fn is_constructor_val(vm: &Vm, v: JsValue) -> bool {
    let Some(mut o) = v.as_obj() else { return false };
    loop {
        match &vm.heap.obj(o).kind {
            ObjectKind::Closure { func, .. } => return vm.heap.func(*func).is_constructor(),
            ObjectKind::NativeFn { is_ctor, .. } => return *is_ctor,
            ObjectKind::Proxy { constructable, .. } => return *constructable,
            ObjectKind::BoundFn { target, .. } => o = *target,
            _ => return false,
        }
    }
}

pub(crate) struct CustomElementDef {
    pub name: String,
    pub ctor: ObjId,
    pub proto: ObjId,
    pub observed_attrs: Vec<String>,
    pub connected_cb: Option<ObjId>,
    pub disconnected_cb: Option<ObjId>,
    pub connected_move_cb: Option<ObjId>,
    pub adopted_cb: Option<ObjId>,
    pub attr_changed_cb: Option<ObjId>,
}

pub(crate) enum Reaction {
    Upgrade(NodeId),
    Connected(NodeId),
    Disconnected(NodeId),
    ConnectedMove(NodeId),
    Adopted(NodeId),
    AttrChanged { node: NodeId, name: String, old: Option<String>, new: Option<String> },
}

impl Reaction {
    fn node(&self) -> NodeId {
        match self {
            Self::Upgrade(n) | Self::Connected(n) | Self::Disconnected(n) | Self::ConnectedMove(n) | Self::Adopted(n) => *n,
            Self::AttrChanged { node, .. } => *node,
        }
    }
}

pub(crate) enum ConstructionEntry {
    Upgrade { node: NodeId, ctor: ObjId },
    AlreadyConstructed,
}

#[derive(Default)]
pub(crate) struct CustomElementsState {
    pub registry_obj: Option<ObjId>,
    pub by_name: HashMap<String, CustomElementDef>,
    pub by_ctor: HashMap<ObjId, String>,
    pub when_defined: HashMap<String, Vec<Capability>>,
    pub construction_stack: Vec<ConstructionEntry>,
    pub reactions: VecDeque<Reaction>,
    pub draining: bool,
    /// Names whose `define` is reading the class right now.
    defining: HashSet<String>,
    /// Elements whose upgrade threw: never upgraded again.
    failed: HashSet<NodeId>,
    scanned_generation: Option<u64>,
}

impl CustomElementsState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(r) = self.registry_obj { tr.mark_obj(r); }
        for d in self.by_name.values() {
            for f in [Some(d.ctor), Some(d.proto), d.connected_cb, d.disconnected_cb, d.connected_move_cb, d.adopted_cb, d.attr_changed_cb].into_iter().flatten() {
                tr.mark_obj(f);
            }
        }
        for cap in self.when_defined.values().flatten() { cap.trace(tr); }
        for e in &self.construction_stack {
            if let ConstructionEntry::Upgrade { ctor, .. } = e { tr.mark_obj(*ctor); }
        }
    }

    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for r in &self.reactions { pin(r.node()); }
        for e in &self.construction_stack {
            if let ConstructionEntry::Upgrade { node, .. } = e { pin(*node); }
        }
    }

    pub fn prune_nodes(&mut self, freed: &HashSet<NodeId>) {
        self.reactions.retain(|r| !freed.contains(&r.node()));
        self.failed.retain(|n| !freed.contains(n));
    }

    /// The definition an HTML element's tag names, when it has one.
    fn def_for(&self, dom: &Dom, n: NodeId) -> Option<&CustomElementDef> {
        let e = dom.element_data(n).filter(|e| e.ns == Namespace::Html)?;
        self.by_name.get(&e.tag)
    }

    /// True for an element a definition can upgrade now.
    fn upgradable(&self, dom: &Dom, n: NodeId) -> bool {
        !self.failed.contains(&n) && dom.element_data(n).is_some_and(|e| !e.custom_defined) && self.def_for(dom, n).is_some()
    }
}

/// The shadow-including inclusive descendants of `root`, in shadow-including
/// tree order (a host's shadow tree before its children). Template contents
/// are other documents' and stay out.
fn shadow_including(dom: &Dom, root: NodeId) -> Vec<NodeId> {
    let (mut out, mut stack) = (Vec::new(), vec![root]);
    while let Some(n) = stack.pop() {
        out.push(n);
        let mut child = dom.last_child(n);
        while let Some(c) = child {
            stack.push(c);
            child = dom.prev_sibling(c);
        }
        stack.extend(dom.shadow_root(n));
    }
    out
}

// ----- hooks called by the DOM bindings -----

/// Before `node` leaves its parent: slot signals, and disconnected
/// callbacks for the custom elements leaving the document.
pub(crate) fn removing(h: &mut WebHost, node: NodeId) {
    if h.page.dom.parent(node).is_none() { return; }
    crate::shadow_js::signal_for(h, node);
    crate::shadow_js::signal_slots_in(h, node);
    if h.custom_elements.by_name.is_empty() || !h.page.dom.is_connected(h.page.doc, node) { return; }
    let ce = &mut h.custom_elements;
    for n in shadow_including(&h.page.dom, node) {
        let defined = h.page.dom.element_data(n).is_some_and(|e| e.custom_defined);
        if defined && ce.def_for(&h.page.dom, n).is_some_and(|d| d.disconnected_cb.is_some()) {
            ce.reactions.push_back(Reaction::Disconnected(n));
        }
    }
}

/// `adoptNode` moved `node` to another document: queue `adoptedCallback`
/// for every defined element in its shadow-including subtree.
pub(crate) fn adopting(h: &mut WebHost, node: NodeId) {
    if h.custom_elements.by_name.is_empty() { return; }
    let ce = &mut h.custom_elements;
    for n in shadow_including(&h.page.dom, node) {
        let defined = h.page.dom.element_data(n).is_some_and(|e| e.custom_defined);
        if defined && ce.def_for(&h.page.dom, n).is_some_and(|d| d.adopted_cb.is_some()) {
            ce.reactions.push_back(Reaction::Adopted(n));
        }
    }
}

/// After `node` was inserted: slot signals, then connected callbacks or
/// upgrades for the custom elements it brought into the document.
pub(crate) fn inserted(h: &mut WebHost, node: NodeId) {
    crate::shadow_js::signal_for(h, node);
    crate::shadow_js::signal_slots_in(h, node);
    if h.custom_elements.by_name.is_empty() || !h.page.dom.is_connected(h.page.doc, node) { return; }
    let ce = &mut h.custom_elements;
    for n in shadow_including(&h.page.dom, node) {
        let dom = &h.page.dom;
        let Some(def) = ce.def_for(dom, n) else { continue };
        if dom.element_data(n).is_some_and(|e| e.custom_defined) {
            if def.connected_cb.is_some() { ce.reactions.push_back(Reaction::Connected(n)); }
        } else if ce.upgradable(dom, n) {
            ce.reactions.push_back(Reaction::Upgrade(n));
        }
    }
}

/// After `node` was atomically moved via `moveBefore`: slot signals and
/// `connectedMoveCallback` (or `disconnectedCallback` + `connectedCallback`).
pub(crate) fn moved(h: &mut WebHost, node: NodeId) {
    crate::shadow_js::signal_for(h, node);
    crate::shadow_js::signal_slots_in(h, node);
    if h.custom_elements.by_name.is_empty() || !h.page.dom.is_connected(h.page.doc, node) { return; }
    let ce = &mut h.custom_elements;
    for n in shadow_including(&h.page.dom, node) {
        let dom = &h.page.dom;
        let Some((has_move, has_disc, has_conn)) = ce.def_for(dom, n).map(|d| {
            (d.connected_move_cb.is_some(), d.disconnected_cb.is_some(), d.connected_cb.is_some())
        }) else { continue };
        if dom.element_data(n).is_some_and(|e| e.custom_defined) {
            if has_move {
                ce.reactions.push_back(Reaction::ConnectedMove(n));
            } else {
                if has_disc { ce.reactions.push_back(Reaction::Disconnected(n)); }
                if has_conn { ce.reactions.push_back(Reaction::Connected(n)); }
            }
        }
    }
}

/// Queues upgrades for the elements a fragment parser just made.
pub(crate) fn upgrade_new(h: &mut WebHost, root: NodeId) {
    if h.custom_elements.by_name.is_empty() { return; }
    for n in shadow_including(&h.page.dom, root) {
        if h.custom_elements.upgradable(&h.page.dom, n) { h.custom_elements.reactions.push_back(Reaction::Upgrade(n)); }
    }
}

/// Sets (`Some`) or removes an attribute, queueing `attributeChangedCallback`
/// for an observed one and slot signals for `slot` and a slot's `name`.
pub(crate) fn set_attr(h: &mut WebHost, n: NodeId, name: &str, value: Option<&str>) {
    let old = h.page.dom.get_attr(n, name).map(str::to_owned);
    if old.is_none() && value.is_none() { return; }
    if let (Some(old), None) = (&old,value) {h.attrs.removed(n,name,old);}
    let slotting = name == "slot";
    if slotting { crate::shadow_js::signal_for(h, n); }
    match value {
        Some(v) => {
            h.page.dom.set_attr(n, name, v);
            h.attrs.sync_plain_set(n, name, v);
        }
        None => h.page.dom.remove_attr(n, name),
    }
    if (name == "src" || name == "href") && value.is_some() { crate::scripts::script_connected(h,n); }
    if name == "async" && old.is_none() && value.is_some() && h.page.dom.is_element(n,Namespace::Html,"script") {
        h.page.non_force_async.insert(n);
    }
    if slotting { crate::shadow_js::signal_for(h, n); }
    if name == "name" { crate::shadow_js::signal_renamed(h, n); }
    let dom = &h.page.dom;
    if !dom.element_data(n).is_some_and(|e| e.custom_defined) { return; }
    let ce = &mut h.custom_elements;
    let observed = ce.def_for(dom, n).is_some_and(|d| d.attr_changed_cb.is_some() && d.observed_attrs.iter().any(|a| a == name));
    if observed {
        ce.reactions.push_back(Reaction::AttrChanged { node: n, name: name.into(), old, new: value.map(str::to_owned) });
    }
}

/// The end of a [CEReactions] binding: runs the queued callbacks, schedules
/// `slotchange`, then lets mutation observers know.
pub(crate) fn mutated(cx: &mut JsContext, value: JsValue) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root(value);
    let result = crate::scripts::run_connected_scripts(cx).and_then(|_| drain_reactions(cx))
        .and_then(|_| crate::shadow_js::schedule_slotchange(cx));
    cx.root_reset(mark);
    result?;
    crate::observers_js::mutated(cx, value)
}

// ----- reactions -----

pub(crate) fn drain_reactions(cx: &mut JsContext) -> JsResult<()> {
    let start = with_host(cx, |_, h| {
        let ce = &mut h.custom_elements;
        if ce.draining || ce.reactions.is_empty() { return Ok(false); }
        ce.draining = true;
        Ok(true)
    })?;
    if !start { return Ok(()); }
    let mut count = 0;
    let result = loop {
        let next = match with_host(cx, |_, h| Ok(h.custom_elements.reactions.pop_front())) {
            Ok(Some(r)) => r,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        count += 1;
        if count > MAX_CE_REACTIONS_PER_TURN {
            let _ = with_host(cx, |_, h| {
                h.custom_elements.reactions.clear();
                h.js_errors += 1;
                h.console(3, "Custom element reaction limit exceeded".into());
                Ok(())
            });
            break Ok(());
        }
        let ran = match next {
            Reaction::Upgrade(n) => upgrade(cx, n),
            other => callback(cx, other),
        };
        if let Err(e) = ran { break Err(e); }
    };
    with_host(cx, |_, h| { h.custom_elements.draining = false; Ok(()) })?;
    result
}

fn callback(cx: &mut JsContext, r: Reaction) -> JsResult<()> {
    let mark = cx.root_mark();
    let call = with_host(cx, |vm, h| {
        let node = r.node();
        if !h.page.dom.element_data(node).is_some_and(|e| e.custom_defined) { return Ok(None); }
        let Some(d) = h.custom_elements.def_for(&h.page.dom, node) else { return Ok(None) };
        let cb = match &r {
            Reaction::Connected(_) => d.connected_cb,
            Reaction::Disconnected(_) => d.disconnected_cb,
            Reaction::ConnectedMove(_) => d.connected_move_cb,
            Reaction::Adopted(_) => d.adopted_cb,
            Reaction::AttrChanged { .. } => d.attr_changed_cb,
            Reaction::Upgrade(_) => None,
        };
        let Some(cb) = cb else { return Ok(None) };
        let this = h.wrap_node(vm, node);
        vm.temp_roots.push(this);
        let mut args = Vec::new();
        if let Reaction::AttrChanged { name, old, new, .. } = &r {
            for s in [Some(name), old.as_ref(), new.as_ref()] {
                let v = s.map_or(JsValue::NULL, |s| vm.new_string(s));
                vm.temp_roots.push(v);
                args.push(v);
            }
            args.push(JsValue::NULL);
        }
        Ok(Some((cb, this, args)))
    });
    let result = match call {
        Ok(Some((cb, this, args))) => match cx.call(JsValue::from_obj(cb), this, &args) {
            Ok(_) => Ok(()),
            Err(JsException::Thrown(e)) => { cx.root(e); crate::events_extra::report_exception_at(cx, e, "", 0, 0) }
            Err(e) => Err(e),
        },
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    cx.root_reset(mark);
    result
}

/// HTML's "upgrade an element": runs the constructor over the existing
/// element, then queues its observed attributes and, when connected,
/// `connectedCallback` to run next. A throwing constructor queues nothing.
fn upgrade(cx: &mut JsContext, n: NodeId) -> JsResult<()> {
    let ctor = with_host(cx, |_, h| {
        let ce = &mut h.custom_elements;
        if !ce.upgradable(&h.page.dom, n) { return Ok(None); }
        let ctor = ce.def_for(&h.page.dom, n).map(|d| d.ctor).unwrap();
        ce.construction_stack.push(ConstructionEntry::Upgrade { node: n, ctor });
        Ok(Some(ctor))
    })?;
    let Some(ctor) = ctor else { return Ok(()) };
    let c = JsValue::from_obj(ctor);
    let mark = cx.root_mark();
    let result = cx.construct(c, &[], c);
    if let Ok(v) = result { cx.root(v); }
    let outcome = with_host(cx, |vm, h| {
        h.custom_elements.construction_stack.pop();
        let same = result.as_ref().is_ok_and(|v| v.as_obj().is_some() && v.as_obj() == h.node_to_obj.get(&n).copied());
        let done = same && h.page.dom.element_data(n).is_some_and(|e| e.custom_defined);
        if !done {
            h.page.dom.set_custom_defined(n, false);
            h.custom_elements.failed.insert(n);
            return Ok(if result.is_ok() { Some(vm.type_error("Custom element constructor did not return the upgraded element")) } else { None });
        }
        let dom = &h.page.dom;
        let ce = &mut h.custom_elements;
        let d = ce.def_for(dom, n).unwrap();
        let mut queue = Vec::new();
        if d.attr_changed_cb.is_some() {
            for a in &dom.element_data(n).unwrap().attrs {
                if d.observed_attrs.iter().any(|o| *o == a.name) {
                    queue.push(Reaction::AttrChanged { node: n, name: a.name.clone(), old: None, new: Some(a.value.clone()) });
                }
            }
        }
        if d.connected_cb.is_some() && dom.is_connected(h.page.doc, n) { queue.push(Reaction::Connected(n)); }
        for r in queue.into_iter().rev() { ce.reactions.push_front(r); }
        Ok(None)
    });
    let reported = match (outcome, result) {
        (Err(e), _) => Err(e),
        (Ok(Some(JsException::Thrown(e))), _) | (Ok(None), Err(JsException::Thrown(e))) => { cx.root(e); crate::events_extra::report_exception_at(cx, e, "", 0, 0) }
        (Ok(Some(e)), _) | (Ok(None), Err(e)) => Err(e),
        (Ok(None), Ok(_)) => Ok(()),
    };
    cx.root_reset(mark);
    reported
}

// ----- HTMLElement and the registry -----

/// `HTMLElement` as `super()` reaches it: finishes an upgrade in progress,
/// or makes a new element for `new MyElement()`.
fn html_element(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    let found = with_host(cx, |vm, h| {
        let def = nt.as_obj().and_then(|nt| h.custom_elements.by_ctor.get(&nt)).and_then(|n| h.custom_elements.by_name.get(n));
        let Some(def) = def else { return Err(vm.type_error("Illegal constructor")) };
        let (name, proto, ctor) = (def.name.clone(), def.proto, def.ctor);
        let mut upgrading = None;
        if let Some(entry) = h.custom_elements.construction_stack.last_mut() {
            if let ConstructionEntry::Upgrade { node, ctor: c } = *entry {
                if c == ctor {
                    *entry = ConstructionEntry::AlreadyConstructed;
                    upgrading = Some(node);
                }
            }
        }
        let Some(node) = upgrading else { return Ok(Ok((name, proto))) };
        // The existing wrapper keeps its identity and takes the class's prototype.
        h.page.dom.set_custom_defined(node, true);
        let wrapper = h.wrap_node(vm, node);
        vm.set_object_proto(wrapper.as_obj().unwrap(), Some(proto));
        Ok(Err(wrapper))
    })?;
    let (name, proto) = match found { Err(upgraded) => return Ok(upgraded), Ok(def) => def };
    let proto = cx.prototype_for_new(nt, proto)?;
    with_host(cx, |vm, h| {
        if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
        let n = h.page.dom.create_element(Namespace::Html, &name);
        h.page.dom.set_custom_defined(n, true);
        h.detached_roots.insert(n);
        let wrapper = h.wrap_node(vm, n);
        vm.set_object_proto(wrapper.as_obj().unwrap(), Some(proto));
        Ok(wrapper)
    })
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    (name == "HTMLElement").then_some(html_element as NativeCallback)
}

/// `document.createElement` of a defined name: runs the constructor. A
/// constructor that throws or returns something else is reported, and the
/// caller makes a plain element instead (`None`).
pub(crate) fn create_defined(cx: &mut JsContext, name: &str) -> JsResult<Option<JsValue>> {
    let Some(ctor) = with_host(cx, |_, h| Ok(h.custom_elements.by_name.get(name).map(|d| d.ctor)))? else { return Ok(None) };
    let c = JsValue::from_obj(ctor);
    let mark = cx.root_mark();
    let result = match cx.construct(c, &[], c) {
        Ok(v) => {
            cx.root(v);
            let ok = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Node).map(crate::shadow_js::node_id).is_some_and(|n| {
                let dom = &h.page.dom;
                dom.parent(n).is_none() && dom.first_child(n).is_none()
                    && dom.element_data(n).is_some_and(|e| e.tag == name && e.custom_defined && e.attrs.is_empty())
            })))?;
            if ok { Ok(Some(v)) } else {
                let e = cx.vm.type_error("Custom element constructor returned a wrong element");
                match e { JsException::Thrown(e) => { cx.root(e); crate::events_extra::report_exception_at(cx, e, "", 0, 0).map(|_| None) } e => Err(e) }
            }
        }
        Err(JsException::Thrown(e)) => { cx.root(e); crate::events_extra::report_exception_at(cx, e, "", 0, 0).map(|_| None) }
        Err(e) => Err(e),
    };
    cx.root_reset(mark);
    result
}

fn define(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(crate::js_host::arg(a, 0))?.to_string();
    let ctor = crate::js_host::arg(a, 1);
    if !is_constructor_val(cx.vm, ctor) { return Err(cx.vm.type_error("customElements.define: not a constructor")); }
    let ctor_obj = ctor.as_obj().unwrap();
    let taken = |h: &WebHost| h.custom_elements.by_name.contains_key(&name) || h.custom_elements.by_ctor.contains_key(&ctor_obj);
    with_host(cx, |vm, h| {
        if !is_valid_custom_element_name(&name) { return Err(h.dom_exception(vm, "SyntaxError", "Invalid custom element name")); }
        if taken(h) || h.custom_elements.defining.contains(&name) {
            return Err(h.dom_exception(vm, "NotSupportedError", "This name or constructor is already defined"));
        }
        if h.custom_elements.by_name.len() >= h.config.max_custom_elements {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Too many custom element definitions"));
        }
        Ok(())
    })?;
    let options = crate::js_host::arg(a, 2);
    if options.is_object() && !cx.get_named(options, "extends")?.is_undefined() {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Customized built-in elements are not supported")));
    }
    with_host(cx, |_, h| { h.custom_elements.defining.insert(name.clone()); Ok(()) })?;
    let mark = cx.root_mark();
    let read = (|| -> JsResult<(ObjId, [Option<ObjId>; 5], Vec<String>)> {
        let proto = cx.get_v(ctor, Atom::PROTOTYPE)?;
        let Some(proto_obj) = proto.as_obj() else { return Err(cx.vm.type_error("Custom element prototype is not an object")) };
        cx.root(proto);
        let mut cbs = [None; 5];
        for (i, key) in ["connectedCallback", "disconnectedCallback", "adoptedCallback", "attributeChangedCallback", "connectedMoveCallback"].iter().enumerate() {
            let v = cx.get_named(proto, key)?;
            if v.is_undefined() { continue; }
            if !cx.vm.is_callable(v) { return Err(cx.vm.type_error(&format!("{key} is not a function"))); }
            cx.root(v);
            cbs[i] = v.as_obj();
        }
        let mut observed = Vec::new();
        if cbs[3].is_some() {
            let list = cx.get_named(ctor, "observedAttributes")?;
            if !list.is_undefined() {
                crate::web_apis::for_each_iterable(cx, list, |cx, v| { observed.push(cx.to_string(v)?.to_string()); Ok(()) })?;
            }
        }
        Ok((proto_obj, cbs, observed))
    })();
    let caps = with_host(cx, |vm, h| {
        h.custom_elements.defining.remove(&name);
        let (proto, [connected_cb, disconnected_cb, adopted_cb, attr_changed_cb, connected_move_cb], observed_attrs) = read?;
        if taken(h) { return Err(h.dom_exception(vm, "NotSupportedError", "This name or constructor is already defined")); }
        let ce = &mut h.custom_elements;
        ce.by_name.insert(name.clone(), CustomElementDef {
            name: name.clone(), ctor: ctor_obj, proto, observed_attrs, connected_cb, disconnected_cb, connected_move_cb, adopted_cb, attr_changed_cb,
        });
        ce.by_ctor.insert(ctor_obj, name.clone());
        for n in shadow_including(&h.page.dom, h.page.doc) {
            if ce.upgradable(&h.page.dom, n) { ce.reactions.push_back(Reaction::Upgrade(n)); }
        }
        Ok(ce.when_defined.remove(&name).unwrap_or_default())
    });
    let result = caps.and_then(|caps| {
        // Root every capability first: settling one may run script (a
        // `then` getter on the constructor) and collect the others.
        for cap in &caps { cap.root(cx); }
        for cap in caps { cap.settle(cx, Ok(ctor))?; }
        drain_reactions(cx)
    });
    cx.root_reset(mark);
    result.map(|_| JsValue::UNDEFINED)
}

fn registry(cx: &mut JsContext, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let first = crate::js_host::arg(a, 0);
    match op {
        "getName" => with_host(cx, |vm, h| {
            let name = first.as_obj().and_then(|c| h.custom_elements.by_ctor.get(&c));
            Ok(name.map_or(JsValue::NULL, |n| vm.new_string(n)))
        }),
        "upgrade" => {
            with_host(cx, |vm, h| {
                let root = h.node(vm, first, HostClass::Node)?;
                for n in shadow_including(&h.page.dom, root) {
                    if h.custom_elements.upgradable(&h.page.dom, n) { h.custom_elements.reactions.push_back(Reaction::Upgrade(n)); }
                }
                Ok(())
            })?;
            drain_reactions(cx).map(|_| JsValue::UNDEFINED)
        }
        "get" => {
            let name = cx.to_string(first)?;
            with_host(cx, |_, h| Ok(h.custom_elements.by_name.get(&*name).map_or(JsValue::UNDEFINED, |d| JsValue::from_obj(d.ctor))))
        }
        _ => {
            let name = cx.to_string(first)?.to_string();
            let mark = cx.root_mark();
            let result = Capability::new(cx).and_then(|cap| {
                let state = with_host(cx, |vm, h| {
                    if !is_valid_custom_element_name(&name) { return Ok(Err(h.dom_exception(vm, "SyntaxError", "Invalid custom element name"))); }
                    if let Some(d) = h.custom_elements.by_name.get(&name) { return Ok(Ok(Some(d.ctor))); }
                    h.custom_elements.when_defined.entry(name).or_default().push(cap);
                    Ok(Ok(None))
                })?;
                match state {
                    Err(e) => cap.settle(cx, Err(e)),
                    Ok(Some(ctor)) => cap.settle(cx, Ok(JsValue::from_obj(ctor))),
                    Ok(None) => Ok(JsValue::from_obj(cap.promise())),
                }
            });
            cx.root_reset(mark);
            result
        }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let p = h.protos["CustomElementRegistry"];
    method(vm, p, "define", 2, define);
    method(vm, p, "get", 1, |cx, _, a| registry(cx, a, "get"));
    method(vm, p, "getName", 1, |cx, _, a| registry(cx, a, "getName"));
    method(vm, p, "whenDefined", 1, |cx, _, a| registry(cx, a, "whenDefined"));
    method(vm, p, "upgrade", 1, |cx, _, a| registry(cx, a, "upgrade"));
    let obj = h.alloc(vm, HostClass::CustomElementRegistry, 0, vec![]);
    h.custom_elements.registry_obj = obj.as_obj();
    crate::js_host::field(vm, vm.global, "customElements", obj);
}

impl PageSession {
    /// After a turn: queues upgrades for connected elements a definition
    /// now covers (the parser made them), then runs the queued reactions and
    /// schedules pending `slotchange` events.
    pub(crate) fn custom_element_checkpoint(&mut self, events: &mut Events) {
        let h = &mut self.host;
        let generation = h.page.dom.generation();
        if !h.custom_elements.by_name.is_empty() && h.custom_elements.scanned_generation != Some(generation) {
            h.custom_elements.scanned_generation = Some(generation);
            let queued: HashSet<NodeId> = h.custom_elements.reactions.iter()
                .filter_map(|r| matches!(r, Reaction::Upgrade(_)).then(|| r.node())).collect();
            for n in shadow_including(&h.page.dom, h.page.doc) {
                if !queued.contains(&n) && h.custom_elements.upgradable(&h.page.dom, n) {
                    h.custom_elements.reactions.push_back(Reaction::Upgrade(n));
                }
            }
        }
        let slots = !h.shadow.pending_slotchanges.is_empty() && !h.shadow.slotchange_queued;
        if h.custom_elements.reactions.is_empty() && !slots { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            drain_reactions(cx)?;
            crate::shadow_js::schedule_slotchange(cx)
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
    }
}
