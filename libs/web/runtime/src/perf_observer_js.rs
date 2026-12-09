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
#![forbid(unsafe_code)]

use crate::js_host::{accessor, arg, field, method, own, prop, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto, NO_CLASS};
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_net::{HttpProtocol, NetTiming, Url};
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
    pub delivery_type: &'static str,
    pub redirect_start: f64,
    pub redirect_end: f64,
    pub fetch_start: f64,
    pub domain_lookup_start: f64,
    pub domain_lookup_end: f64,
    pub connect_start: f64,
    pub secure_connection_start: f64,
    pub connect_end: f64,
    pub request_start: f64,
    pub response_start: f64,
    pub response_end: f64,
    pub transfer_size: u64,
    pub encoded_body_size: u64,
    pub decoded_body_size: u64,
    pub response_status: u16,
    pub tao_passed: bool,
}

pub(crate) struct ResourceNetSample {
    pub initiator_type: &'static str,
    pub requested_url: Url,
    pub final_url: Url,
    pub same_origin_chain: bool,
    pub headers: Vec<(String, String)>,
    pub status: u16,
    pub timing: NetTiming,
    pub redirect_count: u8,
    pub decoded_bytes: usize,
    pub wall_elapsed_ms: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct NavDocMeta {
    pub initial_url: String,
    pub nav_type: &'static str,
    pub status: u16,
    pub encoded_body_size: u64,
    pub decoded_body_size: u64,
}

impl Default for NavDocMeta {
    fn default() -> Self {
        Self { initial_url: String::new(), nav_type: "navigate", status: 200, encoded_body_size: 0, decoded_body_size: 0 }
    }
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
    pub nav_meta: NavDocMeta,
    pub nav_obj: Option<ObjId>,
    paint_emitted: bool,
    nav_emitted: bool,
}

impl Default for PerfObserverState {
    fn default() -> Self {
        Self { entries: Vec::new(), resource_buffer_size: 250, observers: BTreeMap::new(), delivery_queued: false,
            class_observer: NO_CLASS, class_entry_list: NO_CLASS, resource_count: 0, overflow_logged: false,
            nav_meta: NavDocMeta::default(), nav_obj: None, paint_emitted: false, nav_emitted: false }
    }
}

impl PerfObserverState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        class != NO_CLASS && (class == self.class_observer || class == self.class_entry_list)
    }

    /// A registered observer is held by the document's performance object.
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        if let Some(obj) = self.nav_obj { tr.mark_obj(obj); }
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

fn ms(us: u32) -> f64 { f64::from(us) / 1000.0 }
fn coarsen(value: f64) -> f64 { (value * 200.0).floor() / 200.0 }
fn phase_sum(nt: &NetTiming) -> f64 {
    ms(nt.dns_us) + ms(nt.tcp_us) + ms(nt.tls_us) + ms(nt.ttfb_us) + ms(nt.download_us)
}
pub(crate) fn net_lead_ms(nt: &NetTiming) -> f64 { ms(nt.total_us).max(phase_sum(nt)) }
fn alpn_protocol_str(proto: HttpProtocol) -> String {
    match proto {
        HttpProtocol::Local | HttpProtocol::Unknown => String::new(),
        other => other.as_str().into(),
    }
}

pub(crate) fn encoded_body_size(headers: &[(String, String)], transfer: usize, decoded: usize) -> u64 {
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-encoding") && !v.trim().eq_ignore_ascii_case("identity")) {
        let header_len = headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum();
        transfer.saturating_sub(header_len).max(1).min(transfer) as u64
    } else {
        decoded as u64
    }
}

pub(crate) fn init_navigation(h: &mut WebHost, meta: NavDocMeta) { h.sub.wiz.perf.nav_meta = meta; }

/// Timing of a completed subresource, anchored at the page clock's response end.
pub(crate) fn record_resource_from_net(h: &mut WebHost, sample: ResourceNetSample) {
    let nt = &sample.timing;
    let now = h.clock.coarsened_now();
    let sum = phase_sum(nt);
    let span = net_lead_ms(nt).max(sample.wall_elapsed_ms).min(now);
    let scale = if sum > span && sum > 0.0 { span / sum } else { 1.0 };
    let start = coarsen((now - span).max(0.0));
    let doc_origin = h.page.origin.to_string();
    let tao_passed = (sample.same_origin_chain && sample.final_url.origin() == h.page.origin) || sample.headers.iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("timing-allow-origin"))
        .flat_map(|(_, v)| v.split(','))
        .any(|v| v.trim() == "*" || v.trim() == doc_origin);
    let phase = |offset| if tao_passed { coarsen(start + offset * scale).min(now) } else { 0.0 };
    let dns = ms(nt.dns_us);
    let tcp = dns + ms(nt.tcp_us);
    let connect = tcp + ms(nt.tls_us);
    let redirect = if sample.redirect_count > 0 { phase(0.0) } else { 0.0 };
    let encoded = if tao_passed { encoded_body_size(&sample.headers, nt.transfer_bytes, sample.decoded_bytes) } else { 0 };
    let data = ResourceTimingData {
        initiator_type: sample.initiator_type, delivery_type: "",
        next_hop_protocol: if tao_passed { alpn_protocol_str(nt.protocol) } else { String::new() },
        redirect_start: redirect, redirect_end: redirect, fetch_start: start, domain_lookup_start: phase(0.0),
        domain_lookup_end: phase(dns), connect_start: phase(dns), connect_end: phase(connect),
        secure_connection_start: if nt.connection_reused || nt.tls_us == 0 { 0.0 } else { phase(tcp) },
        request_start: phase(connect), response_start: phase(connect + ms(nt.ttfb_us)), response_end: now,
        transfer_size: if tao_passed { (nt.transfer_bytes as u64).max(encoded) } else { 0 },
        encoded_body_size: encoded, decoded_body_size: if tao_passed { sample.decoded_bytes as u64 } else { 0 },
        response_status: if tao_passed { sample.status } else { 0 }, tao_passed,
    };
    queue_entry(h, PerfEntryRecord { name: sample.requested_url.to_string(), kind: PerfEntryKind::Resource(data),
        start_time: start, duration: (now - start).max(0.0) });
}

fn build_navigation_entry(h: &WebHost) -> PerfEntryRecord {
    let marks = &h.page.timing;
    let meta = &h.sub.wiz.perf.nav_meta;
    let nt = marks.net_timing.unwrap_or_default();
    let dns = ms(nt.dns_us);
    let tcp = dns + ms(nt.tcp_us);
    let connect = coarsen(tcp + ms(nt.tls_us));
    let response_start = coarsen(connect + ms(nt.ttfb_us));
    let response_end = coarsen(response_start + ms(nt.download_us)).max(coarsen(net_lead_ms(&nt)));
    let resource = ResourceTimingData {
        initiator_type: "navigation", next_hop_protocol: alpn_protocol_str(nt.protocol), delivery_type: "",
        redirect_start: 0.0, redirect_end: 0.0, fetch_start: 0.0, domain_lookup_start: 0.0,
        domain_lookup_end: coarsen(dns), connect_start: coarsen(dns),
        secure_connection_start: if nt.connection_reused || nt.tls_us == 0 { 0.0 } else { coarsen(tcp) },
        connect_end: connect, request_start: connect, response_start, response_end, transfer_size: nt.transfer_bytes as u64,
        encoded_body_size: meta.encoded_body_size, decoded_body_size: meta.decoded_body_size, response_status: meta.status, tao_passed: true,
    };
    let mut previous = response_end;
    let mut milestone = |offset: Option<f64>| offset.map_or(0.0, |v| { previous = coarsen(v).max(previous); previous });
    let nav = NavigationTimingData {
        resource, dom_interactive: milestone(marks.dom_interactive_ms), dom_content_loaded_start: milestone(marks.dcl_start_ms),
        dom_content_loaded_end: milestone(marks.dcl_end_ms), dom_complete: milestone(marks.dom_complete_ms),
        load_event_start: milestone(marks.load_start_ms), load_event_end: milestone(marks.load_end_ms),
        nav_type: meta.nav_type, redirect_count: u16::from(marks.redirect_count),
    };
    PerfEntryRecord { name: meta.initial_url.clone(), start_time: 0.0, duration: nav.load_event_end, kind: PerfEntryKind::Navigation(nav) }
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
        || (!p.nav_emitted && h.ready_state == ReadyState::Complete && h.page.timing.load_end_ms.is_some() && watched("navigation"))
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
    install_legacy_navigation(vm, h);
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

fn legacy_navigation_type(h: &WebHost) -> f64 {
    match h.sub.wiz.perf.nav_meta.nav_type { "reload" => 1.0, "back_forward" => 2.0, _ => 0.0 }
}

fn install_legacy_navigation(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "PerformanceNavigation", "", illegal);
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    for (name, value) in [("TYPE_NAVIGATE", 0.), ("TYPE_RELOAD", 1.), ("TYPE_BACK_FORWARD", 2.), ("TYPE_RESERVED", 255.)] {
        let key = vm.atoms.intern(name);
        for obj in [proto, ctor] { vm.define_value(obj, key, JsValue::number(value), PropFlags(PropFlags::ENUMERABLE)); }
    }
    accessor(vm, proto, "type", Some(|cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(legacy_navigation_type(h))))), None);
    accessor(vm, proto, "redirectCount", Some(|cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.page.timing.redirect_count))))), None);
    method(vm, proto, "toJSON", 0, |cx, _, _| with_host(cx, |vm, h| {
        let out = vm.new_object();
        num(vm, out, "type", legacy_navigation_type(h));
        num(vm, out, "redirectCount", f64::from(h.page.timing.redirect_count));
        Ok(JsValue::from_obj(out))
    }));
    accessor(vm, h.protos["Performance"], "navigation", Some(|cx, _, _| with_host(cx, |vm, h| {
        let obj = h.sub.wiz.perf.nav_obj.get_or_insert_with(|| vm.alloc_ordinary(Some(h.protos["PerformanceNavigation"])));
        Ok(JsValue::from_obj(*obj))
    })), None);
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
        let obj = vm.alloc_host_object(Some(proto), class_id, id, vec![]);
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
    text(vm, o, "deliveryType", r.delivery_type);
    text(vm, o, "renderBlockingStatus", "non-blocking");
    debug_assert!(r.tao_passed || (r.response_status == 0 && r.next_hop_protocol.is_empty()));
    for (key, v) in [("workerStart", 0.), ("redirectStart", r.redirect_start), ("redirectEnd", r.redirect_end), ("fetchStart", r.fetch_start),
        ("domainLookupStart", r.domain_lookup_start), ("domainLookupEnd", r.domain_lookup_end), ("connectStart", r.connect_start),
        ("connectEnd", r.connect_end), ("secureConnectionStart", r.secure_connection_start), ("requestStart", r.request_start),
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
    let o = vm.alloc_ordinary(Some(h.protos[proto]));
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
        if !h.sub.wiz.perf.nav_emitted && ty.as_deref().is_none_or(|t| t == "navigation") {
            let nav = build_navigation_entry(h);
            if matches(&nav, &name, &ty) { records.push(nav); }
        }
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
        let len = all.as_obj().and_then(|o| vm.array_elements(o)).map_or(0, <[JsValue]>::len);
        let mut out = Vec::new();
        for i in 0..len {
            let Some(elements) = all.as_obj().and_then(|o| vm.array_elements(o)) else { break };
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
                    Ok(JsValue::from_obj(vm.alloc_host_object(Some(proto), class_id, 0, vec![entries])))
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
    if !h.sub.wiz.perf.paint_emitted && h.has_rendered_once {
        h.sub.wiz.perf.paint_emitted = true;
        for name in ["first-paint", "first-contentful-paint"] {
            queue_entry(h, PerfEntryRecord { name: name.into(), kind: PerfEntryKind::Paint, start_time: now, duration: 0. });
        }
    }
    if !h.sub.wiz.perf.nav_emitted && h.ready_state == ReadyState::Complete && h.page.timing.load_end_ms.is_some() {
        h.sub.wiz.perf.nav_emitted = true;
        queue_entry(h, build_navigation_entry(h));
    }
}
