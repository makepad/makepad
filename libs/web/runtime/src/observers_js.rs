#![forbid(unsafe_code)]
//! Frame callbacks, mutation checkpoints and live computed style views.
use crate::js_host::{accessor, arg, internal, method, prop, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_css::FastSet;
use makepad_web_dom::{MutationKind, MutationObserverInit, MutationRecord, NodeId, ObserverId};
use makepad_web_types::{Point,Rect};
use makepad_web_layout::PaintableTree;
use std::collections::HashMap;

#[path = "observers_resize.rs"]
mod resize_obs;
pub(crate) use resize_obs::{largest_text_block, ResizeObserverState};
pub(crate) use resize_obs::new_resize_observer;
use resize_obs::resize_target;

#[path = "remembered_size.rs"]
mod remembered_size;
pub(crate) use remembered_size::{
    apply_remembered, forget_disconnected_and_non_auto, frame_axis, frame_natural_size, request_resize_for_frame,
    style_uses_auto_sizing,
};

pub(crate) struct ExtraAttrMutation {
    pub target: NodeId,
    pub attr_name: String,
    pub attr_ns: Option<String>,
    pub old_value: Option<String>,
}

pub(crate) struct Observer {
    pub obj: ObjId,
    pub callback: ObjId,
    pub configs: HashMap<NodeId, MutationObserverInit>,
    pub extra_records: Vec<ExtraAttrMutation>,
}
impl Observer {
    pub fn trace(&self, tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        tr.mark_obj(self.callback);
    }
}

pub(crate) fn new_observer(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("Expected an observer callback"));
    }
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let value = h.alloc(vm, HostClass::MutationObserver, id, vec![cb]);
    h.observers.insert(
        ObserverId(id),
        Observer { obj: value.as_obj().unwrap(), callback: cb.as_obj().unwrap(), configs: HashMap::new(), extra_records: Vec::new() },
    );
    Ok(value)
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    method(vm, vm.global, "requestAnimationFrame", 1, |cx, _, a| {
        let (vm, h) = host_parts(cx)?;
        let cb = arg(a, 0);
        if !vm.is_callable(cb) {
            return Err(vm.type_error("Expected a frame callback"));
        }
        let id = h.frame_callback_id(vm, None)?;
        h.raf_queue.push_back((id, cb.as_obj().unwrap(), None));
        Ok(JsValue::number(f64::from(id)))
    });
    method(vm, vm.global, "cancelAnimationFrame", 1, |cx, t, a| {
        let (frame, _) = with_host(cx, |vm, h| crate::frame_proxy::require_same_origin_window(vm, h, t))?;
        crate::dom_bindings::require_args(cx, a, 1)?;
        let id = cx.to_uint32(a[0])?;
        let (_, h) = host_parts(cx)?;
        h.raf_queue.retain(|p| p.0 != id || p.2 != frame);
        h.raf_running.retain(|p| p.0 != id || p.2 != frame);
        Ok(JsValue::UNDEFINED)
    });
    let io=h.bootstrap_root_proto("IntersectionObserver");
    macro_rules! io_prop { ($($p:literal),*) => { $(accessor(vm,io,$p,Some(|cx,t,_|intersection_prop(cx,t,$p)),None);)* }; }
    io_prop!("root","rootMargin","scrollMargin","thresholds","delay","trackVisibility");
    crate::js_host::named_methods!(vm, io, intersection_op,
        "observe": 1, "unobserve": 1, "disconnect": 0, "takeRecords": 0,
    );
    macro_rules! readonly_fields {
        ($class:ident, $($p:literal => $i:literal),+ $(,)?) => {{
            let proto = h.bootstrap_root_proto(stringify!($class));
            $(accessor(vm, proto, $p, Some(|cx, t, _| with_host(cx, |vm, h| {
                h.receiver_id(vm, t, HostClass::$class)?;
                Ok(internal(vm, t, $i))
            })), None);)+
        }};
    }
    readonly_fields!(IntersectionObserverEntry,
        "time" => 0, "rootBounds" => 1, "boundingClientRect" => 2, "intersectionRect" => 3,
        "isIntersecting" => 4, "intersectionRatio" => 5, "target" => 6, "isVisible" => 7,
    );
    readonly_fields!(ResizeObserverEntry,
        "target" => 0, "contentRect" => 1, "contentBoxSize" => 2, "borderBoxSize" => 3, "devicePixelContentBoxSize" => 4,
    );
    readonly_fields!(ResizeObserverSize, "inlineSize" => 0, "blockSize" => 1);
    let r = h.bootstrap_root_proto("ResizeObserver");
    crate::js_host::named_methods!(vm, r, resize_target, "observe": 1, "unobserve": 1, "disconnect": 0);
    let p = h.bootstrap_root_proto("MutationObserver");
    method(vm, p, "observe", 1, observe);
    install_record(vm, h);
    method(vm, p, "disconnect", 0, |cx, t, _| {
        let (vm, h) = host_parts(cx)?;
        let id = ObserverId(h.receiver_id(vm, t, HostClass::MutationObserver)?);
        h.page.dom.disconnect_observer(id);
        let obs = h.observers.get_mut(&id).unwrap();
        obs.configs.clear();
        obs.extra_records.clear();
        Ok(JsValue::UNDEFINED)
    });
    method(vm, p, "takeRecords", 0, |cx, t, _| {
        let (vm, h) = host_parts(cx)?;
        let id = ObserverId(h.receiver_id(vm, t, HostClass::MutationObserver)?);
        Ok(records(vm, h, id))
    });
    let p = h.bootstrap_root_proto("ComputedCSSStyleDeclaration");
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
    let (vm, h) = host_parts(cx)?;
    let id = ObserverId(h.receiver_id(vm, t, HostClass::MutationObserver)?);
    let target = h.node(vm, arg(a, 0), HostClass::Node)?;
    let obs = h.observers.get_mut(&id).unwrap();
    obs.configs.insert(target, init.clone());
    h.page.dom.observe(id, target, init);
    Ok(JsValue::UNDEFINED)
}
/// `MutationRecord`'s attributes, in the order of its internal slots.
const RECORD_FIELDS: [&str; 9] = ["type", "target", "addedNodes", "removedNodes", "previousSibling", "nextSibling",
    "attributeName", "attributeNamespace", "oldValue"];

fn install_record(vm: &mut Vm, h: &WebHost) {
    let p = h.bootstrap_root_proto("MutationRecord");
    macro_rules! attributes { ($($i:literal),+) => { $(accessor(vm, p, RECORD_FIELDS[$i], Some(|cx, t, _| record_field(cx, t, $i)), None);)+ }; }
    attributes!(0, 1, 2, 3, 4, 5, 6, 7, 8);
}

fn record_field(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let value = t.as_obj().filter(|&o| vm.host_data(o)
        .is_some_and(|(class, _)| h.host_class(class) == Some(HostClass::MutationRecord)))
        .and_then(|o| vm.host_internal(o)?.get(index).copied());
    value.ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn alloc_record(vm: &mut Vm, h: &WebHost, fields: [JsValue; 9]) -> JsValue {
    h.alloc(vm, HostClass::MutationRecord, 0, fields.to_vec())
}

fn record(vm: &mut Vm, h: &mut WebHost, r: MutationRecord) -> JsValue {
    let kind = vm.new_string(match r.kind {
        MutationKind::Attributes => "attributes",
        MutationKind::CharacterData => "characterData",
        MutationKind::ChildList => "childList",
    });
    let attr_ns = r.attribute_namespace.and_then(|ns| ns.uri()).map_or(JsValue::NULL, |uri| vm.new_string(uri));
    let [target, previous, next] = [Some(r.target), r.previous_sibling, r.next_sibling]
        .map(|n| n.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)));
    let [added, removed] = [r.added_nodes, r.removed_nodes].map(|nodes| {
        let values = nodes.into_iter().map(|n| h.wrap_node(vm, n)).collect();
        JsValue::from_obj(vm.new_array(values))
    });
    let [name, old] = [r.attribute_name, r.old_value].map(|s| s.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s)));
    alloc_record(vm, h, [kind, target, added, removed, previous, next, name, attr_ns, old])
}
fn extra_record(vm: &mut Vm, h: &mut WebHost, r: ExtraAttrMutation) -> JsValue {
    let kind = vm.new_string("attributes");
    let target = h.wrap_node(vm, r.target);
    let added = JsValue::from_obj(vm.new_array(vec![]));
    let removed = JsValue::from_obj(vm.new_array(vec![]));
    let name = vm.new_string(&r.attr_name);
    let ns = r.attr_ns.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s));
    let old = r.old_value.as_deref().map_or(JsValue::NULL, |s| vm.new_string(s));
    alloc_record(vm, h, [kind, target, added, removed, JsValue::NULL, JsValue::NULL, name, ns, old])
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
    /// The id of one more `requestAnimationFrame` callback, or a RangeError when the queue has
    /// taken all the memory it may.
    pub(crate) fn frame_callback_id(&mut self, vm: &mut Vm, frame: Option<NodeId>) -> JsResult<u32> {
        if !self.config.queue_holds((self.raf_queue.len() + 1) * std::mem::size_of::<(u32, ObjId, Option<NodeId>)>()) {
            return Err(vm.range_error("Too many frame callbacks"));
        }
        let counter = match frame.and_then(|f| self.frames.by_iframe.get_mut(&f)) {
            Some(f) => &mut f.raf_serial,
            None => &mut self.raf_serial,
        };
        loop {
            *counter = counter.wrapping_add(1);
            let id = *counter as u32;
            // Only ids that wrapped around can meet one still queued in this document.
            if id != 0 && (*counter <= u64::from(u32::MAX)
                || !self.raf_queue.iter().chain(&self.raf_running).any(|p| p.0 == id && p.2 == frame)) {
                return Ok(id);
            }
        }
    }
    fn needs_delivery(&self) -> bool {
        !self.mutations_queued && !self.observers.is_empty()
            && (self.page.dom.has_pending_mutations()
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
            invoke_observer(cx, cb, obj, rs)?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn invoke_observer(cx: &mut JsContext, cb: JsValue, obj: JsValue, entries: JsValue) -> JsResult<()> {
    crate::events_extra::call_and_report(cx, cb, obj, &[entries, obj])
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
        let bad = !self.host.is_in_active_doc(focused)
            || crate::dom_adapter::is_disabled(dom, focused)
            || std::iter::once(focused).chain(dom.ancestors(focused)).any(|n| {
                dom.has_attr(n, "inert")
                    || dom.get_attr(n, "hidden").is_some_and(|v| !v.eq_ignore_ascii_case("until-found"))
                    || self.host.styles.elements.get(&n).is_some_and(|s| s.box_style.display == makepad_web_css::Display::None)
            });
        if !bad { return; }
        crate::interaction::clear_focus(&mut self.host);
        self.host.input.focus_nav_start = None;
        self.host.input.carousel.focused_pseudo = None;
        self.fire(Some(focused), "blur", "FocusEvent", false, false, Default::default(), events);
        self.fire(Some(focused), "focusout", "FocusEvent", true, false, Default::default(), events);
    }

    pub(crate) fn run_raf(&mut self, events: &mut Events) {
        let doc = self.document;
        self.focus_fixup(events);
        if self.document != doc { return; }
        std::mem::swap(&mut self.host.raf_queue, &mut self.host.raf_running);
        // Update parents before descendants and siblings in tree order. Keep
        // registration order within a document, including the single-window fast path.
        let running = &self.host.raf_running;
        if running.front().is_some_and(|first| running.iter().any(|cb| cb.2 != first.2)) {
            let mut depths = HashMap::new();
            for frame in running.iter().filter_map(|cb| cb.2) {
                depths.entry(frame).or_insert_with(|| self.host.frame_depth(self.host.owner_document(frame)));
            }
            let dom = &self.host.page.dom;
            self.host.raf_running.make_contiguous().sort_by(|a, b| match (a.2, b.2) {
                (Some(x), Some(y)) if x != y => depths[&x].cmp(&depths[&y]).then_with(|| {
                    if dom.compare_document_position(x, y) & makepad_web_dom::DOCUMENT_POSITION_FOLLOWING != 0 {
                        std::cmp::Ordering::Less
                    } else { std::cmp::Ordering::Greater }
                }),
                _ => a.2.cmp(&b.2),
            });
        }
        let time = JsValue::number(self.host.clock.anim_now());
        while let Some((_, f, frame)) = self.host.raf_running.pop_front() {
            if !self.invoke_callback(|cx| {
                let receiver = with_host(cx, |vm, h| Ok(crate::frames::callback_window(vm, h, None, f)))?;
                crate::events_extra::call_and_report(cx, JsValue::from_obj(f), JsValue::from_obj(receiver), &[time])
            }) { break; }
            self.microtasks_in(frame, events);
            self.after_turn(events);
            if self.document != doc {
                break;
            }
        }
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
            Token::Dimension { value, unit, .. } =>
                (makepad_web_css::values::absolute_px(value.into(), &unit.to_ascii_lowercase())? as f32, false),
            Token::Percentage(value) => (value, true),
            _ => return None,
        };
        if !value.is_finite() || edges.len() == 4 {
            return None;
        }
        edges.push(MarginEdge { value, is_percent });
    }
    // An empty margin is `0px`.
    let top = edges.first().copied().unwrap_or(MarginEdge { value: 0., is_percent: false });
    let right = *edges.get(1).unwrap_or(&top);
    let bottom = *edges.get(2).unwrap_or(&top);
    let left = *edges.get(3).unwrap_or(&right);
    Some([top, right, bottom, left])
}
pub(crate) struct IntersectionRecord {
    pub target: NodeId,
    time: f64,
    bounds: Rect,
    root_bounds: Option<Rect>,
    intersection: Option<Rect>,
    ratio: f64,
    visible: bool,
}
#[derive(Clone, Copy, PartialEq)]
struct IntersectionState {
    bucket: usize,
    intersecting: bool,
    visible: bool,
}

pub(crate) struct IntersectionTarget {
    pub node: NodeId,
    previous: Option<IntersectionState>,
    next_update: f64,
    deferred: bool,
    /// Points into the last observed layout only. Its box follows viewport
    /// scrolling without any intervening coordinate maps.
    document_box: Option<usize>,
}

pub(crate) struct IntersectionObserverState {
    obj: ObjId,
    callback: ObjId,
    realm: makepad_js::RealmId,
    pub root: Option<NodeId>,
    root_margin: [MarginEdge; 4],
    root_margin_str: String,
    /// Grows the scrollport of each scroll container between a target and the root.
    scroll_margin: [MarginEdge; 4],
    scroll_margin_str: String,
    thresholds: Vec<f64>,
    delay: i32,
    pub(super) track_visibility: bool,
    pub targets: Vec<IntersectionTarget>,
    pub pending_entries: Vec<IntersectionRecord>,
}
impl IntersectionObserverState {
    pub fn trace(&self, tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        tr.mark_obj(self.callback);
    }
    pub fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.targets.retain(|t| !freed.contains(&t.node));
        self.pending_entries.retain(|r| !freed.contains(&r.target));
        if self.root.is_some_and(|n| freed.contains(&n)) {
            self.root = None;
        }
    }
}
pub(crate) fn new_intersection(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = crate::messaging_js::new_proto(cx, "IntersectionObserver")?;
    let cb = arg(a, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("Expected an intersection callback"));
    }
    let opts = arg(a, 1);
    if !opts.is_nullish() && !opts.is_object() {
        return Err(cx.vm.type_error("Expected an IntersectionObserverInit dictionary"));
    }
    let get = |cx: &mut JsContext, k: &str| if opts.is_nullish() { Ok(JsValue::UNDEFINED) } else { prop(cx, opts, k) };
    let delay = get(cx, "delay")?;
    let delay = cx.to_int32(delay)?;
    let root = get(cx, "root")?;
    cx.root(root);
    let root = with_host(cx, |vm, h| {
        if root.is_nullish() {
            return Ok(None);
        }
        let node = h.node(vm, root, HostClass::Node)?;
        if !h.page.dom.node(node).is_some_and(|n| n.is_document()) && h.page.dom.element_data(node).is_none() {
            return Err(vm.type_error("Expected a Document or Element"));
        }
        Ok(Some(node))
    })?;
    let parse = |cx: &mut JsContext, key: &str| {
        let margin = get(cx, key)?;
        let margin = if margin.is_undefined() { "0px".into() } else { cx.to_string(margin)? };
        let Some(edges) = margins(&margin) else {
            return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", &format!("Invalid {key}"))));
        };
        let text = edges.iter().map(|e| if e.is_percent { format!("{}%", e.value) } else { format!("{}px", e.value.trunc()) })
            .collect::<Vec<_>>().join(" ");
        Ok((edges, text))
    };
    let (root_margin, root_margin_str) = parse(cx, "rootMargin")?;
    let (scroll_margin, scroll_margin_str) = parse(cx, "scrollMargin")?;
    let input = get(cx, "threshold")?;
    let mut thresholds = Vec::new();
    let mut append = |cx: &mut JsContext, v| {
        let n = crate::js_host::idl_num(cx, v, false, "threshold")?;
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
    let track = get(cx, "trackVisibility")?;
    let track_visibility = cx.vm.truthy(track);
    let delay = if track_visibility { delay.max(100) } else { delay };
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let list = vm.new_array(thresholds.iter().map(|&n| JsValue::number(n)).collect());
    vm.freeze_object(list);
    vm.temp_roots.push(JsValue::from_obj(list));
    let value = h.alloc_with_proto(vm, HostClass::IntersectionObserver, proto, id, vec![JsValue::from_obj(list)]);
    vm.temp_roots.pop();
    h.intersection_observers.insert(
        id,
        IntersectionObserverState {
            obj: value.as_obj().unwrap(),
            callback: cb.as_obj().unwrap(),
            realm: vm.current_realm(),
            root,
            root_margin,
            root_margin_str,
            scroll_margin,
            scroll_margin_str,
            thresholds,
            delay,
            track_visibility,
            targets: vec![],
            pending_entries: vec![],
        },
    );
    Ok(value)
}
fn intersection_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::IntersectionObserver)?;
    let o = &h.intersection_observers[&id];
    Ok(match key {
        "root" => o.root.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)),
        "rootMargin" => vm.new_string(&o.root_margin_str),
        "scrollMargin" => vm.new_string(&o.scroll_margin_str),
        "delay" => JsValue::number(o.delay.into()),
        "trackVisibility" => JsValue::from_bool(o.track_visibility),
        _ => internal(vm, t, 0),
    })
}
fn intersection_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::IntersectionObserver)?;
    if op == "takeRecords" {
        return drain_records(cx, id);
    }
    if op == "disconnect" {
        let o = h.intersection_observers.get_mut(&id).unwrap();
        o.targets.clear();
    } else {
        let target = h.node(vm, arg(a, 0), HostClass::Node)?;
        if h.page.dom.element_data(target).is_none() {
            return Err(vm.type_error("Expected an element"));
        }
        let o = h.intersection_observers.get_mut(&id).unwrap();
        if op == "unobserve" {
            o.targets.retain(|t| t.node != target);
        } else if !o.targets.iter().any(|t| t.node == target) {
            o.targets.push(IntersectionTarget { node: target, previous: None, next_update: 0., deferred: false, document_box: None });
            h.intersection_pending = true;
        }
    }
    Ok(JsValue::UNDEFINED)
}
pub(crate) fn new_intersection_entry(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = crate::messaging_js::new_proto(cx, "IntersectionObserverEntry")?;
    let init = arg(a, 0);
    if !init.is_object() {
        return Err(cx.vm.type_error("Expected an IntersectionObserverEntryInit dictionary"));
    }
    let required = |cx: &mut JsContext, key: &str| {
        let value = prop(cx, init, key)?;
        if value.is_undefined() { return Err(cx.vm.type_error(&format!("Missing {key}"))); }
        Ok(cx.root(value))
    };
    let rect = |cx: &mut JsContext, key: &str| -> JsResult<JsValue> {
        let value = required(cx, key)?;
        if value.is_null() && key == "rootBounds" { return Ok(value); }
        let rect = crate::cssom_extra::geometry::call_hook(cx, "readonlyRectFrom", &[value])?;
        Ok(cx.root(rect))
    };
    let bounds = rect(cx, "boundingClientRect")?;
    let ratio = required(cx, "intersectionRatio")?;
    let ratio = crate::js_host::idl_num(cx, ratio, false, "intersectionRatio")?;
    let intersection = rect(cx, "intersectionRect")?;
    let intersects = required(cx, "isIntersecting")?;
    let visible = required(cx, "isVisible")?;
    let root = rect(cx, "rootBounds")?;
    let target = required(cx, "target")?;
    with_host(cx, |vm, h| {
        let n = h.node(vm, target, HostClass::Node)?;
        if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an element")); }
        Ok(())
    })?;
    let time = required(cx, "time")?;
    let time = crate::js_host::idl_num(cx, time, false, "time")?;
    let (vm, h) = host_parts(cx)?;
    let fields = vec![JsValue::number(time), root, bounds, intersection, JsValue::from_bool(vm.truthy(intersects)),
        JsValue::number(ratio), target, JsValue::from_bool(vm.truthy(visible))];
    Ok(h.alloc_with_proto(vm, HostClass::IntersectionObserverEntry, proto, 0, fields))
}

fn drain_records(cx: &mut JsContext, id: u64) -> JsResult<JsValue> {
    let (_, h) = host_parts(cx)?;
    let records = std::mem::take(&mut h.intersection_observers.get_mut(&id).unwrap().pending_entries);
    let mut entries = Vec::with_capacity(records.len());
    for r in records {
        let mut rect = |r| {
            let v = crate::cssom_extra::geometry::readonly_rect(cx, r)?;
            Ok::<_, JsException>(cx.root(v))
        };
        let root_bounds = r.root_bounds.map(&mut rect).transpose()?.unwrap_or(JsValue::NULL);
        let bounds = rect(r.bounds)?;
        let intersection = rect(r.intersection.unwrap_or(Rect::ZERO))?;
        let (vm, h) = host_parts(cx)?;
        let target = h.wrap_node(vm, r.target);
        vm.temp_roots.push(target);
        let entry = h.alloc(vm, HostClass::IntersectionObserverEntry, 0, vec![
            JsValue::number(r.time), root_bounds, bounds, intersection, JsValue::from_bool(r.intersection.is_some()),
            JsValue::number(r.ratio), target, JsValue::from_bool(r.visible),
        ]);
        entries.push(cx.root(entry));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(entries)))
}
/// `rect` grown by a margin whose percentages are of the rect's own axis.
fn grow_by_margin(rect: Rect, margin: [MarginEdge; 4]) -> Rect {
    let [top, right, bottom, left] = std::array::from_fn(|i| {
        let edge = margin[i];
        let axis = if i % 2 == 0 { rect.height } else { rect.width };
        if edge.is_percent { axis * edge.value / 100. } else { edge.value }
    });
    Rect::new(rect.x - left, rect.y - top, rect.width + left + right, rect.height + top + bottom)
}
fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    // Summing a fractional origin and size can round a shared far edge
    // one float above its clip. Keep the unclipped size exact.
    if a.x >= b.x && a.y >= b.y && a.right() <= b.right().next_up() && a.bottom() <= b.bottom().next_up() {
        return Some(a);
    }
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = a.right().min(b.right()) - x;
    let h = a.bottom().min(b.bottom()) - y;
    (w >= 0. && h >= 0.).then(|| Rect::new(x, y, w, h))
}
fn client_padding(tree: &PaintableTree, index: usize) -> Rect {
    mapped_rect(tree, index, tree.nodes[index].padding_box)
}

/// Map a layout fragment into viewport coordinates.
pub(crate) fn mapped_rect(tree: &PaintableTree, index: usize, b: Rect) -> Rect {
    mapped_rect_ex(tree, index, b, None, false)
}

/// Stop at an ancestor for scroll-container coordinates. Scrolling a
/// sticky target into view uses its original position.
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
