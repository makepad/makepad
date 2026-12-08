//! `PerformanceObserver` and the performance timeline (Performance Timeline L2, User Timing,
//! Resource/Navigation/Paint Timing, Long Tasks), plus `performance.getEntries*` over it.
//!
//! Entries are kept as plain records ([`PerfEntryRecord`]) and turned into JS objects only when
//! script asks for them. A cross-origin resource whose response does not pass the
//! `Timing-Allow-Origin` check has its detailed timings and sizes zeroed before it is stored, so
//! no later path can leak them.
//!
//! Cost: queueing an entry is a push plus one check per live observer; observer callbacks run in
//! the lane's turn step, one task per observer with buffered entries, each followed by a
//! microtask checkpoint. Lifecycle entries (navigation, paint) are checked once per turn.
use crate::js_host::{arg, field, method, own, prop, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto, NO_CLASS};
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_net::Url;
use std::collections::BTreeMap;
use std::time::Instant;

pub const MAX_PERF_ENTRIES: usize = 4096;
const SUPPORTED: [&str; 6] = ["longtask", "mark", "measure", "navigation", "paint", "resource"];

#[derive(Clone, Debug)]
pub(crate) enum PerfEntryKind {
    Mark,
    Measure,
    Paint,
    LongTask,
    Resource(ResourceTimingData),
    Navigation(NavigationTimingData),
}

#[derive(Clone, Debug)]
pub(crate) struct ResourceTimingData {
    pub initiator_type: &'static str,
    pub next_hop_protocol: String,
    pub fetch_start: f64,
    pub request_start: f64,
    pub response_start: f64,
    pub response_end: f64,
    pub transfer_size: u64,
    pub encoded_body_size: u64,
    pub decoded_body_size: u64,
    pub response_status: u16,
    pub tao_passed: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct NavigationTimingData {
    pub resource: ResourceTimingData,
    pub dom_interactive: f64,
    pub dom_content_loaded_start: f64,
    pub dom_content_loaded_end: f64,
    pub dom_complete: f64,
    pub load_event_start: f64,
    pub load_event_end: f64,
    pub nav_type: &'static str, // "navigate" | "reload" | "back_forward"
    pub redirect_count: u16,
}

#[derive(Clone, Debug)]
pub(crate) struct PerfEntryRecord {
    pub name: String,
    pub kind: PerfEntryKind,
    pub start_time: f64,
    pub duration: f64,
}

impl PerfEntryRecord {
    fn entry_type(&self) -> &'static str {
        match self.kind {
            PerfEntryKind::Mark => "mark", PerfEntryKind::Measure => "measure", PerfEntryKind::Paint => "paint",
            PerfEntryKind::LongTask => "longtask", PerfEntryKind::Resource(_) => "resource",
            PerfEntryKind::Navigation(_) => "navigation",
        }
    }

    /// A User Timing entry made by `performance.mark` or `performance.measure`.
    pub(crate) fn user_timing(e: &crate::media_youtube_apis::PerfEntry) -> Self {
        let kind = if e.entry_type == "mark" { PerfEntryKind::Mark } else { PerfEntryKind::Measure };
        Self { name: e.name.clone(), kind, start_time: e.start_time, duration: e.duration }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObserveMode { Unset, Single, Multiple }

pub(crate) struct LivePerfObserver {
    obj: ObjId,
    callback: ObjId,
    types: Vec<&'static str>,
    mode: ObserveMode,
    buffer: Vec<PerfEntryRecord>,
    observing: bool,
}

pub(crate) struct PerfObserverState {
    pub entries: Vec<PerfEntryRecord>, // capped at 4096
    pub resource_buffer_size: usize,   // default 250
    pub observers: BTreeMap<u64, LivePerfObserver>,
    pub delivery_queued: bool,
    pub class_observer: HostClassId,
    pub class_entry_list: HostClassId,
    resource_count: usize,
    overflow_logged: bool,
    interactive_at: Option<f64>,
    paint_emitted: bool,
    nav_emitted: bool,
}

impl Default for PerfObserverState {
    fn default() -> Self {
        Self { entries: Vec::new(), resource_buffer_size: 250, observers: BTreeMap::new(), delivery_queued: false,
            class_observer: NO_CLASS, class_entry_list: NO_CLASS, resource_count: 0, overflow_logged: false,
            interactive_at: None, paint_emitted: false, nav_emitted: false }
    }
}

impl PerfObserverState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        class != NO_CLASS && (class == self.class_observer || class == self.class_entry_list)
    }

    /// A registered observer is held by the document's performance object.
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for o in self.observers.values().filter(|o| o.observing || !o.buffer.is_empty()) {
            tr.mark_obj(o.obj);
            tr.mark_obj(o.callback);
        }
    }

    pub(crate) fn trace_object(&self, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(o) = self.observers.get(&id) { tr.mark_obj(o.callback); }
    }

    pub(crate) fn finalize_object(&mut self, id: u64) { self.observers.remove(&id); }
}

/// Adds `rec` to the timeline and to the buffers of the observers watching its type.
pub(crate) fn queue_entry(h: &mut WebHost, rec: PerfEntryRecord) {
    let p = &mut h.sub.wiz.perf;
    let ty = rec.entry_type();
    for o in p.observers.values_mut().filter(|o| o.observing && o.types.contains(&ty)) {
        o.buffer.push(rec.clone());
        p.delivery_queued = true;
    }
    let buffered = ty != "resource" || p.resource_count < p.resource_buffer_size;
    if !buffered { return; }
    if p.entries.len() >= MAX_PERF_ENTRIES {
        if !std::mem::replace(&mut p.overflow_logged, true) {
            h.console(2, format!("Performance timeline is full ({MAX_PERF_ENTRIES} entries); later entries reach observers only"));
        }
        return;
    }
    p.resource_count += usize::from(ty == "resource");
    p.entries.push(rec);
}

/// A subresource response that arrived for the document (Resource Timing §4.5).
pub(crate) fn record_resource(h: &mut WebHost, initiator_type: &'static str, url: &Url, headers: &[(String, String)], status: u16, body_len: usize) {
    let now = h.clock.coarsened_now();
    let doc_origin = h.page.origin.to_string();
    let tao_passed = url.origin() == h.page.origin || headers.iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("timing-allow-origin"))
        .flat_map(|(_, v)| v.split(','))
        .any(|v| v.trim() == "*" || v.trim() == doc_origin);
    let size = body_len as u64;
    let (keep, zero) = (|v: u64| if tao_passed { v } else { 0 }, |v: f64| if tao_passed { v } else { 0. });
    let data = ResourceTimingData {
        initiator_type, next_hop_protocol: if tao_passed { "http/1.1".into() } else { String::new() },
        fetch_start: now, request_start: zero(now), response_start: zero(now), response_end: now,
        transfer_size: keep(size + 300), encoded_body_size: keep(size), decoded_body_size: keep(size),
        response_status: if tao_passed { status } else { 0 }, tao_passed,
    };
    queue_entry(h, PerfEntryRecord { name: url.to_string(), kind: PerfEntryKind::Resource(data), start_time: now, duration: 0. });
}

/// A task the lane ran: a long task entry when it took more than 50 ms.
pub(crate) fn note_task(h: &mut WebHost, started: Instant) {
    let ms = started.elapsed().as_secs_f64() * 1000.;
    if ms <= 50. { return; }
    let now = h.clock.coarsened_now();
    queue_entry(h, PerfEntryRecord { name: "self".into(), kind: PerfEntryKind::LongTask, start_time: (now - ms).max(0.), duration: ms });
}

/// Work for the next turn: callbacks to run, or a lifecycle entry due that an observer waits for.
/// A lifecycle entry nobody observes is made when it is asked for, so it never costs a wakeup.
pub(crate) fn has_pending(h: &WebHost) -> bool {
    let p = &h.sub.wiz.perf;
    let watched = |ty| p.observers.values().any(|o| o.observing && o.types.contains(&ty));
    p.delivery_queued || (!p.paint_emitted && h.has_rendered_once && watched("paint"))
        || (!p.nav_emitted && h.ready_state == ReadyState::Complete && watched("navigation"))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.sub.wiz.perf.class_observer = WebHost::register_dynamic_class(vm, "PerformanceObserver");
    h.sub.wiz.perf.class_entry_list = WebHost::register_dynamic_class(vm, "PerformanceObserverEntryList");
    let obs = define_interface(vm, h, "PerformanceObserver", "", construct);
    method(vm, obs, "observe", 1, observe);
    method(vm, obs, "disconnect", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = observer_id(vm, h, t)?;
        if let Some(o) = h.sub.wiz.perf.observers.get_mut(&id) {
            (o.observing, o.mode) = (false, ObserveMode::Unset);
            o.types.clear();
            o.buffer.clear();
        }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, obs, "takeRecords", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = observer_id(vm, h, t)?;
        let records = h.sub.wiz.perf.observers.get_mut(&id).map(|o| std::mem::take(&mut o.buffer)).unwrap_or_default();
        Ok(entry_array(vm, h, &records))
    }));
    let ctor = own(vm, obs, "constructor").as_obj().unwrap();
    let types = SUPPORTED.iter().map(|t| vm.new_string(t)).collect();
    let types = vm.new_array(types);
    let key = vm.atoms.intern("supportedEntryTypes");
    vm.define_value(ctor, key, JsValue::from_obj(types), PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
    let list = define_interface(vm, h, "PerformanceObserverEntryList", "", illegal);
    method(vm, list, "getEntries", 0, |cx, t, _| list_entries(cx, t, None, None));
    method(vm, list, "getEntriesByType", 1, |cx, t, a| { let ty = cx.to_string(arg(a, 0))?.to_string(); list_entries(cx, t, None, Some(ty)) });
    method(vm, list, "getEntriesByName", 1, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?.to_string();
        let ty = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?.to_string()) };
        list_entries(cx, t, Some(name), ty)
    });
    let entry = define_interface(vm, h, "PerformanceEntry", "", illegal);
    method(vm, entry, "toJSON", 0, to_json);
    for (name, parent) in [("PerformanceMark", "PerformanceEntry"), ("PerformanceMeasure", "PerformanceEntry"),
        ("PerformancePaintTiming", "PerformanceEntry"), ("PerformanceLongTaskTiming", "PerformanceEntry"),
        ("PerformanceResourceTiming", "PerformanceEntry"), ("PerformanceNavigationTiming", "PerformanceResourceTiming")] {
        define_interface(vm, h, name, parent, illegal);
    }
    let perf = h.protos["Performance"];
    method(vm, perf, "getEntries", 0, |cx, _, _| timeline(cx, None, None));
    method(vm, perf, "getEntriesByType", 1, |cx, _, a| { let ty = cx.to_string(arg(a, 0))?.to_string(); timeline(cx, None, Some(ty)) });
    method(vm, perf, "getEntriesByName", 1, |cx, _, a| {
        let name = cx.to_string(arg(a, 0))?.to_string();
        let ty = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?.to_string()) };
        timeline(cx, Some(name), ty)
    });
    method(vm, perf, "clearMarks", 0, |cx, _, a| clear(cx, a, "mark"));
    method(vm, perf, "clearMeasures", 0, |cx, _, a| clear(cx, a, "measure"));
    method(vm, perf, "clearResourceTimings", 0, |cx, _, a| clear(cx, a, "resource"));
    method(vm, perf, "setResourceTimingBufferSize", 1, |cx, _, a| {
        let n = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |_, h| { h.sub.wiz.perf.resource_buffer_size = n; Ok(JsValue::UNDEFINED) })
    });
}

fn observer_id(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    dyn_id(vm, t, h.sub.wiz.perf.class_observer).filter(|id| h.sub.wiz.perf.observers.contains_key(id))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "PerformanceObserver")?;
    let callback = arg(a, 0);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("PerformanceObserver requires a callback")); }
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let class_id = h.sub.wiz.perf.class_observer;
        let obj = vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id: id, internal: vec![] });
        h.sub.wiz.perf.observers.insert(id, LivePerfObserver { obj, callback: callback.as_obj().unwrap(), types: Vec::new(),
            mode: ObserveMode::Unset, buffer: Vec::new(), observing: false });
        Ok(JsValue::from_obj(obj))
    })
}

fn observe(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| observer_id(vm, h, t))?;
    let options = arg(a, 0);
    let (entry_types, ty, buffered) = if options.is_object() {
        let buffered = prop(cx, options, "buffered")?;
        (prop(cx, options, "entryTypes")?, prop(cx, options, "type")?, cx.vm.truthy(buffered))
    } else { (JsValue::UNDEFINED, JsValue::UNDEFINED, false) };
    if entry_types.is_undefined() == ty.is_undefined() {
        return Err(cx.vm.type_error("observe() needs exactly one of entryTypes and type"));
    }
    let multiple = !entry_types.is_undefined();
    let mut names = Vec::new();
    if multiple {
        crate::web_apis::for_each_iterable(cx, entry_types, |cx, v| { names.push(cx.to_string(v)?.to_string()); Ok(()) })?;
    } else {
        names.push(cx.to_string(ty)?.to_string());
    }
    with_host(cx, |vm, h| {
        emit_lifecycle_entries(h);
        let mode = if multiple { ObserveMode::Multiple } else { ObserveMode::Single };
        let current = h.sub.wiz.perf.observers[&id].mode;
        if current != ObserveMode::Unset && current != mode {
            return Err(h.dom_exception(vm, "InvalidModificationError", "Cannot mix entryTypes and type on one observer"));
        }
        let types: Vec<&'static str> = names.iter().filter_map(|n| SUPPORTED.iter().copied().find(|s| *s == n.as_str())).collect();
        if types.is_empty() {
            h.console(2, format!("PerformanceObserver: no supported entry types in {names:?}"));
            return Ok(JsValue::UNDEFINED);
        }
        let p = &mut h.sub.wiz.perf;
        let o = p.observers.get_mut(&id).unwrap();
        (o.mode, o.observing) = (mode, true);
        if multiple {
            o.types = types;
        } else {
            if !o.types.contains(&types[0]) { o.types.push(types[0]); }
            if buffered {
                o.buffer.extend(p.entries.iter().filter(|e| e.entry_type() == types[0]).cloned());
                p.delivery_queued |= !o.buffer.is_empty();
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn num(vm: &mut Vm, o: ObjId, key: &str, v: f64) { field(vm, o, key, JsValue::number(v)); }
fn text(vm: &mut Vm, o: ObjId, key: &str, v: &str) { let s = vm.new_string(v); field(vm, o, key, s); }

fn resource_fields(vm: &mut Vm, o: ObjId, r: &ResourceTimingData) {
    text(vm, o, "initiatorType", r.initiator_type);
    text(vm, o, "nextHopProtocol", &r.next_hop_protocol);
    text(vm, o, "renderBlockingStatus", "non-blocking");
    let tao = |v: f64| if r.tao_passed { v } else { 0. };
    for (key, v) in [("workerStart", 0.), ("redirectStart", 0.), ("redirectEnd", 0.), ("fetchStart", r.fetch_start),
        ("domainLookupStart", tao(r.fetch_start)), ("domainLookupEnd", tao(r.fetch_start)), ("connectStart", tao(r.fetch_start)),
        ("connectEnd", tao(r.fetch_start)), ("secureConnectionStart", 0.), ("requestStart", r.request_start),
        ("responseStart", r.response_start), ("responseEnd", r.response_end), ("transferSize", r.transfer_size as f64),
        ("encodedBodySize", r.encoded_body_size as f64), ("decodedBodySize", r.decoded_body_size as f64),
        ("responseStatus", f64::from(r.response_status))] {
        num(vm, o, key, v);
    }
}

fn entry_object(vm: &mut Vm, h: &WebHost, rec: &PerfEntryRecord) -> JsValue {
    let proto = match rec.kind {
        PerfEntryKind::Mark => "PerformanceMark", PerfEntryKind::Measure => "PerformanceMeasure",
        PerfEntryKind::Paint => "PerformancePaintTiming", PerfEntryKind::LongTask => "PerformanceLongTaskTiming",
        PerfEntryKind::Resource(_) => "PerformanceResourceTiming", PerfEntryKind::Navigation(_) => "PerformanceNavigationTiming",
    };
    let o = vm.alloc_object(Some(h.protos[proto]), ObjectKind::Ordinary);
    vm.temp_roots.push(JsValue::from_obj(o));
    text(vm, o, "name", &rec.name);
    text(vm, o, "entryType", rec.entry_type());
    num(vm, o, "startTime", rec.start_time);
    num(vm, o, "duration", rec.duration);
    match &rec.kind {
        PerfEntryKind::Mark | PerfEntryKind::Measure => field(vm, o, "detail", JsValue::NULL),
        PerfEntryKind::LongTask => { let a = vm.new_array(vec![]); field(vm, o, "attribution", JsValue::from_obj(a)); }
        PerfEntryKind::Paint => {}
        PerfEntryKind::Resource(r) => resource_fields(vm, o, r),
        PerfEntryKind::Navigation(n) => {
            resource_fields(vm, o, &n.resource);
            for (key, v) in [("unloadEventStart", 0.), ("unloadEventEnd", 0.), ("domInteractive", n.dom_interactive),
                ("domContentLoadedEventStart", n.dom_content_loaded_start), ("domContentLoadedEventEnd", n.dom_content_loaded_end),
                ("domComplete", n.dom_complete), ("loadEventStart", n.load_event_start), ("loadEventEnd", n.load_event_end),
                ("redirectCount", f64::from(n.redirect_count))] {
                num(vm, o, key, v);
            }
            text(vm, o, "type", n.nav_type);
        }
    }
    vm.temp_roots.pop();
    JsValue::from_obj(o)
}

fn entry_array(vm: &mut Vm, h: &WebHost, records: &[PerfEntryRecord]) -> JsValue {
    let mark = vm.temp_roots.len();
    let items: Vec<JsValue> = records.iter().map(|r| { let v = entry_object(vm, h, r); vm.temp_roots.push(v); v }).collect();
    let array = vm.new_array(items);
    vm.temp_roots.truncate(mark);
    JsValue::from_obj(array)
}

fn matches(rec: &PerfEntryRecord, name: &Option<String>, ty: &Option<String>) -> bool {
    name.as_ref().is_none_or(|n| *n == rec.name) && ty.as_ref().is_none_or(|t| t == rec.entry_type())
}

fn timeline(cx: &mut JsContext, name: Option<String>, ty: Option<String>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        emit_lifecycle_entries(h);
        let mut records: Vec<PerfEntryRecord> = h.sub.wiz.perf.entries.iter().filter(|r| matches(r, &name, &ty)).cloned().collect();
        records.sort_by(|a, b| a.start_time.total_cmp(&b.start_time));
        Ok(entry_array(vm, h, &records))
    })
}

fn clear(cx: &mut JsContext, a: &[JsValue], kind: &'static str) -> JsResult<JsValue> {
    let name = if arg(a, 0).is_undefined() || kind == "resource" { None } else { Some(cx.to_string(a[0])?.to_string()) };
    with_host(cx, |_, h| {
        let p = &mut h.sub.wiz.perf;
        p.entries.retain(|e| e.entry_type() != kind || name.as_ref().is_some_and(|n| *n != e.name));
        if kind == "resource" { p.resource_count = 0; }
        h.media_playback.yt.perf_entries.retain(|e| e.entry_type != kind || name.as_ref().is_some_and(|n| *n != e.name));
        Ok(JsValue::UNDEFINED)
    })
}

fn list_entries(cx: &mut JsContext, t: JsValue, name: Option<String>, ty: Option<String>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        dyn_id(vm, t, h.sub.wiz.perf.class_entry_list).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let all = crate::js_host::internal(vm, t, 0);
        let len = match all.as_obj().map(|o| &vm.heap.obj(o).kind) { Some(ObjectKind::Array { elements, .. }) => elements.len(), _ => 0 };
        let mut out = Vec::new();
        for i in 0..len {
            let Some(ObjectKind::Array { elements, .. }) = all.as_obj().map(|o| &vm.heap.obj(o).kind) else { break };
            let Some(e) = elements[i].as_obj() else { continue };
            let read = |vm: &mut Vm, key: &str| { let v = own(vm, e, key); v.as_str_id().map(|s| vm.str_of(s).to_string()) };
            let (n, k) = (read(vm, "name").unwrap_or_default(), read(vm, "entryType").unwrap_or_default());
            if name.as_ref().is_none_or(|x| *x == n) && ty.as_ref().is_none_or(|x| *x == k) { out.push(JsValue::from_obj(e)); }
        }
        Ok(JsValue::from_obj(vm.new_array(out)))
    })
}

fn to_json(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let Some(src) = t.as_obj() else { return Err(cx.vm.type_error("Illegal invocation")) };
    let out = cx.vm.new_object();
    for key in cx.vm.own_keys(src) {
        if cx.vm.atoms.is_symbol(key) || !cx.vm.own_flags(src, key).is_some_and(|f| f.enumerable()) { continue; }
        let v = cx.get_v(t, key)?;
        cx.vm.define_value(out, key, v, PropFlags::DEFAULT);
    }
    Ok(JsValue::from_obj(out))
}

impl PageSession {
    /// Navigation and paint entries once the document reaches them, then observer callbacks.
    pub(crate) fn step_perf(&mut self, events: &mut Events) {
        emit_lifecycle_entries(&mut self.host);
        if !std::mem::take(&mut self.host.sub.wiz.perf.delivery_queued) { return; }
        let doc = self.document;
        let ids: Vec<u64> = self.host.sub.wiz.perf.observers.iter().filter(|(_, o)| !o.buffer.is_empty()).map(|(&id, _)| id).collect();
        for id in ids {
            let Some(o) = self.host.sub.wiz.perf.observers.get_mut(&id) else { continue };
            let records = std::mem::take(&mut o.buffer);
            if records.is_empty() { continue; }
            let (obj, callback) = (JsValue::from_obj(o.obj), JsValue::from_obj(o.callback));
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { return };
            let result = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark();
                cx.root(obj);
                cx.root(callback);
                let list = with_host(cx, |vm, h| {
                    let entries = entry_array(vm, h, &records);
                    let class_id = h.sub.wiz.perf.class_entry_list;
                    let proto = h.protos["PerformanceObserverEntryList"];
                    Ok(JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id: 0, internal: vec![entries] })))
                });
                let r = list.and_then(|list| { cx.root(list); cx.call(callback, obj, &[list, obj]) });
                cx.root_reset(mark);
                r
            });
            self.record_ops();
            if let Err(e) = result { self.report_error(e); }
            self.microtasks(events);
            if self.document != doc { return; }
        }
    }
}

/// The navigation entry once the document is complete, and the paint entries once it painted.
fn emit_lifecycle_entries(h: &mut WebHost) {
    let now = h.clock.coarsened_now();
    if h.ready_state != ReadyState::Loading && h.sub.wiz.perf.interactive_at.is_none() { h.sub.wiz.perf.interactive_at = Some(now); }
    if !h.sub.wiz.perf.paint_emitted && h.has_rendered_once {
        h.sub.wiz.perf.paint_emitted = true;
        for name in ["first-paint", "first-contentful-paint"] {
            queue_entry(h, PerfEntryRecord { name: name.into(), kind: PerfEntryKind::Paint, start_time: now, duration: 0. });
        }
    }
    if h.sub.wiz.perf.nav_emitted || h.ready_state != ReadyState::Complete { return; }
    h.sub.wiz.perf.nav_emitted = true;
    let interactive = h.sub.wiz.perf.interactive_at.unwrap_or(now);
    let resource = ResourceTimingData { initiator_type: "navigation", next_hop_protocol: "http/1.1".into(), fetch_start: 0.,
        request_start: 0., response_start: 0., response_end: interactive, transfer_size: 0, encoded_body_size: 0,
        decoded_body_size: 0, response_status: 200, tao_passed: true };
    let nav = NavigationTimingData { resource, dom_interactive: interactive, dom_content_loaded_start: interactive,
        dom_content_loaded_end: interactive, dom_complete: now, load_event_start: now, load_event_end: now,
        nav_type: "navigate", redirect_count: 0 };
    let name = h.page.url.to_string();
    queue_entry(h, PerfEntryRecord { name, kind: PerfEntryKind::Navigation(nav), start_time: 0., duration: now });
}
