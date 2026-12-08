//! Frame callbacks, mutation checkpoints and live computed style views.
use crate::js_host::{accessor, arg, field, method, prop, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind};
use makepad_web_dom::{MutationKind, MutationObserverInit, MutationRecord, NodeId, ObserverId};
use makepad_web_types::{Point,Rect};
use makepad_web_layout::PaintableTree;
use std::collections::{HashSet,HashMap};

#[path = "remembered_size.rs"]
mod remembered_size;
pub(crate) use remembered_size::{apply_remembered, frame_natural_size};

pub(crate) struct ExtraAttrMutation {
    pub target: NodeId,
    pub attr_name: String,
    pub attr_ns: Option<String>,
    pub old_value: Option<String>,
}

pub(crate) struct Observer {
    pub obj: ObjId,
    pub callback: ObjId,
    pub targets: HashSet<NodeId>,
    pub configs: HashMap<NodeId, MutationObserverInit>,
    pub extra_records: Vec<ExtraAttrMutation>,
}
impl Observer {
    pub fn trace(&self, tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        tr.mark_obj(self.callback);
    }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name { "MutationObserver" => Some(new_observer), "ResizeObserver" => Some(new_resize_observer), "IntersectionObserver" => Some(new_intersection), _ => None }
}
fn new_observer(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("Expected an observer callback"));
    }
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let value = h.alloc(vm, HostClass::MutationObserver, id, vec![cb]);
        h.observers.insert(
            ObserverId(id),
            Observer { obj: value.as_obj().unwrap(), callback: cb.as_obj().unwrap(), targets: HashSet::new(), configs: HashMap::new(), extra_records: Vec::new() },
        );
        Ok(value)
    })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    method(vm, vm.global, "requestAnimationFrame", 1, |cx, _, a| {
        with_host(cx, |vm, h| {
            let cb = arg(a, 0);
            if !vm.is_callable(cb) {
                return Err(vm.type_error("Expected a frame callback"));
            }
            if h.raf_queue.len() >= h.config.max_timers {
                return Err(vm.range_error("Frame callback limit exceeded"));
            }
            let id = loop {
                let id = h.fresh_id() as u32;
                if id != 0 && !h.raf_queue.iter().chain(&h.raf_running).any(|p| p.0 == id) {
                    break id;
                }
            };
            h.raf_queue.push_back((id, cb.as_obj().unwrap()));
            Ok(JsValue::number(f64::from(id)))
        })
    });
    method(vm, vm.global, "cancelAnimationFrame", 1, |cx, _, a| {
        let id = cx.to_integer(arg(a, 0))? as u32;
        with_host(cx, |_, h| {
            h.raf_queue.retain(|p| p.0 != id);
            h.raf_running.retain(|p| p.0 != id);
            Ok(JsValue::UNDEFINED)
        })
    });
    let io=h.protos["IntersectionObserver"];
    macro_rules! io_prop { ($($p:literal),*) => { $(accessor(vm,io,$p,Some(|cx,t,_|intersection_prop(cx,t,$p)),None);)* }; }
    io_prop!("root","rootMargin","thresholds");
    macro_rules! io_method { ($($m:literal=>$n:literal),*) => { $(method(vm,io,$m,$n,|cx,t,a|intersection_op(cx,t,a,$m));)* }; }
    io_method!("observe"=>1,"unobserve"=>1,"disconnect"=>0,"takeRecords"=>0);
    let r = h.protos["ResizeObserver"];
    method(vm,r,"observe",1,|cx,t,a| resize_target(cx,t,a,"observe"));
    method(vm,r,"unobserve",1,|cx,t,a| resize_target(cx,t,a,"unobserve"));
    method(vm,r,"disconnect",0,|cx,t,a| resize_target(cx,t,a,"disconnect"));
    let p = h.protos["MutationObserver"];
    method(vm, p, "observe", 2, observe);
    method(vm, p, "disconnect", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = ObserverId(h.receiver_id(vm, t, HostClass::MutationObserver)?);
            h.page.dom.disconnect_observer(id);
            let obs = h.observers.get_mut(&id).unwrap();
            obs.targets.clear();
            obs.configs.clear();
            obs.extra_records.clear();
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, p, "takeRecords", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = ObserverId(h.receiver_id(vm, t, HostClass::MutationObserver)?);
            Ok(records(vm, h, id))
        })
    });
    method(vm, vm.global, "getComputedStyle", 1, |cx, _, a| {
        // The pseudo-element rides in bits 32..36 of the id.
        let pseudo = match arg(a, 1) {
            v if v.is_undefined() || v.is_null() => 0,
            v => match cx.to_string(v)?.to_ascii_lowercase().as_str() {
                "::before" | ":before" => 1,
                "::after" | ":after" => 2,
                "::first-line" | ":first-line" => 4,
                "::first-letter" | ":first-letter" => 5,
                "::marker" => 6,
                "::placeholder" => 7,
                "::selection" => 8,
                "::backdrop" => 9,
                p if p.starts_with(':') => 3,
                _ => 0,
            },
        };
        with_host(cx, |vm, h| {
            let el = arg(a, 0);
            let n = h.node(vm, el, HostClass::Node)?;
            if h.page.dom.element_data(n).is_none() {
                return Err(vm.type_error("Expected an element"));
            }
            let target = h.alloc(vm, HostClass::ComputedStyle, u64::from(n.0.get()) | pseudo << 32, vec![el]);
            vm.temp_roots.push(target);
            vm.has_proxies = true;
            let proxy = vm.alloc_object(None, ObjectKind::Proxy {
                target: target.as_obj(),
                handler: Some(h.intrinsics.unwrap().computed_style_handler),
                callable: false,
                constructable: false,
            });
            vm.temp_roots.pop();
            Ok(JsValue::from_obj(proxy))
        })
    });
    let p = h.protos["ComputedCSSStyleDeclaration"];
    method(vm, p, "getPropertyValue", 1, |cx, t, a| {
        let k = cx.to_string(arg(a, 0))?;
        computed(cx, t, &k)
    });
    method(vm, p, "getPropertyPriority", 1, |cx, _, _| Ok(cx.vm.new_string("")));
    for name in ["setProperty", "removeProperty"] {
        method(vm, p, name, 1, readonly);
    }
    // The camelCase accessors come from `cssom_js::install`.
}
fn readonly(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "NoModificationAllowedError", "Computed styles are read-only")))
}
fn computed(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    crate::cssom_js::computed_property(cx, t, key)
}

fn observe(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opts = arg(a, 1);
    let flag = |cx: &mut JsContext, k: &str| -> JsResult<Option<bool>> {
        let v = prop(cx, opts, k)?;
        Ok((!v.is_undefined()).then(|| cx.vm.truthy(v)))
    };
    let attributes = flag(cx, "attributes")?;
    let character_data = flag(cx, "characterData")?;
    let old_attr = flag(cx, "attributeOldValue")?;
    let old_char = flag(cx, "characterDataOldValue")?;
    let filter = prop(cx, opts, "attributeFilter")?;
    let attribute_filter = if filter.is_undefined() {
        None
    } else {
        cx.root(filter);
        if !filter.is_object() {
            return Err(cx.vm.type_error("Expected an attribute filter array"));
        }
        let mut names = vec![];
        crate::web_apis::for_each_iterable(cx,filter,|cx,v|{names.push(cx.to_string(v)?.to_string());Ok(())})?;
        Some(names)
    };
    let init = MutationObserverInit {
        attributes: attributes.unwrap_or(old_attr.is_some() || attribute_filter.is_some()),
        character_data: character_data.unwrap_or(old_char.is_some()),
        attribute_old_value: old_attr.unwrap_or(false),
        character_data_old_value: old_char.unwrap_or(false),
        child_list: flag(cx, "childList")?.unwrap_or(false),
        subtree: flag(cx, "subtree")?.unwrap_or(false),
        attribute_filter,
    };
    if !(init.attributes || init.character_data || init.child_list)
        || (!init.attributes && (init.attribute_old_value || init.attribute_filter.is_some()))
        || (!init.character_data && init.character_data_old_value)
    {
        return Err(cx.vm.type_error("Invalid observer options"));
    }
    with_host(cx, |vm, h| {
        let id = ObserverId(h.receiver_id(vm, t, HostClass::MutationObserver)?);
        let target = h.node(vm, arg(a, 0), HostClass::Node)?;
        let obs = h.observers.get_mut(&id).unwrap();
        obs.targets.insert(target);
        obs.configs.insert(target, init.clone());
        h.page.dom.observe(id, target, init);
        Ok(JsValue::UNDEFINED)
    })
}
fn record(vm: &mut Vm, h: &mut WebHost, r: MutationRecord) -> JsValue {
    let obj = vm.alloc_object(Some(h.protos["MutationRecord"]), ObjectKind::Ordinary);
    let kind = match r.kind {
        MutationKind::Attributes => "attributes",
        MutationKind::CharacterData => "characterData",
        MutationKind::ChildList => "childList",
    };
    let attr_ns = match r.attribute_namespace {
        Some(makepad_web_dom::AttrNamespace::XLink) => vm.new_string("http://www.w3.org/1999/xlink"),
        Some(makepad_web_dom::AttrNamespace::Xml) => vm.new_string("http://www.w3.org/XML/1998/namespace"),
        Some(makepad_web_dom::AttrNamespace::Xmlns) => vm.new_string("http://www.w3.org/2000/xmlns/"),
        _ => JsValue::NULL,
    };
    field(vm, obj, "attributeNamespace", attr_ns);
    let kind = vm.new_string(kind);
    field(vm, obj, "type", kind);
    for (key, n) in [("target", Some(r.target)), ("previousSibling", r.previous_sibling), ("nextSibling", r.next_sibling)] {
        let v = n.map_or(JsValue::NULL, |n| h.wrap_node(vm, n));
        field(vm, obj, key, v);
    }
    for (key, nodes) in [("addedNodes", r.added_nodes), ("removedNodes", r.removed_nodes)] {
        let values = nodes.into_iter().map(|n| h.wrap_node(vm, n)).collect();
        let array = vm.new_array(values);
        field(vm, obj, key, JsValue::from_obj(array));
    }
    for (key, s) in [("attributeName", r.attribute_name), ("oldValue", r.old_value)] {
        let v = s.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s));
        field(vm, obj, key, v);
    }
    JsValue::from_obj(obj)
}
fn extra_record(vm: &mut Vm, h: &mut WebHost, r: ExtraAttrMutation) -> JsValue {
    let obj = vm.alloc_object(Some(h.protos["MutationRecord"]), ObjectKind::Ordinary);
    let kind = vm.new_string("attributes");
    field(vm, obj, "type", kind);
    let tgt = h.wrap_node(vm, r.target);
    field(vm, obj, "target", tgt);
    field(vm, obj, "previousSibling", JsValue::NULL);
    field(vm, obj, "nextSibling", JsValue::NULL);
    let a1 = vm.new_array(vec![]);
    let a2 = vm.new_array(vec![]);
    field(vm, obj, "addedNodes", JsValue::from_obj(a1));
    field(vm, obj, "removedNodes", JsValue::from_obj(a2));
    let an = vm.new_string(&r.attr_name);
    field(vm, obj, "attributeName", an);
    let ns = r.attr_ns.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s));
    field(vm, obj, "attributeNamespace", ns);
    let ov = r.old_value.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s));
    field(vm, obj, "oldValue", ov);
    JsValue::from_obj(obj)
}

/// Records that `removed` left `old_parent` so the mutation-observer microtask is
/// queued even when no `childList` record was emitted (WHATWG DOM §4.3.2 step 10).
pub(crate) fn note_removal_for_transient(h: &mut WebHost, removed: NodeId, old_parent: NodeId) {
    if h.observers.is_empty() {
        return;
    }
    let has_subtree_obs = std::iter::once(old_parent)
        .chain(h.page.dom.ancestors(old_parent))
        .any(|anc| {
            h.transient_nodes.contains(&anc)
                || h.observers.values().any(|o| o.configs.get(&anc).is_some_and(|c| c.subtree))
        });
    if has_subtree_obs {
        h.transient_nodes.insert(removed);
        h.transient_mutations_pending = true;
    }
}

pub(crate) fn record_ns_attr_mutation(h: &mut WebHost, target: NodeId, ns: Option<&str>, local_name: &str, old_value: Option<String>) {
    if h.observers.is_empty() { return; }
    let mut ancestors = Vec::new();
    let mut cur = Some(target);
    while let Some(n) = cur {
        ancestors.push((n, n != target));
        cur = h.page.dom.parent(n);
    }
    for obs in h.observers.values_mut() {
        let mut matched = false;
        let mut want_old = false;
        for &(anc, is_ancestor) in &ancestors {
            let Some(cfg) = obs.configs.get(&anc) else { continue };
            if is_ancestor && !cfg.subtree { continue; }
            if !cfg.attributes { continue; }
            if let Some(filter) = &cfg.attribute_filter {
                if ns.is_some() || !filter.iter().any(|f| f == local_name) { continue; }
            }
            matched = true;
            want_old |= cfg.attribute_old_value;
        }
        if matched {
            obs.extra_records.push(ExtraAttrMutation {
                target,
                attr_name: local_name.to_owned(),
                attr_ns: ns.map(str::to_owned),
                old_value: if want_old { old_value.clone() } else { None },
            });
        }
    }
}

fn records(vm: &mut Vm, h: &mut WebHost, id: ObserverId) -> JsValue {
    let mut values: Vec<JsValue> = h.page.dom.take_mutation_records(id).into_iter().map(|r| record(vm, h, r)).collect();
    let extras = h.observers.get_mut(&id).map(|o| std::mem::take(&mut o.extra_records)).unwrap_or_default();
    values.extend(extras.into_iter().map(|r| extra_record(vm, h, r)));
    JsValue::from_obj(vm.new_array(values))
}

impl WebHost {
    fn needs_delivery(&self) -> bool {
        !self.mutations_queued && !self.observers.is_empty()
            && (self.transient_mutations_pending
                || !self.page.dom.observers_with_records().is_empty()
                || self.observers.values().any(|o| !o.extra_records.is_empty()))
    }
    pub(crate) fn maybe_queue_mutations(cx: &mut JsContext) -> JsResult<()> {
        let f = with_host(cx, |_, h| {
            if !h.needs_delivery() {
                return Ok(None);
            }
            h.mutations_queued = true;
            Ok(h.intrinsics)
        })?;
        if let Some(f) = f {
            let result =
                cx.call(JsValue::from_obj(f.queue_microtask), JsValue::UNDEFINED, &[JsValue::from_obj(f.deliver_mutations)]);
            if let Err(e) = result {
                with_host(cx, |_, h| {
                    h.mutations_queued = false;
                    Ok(())
                })?;
                return Err(e);
            }
        }
        Ok(())
    }
    pub(crate) fn discard_mutations(&mut self) {
        self.mutations_queued = false;
        self.transient_mutations_pending = false;
        self.transient_nodes.clear();
        self.page.dom.clear_all_transient_observers();
        for id in self.page.dom.observers_with_records() {
            self.page.dom.take_mutation_records(id);
        }
        for obs in self.observers.values_mut() { obs.extra_records.clear(); }
    }
}
pub(crate) fn mutated(cx: &mut JsContext, value: JsValue) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root(value);
    let result = WebHost::maybe_queue_mutations(cx);
    cx.root_reset(mark);
    result.map(|_| value)
}
pub(crate) fn deliver(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ids = with_host(cx, |_, h| {
        h.mutations_queued = false;
        h.transient_mutations_pending = false;
        h.transient_nodes.clear();
        // WHATWG DOM §4.3.3: iterate observers in creation order, clearing each
        // observer's transient registrations even if its record queue is empty.
        let ids: Vec<ObserverId> = h.observers.keys().copied().collect();
        Ok(ids)
    })?;
    for id in ids {
        let call = with_host(cx, |vm, h| {
            let Some(obs) = h.observers.get(&id) else { return Ok(None) };
            let (cb, obj) = (obs.callback, obs.obj);
            let rs = h.page.dom.take_mutation_records(id);
            h.page.dom.clear_transient_observers(id);
            let extras = h.observers.get_mut(&id).map(|o| std::mem::take(&mut o.extra_records)).unwrap_or_default();
            if rs.is_empty() && extras.is_empty() {
                return Ok(None);
            }
            let mut values: Vec<JsValue> = rs.into_iter().map(|r| record(vm, h, r)).collect();
            values.extend(extras.into_iter().map(|r| extra_record(vm, h, r)));
            Ok(Some((JsValue::from_obj(cb), JsValue::from_obj(obj), JsValue::from_obj(vm.new_array(values)))))
        })?;
        if let Some((cb, obj, rs)) = call {
            match cx.call(cb, obj, &[rs, obj]) {
                Err(JsException::Thrown(e)) => {
                    cx.root(e);
                    let cb_win = with_host(cx, |vm, h| {
                        Ok(cb.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm, h, o)).map(|(_, w)| w))
                    })?;
                    crate::events_extra::report_exception_on(cx, cb_win, e, "", 0, 0)?;
                }
                other => {
                    other?;
                }
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}
impl PageSession {
    pub(crate) fn queue_pending_mutations(&mut self) {
        if self.host.needs_delivery() {
            if let Some(js) = &mut self.js {
                if let Err(e) = js.with_context(Some(&mut self.host), WebHost::maybe_queue_mutations) {
                    self.report_error(e);
                }
            }
        }
    }
    fn focus_fixup(&mut self, events: &mut Events) {
        let Some(focused) = self.host.input.focus else { return };
        self.host.update_animated_styles();
        let dom = &self.host.page.dom;
        let bad = !dom.is_connected(self.host.page.doc, focused)
            || crate::dom_adapter::is_disabled(dom, focused)
            || std::iter::once(focused).chain(dom.ancestors(focused)).any(|n| {
                dom.has_attr(n, "inert")
                    || dom.get_attr(n, "hidden").is_some_and(|v| !v.eq_ignore_ascii_case("until-found"))
                    || self.host.styles.elements.get(&n).is_some_and(|s| s.box_style.display == makepad_web_css::Display::None)
            });
        if !bad { return; }
        self.host.input.focus = None;
        self.host.page.dom.set_pseudo_state(focused, makepad_web_dom::PseudoState::FOCUS, false);
        self.host.dirty.style = true;
        self.fire(Some(focused), "blur", "Event", false, false, Default::default(), events);
        self.fire(Some(focused), "focusout", "Event", true, false, Default::default(), events);
    }

    pub(crate) fn run_raf(&mut self, events: &mut Events) {
        let doc = self.document;
        self.focus_fixup(events);
        if self.document != doc { return; }
        std::mem::swap(&mut self.host.raf_queue, &mut self.host.raf_running);
        let time = JsValue::number(self.host.clock.now());
        while let Some((_, f)) = self.host.raf_running.pop_front() {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            let result =
                js.with_context(Some(&mut self.host), |cx| cx.call(JsValue::from_obj(f), JsValue::from_obj(cx.vm.global), &[time]));
            self.record_ops();
            if let Err(e) = result {
                self.report_error(e);
            }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != doc {
                break;
            }
        }
    }
}

pub(crate) struct ResizeObserverState {
    pub obj: ObjId,
    pub callback: ObjId,
    pub targets: Vec<NodeId>,
    last_sizes: HashMap<NodeId,(f32,f32,f32,f32)>,
}
impl ResizeObserverState {
    pub fn trace(&self,tr: &mut GcTracer) { tr.mark_obj(self.obj); tr.mark_obj(self.callback); }
}

fn new_resize_observer(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Expected a resize callback")); }
    with_host(cx,|vm,h| {
        let id = h.fresh_id();
        let value = h.alloc(vm,HostClass::ResizeObserver,id,vec![cb]);
        h.resize_observers.insert(id,ResizeObserverState { obj:value.as_obj().unwrap(), callback:cb.as_obj().unwrap(),
            targets:vec![],last_sizes:HashMap::new() });
        Ok(value)
    })
}
fn resize_target(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::ResizeObserver)?;
        if op == "disconnect" {
            let r = h.resize_observers.get_mut(&id).unwrap();
            r.targets.clear(); r.last_sizes.clear();
        } else {
            let n = h.node(vm,arg(a,0),HostClass::Node)?;
            if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an element")); }
            let r = h.resize_observers.get_mut(&id).unwrap();
            if op == "unobserve" { r.targets.retain(|&t| t != n); r.last_sizes.remove(&n); }
            else if !r.targets.contains(&n) { r.targets.push(n); h.resize_pending = true; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn box_size(vm: &mut Vm,width: f32,height: f32) -> JsValue {
    let size = vm.new_object();
    field(vm,size,"inlineSize",JsValue::number(width as f64));
    field(vm,size,"blockSize",JsValue::number(height as f64));
    JsValue::from_obj(vm.new_array(vec![JsValue::from_obj(size)]))
}

fn resize_entries(vm: &mut Vm,h: &mut WebHost,id: u64) -> Option<(JsValue,JsValue,JsValue)> {
    let r = h.resize_observers.get_mut(&id)?;
    let (obj,callback) = (JsValue::from_obj(r.obj),JsValue::from_obj(r.callback));
    let mut changed = Vec::new();
    for &target in &r.targets {
        let (x,y,w,height,bw,bh) = h.paint_tree.find(crate::tree_build::layout_id(target)).map_or(
            (0.,0.,0.,0.,0.,0.), |n| {
                let c = n.content_box; let b = n.border_box;
                (c.x-n.padding_box.x,c.y-n.padding_box.y,c.width,c.height,b.width,b.height)
            });
        let sizes = (w,height,bw,bh);
        if r.last_sizes.get(&target) == Some(&sizes) { continue; }
        r.last_sizes.insert(target,sizes);
        changed.push((target,x,y,sizes));
    }
    if changed.is_empty() { return None; }
    let entries = changed.into_iter().map(|(target,x,y,(w,height,bw,bh))| {
        let rect = vm.new_object();
        for (k,v) in [("x",x),("left",x),("y",y),("top",y),("width",w),("height",height),("right",x+w),("bottom",y+height)] {
            field(vm,rect,k,JsValue::number(v as f64));
        }
        let entry = vm.new_object();
        let target = h.wrap_node(vm,target);
        field(vm,entry,"target",target); field(vm,entry,"contentRect",JsValue::from_obj(rect));
        let content = box_size(vm,w,height); let border = box_size(vm,bw,bh);
        field(vm,entry,"contentBoxSize",content); field(vm,entry,"borderBoxSize",border);
        JsValue::from_obj(entry)
    }).collect();
    Some((callback,obj,JsValue::from_obj(vm.new_array(entries))))
}

impl PageSession {
    pub(crate) fn resize_observer_layout(&mut self,measurer: &mut dyn makepad_web_types::TextMeasurer,events: &mut Events) -> bool {
        let mut laid_out = self.host.flush_layout(measurer);
        // CSS Sizing 4: remembered sizes; one more layout when a responsive frame's size changed.
        if self.host.sync_rendered_sizes(laid_out) { laid_out |= self.host.flush_layout(measurer); }
        let pending = std::mem::take(&mut self.host.resize_pending);
        if self.host.resize_observers.is_empty() || !(laid_out || pending || self.host.dirty.paint) { return laid_out; }
        for _ in 0..8 {
            let doc = self.document;
            let ids: Vec<_> = self.host.resize_observers.keys().copied().collect();
            let mut delivered = false;
            for id in ids {
                self.set_fuel(self.config.turn_ops_budget);
                let Some(js) = &mut self.js else { return laid_out };
                let result = js.with_context(Some(&mut self.host),|cx| {
                    let Some((cb,obj,entries)) = with_host(cx,|vm,h| Ok(resize_entries(vm,h,id)))? else { return Ok(false); };
                    let mark = cx.root_mark(); cx.root(cb); cx.root(obj); cx.root(entries);
                    let result = cx.call(cb,obj,&[entries,obj]);
                    cx.root_reset(mark); result.map(|_| true)
                });
                match result { Ok(false) => continue, Err(e) => self.report_error(e), Ok(true) => {} }
                delivered = true;
                self.record_ops(); self.microtasks(events); self.after_turn(events);
                if self.document != doc { return self.host.flush_layout(measurer); }
            }
            if !delivered { return laid_out; }
            laid_out |= self.host.flush_layout(measurer);
        }
        self.host.resize_pending = true;
        laid_out
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MarginEdge {
    value: f32,
    is_percent: bool,
}
fn margins(raw: &str) -> Option<[MarginEdge; 4]> {
    use makepad_web_css::{tokenize, Token};
    let mut edges = Vec::new();
    for token in tokenize(raw) {
        let (value, is_percent) = match token {
            Token::Whitespace => continue,
            Token::Dimension { value, unit, .. } if unit.eq_ignore_ascii_case("px") => (value, false),
            Token::Percentage(value) => (value, true),
            _ => return None,
        };
        if !value.is_finite() || edges.len() == 4 {
            return None;
        }
        edges.push(MarginEdge { value, is_percent });
    }
    let top = *edges.first()?;
    let right = *edges.get(1).unwrap_or(&top);
    let bottom = *edges.get(2).unwrap_or(&top);
    let left = *edges.get(3).unwrap_or(&right);
    Some([top, right, bottom, left])
}
pub(crate) struct IntersectionRecord {
    pub target: NodeId,
    time: f64,
    bounds: Rect,
    root_bounds: Rect,
    intersection: Option<Rect>,
    ratio: f64,
}
pub(crate) struct IntersectionObserverState {
    obj: ObjId,
    callback: ObjId,
    pub root: Option<NodeId>,
    root_margin: [MarginEdge; 4],
    root_margin_str: String,
    thresholds: Vec<f64>,
    pub targets: Vec<NodeId>,
    prev: HashMap<NodeId, usize>,
    pub pending_entries: Vec<IntersectionRecord>,
}
impl IntersectionObserverState {
    pub fn trace(&self, tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        tr.mark_obj(self.callback);
    }
    pub fn prune(&mut self, freed: &HashSet<NodeId>) {
        self.targets.retain(|n| !freed.contains(n));
        self.prev.retain(|n, _| !freed.contains(n));
        self.pending_entries.retain(|r| !freed.contains(&r.target));
        if self.root.is_some_and(|n| freed.contains(&n)) {
            self.root = None;
        }
    }
}
fn new_intersection(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("Expected an intersection callback"));
    }
    let opts = arg(a, 1);
    let get = |cx: &mut JsContext, k: &str| if opts.is_nullish() { Ok(JsValue::UNDEFINED) } else { prop(cx, opts, k) };
    let root = get(cx, "root")?;
    cx.root(root);
    let root = with_host(cx, |vm, h| {
        if root.is_nullish() {
            return Ok(None);
        }
        let node = h.node(vm, root, HostClass::Node)?;
        if node != h.page.doc && h.page.dom.element_data(node).is_none() {
            return Err(vm.type_error("Expected a Document or Element"));
        }
        Ok(Some(node))
    })?;
    let margin = get(cx, "rootMargin")?;
    let margin = if margin.is_undefined() { "0px".into() } else { cx.to_string(margin)? };
    let Some(root_margin) = margins(&margin) else {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", "Invalid rootMargin")));
    };
    let root_margin_str = root_margin
        .iter()
        .map(|e| format!("{}{}", e.value, if e.is_percent { "%" } else { "px" }))
        .collect::<Vec<_>>()
        .join(" ");
    let input = get(cx, "threshold")?;
    let mut thresholds = Vec::new();
    let mut append = |cx: &mut JsContext, v| {
        let n = cx.to_number(v)?;
        if !(0.0..=1.0).contains(&n) {
            return Err(cx.vm.range_error("Intersection threshold must be between zero and one"));
        }
        cx.vm.check_alloc((thresholds.len() + 1) * 8)?;
        thresholds.push(n);
        Ok(())
    };
    if input.is_object() {
        crate::web_apis::for_each_iterable(cx, input, &mut append)?;
    } else if !input.is_undefined() {
        append(cx, input)?;
    }
    if thresholds.is_empty() {
        thresholds.push(0.);
    }
    thresholds.sort_by(f64::total_cmp);
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let value = h.alloc(vm, HostClass::IntersectionObserver, id, vec![]);
        h.intersection_observers.insert(
            id,
            IntersectionObserverState {
                obj: value.as_obj().unwrap(),
                callback: cb.as_obj().unwrap(),
                root,
                root_margin,
                root_margin_str,
                thresholds,
                targets: vec![],
                prev: HashMap::new(),
                pending_entries: vec![],
            },
        );
        Ok(value)
    })
}
fn intersection_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::IntersectionObserver)?;
        let o = &h.intersection_observers[&id];
        Ok(match key {
            "root" => o.root.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)),
            "rootMargin" => vm.new_string(&o.root_margin_str),
            _ => JsValue::from_obj(vm.new_array(o.thresholds.iter().map(|&n| JsValue::number(n)).collect())),
        })
    })
}
fn intersection_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::IntersectionObserver)?;
        if op == "takeRecords" {
            return Ok(drain_records(vm, h, id));
        }
        if op == "disconnect" {
            let o = h.intersection_observers.get_mut(&id).unwrap();
            o.targets.clear();
            o.prev.clear();
        } else {
            let target = h.node(vm, arg(a, 0), HostClass::Node)?;
            if h.page.dom.element_data(target).is_none() {
                return Err(vm.type_error("Expected an element"));
            }
            let o = h.intersection_observers.get_mut(&id).unwrap();
            if op == "unobserve" {
                o.targets.retain(|&n| n != target);
                o.prev.remove(&target);
            } else if !o.targets.contains(&target) {
                o.targets.push(target);
                h.intersection_pending = true;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
pub(crate) fn rect_object(vm: &mut Vm, r: Rect) -> JsValue {
    let obj = vm.new_object();
    for (k, v) in [
        ("x", r.x),
        ("y", r.y),
        ("left", r.x),
        ("top", r.y),
        ("right", r.right()),
        ("bottom", r.bottom()),
        ("width", r.width),
        ("height", r.height),
    ] {
        field(vm, obj, k, JsValue::number(v.into()));
    }
    JsValue::from_obj(obj)
}
fn drain_records(vm: &mut Vm, h: &mut WebHost, id: u64) -> JsValue {
    let records = std::mem::take(&mut h.intersection_observers.get_mut(&id).unwrap().pending_entries);
    let entries = records
        .into_iter()
        .map(|r| {
            let e = vm.new_object();
            let node = h.wrap_node(vm, r.target);
            field(vm, e, "target", node);
            field(vm, e, "time", JsValue::number(r.time));
            field(vm, e, "isIntersecting", JsValue::from_bool(r.intersection.is_some()));
            field(vm, e, "intersectionRatio", JsValue::number(r.ratio));
            for (k, rect) in [
                ("boundingClientRect", r.bounds),
                ("rootBounds", r.root_bounds),
                ("intersectionRect", r.intersection.unwrap_or(Rect::ZERO)),
            ] {
                let v = rect_object(vm, rect);
                field(vm, e, k, v);
            }
            JsValue::from_obj(e)
        })
        .collect();
    JsValue::from_obj(vm.new_array(entries))
}
fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = a.right().min(b.right()) - x;
    let h = a.bottom().min(b.bottom()) - y;
    (w >= 0. && h >= 0.).then(|| Rect::new(x, y, w, h))
}
fn client_padding(tree: &PaintableTree, index: usize) -> Rect {
    mapped_rect(tree, index, tree.nodes[index].padding_box, None)
}

/// Map a layout fragment into a scroll container's coordinate system, or
/// into viewport coordinates when all ancestor maps are included.
pub(crate) fn mapped_rect(tree: &PaintableTree, index: usize, b: Rect, container: Option<usize>) -> Rect {
    mapped_rect_ex(tree, index, b, container, false)
}

pub(crate) fn mapped_rect_ex(
    tree: &PaintableTree,
    index: usize,
    b: Rect,
    container: Option<usize>,
    skip_self_sticky: bool,
) -> Rect {
    let mut corners = [
        Point::new(b.x, b.y),
        Point::new(b.right(), b.y),
        Point::new(b.x, b.bottom()),
        Point::new(b.right(), b.bottom()),
    ];
    let mut cur = Some(index);
    let mut fixed = false;
    while let Some(i) = cur {
        if Some(i) == container { break; }
        let n = &tree.nodes[i];
        let scroll = if i != index && i != 0 { n.scroll_offset } else { Point::ZERO };
        let transform = tree.node_transform(i);
        let sticky = if skip_self_sticky && i == index { Point::ZERO } else { tree.sticky_offset(i) };
        for p in &mut corners {
            p.x -= scroll.x;
            p.y -= scroll.y;
            if let Some(m) = transform {
                *p = makepad_web_css::map_point(m, *p);
            }
            p.x += sticky.x;
            p.y += sticky.y;
        }
        fixed |= tree.is_viewport_fixed(i);
        cur = n.parent;
    }
    let x = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
    let y = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    let w = corners.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max) - x;
    let h = corners.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max) - y;
    let scroll = if fixed || container.is_some() { Point::ZERO } else { tree.viewport_scroll };
    Rect::new(x - scroll.x, y - scroll.y, w, h)
}

impl PageSession {
    pub(crate) fn deliver_intersections(&mut self, events: &mut Events) {
        use crate::tree_build::layout_id;
        let tree = &self.host.paint_tree;
        let mut clips = HashMap::<usize, Rect>::new();
        let mut bounds = HashMap::<NodeId, Option<Rect>>::new();
        let time = self.host.clock.now();
        let doc = self.host.page.doc;
        let mut notify = Vec::new();
        for (&id, o) in &mut self.host.intersection_observers {
            let root = o.root.filter(|&n| n != doc);
            let root_index = root.and_then(|n| tree.index_of(layout_id(n)));
            let root_box = if root.is_none() {
                Rect::new(0., 0., tree.viewport.width, tree.viewport.height)
            } else {
                root_index.map_or(Rect::ZERO, |i| *clips.entry(i).or_insert_with(|| client_padding(tree, i)))
            };
            let [top, right, bottom, left] = std::array::from_fn(|i| {
                let edge = o.root_margin[i];
                let axis = if i % 2 == 0 { root_box.height } else { root_box.width };
                if edge.is_percent { axis * edge.value / 100. } else { edge.value }
            });
            let root_bounds = Rect::new(
                root_box.x - left,
                root_box.y - top,
                root_box.width + left + right,
                root_box.height + top + bottom,
            );
            for &target in &o.targets {
                let box_id = layout_id(target);
                let bbox = *bounds.entry(target).or_insert_with(|| tree.bounding_client_rect(box_id));
                let mut intersection = bbox.and_then(|b| overlap(b, root_bounds));
                let mut ancestor = tree.find(box_id).and_then(|n| n.parent);
                while let Some(i) = ancestor {
                    if Some(i) == root_index {
                        break;
                    }
                    let n = &tree.nodes[i];
                    let (clip_x, clip_y) = n.style.box_style.clip_axes();
                    if i != 0 && (clip_x || clip_y) {
                        intersection = intersection.and_then(|b| {
                            let mut clip = *clips.entry(i).or_insert_with(|| client_padding(tree, i));
                            if !clip_x { (clip.x, clip.width) = (b.x, b.width); }
                            if !clip_y { (clip.y, clip.height) = (b.y, b.height); }
                            overlap(b, clip)
                        });
                    }
                    ancestor = n.parent;
                }
                if root.is_some() && (root_index.is_none() || ancestor != root_index) {
                    intersection = None;
                }
                let bounds = bbox.unwrap_or(Rect::ZERO);
                let area = f64::from(bounds.width) * f64::from(bounds.height);
                let ratio = if area > 0. {
                    intersection.map_or(0., |r| (f64::from(r.width) * f64::from(r.height) / area).clamp(0., 1.))
                } else if intersection.is_some() {
                    1.
                } else {
                    0.
                };
                let bucket = if intersection.is_none() { 0 } else { o.thresholds.partition_point(|&v| v <= ratio) };
                if o.prev.insert(target, bucket) != Some(bucket) {
                    o.pending_entries.push(IntersectionRecord {
                        target,
                        time,
                        bounds,
                        root_bounds,
                        intersection,
                        ratio,
                    });
                }
            }
            if !o.pending_entries.is_empty() {
                notify.push(id);
            }
        }
        let document = self.document;
        for id in notify {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { return };
            let result = js.with_context(Some(&mut self.host), |cx| {
                let args = with_host(cx, |vm, h| {
                    let Some(o) = h.intersection_observers.get(&id) else { return Ok(None) };
                    if o.pending_entries.is_empty() {
                        return Ok(None);
                    }
                    let (cb, obj) = (JsValue::from_obj(o.callback), JsValue::from_obj(o.obj));
                    Ok(Some((cb, obj, drain_records(vm, h, id))))
                })?;
                let Some((cb, obj, entries)) = args else { return Ok(()) };
                let mark = cx.root_mark();
                cx.root(cb);
                cx.root(obj);
                cx.root(entries);
                let result = cx.call(cb, obj, &[entries, obj]);
                cx.root_reset(mark);
                result.map(|_| ())
            });
            self.record_ops();
            if let Err(e) = result {
                self.report_error(e);
            }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != document {
                return;
            }
        }
    }
}
