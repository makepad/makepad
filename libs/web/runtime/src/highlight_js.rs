#![forbid(unsafe_code)]
//! The CSS Custom Highlight API: `Highlight`, `HighlightRegistry` and `CSS.highlights`.
//!
//! A `Highlight` is a host object over a real `Set` of ranges and a `HighlightRegistry` one over
//! a real `Map` of highlights, so iteration is live and ordered as the setlike and maplike
//! rules ask. The collection operations are the realm's own, captured on the prototypes when
//! they are installed, so a page that replaces `Set.prototype` or `Map.prototype` methods
//! changes nothing here.
//!
//! What is painted is read from them once a turn, when script changed one ([`PageSession::follow_highlights`]).
use crate::highlight_css::Kind;
use crate::highlight_paint::Source;
use crate::js_host::idl_num;
use crate::js_host::{accessor, arg, field, method, own, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto};
use crate::ranges::{compare, validate, LiveRange, Point};
use crate::session::PageSession;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, PropFlags};

const HIGHLIGHT: &str = "Highlight";
const REGISTRY: &str = "HighlightRegistry";
/// The realm's registry, remembered per document.
const REGISTRY_OBJECT: &str = "HighlightRegistryObject";
/// `HighlightType`, by the index a highlight stores.
const TYPES: [&str; 3] = ["highlight", "spelling-error", "grammar-error"];
/// The slots of a highlight after its set.
const PRIORITY: usize = 1;
const TYPE: usize = 2;

/// Hides the realm's own `names` of `from` on `proto`, where the interface's operations find them.
fn capture(vm: &mut Vm, proto: makepad_js::ObjId, from: makepad_js::ObjId, names: &[&str]) {
    for name in names {
        let function = own(vm, from, name);
        let key = vm.atoms.intern(&format!("\0{name}"));
        vm.define_value(proto, key, function, PropFlags::HIDDEN);
    }
    let size = vm.atoms.intern("size");
    if let Some((SlotValue::Accessor { get: Some(get), .. }, _)) = vm.get_own(from, size) {
        let key = vm.atoms.intern("\0size");
        vm.define_value(proto, key, JsValue::from_obj(get), PropFlags::HIDDEN);
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() { return; }
    let global = vm.global;
    let Some(css) = own(vm, global, "CSS").as_obj() else { return };
    for name in [HIGHLIGHT, REGISTRY] { vm.register_host_class(name); }
    let highlight = define_interface(vm, h, HIGHLIGHT, "", construct);
    let registry = define_interface(vm, h, REGISTRY, "", illegal);
    let (map, set) = (vm.realm.collection_protos[0], vm.realm.collection_protos[1]);
    capture(vm, highlight, set, &["has", "delete", "clear", "keys", "values", "entries", "add"]);
    capture(vm, registry, map, &["get", "has", "delete", "clear", "keys", "values", "entries", "set"]);
    let (map_iterator, set_iterator) = (vm.realm.collection_iter_protos[0], vm.realm.collection_iter_protos[1]);
    capture(vm, highlight, set_iterator, &["next"]);
    capture(vm, registry, map_iterator, &["next"]);

    macro_rules! operations {
        ($proto:expr, $class:expr, $(($name:literal, $length:expr)),*) => {
            $( method(vm, $proto, $name, $length, |cx, t, a| delegate(cx, t, a, $class, $name)); )*
            method(vm, $proto, "forEach", 1, |cx, t, a| for_each(cx, t, a, $class));
            accessor(vm, $proto, "size", Some(|cx, t, _| delegate(cx, t, &[], $class, "size")), None);
        };
    }
    operations!(highlight, HIGHLIGHT, ("has", 1), ("delete", 1), ("clear", 0), ("keys", 0), ("values", 0), ("entries", 0));
    operations!(registry, REGISTRY, ("get", 1), ("has", 1), ("delete", 1), ("clear", 0), ("keys", 0), ("values", 0), ("entries", 0));
    method(vm, highlight, "add", 1, |cx, t, a| {
        let set = collection(cx, t, HIGHLIGHT)?;
        let range = arg(a, 0);
        if !is_abstract_range(cx, range)? { return Err(cx.vm.type_error("Highlight.add requires an AbstractRange")); }
        let add = captured(cx, HIGHLIGHT, "add")?;
        cx.call(add, set, &[range])?;
        changed(cx, t)
    });
    method(vm, registry, "set", 2, |cx, t, a| {
        let map = collection(cx, t, REGISTRY)?;
        crate::dom_bindings::require_args(cx, a, 2)?;
        let name = cx.to_string_value(a[0])?;
        if !is_highlight(cx, a[1]) { return Err(cx.vm.type_error("HighlightRegistry.set requires a Highlight")); }
        let set = captured(cx, REGISTRY, "set")?;
        cx.call(set, map, &[name, a[1]])?;
        changed(cx, t)
    });
    method(vm, registry, "highlightsFromPoint", 2, highlights_from_point);
    let (values, entries) = (own(vm, highlight, "values"), own(vm, registry, "entries"));
    vm.define_value(highlight, Atom::SYM_ITERATOR, values, PropFlags::HIDDEN);
    vm.define_value(registry, Atom::SYM_ITERATOR, entries, PropFlags::HIDDEN);

    accessor(vm, highlight, "priority", Some(|cx, t, _| slot(cx, t, PRIORITY)),
        Some(|cx, t, a| { let n = cx.to_int32(arg(a, 0))?; set_slot(cx, t, PRIORITY, JsValue::number(f64::from(n))) }));
    accessor(vm, highlight, "type", Some(|cx, t, _| {
        let index = slot(cx, t, TYPE)?.as_number().unwrap_or(0.0) as usize;
        Ok(cx.vm.new_string(TYPES[index]))
    }), Some(|cx, t, a| {
        // An enumeration assignment of an unknown keyword changes nothing.
        slot(cx, t, TYPE)?;
        let keyword = cx.to_string(arg(a, 0))?;
        let Some(index) = TYPES.iter().position(|&k| k == &*keyword) else { return Ok(JsValue::UNDEFINED) };
        set_slot(cx, t, TYPE, JsValue::number(index as f64))
    }));
    accessor(vm, css, "highlights", Some(registry_object), None);
}

/// The collection and slots of `t`, a host object of `class`.
fn this_slots(cx: &mut JsContext, t: JsValue, class: &str) -> JsResult<Vec<JsValue>> {
    let slots = t.as_obj()
        .filter(|&o| cx.vm.host_data(o).is_some_and(|(c, _)| cx.vm.host_classes[c.0 as usize].name == class))
        .and_then(|o| cx.vm.host_internal(o).map(<[JsValue]>::to_vec));
    slots.ok_or_else(|| cx.vm.type_error(&format!("Illegal invocation: expected {class}")))
}

fn collection(cx: &mut JsContext, t: JsValue, class: &str) -> JsResult<JsValue> {
    Ok(this_slots(cx, t, class)?[0])
}

fn slot(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    Ok(this_slots(cx, t, HIGHLIGHT)?[index])
}

fn set_slot(cx: &mut JsContext, t: JsValue, index: usize, value: JsValue) -> JsResult<JsValue> {
    this_slots(cx, t, HIGHLIGHT)?;
    if let Some(slots) = t.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) { slots[index] = value; }
    changed(cx, JsValue::UNDEFINED)
}

/// Answers `result` after a change of a registry or a highlight, which the next frame shows.
fn changed(cx: &mut JsContext, result: JsValue) -> JsResult<JsValue> {
    with_host(cx, |_, h| { h.sub.highlights.stale = true; Ok(result) })
}

/// The realm's own `name` operation of `class`'s collection.
fn captured(cx: &mut JsContext, class: &str, name: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let proto = h.proto(vm, class);
    Ok(own(vm, proto, &format!("\0{name}")))
}

fn delegate(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: &str, name: &str) -> JsResult<JsValue> {
    let collection = collection(cx, t, class)?;
    let operation = captured(cx, class, name)?;
    let result = cx.call(operation, collection, a)?;
    if matches!(name, "delete" | "clear") { changed(cx, result) } else { Ok(result) }
}

/// `forEach`, over the collection's own iterator so that entries added meanwhile are visited.
fn for_each(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: &str) -> JsResult<JsValue> {
    let collection = collection(cx, t, class)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let callback = a[0];
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("forEach requires a callback function")); }
    let (entries, next) = (captured(cx, class, "entries")?, captured(cx, class, "next")?);
    let iterator = cx.call(entries, collection, &[])?;
    cx.with_temp_roots(|cx| {
        cx.root(iterator);
        loop {
            let step = cx.call(next, iterator, &[])?;
            let done = cx.get_named(step, "done")?;
            if cx.vm.truthy(done) { return Ok(JsValue::UNDEFINED); }
            let pair = cx.get_named(step, "value")?;
            let (key, value) = (cx.get_named(pair, "0")?, cx.get_named(pair, "1")?);
            // A highlight's entries repeat the range; a registry's are name and highlight.
            let args = if class == HIGHLIGHT { [key, key, t] } else { [value, key, t] };
            cx.call(callback, arg(a, 1), &args)?;
        }
    })
}

fn is_highlight(cx: &mut JsContext, v: JsValue) -> bool {
    v.as_obj().is_some_and(|o| cx.vm.host_data(o).is_some_and(|(c, _)| cx.vm.host_classes[c.0 as usize].name == HIGHLIGHT))
}

fn is_abstract_range(cx: &mut JsContext, v: JsValue) -> JsResult<bool> {
    let (vm, h) = host_parts(cx)?;
    Ok([HostClass::Range, HostClass::StaticRange, HostClass::OpaqueRange].into_iter().any(|c| h.try_id(vm, v, c).is_some()))
}

/// `new Highlight(...initialRanges)`.
fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, HIGHLIGHT)?;
    for &range in a {
        if !is_abstract_range(cx, range)? { return Err(cx.vm.type_error("Highlight requires AbstractRange arguments")); }
    }
    let set = JsValue::from_obj(cx.vm.alloc_set(Some(cx.vm.realm.collection_protos[1])));
    let mark = cx.root_mark();
    cx.root(set);
    let add = captured(cx, HIGHLIGHT, "add");
    let result = add.and_then(|add| {
        for &range in a { cx.call(add, set, &[range])?; }
        let (vm, _) = host_parts(cx)?;
        let class = vm.find_host_class(HIGHLIGHT).expect("registered Highlight class");
        let slots = vec![set, JsValue::number(0.0), JsValue::number(0.0)];
        Ok(JsValue::from_obj(vm.alloc_host_object(Some(proto), class, 0, slots)))
    });
    cx.root_reset(mark);
    result
}

/// `CSS.highlights`: one registry per document.
fn registry_object(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    if let Some(&cached) = h.frames.frame_protos.get(&(doc, REGISTRY_OBJECT)) { return Ok(JsValue::from_obj(cached)); }
    let map = JsValue::from_obj(vm.alloc_map(Some(vm.realm.collection_protos[0])));
    vm.temp_roots.push(map);
    let class = vm.find_host_class(REGISTRY).expect("registered HighlightRegistry class");
    let proto = h.proto(vm, REGISTRY);
    let registry = vm.alloc_host_object(Some(proto), class, 0, vec![map]);
    vm.temp_roots.pop();
    h.frames.frame_protos.insert((doc, REGISTRY_OBJECT), registry);
    Ok(JsValue::from_obj(registry))
}

/// A highlight's priority and ranges, in the order it holds them.
fn highlight_parts(cx: &mut JsContext, highlight: JsValue) -> Option<(i32, Vec<JsValue>)> {
    let slots = this_slots(cx, highlight, HIGHLIGHT).ok()?;
    let ranges = cx.vm.collection_entries(slots[0].as_obj()?)?.iter().flatten().map(|&(k, _)| k).collect();
    Some((slots[PRIORITY].as_number().unwrap_or(0.0) as i32, ranges))
}

/// Where the boundaries of `range` are read from; `None` for a range of a control's value.
fn source(cx: &mut JsContext, range: JsValue) -> Option<Source> {
    let slots = range.as_obj().and_then(|o| cx.vm.host_internal(o)).map(<[JsValue]>::to_vec);
    with_host(cx, |vm, h| {
        if let Some(id) = h.try_id(vm, range, HostClass::Range) { return Ok(Some(Source::Live(id))); }
        let (true, Some(slots)) = (h.try_id(vm, range, HostClass::StaticRange).is_some(), slots) else { return Ok(None) };
        let mut point = |node: JsValue, offset: JsValue| Some(Point::new(h.node(vm, node, HostClass::Node).ok()?, offset.as_number()? as usize));
        let (Some(end), Some(start)) = (point(slots[0], slots[1]), point(slots[2], slots[3])) else { return Ok(None) };
        Ok(Some(Source::Static(LiveRange { start, end })))
    }).ok().flatten()
}

/// The live `Range` whose boxes show where `range` is: itself, or a `StaticRange`'s valid boundaries.
/// A collapsed or invalid range has none.
fn live_range(cx: &mut JsContext, range: JsValue) -> Option<JsValue> {
    let source = source(cx, range)?;
    with_host(cx, |vm, h| {
        let LiveRange { start, end } = match source {
            Source::Live(id) => return Ok(h.ranges.get(&id).filter(|r| r.start != r.end).map(|_| range)),
            Source::Static(range) => range,
        };
        if validate(vm, h, start).is_err() || validate(vm, h, end).is_err() || !compare(&h.page.dom, start, end).is_lt() { return Ok(None); }
        let id = h.fresh_id();
        h.ranges.insert(id, LiveRange { start, end });
        Ok(Some(h.alloc(vm, HostClass::Range, id, vec![])))
    }).ok().flatten()
}

/// Reads what every registry holds, in the order it is painted: by priority, then by when it was
/// registered.
fn read_registries(cx: &mut JsContext) -> JsResult<()> {
    let registries: Vec<_> = with_host(cx, |_, h| Ok(h.frames.frame_protos.iter()
        .filter(|((_, name), _)| *name == REGISTRY_OBJECT).map(|(&(doc, _), &registry)| (doc, registry)).collect()))?;
    let mut read = Vec::with_capacity(registries.len());
    for (doc, registry) in registries {
        let map = cx.vm.host_internal(registry).and_then(|slots| slots[0].as_obj());
        let entries: Vec<_> = map.and_then(|map| cx.vm.collection_entries(map)).map(|e| e.iter().flatten().copied().collect()).unwrap_or_default();
        let mut highlights = Vec::with_capacity(entries.len());
        for (name, highlight) in entries {
            let Some((priority, ranges)) = highlight_parts(cx, highlight) else { continue };
            let kind = Kind::Named((&*cx.to_string(name)?).into());
            highlights.push((priority, kind, ranges.into_iter().filter_map(|range| source(cx, range)).collect()));
        }
        highlights.sort_by_key(|h| h.0);
        read.push((doc, highlights.into_iter().map(|(_, kind, sources)| (kind, sources)).collect()));
    }
    with_host(cx, |_, h| { h.sub.highlights.registered = read; Ok(()) })
}

impl PageSession {
    /// Has the frame that follows a turn show the highlights as they are after it.
    pub(crate) fn follow_highlights(&mut self) {
        if std::mem::take(&mut self.host.sub.highlights.stale) {
            if let Some(js) = &mut self.js {
                // Nothing here runs script, and a name is a string already.
                let _ = js.with_context(Some(&mut self.host), |cx| Ok(read_registries(cx).is_ok()));
            }
        }
        self.host.follow_highlights();
    }
}

/// Whether one of the boxes of `range` contains the point.
fn range_hit(cx: &mut JsContext, range: JsValue, x: f64, y: f64) -> JsResult<bool> {
    let Some(live) = live_range(cx, range) else { return Ok(false) };
    let rects = with_host(cx, |vm, h| { let proto = h.proto(vm, "Range"); Ok(own(vm, proto, "getClientRects")) })?;
    let list = cx.call(rects, live, &[])?;
    let count = cx.get_named(list, "length")?.as_number().unwrap_or(0.0) as usize;
    for i in 0..count {
        let rect = cx.get_named(list, &i.to_string())?;
        let mut edge = |name: &str| -> JsResult<f64> { Ok(cx.get_named(rect, name)?.as_number().unwrap_or(f64::NAN)) };
        let (left, top, right, bottom) = (edge("left")?, edge("top")?, edge("right")?, edge("bottom")?);
        if left <= x && x < right && top <= y && y < bottom { return Ok(true); }
    }
    Ok(false)
}

/// `highlightsFromPoint(x, y)`: the highlights with a range under the point, painted-last first.
fn highlights_from_point(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let map = collection(cx, t, REGISTRY)?;
    crate::dom_bindings::require_args(cx, a, 2)?;
    let (x, y) = (idl_num(cx, a[0], true, "x")?, idl_num(cx, a[1], true, "y")?);
    let options = arg(a, 2);
    if !options.is_nullish() && !options.is_object() { return Err(cx.vm.type_error("The options are not a dictionary")); }
    let (in_viewport, own_document) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        let (w, hh) = (f64::from(h.viewport.width), f64::from(h.viewport.height));
        Ok((x >= 0.0 && y >= 0.0 && x < w && y < hh, doc == h.page.doc))
    })?;
    let mut hits: Vec<(i32, usize, JsValue, Vec<JsValue>)> = Vec::new();
    if in_viewport && own_document {
        let registered: Vec<JsValue> = map.as_obj().and_then(|o| cx.vm.collection_entries(o))
            .map(|e| e.iter().flatten().map(|&(_, v)| v).collect()).unwrap_or_default();
        for (order, highlight) in registered.into_iter().enumerate() {
            let Some((priority, ranges)) = highlight_parts(cx, highlight) else { continue };
            let mut under = Vec::new();
            for range in ranges {
                if range_hit(cx, range, x, y)? { under.push(range); }
            }
            if !under.is_empty() { hits.push((priority, order, highlight, under)); }
        }
    }
    hits.sort_by(|l, r| (r.0, r.1).cmp(&(l.0, l.1)));
    let mark = cx.vm.temp_roots.len();
    let mut results = Vec::with_capacity(hits.len());
    for (_, _, highlight, ranges) in hits {
        let ranges = JsValue::from_obj(cx.vm.new_array(ranges));
        cx.vm.temp_roots.push(ranges);
        let result = cx.vm.alloc_ordinary(Some(cx.vm.realm.object_proto));
        field(cx.vm, result, "highlight", highlight);
        field(cx.vm, result, "ranges", ranges);
        let result = JsValue::from_obj(result);
        cx.vm.temp_roots.push(result);
        results.push(result);
    }
    let list = JsValue::from_obj(cx.vm.new_array(results));
    cx.vm.temp_roots.truncate(mark);
    Ok(list)
}
