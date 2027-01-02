//! `PerformanceObserver` and the performance timeline (Performance Timeline L2, User Timing L3,
//! Resource/Navigation/Paint Timing, Long Tasks), plus `performance.getEntries*` over it.
//! Each window has its own timeline, time origin and observers; resource, navigation, paint
//! and long task entries belong to the top-level one.
//!
//! Records keep the original mark or measure returned to script. Other entries are turned
//! into JS objects on demand. A cross-origin resource whose response does not pass the
//! `Timing-Allow-Origin` check has its detailed timings and sizes zeroed before it is stored, so
//! no later path can leak them.
//!
//! Cost: queueing an entry is a push plus one check per live observer; observer callbacks run in
//! the lane's turn step, one task per observer with buffered entries, each followed by a
//! microtask checkpoint. Lifecycle entries (navigation, paint) are checked once per turn.
#![forbid(unsafe_code)]

use crate::devtools_net::FetchTelemetry;
use crate::js_host::{accessor, arg, field, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto};
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, ObjId, PropFlags, RealmId};
use makepad_web_net::{HttpProtocol, NetTiming, Url};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::rc::Rc;
use std::time::Instant;

const LCP: &str = "largest-contentful-paint";
const SUPPORTED: [&str; 7] = [LCP, "longtask", "mark", "measure", "navigation", "paint", "resource"];
const TOP: RealmId = RealmId(0);
/// The read-only attributes of `PerformanceTiming`, which a window's mark names may not take.
const TIMING_ATTRIBUTES: [(&str, makepad_js::NativeCallback); 21] = [
    ("navigationStart", timing_attribute::<0>), ("unloadEventStart", timing_attribute::<1>),
    ("unloadEventEnd", timing_attribute::<2>), ("redirectStart", timing_attribute::<3>),
    ("redirectEnd", timing_attribute::<4>), ("fetchStart", timing_attribute::<5>),
    ("domainLookupStart", timing_attribute::<6>), ("domainLookupEnd", timing_attribute::<7>),
    ("connectStart", timing_attribute::<8>), ("connectEnd", timing_attribute::<9>),
    ("secureConnectionStart", timing_attribute::<10>), ("requestStart", timing_attribute::<11>),
    ("responseStart", timing_attribute::<12>), ("responseEnd", timing_attribute::<13>),
    ("domLoading", timing_attribute::<14>), ("domInteractive", timing_attribute::<15>),
    ("domContentLoadedEventStart", timing_attribute::<16>), ("domContentLoadedEventEnd", timing_attribute::<17>),
    ("domComplete", timing_attribute::<18>), ("loadEventStart", timing_attribute::<19>),
    ("loadEventEnd", timing_attribute::<20>),
];

#[derive(Clone, Debug)]
pub(crate) enum PerfEntryKind {
    Mark,
    Measure,
    Paint,
    LargestText { element: makepad_web_dom::NodeHandle, id: String, size: u64 },
    LongTask,
    Resource(ResourceTimingData),
    Navigation(NavigationTimingData),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceTimingData {
    initiator_type: &'static str,
    next_hop_protocol: &'static str,
    redirect: f64,
    fetch_start: f64,
    domain_lookup_start: f64,
    domain_lookup_end: f64,
    secure_connection_start: f64,
    connect_end: f64,
    response_start: f64,
    response_end: f64,
    transfer_size: u64,
    encoded_body_size: u64,
    decoded_body_size: u64,
    response_status: u16,
    tao_passed: bool,
}

/// A view of the response while its headers still belong to the fetch.
pub(crate) struct ResourceNetSample<'a> {
    pub initiator_type: &'static str,
    pub requested_url: &'a Url,
    pub final_url: &'a Url,
    pub same_origin_chain: bool,
    pub telemetry: &'a FetchTelemetry,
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

#[derive(Clone, Debug, Default)]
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
    navigation_id: u64,
    // Observers and the timeline share the same wrapper, even after clear*().
    object: Cell<Option<ObjId>>,
    pub start_time: f64,
    pub duration: f64,
}

impl PerfEntryRecord {
    fn entry_type(&self) -> &'static str {
        match self.kind {
            PerfEntryKind::Mark => "mark", PerfEntryKind::Measure => "measure", PerfEntryKind::Paint => "paint",
            PerfEntryKind::LargestText { .. } => LCP,
            PerfEntryKind::LongTask => "longtask", PerfEntryKind::Resource(_) => "resource",
            PerfEntryKind::Navigation(_) => "navigation",
        }
    }

    fn wrapper(&self) -> Option<JsValue> {
        self.object.get().map(JsValue::from_obj)
    }

    /// What it takes in a timeline; the `detail` is the JS heap's.
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.name.len() + match &self.kind {
            PerfEntryKind::LargestText { id, .. } => id.len(),
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObserveMode { Unset, Single, Multiple }

pub(crate) struct LivePerfObserver {
    /// The window whose timeline it watches.
    realm: RealmId,
    obj: ObjId,
    callback: ObjId,
    types: Vec<&'static str>,
    mode: ObserveMode,
    buffer: Vec<Rc<PerfEntryRecord>>,
    observing: bool,
    report_drops: bool,
}

/// One window's performance timeline.
struct Timeline {
    entries: Vec<Rc<PerfEntryRecord>>,
    /// `PerfEntryRecord::bytes` of all `entries`.
    bytes: usize,
    resource_buffer_size: usize,   // default 250
    resource_count: usize,
    dropped: HashMap<&'static str, u64>,
    navigation_id: u64,
    overflow_logged: bool,
    /// This window's time origin, in whole ms after the top-level one, so it falls on a
    /// millisecond of the epoch too ([`time_origin`]).
    origin_offset: f64,
}

impl Default for Timeline {
    fn default() -> Self {
        Self { entries: Vec::new(), bytes: 0, resource_buffer_size: 250, resource_count: 0, dropped: HashMap::new(),
            navigation_id: 100 + RandomState::new().hash_one(()) % 9901, overflow_logged: false, origin_offset: 0.0 }
    }
}

crate::js_host::class_group!(Classes {
    observer: "PerformanceObserver", entry_list: "PerformanceObserverEntryList",
    mark: "PerformanceMark", measure: "PerformanceMeasure", legacy_timing: "PerformanceTiming",
    legacy_navigation: "PerformanceNavigation", entry: "PerformanceEntry",
});

#[derive(Default)]
pub(crate) struct PerfObserverState {
    classes: Classes,
    timelines: HashMap<RealmId, Timeline>,
    /// The window of each `performance` object, by its event target id.
    object_realms: HashMap<u64, RealmId>,
    pub observers: BTreeMap<u64, LivePerfObserver>,
    pub delivery_queued: bool,
    pub nav_meta: NavDocMeta,
    /// `performance.navigation`, one per realm.
    pub nav_objs: HashMap<RealmId, ObjId>,
    paint_emitted: bool,
    largest_text: u64,
    /// When the first paint happened, in milliseconds since the time origin.
    first_paint_ms: Option<f64>,
    nav_emitted: bool,
}

impl PerfObserverState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.classes.contains(class)
    }

    /// A registered observer is held by the document's performance object.
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for &obj in self.nav_objs.values() { tr.mark_obj(obj); }
        for o in self.observers.values().filter(|o| o.observing || !o.buffer.is_empty()) {
            tr.mark_obj(o.obj);
            tr.mark_obj(o.callback);
        }
        let buffered = self.observers.values().flat_map(|o| &o.buffer);
        for entry in self.timelines.values().flat_map(|t| &t.entries).chain(buffered).filter_map(|r| r.wrapper()) {
            tr.mark_value(entry);
        }
    }

    /// Registers the `performance` object `id` of the window in `realm`.
    pub(crate) fn add_window(&mut self, id: u64, realm: RealmId, origin_offset: f64) {
        self.object_realms.insert(id, realm);
        self.timelines.entry(realm).or_default().origin_offset = origin_offset.floor();
    }

    /// The window in `realm` shows another document, whose timeline starts empty.
    pub(crate) fn restart_window(&mut self, realm: RealmId, origin_offset: f64) {
        self.timelines.insert(realm, Timeline { origin_offset: origin_offset.floor(), ..Default::default() });
    }

    /// Entries created before a history restoration retain their navigation ID.
    pub(crate) fn restored(&mut self) {
        for t in self.timelines.values_mut() {
            t.navigation_id += 1 + RandomState::new().hash_one(()) % 100;
        }
    }

    /// Moves the timeline and the observers of the window in `realm` into a state of their own.
    pub(crate) fn split_off(&mut self, realm: RealmId) -> Self {
        let mut own = Self::default();
        own.timelines.extend(self.timelines.remove_entry(&realm));
        own.nav_objs.extend(self.nav_objs.remove_entry(&realm));
        own.observers = self.observers.extract_if(.., |_, o| o.realm == realm).collect();
        own
    }

    /// Takes back what `split_off` moved.
    pub(crate) fn absorb(&mut self, own: Self) {
        self.timelines.extend(own.timelines);
        self.nav_objs.extend(own.nav_objs);
        self.observers.extend(own.observers);
    }

    /// Marks everything a `split_off` state holds, idle observers included.
    pub(crate) fn mark_all(&self, tr: &mut GcTracer<'_>) {
        self.mark_roots(tr);
        for o in self.observers.values() { tr.mark_obj(o.obj); tr.mark_obj(o.callback); }
    }

    pub(crate) fn forget_realm(&mut self, realm: RealmId) { self.object_realms.retain(|_, r| *r != realm); }

    pub(crate) fn origin_offset(&self, realm: RealmId) -> f64 {
        self.timelines.get(&realm).map_or(0.0, |t| t.origin_offset)
    }

    pub(crate) fn trace_object(&self, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(o) = self.observers.get(&id) { tr.mark_obj(o.callback); }
    }

    pub(crate) fn finalize_object(&mut self, id: u64) { self.observers.remove(&id); }
}

fn navigation_id(h: &WebHost, realm: RealmId) -> u64 {
    if h.config.worker_scope.is_some() { return 0; }
    h.sub.wiz.perf.timelines.get(&realm).map_or(0, |t| t.navigation_id)
}

/// Adds `rec` to the timeline of the window in `realm` and to the buffers of its observers
/// watching that type.
fn queue_entry(h: &mut WebHost, realm: RealmId, rec: PerfEntryRecord) {
    let p = &mut h.sub.wiz.perf;
    let rec = Rc::new(rec);
    let ty = rec.entry_type();
    for o in p.observers.values_mut().filter(|o| o.observing && o.realm == realm && o.types.contains(&ty)) {
        o.buffer.push(rec.clone());
        p.delivery_queued = true;
    }
    let t = p.timelines.entry(realm).or_default();
    let buffered = ty != "resource" || t.resource_count < t.resource_buffer_size;
    let bytes = t.bytes + rec.bytes();
    if !buffered || !h.config.queue_holds(bytes) {
        *t.dropped.entry(ty).or_default() += 1;
        if buffered && !std::mem::replace(&mut t.overflow_logged, true) {
            let count = t.entries.len();
            h.console(2, format!("Performance timeline is full ({count} entries); later entries reach observers only"));
        }
        return;
    }
    t.bytes = bytes;
    t.resource_count += usize::from(ty == "resource");
    t.entries.push(rec);
}

/// The window a `performance` method acts on: its receiver's, else the running one.
pub(crate) fn receiver_realm(vm: &Vm, h: &WebHost, t: JsValue) -> RealmId {
    h.try_id(vm, t, HostClass::EventTargetObj).and_then(|id| h.sub.wiz.perf.object_realms.get(&id).copied())
        .unwrap_or_else(|| vm.current_realm())
}

/// `performance.now()` of the window in `realm`.
pub(crate) fn now_in(h: &WebHost, realm: RealmId) -> f64 {
    h.clock.coarsened_now() - h.sub.wiz.perf.origin_offset(realm)
}

/// `performance.timeOrigin` of the window in `realm` (HR-Time §6): the epoch millisecond it falls
/// in. `Date.now()` and `timing.navigationStart` count whole milliseconds, and neither may
/// precede it: pages pass their distance to it on as a mark's `startTime`.
fn time_origin(h: &WebHost, realm: RealmId) -> f64 {
    h.clock.time_origin_ms().floor() + h.sub.wiz.perf.origin_offset(realm)
}

fn ms(us: u32) -> f64 { f64::from(us) / 1000.0 }
fn coarsen(value: f64) -> f64 { (value * 200.0).floor() / 200.0 }
fn phase_sum(nt: &NetTiming) -> f64 {
    ms(nt.dns_us) + ms(nt.tcp_us) + ms(nt.tls_us) + ms(nt.ttfb_us) + ms(nt.download_us)
}
pub(crate) fn net_lead_ms(nt: &NetTiming) -> f64 { ms(nt.total_us).max(phase_sum(nt)) }

impl ResourceTimingData {
    /// Navigation phases start at zero. Subresources use the same offsets
    /// scaled to fit the time the request could have taken in this document.
    fn set_phases(&mut self, nt: &NetTiming, scale: f64) {
        let phase = |offset| coarsen(self.fetch_start + offset * scale).min(self.response_end);
        let dns = ms(nt.dns_us);
        let tcp = dns + ms(nt.tcp_us);
        let connect = tcp + ms(nt.tls_us);
        self.next_hop_protocol = if nt.protocol == HttpProtocol::Local { "" } else { nt.protocol.as_str() };
        self.domain_lookup_start = phase(0.0);
        self.domain_lookup_end = phase(dns);
        self.secure_connection_start = if nt.connection_reused || nt.tls_us == 0 { 0.0 } else { phase(tcp) };
        self.connect_end = phase(connect);
        self.response_start = phase(connect + ms(nt.ttfb_us));
    }
}

pub(crate) fn encoded_body_size(headers: &[(CompactStr, CompactStr)], transfer: usize, decoded: usize) -> u64 {
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-encoding") && !v.trim().eq_ignore_ascii_case("identity")) {
        let header_len = headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum();
        transfer.saturating_sub(header_len).max(1).min(transfer) as u64
    } else {
        decoded as u64
    }
}

pub(crate) fn init_navigation(h: &mut WebHost, meta: NavDocMeta) {
    h.sub.wiz.perf.nav_meta = meta;
    align_time_origin(h);
}

/// Starts the page's clock on the millisecond of the epoch its navigation began in. The rest of
/// that millisecond is then part of every time read from the clock, so that a frame's own origin,
/// a whole number of milliseconds later, falls on the millisecond its navigation began in too.
fn align_time_origin(h: &mut WebHost) {
    let origin = h.clock.time_origin_ms();
    if origin.fract() == 0.0 { return; }
    let lead = h.page.timing.net_timing.map_or(0.0, |nt| net_lead_ms(&nt)) + origin.fract();
    h.clock.set_nav_lead_ms(lead);
    // An epoch time has steps of 1/4096 ms: rounded to one, the origin can miss the millisecond.
    if h.clock.time_origin_ms() < origin.floor() { h.clock.set_nav_lead_ms(lead - 1.0 / 1024.0); }
}

/// Timing of a completed subresource, anchored at the page clock's response end.
pub(crate) fn record_resource_from_net(h: &mut WebHost, sample: ResourceNetSample<'_>) {
    let t = sample.telemetry;
    let nt = &t.timing;
    let now = h.clock.network_time(t.finished).unwrap_or_else(|| h.clock.coarsened_now());
    let sum = phase_sum(nt);
    let elapsed = t.finished.saturating_duration_since(t.started).as_secs_f64() * 1000.0;
    // Round each endpoint on the same timeline as performance.now(). Subtracting
    // an unrounded duration from a rounded end could predate the initiating call.
    let start = h.clock.network_time(t.started).map_or_else(
        || coarsen((now - ms(nt.total_us).max(sum).max(elapsed)).max(0.0)), |at| at.min(now));
    let span = now - start;
    let tao_passed = !t.timing_allow_failed && ((sample.same_origin_chain && sample.final_url.origin() == h.page.origin) || {
        t.response_headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("timing-allow-origin"))
            .flat_map(|(_, v)| v.split(',')).any(|v| v.trim() == "*" || crate::web_apis::shows_as(&h.page.origin, v.trim()))
    });
    let mut data = ResourceTimingData {
        initiator_type: sample.initiator_type, fetch_start: start, response_end: now, tao_passed, ..Default::default()
    };
    if tao_passed {
        data.set_phases(nt, if sum > span && sum > 0.0 { span / sum } else { 1.0 });
        if t.redirect_count > 0 { data.redirect = data.domain_lookup_start; }
        data.encoded_body_size = encoded_body_size(&t.response_headers, nt.transfer_bytes, t.decoded_bytes);
        data.transfer_size = (nt.transfer_bytes as u64).max(data.encoded_body_size);
        data.decoded_body_size = t.decoded_bytes as u64;
        data.response_status = t.status.unwrap_or(0);
    }
    queue_entry(h, TOP, PerfEntryRecord { name: sample.requested_url.to_string(), kind: PerfEntryKind::Resource(data),
        navigation_id: navigation_id(h, TOP), object: Cell::new(None),
        start_time: start, duration: (now - start).max(0.0) });
}

fn build_navigation_entry(h: &WebHost) -> PerfEntryRecord {
    let marks = &h.page.timing;
    let meta = &h.sub.wiz.perf.nav_meta;
    let nt = marks.net_timing.unwrap_or_default();
    let response_end = coarsen(net_lead_ms(&nt));
    let mut resource = ResourceTimingData {
        initiator_type: "navigation", response_end, transfer_size: nt.transfer_bytes as u64,
        encoded_body_size: meta.encoded_body_size, decoded_body_size: meta.decoded_body_size,
        response_status: meta.status, tao_passed: true, ..Default::default()
    };
    resource.set_phases(&nt, 1.0);
    navigation_entry(meta.initial_url.clone(), meta.nav_type, resource, marks, 0.0, navigation_id(h, TOP))
}

fn navigation_entry(name: String, nav_type: &'static str, resource: ResourceTimingData,
    marks: &crate::page::NavTimingMarks, origin: f64, navigation_id: u64) -> PerfEntryRecord {
    let mut previous = resource.response_end;
    let mut milestone = |offset: Option<f64>| offset.map_or(0.0, |v| { previous = coarsen(v - origin).max(previous); previous });
    let nav = NavigationTimingData {
        resource, dom_interactive: milestone(marks.dom_interactive_ms), dom_content_loaded_start: milestone(marks.dcl_start_ms),
        dom_content_loaded_end: milestone(marks.dcl_end_ms), dom_complete: milestone(marks.dom_complete_ms),
        load_event_start: milestone(marks.load_start_ms), load_event_end: milestone(marks.load_end_ms),
        nav_type, redirect_count: u16::from(marks.redirect_count),
    };
    PerfEntryRecord { name, navigation_id, object: Cell::new(None), start_time: 0.0, duration: nav.load_event_end, kind: PerfEntryKind::Navigation(nav) }
}

fn navigation_frame(h: &WebHost, realm: RealmId) -> Option<&crate::frames::FrameState> {
    let iframe = h.frames.isolated_realms.get(&realm)?.iframe;
    h.frames.by_iframe.get(&iframe).filter(|f| f.js.is_some_and(|js| js.realm_id == realm))
}

fn frame_navigation_entry(h: &WebHost, realm: RealmId) -> Option<PerfEntryRecord> {
    let frame = navigation_frame(h, realm)?;
    let name = frame.url.to_string();
    // The initial `about:blank` of a frame was never navigated to.
    if name == "about:blank" { return None; }
    let resource = ResourceTimingData {
        initiator_type: "navigation", response_status: 200, tao_passed: true, ..Default::default()
    };
    Some(navigation_entry(name, "navigate", resource, &frame.timing, h.sub.wiz.perf.origin_offset(realm), navigation_id(h, realm)))
}

/// A task the lane ran: a long task entry when it took more than 50 ms.
pub(crate) fn note_task(h: &mut WebHost, started: Instant) {
    let ms = started.elapsed().as_secs_f64() * 1000.;
    if ms <= 50. { return; }
    let now = h.clock.coarsened_now();
    queue_entry(h, TOP, PerfEntryRecord { name: "self".into(), kind: PerfEntryKind::LongTask,
        navigation_id: navigation_id(h, TOP), object: Cell::new(None), start_time: (now - ms).max(0.), duration: ms });
}

/// Work for the next turn: callbacks to run, or a lifecycle entry due that an observer waits for.
/// A lifecycle entry nobody observes is made when it is asked for, so it never costs a wakeup.
pub(crate) fn has_pending(h: &WebHost) -> bool {
    let p = &h.sub.wiz.perf;
    let watched = |ty| p.observers.values().any(|o| o.observing && o.realm == TOP && o.types.contains(&ty));
    p.delivery_queued || h.config.worker_scope.is_none() && ((!p.paint_emitted && h.has_rendered_once && watched("paint"))
        || (!p.nav_emitted && h.ready_state == ReadyState::Complete && h.page.timing.load_end_ms.is_some() && watched("navigation")))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.sub.wiz.perf.classes = Classes::register(vm);
    let obs = crate::messaging_js::define_constructor(vm, h, "PerformanceObserver", "", 1, construct);
    method(vm, obs, "observe", 0, observe);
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
        let Some(observer) = h.sub.wiz.perf.observers.get_mut(&id) else { return Ok(JsValue::from_obj(vm.new_array(vec![]))) };
        let realm = observer.realm;
        let records = std::mem::take(&mut observer.buffer);
        Ok(entry_array(vm, h, realm, &records))
    }));
    let ctor = own(vm, obs, "constructor").as_obj().unwrap();
    let types = SUPPORTED.iter().filter(|&&t| t != LCP || h.config.worker_scope.is_none()).map(|t| vm.new_string(t)).collect();
    let types = vm.new_array(types);
    vm.freeze_object(types);
    let key = vm.atoms.intern("supportedEntryTypes");
    vm.define_value(ctor, key, JsValue::from_obj(types), PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
    let list = define_interface(vm, h, "PerformanceObserverEntryList", "", illegal);
    method(vm, list, "getEntries", 0, |cx, t, _| list_entries(cx, t, None, None));
    method(vm, list, "getEntriesByType", 1, |cx, t, a| {
        if a.is_empty() { return type_error(cx, "getEntriesByType requires a type"); }
        let ty = cx.to_string(a[0])?;
        list_entries(cx, t, None, Some(&*ty))
    });
    method(vm, list, "getEntriesByName", 1, |cx, t, a| {
        if a.is_empty() { return type_error(cx, "getEntriesByName requires a name"); }
        let name = cx.to_string(a[0])?;
        let ty = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?) };
        list_entries(cx, t, Some(&*name), ty.as_deref())
    });
    let entry = define_interface(vm, h, "PerformanceEntry", "", illegal);
    for (name, get) in ENTRY_ATTRIBUTES { accessor(vm, entry, name, Some(get), None); }
    method(vm, entry, "toJSON", 0, to_json);
    let mark = define_interface(vm, h, "PerformanceMark", "PerformanceEntry", construct_mark);
    let mark_ctor = own(vm, mark, "constructor").as_obj().unwrap();
    vm.define_value(mark_ctor, Atom::LENGTH, JsValue::number(1.0), PropFlags(PropFlags::CONFIGURABLE));
    for (name, parent) in [("PerformanceMeasure", "PerformanceEntry"),
        ("PerformancePaintTiming", "PerformanceEntry"), ("PerformanceLongTaskTiming", "PerformanceEntry"),
        ("PerformanceResourceTiming", "PerformanceEntry"), ("PerformanceNavigationTiming", "PerformanceResourceTiming")] {
        define_interface(vm, h, name, parent, illegal);
    }
    for name in ["PerformanceMark", "PerformanceMeasure"] {
        let proto = h.bootstrap_root_proto(name);
        let get: makepad_js::NativeCallback = if name == "PerformanceMark" { detail::<false> } else { detail::<true> };
        accessor(vm, proto, "detail", Some(get), None);
    }
    if h.config.worker_scope.is_none() {
        define_interface(vm, h, "LargestContentfulPaint", "PerformanceEntry", illegal);
        install_legacy_navigation(vm, h);
    }
    let perf = h.bootstrap_root_proto("Performance");
    accessor(vm, perf, "timeOrigin", Some(|cx, t, _| {
        check_receiver(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        Ok(JsValue::number(time_origin(h, receiver_realm(vm, h, t))))
    }), None);
    method(vm, perf, "toJSON", 0, performance_to_json);
    method(vm, perf, "mark", 1, mark_method);
    method(vm, perf, "measure", 1, measure_method);
    method(vm, perf, "getEntries", 0, |cx, t, _| { check_receiver(cx, t)?; timeline(cx, t, None, None) });
    method(vm, perf, "getEntriesByType", 1, |cx, t, a| {
        check_receiver(cx, t)?;
        if a.is_empty() { return type_error(cx, "getEntriesByType requires a type"); }
        let ty = cx.to_string(a[0])?;
        timeline(cx, t, None, Some(&*ty))
    });
    method(vm, perf, "getEntriesByName", 1, |cx, t, a| {
        check_receiver(cx, t)?;
        if a.is_empty() { return type_error(cx, "getEntriesByName requires a name"); }
        let name = cx.to_string(a[0])?;
        let ty = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?) };
        timeline(cx, t, Some(&*name), ty.as_deref())
    });
    method(vm, perf, "clearMarks", 0, |cx, t, a| clear(cx, t, a, "mark"));
    method(vm, perf, "clearMeasures", 0, |cx, t, a| clear(cx, t, a, "measure"));
    method(vm, perf, "clearResourceTimings", 0, |cx, t, a| clear(cx, t, a, "resource"));
    method(vm, perf, "setResourceTimingBufferSize", 1, |cx, t, a| {
        check_receiver(cx, t)?;
        if a.is_empty() { return type_error(cx, "setResourceTimingBufferSize requires a size"); }
        let n = cx.to_uint32(a[0])? as usize;
        let (vm, h) = host_parts(cx)?;
        let realm = receiver_realm(vm, h, t);
        h.sub.wiz.perf.timelines.entry(realm).or_default().resource_buffer_size = n;
        Ok(JsValue::UNDEFINED)
    });
}

// ----- User Timing L3 -----

fn type_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> { Err(cx.vm.type_error(message)) }

fn is_window(cx: &mut JsContext) -> JsResult<bool> {
    with_host(cx, |_, h| Ok(h.config.worker_scope.is_none()))
}

fn clone_detail(cx: &mut JsContext, realm: RealmId, detail: JsValue) -> JsResult<JsValue> {
    if detail.is_nullish() { return Ok(JsValue::NULL); }
    let copy = cx.in_realm(realm, |cx| crate::platform_js::structured_clone_value(cx, detail))?;
    Ok(cx.root(copy))
}

/// The `PerformanceMark` constructor's steps, short of adding the entry to a timeline.
fn new_mark(cx: &mut JsContext, realm: RealmId, a: &[JsValue]) -> JsResult<PerfEntryRecord> {
    if a.is_empty() { return type_error(cx, "A performance mark needs a name"); }
    let name = cx.to_string(a[0])?.to_string();
    // Web IDL converts the dictionary before the constructor checks the name.
    let options = arg(a, 1);
    let (mut detail, mut start) = (JsValue::UNDEFINED, None);
    if options.is_object() {
        detail = prop(cx, options, "detail")?;
        cx.root(detail);
        let time = prop(cx, options, "startTime")?;
        if !time.is_undefined() {
            let time = cx.to_number(time)?;
            if !time.is_finite() { return type_error(cx, "Invalid mark startTime"); }
            start = Some(time);
        }
    } else if !options.is_nullish() {
        return type_error(cx, "PerformanceMarkOptions must be an object");
    }
    if TIMING_ATTRIBUTES.iter().any(|&(key, _)| key == name) && is_window(cx)? {
        let message = format!("'{name}' is a PerformanceTiming attribute and cannot name a mark");
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", &message)));
    }
    let start_time = match start {
        Some(s) if s < 0.0 => return type_error(cx, "Invalid mark startTime"),
        Some(s) => s,
        None => with_host(cx, |_, h| Ok(now_in(h, realm)))?,
    };
    let detail = clone_detail(cx, realm, detail)?;
    let (vm, h) = host_parts(cx)?;
    let navigation_id = navigation_id(h, realm);
    let slots = entry_slots(vm, &name, "mark", start_time, 0.0, navigation_id, detail);
    let o = vm.alloc_host_object(Some(h.proto_for_realm(realm, "PerformanceMark")), h.sub.wiz.perf.classes.mark, 0, slots);
    Ok(PerfEntryRecord { name, kind: PerfEntryKind::Mark, navigation_id, object: Cell::new(Some(o)), start_time, duration: 0.0 })
}

fn construct_mark(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "PerformanceMark")?;
    cx.root(JsValue::from_obj(proto));
    let realm = cx.vm.current_realm();
    let rec = new_mark(cx, realm, a)?;
    let (vm, h) = host_parts(cx)?;
    let entry = entry_object(vm, h, &rec);
    if let Some(o) = entry.as_obj() { vm.set_object_proto(o, Some(proto)); }
    Ok(entry)
}

/// WebIDL's receiver check: `t` must be a window's or worker's `performance` object.
pub(crate) fn check_receiver(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    h.try_id(vm, t, HostClass::EventTargetObj).filter(|id| h.sub.wiz.perf.object_realms.contains_key(id))
        .map(drop).ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// `performance.toJSON()`: the time origin, and a window's legacy `timing` and `navigation`.
fn performance_to_json(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    check_receiver(cx, t)?;
    let mark = cx.root_mark();
    let object = cx.vm.new_object();
    let out = cx.root(JsValue::from_obj(object));
    let keys: &[&str] = if is_window(cx)? { &["timeOrigin", "timing", "navigation"] } else { &["timeOrigin"] };
    for &key in keys {
        let mut value = prop(cx, t, key)?;
        if value.is_object() {
            cx.root(value);
            let to_json = prop(cx, value, "toJSON")?;
            if cx.vm.is_callable(to_json) { value = cx.call(to_json, value, &[])?; }
        }
        if !value.is_undefined() { field(cx.vm, object, key, value); }
    }
    cx.root_reset(mark);
    Ok(out)
}

fn mark_method(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    check_receiver(cx, t)?;
    let realm = with_host(cx, |vm, h| Ok(receiver_realm(vm, h, t)))?;
    let rec = new_mark(cx, realm, a)?;
    let (vm, h) = host_parts(cx)?;
    let entry = entry_object(vm, h, &rec);
    queue_entry(h, realm, rec);
    Ok(entry)
}

/// Web IDL converts each dictionary member before reading the next. Mark
/// lookup, including the negative timestamp check, belongs to User Timing.
fn measure_member(cx: &mut JsContext, options: JsValue, key: &str) -> JsResult<JsValue> {
    let v = prop(cx, options, key)?;
    if v.is_undefined() { return Ok(v); }
    if key == "duration" || v.is_number() {
        let time = cx.to_number(v)?;
        if !time.is_finite() { return type_error(cx, "A measure's time must be finite"); }
        return Ok(JsValue::number(time));
    }
    let name = cx.to_string_value(v)?;
    Ok(cx.root(name))
}

/// "Convert a mark to a timestamp": a time, a `PerformanceTiming` attribute or a mark name.
fn mark_time(cx: &mut JsContext, realm: RealmId, mark: JsValue) -> JsResult<f64> {
    if let Some(time) = mark.as_number() {
        if time < 0.0 { return type_error(cx, "A measure's time cannot be negative"); }
        return Ok(time);
    }
    let name = cx.to_string(mark)?;
    if let Some(index) = TIMING_ATTRIBUTES.iter().position(|&(key, _)| key == name.as_ref()) {
        if !is_window(cx)? { return type_error(cx, "PerformanceTiming attributes exist only in a window"); }
        if name.as_ref() == "navigationStart" { return Ok(0.0); }
        let times = with_host(cx, |_, h| Ok(legacy_times(h, realm)))?;
        let (start, at) = (times[0], times[index]);
        if at == 0.0 {
            let message = format!("'{name}' has not happened yet");
            return with_host(cx, |vm, h| Err(h.dom_exception(vm, "InvalidAccessError", &message)));
        }
        return Ok(at - start);
    }
    let (vm, h) = host_parts(cx)?;
    let entries = h.sub.wiz.perf.timelines.get(&realm).map_or(&[][..], |t| &t.entries);
    match entries.iter().rev().find(|e| e.entry_type() == "mark" && e.name == name.as_ref()) {
        Some(e) => Ok(e.start_time),
        None => Err(h.dom_exception(vm, "SyntaxError", &format!("The mark '{name}' does not exist."))),
    }
}

/// `performance.measure(name, startOrMeasureOptions, endMark)`.
fn measure_method(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    check_receiver(cx, t)?;
    if a.is_empty() { return type_error(cx, "performance.measure requires a name"); }
    let name = cx.to_string(a[0])?.to_string();
    let second = arg(a, 1);
    let (detail, duration, end, start) = if second.is_object() {
        let detail = prop(cx, second, "detail")?;
        cx.root(detail);
        (detail, measure_member(cx, second, "duration")?, measure_member(cx, second, "end")?,
            measure_member(cx, second, "start")?)
    } else {
        // The other arm and endMark are DOMStrings, even for numeric arguments.
        let start = if second.is_nullish() { JsValue::UNDEFINED } else { cx.to_string_value(second)? };
        (JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::UNDEFINED, cx.root(start))
    };
    let end_mark = if arg(a, 2).is_undefined() { JsValue::UNDEFINED } else { cx.to_string_value(a[2])? };
    if second.is_object() && [detail, duration, end, start].iter().any(|v| !v.is_undefined()) {
        if !end_mark.is_undefined() { return type_error(cx, "measure() takes an options object or an end mark, not both"); }
        if start.is_undefined() && end.is_undefined() { return type_error(cx, "measure() options need a start or an end"); }
        if !start.is_undefined() && !end.is_undefined() && !duration.is_undefined() {
            return type_error(cx, "measure() options cannot hold start, duration and end at once");
        }
    }
    let realm = with_host(cx, |vm, h| Ok(receiver_realm(vm, h, t)))?;
    let end = if end_mark.is_undefined() { end } else { end_mark };
    let (start_time, end_time) = if !duration.is_undefined() {
        if !end.is_undefined() {
            let at = mark_time(cx, realm, end)?;
            (at - mark_time(cx, realm, duration)?, at)
        } else {
            let at = mark_time(cx, realm, start)?;
            (at, at + mark_time(cx, realm, duration)?)
        }
    } else {
        let end = if end.is_undefined() { with_host(cx, |_, h| Ok(now_in(h, realm)))? } else { mark_time(cx, realm, end)? };
        let start = if start.is_undefined() { 0.0 } else { mark_time(cx, realm, start)? };
        (start, end)
    };
    let detail = clone_detail(cx, realm, detail)?;
    let (vm, h) = host_parts(cx)?;
    let duration = end_time - start_time;
    let navigation_id = navigation_id(h, realm);
    let slots = entry_slots(vm, &name, "measure", start_time, duration, navigation_id, detail);
    let o = vm.alloc_host_object(Some(h.proto_for_realm(realm, "PerformanceMeasure")), h.sub.wiz.perf.classes.measure, 0, slots);
    queue_entry(h, realm, PerfEntryRecord { name, kind: PerfEntryKind::Measure, navigation_id, object: Cell::new(Some(o)), start_time, duration });
    Ok(JsValue::from_obj(o))
}

fn navigation_values(cx: &mut JsContext, t: JsValue) -> JsResult<(f64, f64)> {
    let (vm, h) = host_parts(cx)?;
    let realm = legacy_realm(vm, h, t, h.sub.wiz.perf.classes.legacy_navigation)?;
    if realm != TOP {
        let redirects = navigation_frame(h, realm).map_or(0, |f| f.timing.redirect_count);
        return Ok((0.0, f64::from(redirects)));
    }
    let ty = match h.sub.wiz.perf.nav_meta.nav_type { "reload" => 1.0, "back_forward" => 2.0, _ => 0.0 };
    Ok((ty, f64::from(h.page.timing.redirect_count)))
}

/// Navigation Timing §8.1. The legacy attributes are epoch milliseconds.
fn legacy_times(h: &WebHost, realm: RealmId) -> [f64; TIMING_ATTRIBUTES.len()] {
    let origin = h.sub.wiz.perf.origin_offset(realm);
    let start = time_origin(h, realm);
    let marks = if realm == TOP { h.page.timing } else { navigation_frame(h, realm).map(|f| f.timing).unwrap_or_default() };
    let nt = marks.net_timing.unwrap_or_default();
    let next = |at: f64, duration: f64| (at + duration).round().max(at);
    let dns_end = next(start, ms(nt.dns_us));
    let secure = if nt.connection_reused || nt.tls_us == 0 { 0.0 } else { next(dns_end, ms(nt.tcp_us)) };
    let connect_end = next(dns_end, ms(nt.tcp_us) + ms(nt.tls_us));
    let response = next(connect_end, ms(nt.ttfb_us));
    let response_end = next(response, ms(nt.download_us));
    let loading = (start + net_lead_ms(&nt)).round().max(response_end);
    let redirect = if marks.redirect_count == 0 { 0.0 } else { start };
    let mut previous = loading;
    let mut milestone = |offset: Option<f64>| offset.map_or(0.0, |offset| {
        previous = (start + (offset - origin)).round().max(previous);
        previous
    });
    [start, 0.0, 0.0, redirect, redirect, start, start, dns_end, dns_end, connect_end, secure,
        connect_end, response, response_end, loading, milestone(marks.dom_interactive_ms),
        milestone(marks.dcl_start_ms), milestone(marks.dcl_end_ms), milestone(marks.dom_complete_ms),
        milestone(marks.load_start_ms), milestone(marks.load_end_ms)]
}

fn legacy_realm(vm: &mut Vm, h: &WebHost, t: JsValue, class: HostClassId) -> JsResult<RealmId> {
    dyn_id(vm, t, class).and_then(|id| h.sub.wiz.perf.object_realms.get(&id).copied())
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn timing_values(cx: &mut JsContext, t: JsValue) -> JsResult<[f64; TIMING_ATTRIBUTES.len()]> {
    let (vm, h) = host_parts(cx)?;
    let realm = legacy_realm(vm, h, t, h.sub.wiz.perf.classes.legacy_timing)?;
    Ok(legacy_times(h, realm))
}

fn timing_attribute<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::number(timing_values(cx, t)?[I]))
}

fn install_legacy_navigation(vm: &mut Vm, h: &mut WebHost) {
    let timing = define_interface(vm, h, "PerformanceTiming", "", illegal);
    for (name, get) in TIMING_ATTRIBUTES {
        accessor(vm, timing, name, Some(get), None);
    }
    method(vm, timing, "toJSON", 0, |cx, t, _| {
        let times = timing_values(cx, t)?;
        let out = cx.vm.new_object();
        for ((name, _), value) in TIMING_ATTRIBUTES.into_iter().zip(times) { num(cx.vm, out, name, value); }
        Ok(JsValue::from_obj(out))
    });
    accessor(vm, h.bootstrap_root_proto("Performance"), "timing", Some(|cx, t, _| {
        check_receiver(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let performance = t.as_obj().unwrap();
        if let Some(&timing) = vm.host_internal(performance).and_then(|slots| slots.first()) { return Ok(timing); }
        let realm = receiver_realm(vm, h, t);
        let proto = h.proto_for_realm(realm, "PerformanceTiming");
        let id = vm.host_data(performance).unwrap().1;
        let timing = vm.alloc_host_object(Some(proto), h.sub.wiz.perf.classes.legacy_timing, id, vec![]);
        let value = JsValue::from_obj(timing);
        vm.host_internal_mut(performance).unwrap().push(value);
        Ok(value)
    }), None);
    let proto = define_interface(vm, h, "PerformanceNavigation", "", illegal);
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    for (name, value) in [("TYPE_NAVIGATE", 0.), ("TYPE_RELOAD", 1.), ("TYPE_BACK_FORWARD", 2.), ("TYPE_RESERVED", 255.)] {
        let key = vm.atoms.intern(name);
        for obj in [proto, ctor] { vm.define_value(obj, key, JsValue::number(value), PropFlags(PropFlags::ENUMERABLE)); }
    }
    accessor(vm, proto, "type", Some(|cx, t, _| Ok(JsValue::number(navigation_values(cx, t)?.0))), None);
    accessor(vm, proto, "redirectCount", Some(|cx, t, _| Ok(JsValue::number(navigation_values(cx, t)?.1))), None);
    method(vm, proto, "toJSON", 0, |cx, t, _| {
        let (ty, redirects) = navigation_values(cx, t)?;
        let out = cx.vm.new_object();
        num(cx.vm, out, "type", ty);
        num(cx.vm, out, "redirectCount", redirects);
        Ok(JsValue::from_obj(out))
    });
    accessor(vm, h.bootstrap_root_proto("Performance"), "navigation", Some(|cx, t, _| {
        check_receiver(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let realm = receiver_realm(vm, h, t);
        let proto = h.proto_for_realm(realm, "PerformanceNavigation");
        let id = vm.host_data(t.as_obj().unwrap()).unwrap().1;
        let class = h.sub.wiz.perf.classes.legacy_navigation;
        let obj = h.sub.wiz.perf.nav_objs.entry(realm).or_insert_with(|| vm.alloc_host_object(Some(proto), class, id, vec![]));
        Ok(JsValue::from_obj(*obj))
    }), None);
}

fn observer_id(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    dyn_id(vm, t, h.sub.wiz.perf.classes.observer).filter(|id| h.sub.wiz.perf.observers.contains_key(id))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "PerformanceObserver")?;
    let callback = arg(a, 0);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("PerformanceObserver requires a callback")); }
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let class_id = h.sub.wiz.perf.classes.observer;
    let obj = vm.alloc_host_object(Some(proto), class_id, id, vec![]);
    let realm = vm.current_realm();
    h.sub.wiz.perf.observers.insert(id, LivePerfObserver { realm, obj, callback: callback.as_obj().unwrap(), types: Vec::new(),
        mode: ObserveMode::Unset, buffer: Vec::new(), observing: false, report_drops: false });
    Ok(JsValue::from_obj(obj))
}

fn observe(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| observer_id(vm, h, t))?;
    let options = arg(a, 0);
    if !options.is_object() { return type_error(cx, "Missing observation options"); }
    let buffered = prop(cx, options, "buffered")?;
    let entry_types = prop(cx, options, "entryTypes")?;
    let multiple = !entry_types.is_undefined();
    let mut names = Vec::new();
    if multiple {
        if !entry_types.is_object() { return type_error(cx, "entryTypes must be a sequence"); }
        crate::web_apis::for_each_iterable(cx, entry_types, |cx, v| { names.push(cx.to_string(v)?); Ok(()) })?;
    }
    let ty = prop(cx, options, "type")?;
    if multiple == !ty.is_undefined() || (multiple && !buffered.is_undefined()) {
        return type_error(cx, "Use entryTypes alone or type with optional buffered");
    }
    if !multiple { names.push(cx.to_string(ty)?); }
    let buffered = cx.vm.truthy(buffered);
    let (vm, h) = host_parts(cx)?;
    emit_lifecycle_entries(h);
    let mode = if multiple { ObserveMode::Multiple } else { ObserveMode::Single };
    let current = h.sub.wiz.perf.observers[&id].mode;
    if current != ObserveMode::Unset && current != mode {
        return Err(h.dom_exception(vm, "InvalidModificationError", "Cannot mix entryTypes and type on one observer"));
    }
    let types: Vec<&'static str> = names.iter().filter_map(|n| SUPPORTED.iter().copied()
        .find(|s| **s == **n && (*s != LCP || h.config.worker_scope.is_none()))).collect();
    if types.is_empty() {
        h.console(2, format!("PerformanceObserver: no supported entry types in {names:?}"));
        return Ok(JsValue::UNDEFINED);
    }
    let p = &mut h.sub.wiz.perf;
    let o = p.observers.get_mut(&id).unwrap();
    (o.mode, o.observing, o.report_drops) = (mode, true, true);
    if multiple {
        o.types = types;
    } else {
        if !o.types.contains(&types[0]) { o.types.push(types[0]); }
        if buffered {
            let entries = p.timelines.get(&o.realm).map_or(&[][..], |t| &t.entries);
            o.buffer.extend(entries.iter().filter(|e| e.entry_type() == types[0]).cloned());
            p.delivery_queued |= !o.buffer.is_empty();
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn num(vm: &mut Vm, o: ObjId, key: &str, v: f64) { field(vm, o, key, JsValue::number(v)); }
fn text(vm: &mut Vm, o: ObjId, key: &str, v: &str) { let s = vm.new_string(v); field(vm, o, key, s); }

fn resource_fields(vm: &mut Vm, o: ObjId, r: &ResourceTimingData) {
    text(vm, o, "initiatorType", r.initiator_type);
    text(vm, o, "nextHopProtocol", r.next_hop_protocol);
    text(vm, o, "deliveryType", "");
    text(vm, o, "renderBlockingStatus", "non-blocking");
    debug_assert!(r.tao_passed || (r.response_status == 0 && r.next_hop_protocol.is_empty()));
    for (key, v) in [("workerStart", 0.), ("redirectStart", r.redirect), ("redirectEnd", r.redirect), ("fetchStart", r.fetch_start),
        ("domainLookupStart", r.domain_lookup_start), ("domainLookupEnd", r.domain_lookup_end), ("connectStart", r.domain_lookup_end),
        ("connectEnd", r.connect_end), ("secureConnectionStart", r.secure_connection_start), ("requestStart", r.connect_end),
        ("responseStart", r.response_start), ("responseEnd", r.response_end), ("transferSize", r.transfer_size as f64),
        ("encodedBodySize", r.encoded_body_size as f64), ("decodedBodySize", r.decoded_body_size as f64),
        ("responseStatus", f64::from(r.response_status))] {
        num(vm, o, key, v);
    }
}

// Performance Timeline §4.3. Page-defined properties may shadow the
// prototype accessors without changing the values seen by observers.
const ENTRY_ATTRIBUTES: [(&str, makepad_js::NativeCallback); 5] = [
    ("name", entry_attribute::<0>), ("entryType", entry_attribute::<1>),
    ("startTime", entry_attribute::<2>), ("duration", entry_attribute::<3>),
    ("navigationId", entry_attribute::<4>),
];

fn entry_slots(vm: &mut Vm, name: &str, ty: &str, start: f64, duration: f64, navigation_id: u64, detail: JsValue) -> Vec<JsValue> {
    vec![vm.new_string(name), vm.new_string(ty), JsValue::number(start), JsValue::number(duration), JsValue::number(navigation_id as f64), detail]
}

fn entry_id(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(ObjId, HostClassId)> {
    let c = h.sub.wiz.perf.classes;
    t.as_obj().and_then(|o| vm.host_data(o).map(|(class, _)| (o, class)))
        .filter(|&(_, class)| class == c.entry || class == c.mark || class == c.measure)
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn entry_attribute<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    entry_id(vm, h, t)?;
    Ok(crate::js_host::internal(vm, t, I))
}

fn entry_object(vm: &mut Vm, h: &mut WebHost, rec: &PerfEntryRecord) -> JsValue {
    if let Some(entry) = rec.wrapper() { return entry; }
    let proto = match rec.kind {
        PerfEntryKind::Mark | PerfEntryKind::Measure => unreachable!("user timing entries are created with their wrappers"),
        PerfEntryKind::LargestText { .. } => "LargestContentfulPaint",
        PerfEntryKind::Paint => "PerformancePaintTiming", PerfEntryKind::LongTask => "PerformanceLongTaskTiming",
        PerfEntryKind::Resource(_) => "PerformanceResourceTiming", PerfEntryKind::Navigation(_) => "PerformanceNavigationTiming",
    };
    let proto = h.proto(vm, proto);
    let slots = entry_slots(vm, &rec.name, rec.entry_type(), rec.start_time, rec.duration, rec.navigation_id, JsValue::UNDEFINED);
    let o = vm.alloc_host_object(Some(proto), h.sub.wiz.perf.classes.entry, 0, slots);
    vm.temp_roots.push(JsValue::from_obj(o));
    match &rec.kind {
        PerfEntryKind::Mark | PerfEntryKind::Measure => {}
        PerfEntryKind::LongTask => { let a = vm.new_array(vec![]); field(vm, o, "attribution", JsValue::from_obj(a)); }
        PerfEntryKind::Paint => {}
        PerfEntryKind::LargestText { element, id, size } => {
            num(vm, o, "renderTime", rec.start_time);
            num(vm, o, "loadTime", 0.);
            num(vm, o, "size", *size as f64);
            text(vm, o, "id", id);
            text(vm, o, "url", "");
            let target = h.page.dom.resolve(*element).filter(|&n| h.page.dom.subtree_root(n) == h.page.doc)
                .map_or(JsValue::NULL, |n| h.wrap_node(vm, n));
            field(vm, o, "element", target);
        }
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
    rec.object.set(Some(o));
    vm.temp_roots.pop();
    JsValue::from_obj(o)
}

fn detail<const MEASURE: bool>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let classes = with_host(cx, |_, h| Ok(h.sub.wiz.perf.classes))?;
    let class = if MEASURE { classes.measure } else { classes.mark };
    if dyn_id(cx.vm, t, class).is_none() { return type_error(cx, "Illegal invocation"); }
    Ok(crate::js_host::internal(cx.vm, t, ENTRY_ATTRIBUTES.len()))
}

fn entry_array(vm: &mut Vm, h: &mut WebHost, realm: RealmId, records: &[Rc<PerfEntryRecord>]) -> JsValue {
    let mark = vm.temp_roots.len();
    // The observer may still have marks that were cleared from their timeline.
    vm.temp_roots.extend(records.iter().filter_map(|r| r.wrapper()));
    // Entries belong to the observed timeline. Web IDL creates the sequence
    // in the operation's realm even when another window's method was borrowed.
    let items = vm.in_realm(realm, |vm| records.iter().map(|r| {
        let v = entry_object(vm, h, r);
        vm.temp_roots.push(v);
        v
    }).collect());
    let array = vm.new_array(items);
    vm.temp_roots.truncate(mark);
    JsValue::from_obj(array)
}

fn matches(rec: &PerfEntryRecord, name: Option<&str>, ty: Option<&str>) -> bool {
    name.is_none_or(|n| n == rec.name) && ty.is_none_or(|t| t == rec.entry_type())
}

fn timeline(cx: &mut JsContext, t: JsValue, name: Option<&str>, ty: Option<&str>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    emit_lifecycle_entries(h);
    let realm = receiver_realm(vm, h, t);
    let entries = h.sub.wiz.perf.timelines.get(&realm).map_or(&[][..], |t| &t.entries);
    let mut records: Vec<Rc<PerfEntryRecord>> = entries.iter().filter(|r| r.entry_type() != LCP && matches(r, name, ty)).cloned().collect();
    if h.config.worker_scope.is_none() && ty.is_none_or(|t| t == "navigation") {
        let nav = if realm == TOP {
            (!h.sub.wiz.perf.nav_emitted).then(|| build_navigation_entry(h))
        } else { frame_navigation_entry(h, realm) };
        if let Some(nav) = nav.filter(|nav| matches(nav, name, ty)) { records.push(Rc::new(nav)); }
    }
    records.sort_by(|a, b| a.start_time.total_cmp(&b.start_time));
    Ok(entry_array(vm, h, realm, &records))
}

fn clear(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &'static str) -> JsResult<JsValue> {
    check_receiver(cx, t)?;
    let name = if arg(a, 0).is_undefined() || kind == "resource" { None } else { Some(cx.to_string(a[0])?) };
    let (vm, h) = host_parts(cx)?;
    let realm = receiver_realm(vm, h, t);
    let t = h.sub.wiz.perf.timelines.entry(realm).or_default();
    t.entries.retain(|e| e.entry_type() != kind || name.as_ref().is_some_and(|n| **n != *e.name));
    t.bytes = t.entries.iter().map(|r| r.bytes()).sum();
    if kind == "resource" { t.resource_count = 0; }
    Ok(JsValue::UNDEFINED)
}

fn list_entries(cx: &mut JsContext, t: JsValue, name: Option<&str>, ty: Option<&str>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    dyn_id(vm, t, h.sub.wiz.perf.classes.entry_list).ok_or_else(|| vm.type_error("Illegal invocation"))?;
    let all = crate::js_host::internal(vm, t, 0);
    let elements = all.as_obj().and_then(|o| vm.array_elements(o)).unwrap_or_default();
    let mut out = Vec::new();
    for &entry in elements {
        let read = |i| crate::js_host::internal(vm, entry, i).as_str_id().map(|s| vm.str_slice(s));
        if name.is_none_or(|n| read(0) == Some(n)) && ty.is_none_or(|k| read(1) == Some(k)) {
            out.push(entry);
        }
    }
    Ok(JsValue::from_obj(vm.new_array(out)))
}

fn to_json(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (src, class) = entry_id(vm, h, t)?;
    let out = vm.new_object();
    for (i, (name, _)) in ENTRY_ATTRIBUTES.iter().enumerate() {
        let value = crate::js_host::internal(vm, t, i);
        field(vm, out, name, value);
    }
    // Resource, navigation and long-task timing also expose their own fields.
    if class == h.sub.wiz.perf.classes.entry {
        for key in vm.own_keys(src) {
            if vm.atoms.is_symbol(key) || vm.own_flags(out, key).is_some() || key == vm.atoms.intern("element") { continue; }
            if let Some((makepad_js::object::SlotValue::Data(v), flags)) = vm.get_own(src, key) {
                if flags.enumerable() { vm.define_value(out, key, v, PropFlags::DEFAULT); }
            }
        }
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
            let mut records = std::mem::take(&mut o.buffer);
            if records.is_empty() { continue; }
            records.sort_by(|a, b| a.start_time.total_cmp(&b.start_time));
            let (obj, callback, timeline) = (JsValue::from_obj(o.obj), JsValue::from_obj(o.callback), o.realm);
            let dropped = std::mem::take(&mut o.report_drops).then(|| {
                self.host.sub.wiz.perf.timelines.get(&timeline).map_or(0, |t| {
                    t.dropped.iter().filter(|(ty, _)| o.types.contains(ty)).map(|(_, n)| *n).sum::<u64>()
                })
            });
            if !self.run_js_task(events, |cx| {
                cx.root(obj);
                cx.root(callback);
                let list = with_host(cx, |vm, h| {
                    // The list belongs to the callback's window.
                    let realm = callback.as_obj().map_or(vm.current_realm(), |f| vm.fn_realm_of(f));
                    vm.in_realm(realm, |vm| {
                        let entries = entry_array(vm, h, timeline, &records);
                        let class_id = h.sub.wiz.perf.classes.entry_list;
                        let proto = h.proto(vm, "PerformanceObserverEntryList");
                        vm.temp_roots.push(entries);
                        let options = vm.new_object();
                        if let Some(count) = dropped { num(vm, options, "droppedEntriesCount", count as f64); }
                        vm.temp_roots.push(JsValue::from_obj(options));
                        let list = vm.alloc_host_object(Some(proto), class_id, 0, vec![entries]);
                        vm.temp_roots.pop();
                        vm.temp_roots.pop();
                        Ok((JsValue::from_obj(list), JsValue::from_obj(options)))
                    })
                });
                list.and_then(|(list, options)| { cx.root(list); cx.root(options); cx.call(callback, obj, &[list, obj, options]) })
            }) { return; }
            if self.document != doc { return; }
        }
    }
}

/// Sample new layout, not timer turns or compositor-only frames. Input
/// ends candidate collection for the lifetime of the document.
pub(crate) fn record_text_paint(h: &mut WebHost) {
    if !h.config.enable_js || h.input.has_been_activated() || h.is_hidden(h.page.doc) || h.config.worker_scope.is_some() { return; }
    let Some((node, size)) = crate::observers_js::largest_text_block(h, h.sub.wiz.perf.largest_text) else { return };
    let Some(element) = h.page.dom.handle(node) else { return };
    let id = if h.page.dom.subtree_root(node) == h.page.doc {
        h.page.dom.get_attr(node, "id").unwrap_or("").to_owned()
    } else { String::new() };
    h.sub.wiz.perf.largest_text = size;
    queue_entry(h, TOP, PerfEntryRecord { name: String::new(), kind: PerfEntryKind::LargestText { element, id, size },
        navigation_id: navigation_id(h, TOP), object: Cell::new(None), start_time: h.clock.coarsened_now(), duration: 0. });
}

/// When the document first painted, in milliseconds since the time origin; none before it painted.
pub(crate) fn first_paint_ms(h: &mut WebHost) -> Option<f64> {
    emit_lifecycle_entries(h);
    h.sub.wiz.perf.first_paint_ms
}

/// The navigation entry once the document is complete, and the paint entries once it painted.
fn emit_lifecycle_entries(h: &mut WebHost) {
    if h.config.worker_scope.is_some() { return; }
    let now = h.clock.coarsened_now();
    if !h.sub.wiz.perf.paint_emitted && h.has_rendered_once {
        h.sub.wiz.perf.paint_emitted = true;
        h.sub.wiz.perf.first_paint_ms = Some(now);
        for name in ["first-paint", "first-contentful-paint"] {
            queue_entry(h, TOP, PerfEntryRecord { name: name.into(), kind: PerfEntryKind::Paint,
                navigation_id: navigation_id(h, TOP), object: Cell::new(None), start_time: now, duration: 0. });
        }
    }
    if !h.sub.wiz.perf.nav_emitted && h.ready_state == ReadyState::Complete && h.page.timing.load_end_ms.is_some() {
        h.sub.wiz.perf.nav_emitted = true;
        queue_entry(h, TOP, build_navigation_entry(h));
    }
}

/// The frame's navigation starts 7.5 ms into a page that began `eighths` of a millisecond, or a
/// network response, before or after a whole one.
#[test]
fn a_frames_time_origin_carries_the_fraction_of_its_pages() {
    use makepad_web_net::MockTransport;
    use makepad_web_types::Size;

    const N: f64 = 2e12;
    let child = RealmId(9);
    for (eighths, total_us) in (0..8).map(|n| (n, 0)).chain((0..200).map(|n| (n % 8, 82_000 + n * 7))) {
        let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), MockTransport::default());
        let h = &mut page.host;
        let lead = f64::from(total_us) / 1000.0;
        let began = N + f64::from(eighths) / 8.0 - lead;
        h.clock.start_after(N + f64::from(eighths) / 8.0);
        h.page.timing.net_timing = Some(NetTiming { total_us, ..Default::default() });
        h.clock.set_nav_lead_ms(lead);
        init_navigation(h, NavDocMeta::default());
        assert_eq!(time_origin(h, TOP), began.floor(), "{eighths}/8, {lead} ms");
        let fraction = began.fract();
        assert!(now_in(h, TOP) >= lead + fraction - 0.25, "the clock runs from its origin");

        // Read from the clock 7.5 ms after the navigation began: 0.75 + 7.5 is in the ninth one.
        h.sub.wiz.perf.add_window(1, child, fraction + 7.5);
        assert_eq!(time_origin(h, child), (began + 7.5).floor(), "{eighths}/8, {lead} ms");
        h.clock.advance(std::time::Duration::from_micros(7500));
        assert!(now_in(h, child) >= 0.0);
        assert_eq!(time_origin(h, child) + now_in(h, child), time_origin(h, TOP) + now_in(h, TOP));
        assert_eq!(legacy_times(h, child)[0], time_origin(h, child));
        assert!(time_origin(h, child) <= h.clock.date_now().floor());
    }
}

#[test]
fn resource_timing_scales_phases_and_hides_withheld_redirects() {
    use crate::fetch_worker::ResourceKind;
    use makepad_web_net::MockTransport;
    use makepad_web_types::Size;

    let config = crate::RuntimeConfig { deterministic_clock: true, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, MockTransport::default());
    let h = &mut page.host;
    let start = Url::parse("https://cdn.test/start").unwrap();
    let end = Url::parse("https://other.test/style").unwrap();
    let mut net = FetchTelemetry::begin("GET", ResourceKind::Stylesheet { slot: 0, depth: 0 });
    net.timing = NetTiming {
        dns_us: 1000, tcp_us: 2000, tls_us: 3000, ttfb_us: 4000, download_us: 10000,
        protocol: HttpProtocol::Http2, transfer_bytes: 180, ..Default::default()
    };
    net.redirect_count = 1;
    net.response_headers.push(("Timing-Allow-Origin".into(), "*".into()));
    net.status = Some(200);
    net.decoded_bytes = 145;
    let record = |h: &mut WebHost, telemetry: &FetchTelemetry| {
        record_resource_from_net(h, ResourceNetSample {
            initiator_type: "link", requested_url: &start, final_url: &end, same_origin_chain: false, telemetry,
        });
        let rec = h.sub.wiz.perf.timelines[&TOP].entries.last().unwrap();
        assert_eq!(rec.name, "https://cdn.test/start");
        let PerfEntryKind::Resource(data) = &rec.kind else { panic!("resource entry") };
        data.clone()
    };
    h.clock.advance(std::time::Duration::from_millis(10));
    let scaled = record(h, &net);
    assert_eq!((scaled.domain_lookup_end, scaled.secure_connection_start, scaled.connect_end), (0.5, 1.5, 3.));
    assert_eq!((scaled.response_start, scaled.response_end, scaled.next_hop_protocol), (5., 10., "h2"));
    assert_eq!((scaled.transfer_size, scaled.encoded_body_size, scaled.decoded_body_size), (180, 145, 145));
    h.clock.advance(std::time::Duration::from_millis(20));
    net.timing.connection_reused = true;
    let reused = record(h, &net);
    assert_eq!((reused.redirect, reused.secure_connection_start, reused.response_start), (10., 0., 20.));
    net.timing_allow_failed = true;
    let hidden = record(h, &net);
    assert_eq!((hidden.fetch_start, hidden.response_end), (10., 30.));
    assert_eq!((hidden.redirect, hidden.response_start, hidden.next_hop_protocol), (0., 0., ""));
    assert_eq!((hidden.transfer_size, hidden.decoded_body_size, hidden.response_status), (0, 0, 0));
}
