//! The browser's identity as script sees it: `navigator` (a desktop Chrome, a Safari on a Mac or
//! this browser itself, as the wire profile and the user agent say, with its built-in PDF viewer's `plugins` and `mimeTypes`),
//! Chrome's `navigator.userAgentData` and `window.chrome`, `navigator.sendBeacon`,
//! `window.opener`.
//!
//! Cost: install-time objects. `chrome.loadTimes()` and
//! `chrome.csi()` build one small object per call.
#![forbid(unsafe_code)]

use crate::blob_js;
use crate::fetch_js::Capability;
use crate::fetch_worker::BeaconJob;
use crate::js_host::{accessor, arg, field, internal, method, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal};
use crate::platform_js::{interface, strings};
use crate::WireProfile;
use makepad_js::error::JsResult;
use makepad_js::object::PropFlags;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_net::{RequestMode, UaClientHints, Url};

/// The five PDF viewer plugins every current desktop browser lists when it shows PDFs
/// itself (HTML §8.9.1.6 "PDF viewer plugins"), each for the two PDF types.
const PDF_PLUGINS: [&str; 5] = ["PDF Viewer", "Chrome PDF Viewer", "Chromium PDF Viewer", "Microsoft Edge PDF Viewer", "WebKit built-in PDF"];
const PDF_TYPES: [&str; 2] = ["application/pdf", "text/pdf"];

/// Traced slots of a secure Navigator. A frame clones the pristine navigator,
/// including its own UA data object, before any battery promise is created.
const UA_DATA: usize = 0;
const BATTERY_PROMISE: usize = 1;
pub(crate) const CREDENTIALS: usize = 2;

/// An array-like `PluginArray` / `MimeTypeArray` / `Plugin`: indexed and named entries,
/// `length`, `item()` and `namedItem()`.
fn array_like(vm: &mut Vm, proto: ObjId, entries: &[(String, JsValue)]) -> ObjId {
    let obj = vm.alloc_ordinary(Some(proto));
    for (i, (name, value)) in entries.iter().enumerate() {
        let key = vm.atoms.intern(&i.to_string());
        vm.define_value(obj, key, *value, PropFlags::DEFAULT);
        let named = vm.atoms.intern(name);
        vm.define_value(obj, named, *value, PropFlags::HIDDEN);
    }
    let length = vm.atoms.intern("length");
    vm.define_value(obj, length, JsValue::number(entries.len() as f64), PropFlags::HIDDEN);
    obj
}

fn collection_proto(vm: &mut Vm, name: &str) -> ObjId {
    let proto = interface(vm, name);
    method(vm, proto, "item", 1, |cx, t, a| {
        let index = cx.to_number(arg(a, 0))?;
        let key = if index.is_finite() && index >= 0.0 { (index as u64).to_string() } else { return Ok(JsValue::NULL) };
        let v = prop(cx, t, &key)?;
        Ok(if v.is_undefined() { JsValue::NULL } else { v })
    });
    method(vm, proto, "namedItem", 1, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?.to_string();
        let length = prop(cx, t, "length")?.as_number().unwrap_or(0.0) as usize;
        for i in 0..length {
            let entry = prop(cx, t, &i.to_string())?;
            let key = if prop(cx, entry, "type")?.is_undefined() { "name" } else { "type" };
            let value = prop(cx, entry, key)?;
            if cx.to_string(value)?.to_string() == name { return Ok(entry); }
        }
        Ok(JsValue::NULL)
    });
    proto
}

fn install_pdf_plugins(vm: &mut Vm, h: &mut WebHost) {
    let mark = vm.temp_roots.len();
    let (plugin_array, plugin, mime_array, mime) =
        (collection_proto(vm, "PluginArray"), collection_proto(vm, "Plugin"), collection_proto(vm, "MimeTypeArray"), interface(vm, "MimeType"));
    method(vm, plugin_array, "refresh", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    let mime_objs: Vec<ObjId> = PDF_TYPES.iter().map(|&ty| {
        let m = vm.alloc_ordinary(Some(mime));
        vm.temp_roots.push(JsValue::from_obj(m));
        strings(vm, m, &[("type", ty), ("suffixes", "pdf"), ("description", "Portable Document Format")]);
        m
    }).collect();
    let mut plugins = Vec::new();
    for name in PDF_PLUGINS {
        let types: Vec<(String, JsValue)> = PDF_TYPES.iter().zip(&mime_objs).map(|(t, &m)| (t.to_string(), JsValue::from_obj(m))).collect();
        let p = array_like(vm, plugin, &types);
        vm.temp_roots.push(JsValue::from_obj(p));
        strings(vm, p, &[("name", name), ("filename", "internal-pdf-viewer"), ("description", "Portable Document Format")]);
        plugins.push((name.to_string(), JsValue::from_obj(p)));
    }
    // Each MIME type names the first plugin as the one that handles it.
    for &m in &mime_objs { field(vm, m, "enabledPlugin", plugins[0].1); }
    let list = array_like(vm, plugin_array, &plugins);
    navigator_getter(vm, h, "plugins", JsValue::from_obj(list));
    let types: Vec<(String, JsValue)> = PDF_TYPES.iter().zip(&mime_objs).map(|(t, &m)| (t.to_string(), JsValue::from_obj(m))).collect();
    let list = array_like(vm, mime_array, &types);
    navigator_getter(vm, h, "mimeTypes", JsValue::from_obj(list));
    vm.temp_roots.truncate(mark);
}

/// `navigator.connection` (Network Information): a fast wired link that saves no data.
fn install_connection(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "NetworkInformation", "EventTarget", illegal);
    macro_rules! readonly {
        ($($key:literal => $value:expr),*) => { $(accessor(vm, proto, $key, Some(|cx, t, _| {
            let (vm, h) = host_parts(cx)?;
            if !t.as_obj().and_then(|o| vm.object_proto(o)).is_some_and(|p| h.is_proto_any_realm("NetworkInformation", p)) {
                return Err(vm.type_error("Illegal invocation"));
            }
            Ok($value(vm))
        }), None);)* };
    }
    readonly!("effectiveType" => |vm: &mut Vm| vm.new_string(UaClientHints::EFFECTIVE_TYPE), "type" => |vm: &mut Vm| vm.new_string("wifi"),
        "downlink" => |_: &mut Vm| JsValue::number(UaClientHints::DOWNLINK_MBPS.into()), "rtt" => |_: &mut Vm| JsValue::number(UaClientHints::RTT_MS.into()),
        "downlinkMax" => |_: &mut Vm| JsValue::number(f64::INFINITY), "saveData" => |_: &mut Vm| JsValue::FALSE);
    crate::events_js::event_handlers!(vm, proto; "change");
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let connection = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, Vec::new());
    navigator_getter(vm, h, "connection", connection);
}

/// Battery Status §6: when the platform supplies no readings, report a full battery
/// on external power with no estimate of the time remaining on battery.
fn install_battery(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "BatteryManager", "EventTarget", illegal);
    macro_rules! reading {
        ($key:literal, $name:literal, $value:expr) => {
            accessor(vm, proto, $key, Some(|cx, t, _| with_host(cx, |vm, h| {
                h.receiver_id(vm, t, HostClass::EventTargetObj)?;
                if !t.as_obj().and_then(|o| vm.object_proto(o)).is_some_and(|p| h.is_proto_any_realm("BatteryManager", p)) {
                    return Err(vm.type_error("Illegal invocation"));
                }
                Ok($value)
            })), None);
            crate::events_js::event_handlers!(vm, proto; $name);
        }
    }
    reading!("charging", "chargingchange", JsValue::TRUE);
    reading!("chargingTime", "chargingtimechange", JsValue::number(0.));
    reading!("dischargingTime", "dischargingtimechange", JsValue::number(f64::INFINITY));
    reading!("level", "levelchange", JsValue::number(1.));
    method(vm, h.bootstrap_root_proto("Navigator"), "getBattery", 0, get_battery);
}

fn get_battery(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    enum BatteryRequest { Return(JsValue), Create(ObjId, NodeId) }
    let owner = with_host(cx, |vm, h| {
        let doc = navigator_doc(vm, h, t)?;
        if !h.is_active_doc(doc) { return Ok(BatteryRequest::Return(JsValue::UNDEFINED)); }
        if !h.policy_allows(doc, "battery") {
            return Err(h.dom_exception(vm, "NotAllowedError", "Battery status is disabled by Permissions Policy"));
        }
        let nav = t.as_obj().unwrap();
        let promise = internal(vm, t, BATTERY_PROMISE);
        if !promise.is_undefined() { return Ok(BatteryRequest::Return(promise)); }
        Ok(BatteryRequest::Create(nav, doc))
    });
    let (nav, doc) = match owner {
        Ok(BatteryRequest::Return(value)) => return Ok(value),
        Ok(BatteryRequest::Create(nav, doc)) => (nav, doc),
        Err(e) => return Capability::from_result(cx, Err(e)),
    };
    let cap = Capability::new(cx)?;
    let result = with_host(cx, |vm, h| {
        vm.host_internal_mut(nav).unwrap()[BATTERY_PROMISE] = cap.value();
        let id = h.fresh_id();
        h.host_event_targets.insert(id, Vec::new());
        h.events.target_owner_frame.insert(id, doc);
        let proto = h.proto_for_realm(h.doc_realm_id(doc), "BatteryManager");
        Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, vec![]))
    });
    cap.settle(cx, result)
}

/// `navigator.userActivation` (HTML §6.4.4): whether the user has just acted on the page, and
/// whether they ever have.
fn install_user_activation(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "UserActivation", "", illegal);
    macro_rules! readonly {
        ($($key:literal => $value:expr),*) => { $(accessor(vm, proto, $key, Some(|cx, t, _| {
            let (vm, h) = host_parts(cx)?;
            if !t.as_obj().and_then(|o| vm.object_proto(o)).is_some_and(|p| h.is_proto_any_realm("UserActivation", p)) {
                return Err(vm.type_error("Illegal invocation"));
            }
            Ok(JsValue::from_bool($value(h)))
        }), None);)* };
    }
    readonly!("hasBeenActive" => |h: &WebHost| h.input.has_been_activated(),
        "isActive" => |h: &WebHost| h.input.has_transient_activation(h.clock.now()));
    let activation = vm.alloc_ordinary(Some(proto));
    navigator_getter(vm, h, "userActivation", JsValue::from_obj(activation));
}

/// The hints `getHighEntropyValues()` knows, besides the low-entropy `brands`, `mobile` and
/// `platform` it always returns.
const HIGH_ENTROPY_HINTS: [&str; 8] =
    ["architecture", "bitness", "formFactors", "fullVersionList", "model", "platformVersion", "uaFullVersion", "wow64"];

/// `navigator.userAgentData` (User-Agent Client Hints §3): the same brands, platform and device
/// values the profile's `Sec-CH-UA*` headers carry. Chrome shows it to secure contexts only.
fn install_ua_data(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "NavigatorUAData", "", illegal);
    accessor(vm, proto, "brands", Some(|cx, t, _| {
        let (hints, _) = ua_hints(cx, t)?;
        Ok(JsValue::from_obj(brand_list(cx.vm, hints.ua_brands(), true)))
    }), None);
    accessor(vm, proto, "mobile", Some(|cx, t, _| Ok(JsValue::from_bool(ua_hints(cx, t)?.0.ua_mobile))), None);
    accessor(vm, proto, "platform", Some(|cx, t, _| {
        let platform = ua_hints(cx, t)?.0.ua_platform;
        Ok(cx.vm.new_string(platform))
    }), None);
    method(vm, proto, "getHighEntropyValues", 1, high_entropy_values);
    method(vm, proto, "toJSON", 0, |cx, t, _| {
        let (hints, _) = ua_hints(cx, t)?;
        Ok(JsValue::from_obj(ua_values(cx.vm, &hints, &[])))
    });
    let owner = h.navigator_obj.unwrap();
    let class = vm.register_host_class("NavigatorUAData");
    let data = vm.alloc_host_object(Some(proto), class, 0, vec![JsValue::from_obj(owner)]);
    vm.host_internal_mut(owner).unwrap().extend([JsValue::from_obj(data), JsValue::UNDEFINED]);
    accessor(vm, h.bootstrap_root_proto("Navigator"), "userAgentData", Some(|cx, t, _| with_host(cx, |vm, h| {
        navigator_doc(vm, h, t)?;
        Ok(internal(vm, t, UA_DATA))
    })), None);
}

/// The profile's client hints, once `this` is checked to be a `NavigatorUAData`.
fn ua_hints(cx: &mut JsContext, this: JsValue) -> JsResult<(UaClientHints, NodeId)> {
    let (vm, h) = host_parts(cx)?;
    let Some(obj) = this.as_obj() else { return Err(vm.type_error("Illegal invocation")) };
    let owner = internal(vm, this, 0);
    let doc = navigator_doc(vm, h, owner)?;
    if internal(vm, owner, UA_DATA).as_obj() != Some(obj) { return Err(vm.type_error("Illegal invocation")); }
    let hints = h.config.client_profile().ua_client_hints.ok_or_else(|| vm.type_error("Illegal invocation"))?;
    Ok((hints, doc))
}

/// `NavigatorUABrandVersion` dictionaries, as a frozen array for the `brands` attribute.
fn brand_list(vm: &mut Vm, brands: Vec<(&str, &str)>, frozen: bool) -> ObjId {
    let items = brands.into_iter().map(|(brand, version)| {
        let item = vm.new_object();
        strings(vm, item, &[("brand", brand), ("version", version)]);
        JsValue::from_obj(item)
    }).collect();
    let list = vm.new_array(items);
    if frozen { vm.freeze_object(list); }
    list
}

/// A `UADataValues` dictionary with the low-entropy members and the known hints of `asked`; its
/// members are in lexicographic order, as a WebIDL dictionary converts them.
fn ua_values(vm: &mut Vm, hints: &UaClientHints, asked: &[String]) -> ObjId {
    let values = vm.new_object();
    let wants = |name: &str| asked.iter().any(|a| a == name);
    for name in ["architecture", "bitness", "brands", "formFactors", "fullVersionList", "mobile", "model", "platform",
        "platformVersion", "uaFullVersion", "wow64"] {
        let value = match name {
            "brands" => JsValue::from_obj(brand_list(vm, hints.ua_brands(), false)),
            "mobile" => JsValue::from_bool(hints.ua_mobile),
            "platform" => vm.new_string(hints.ua_platform),
            _ if !wants(name) => continue,
            "architecture" => vm.new_string(hints.ua_arch),
            "bitness" => vm.new_string(hints.ua_bitness),
            "formFactors" => {
                let items = hints.ua_form_factors.iter().map(|f| vm.new_string(f)).collect();
                JsValue::from_obj(vm.new_array(items))
            }
            "fullVersionList" => JsValue::from_obj(brand_list(vm, hints.ua_full_version_list(), false)),
            "model" => vm.new_string(hints.ua_model),
            "platformVersion" => vm.new_string(hints.ua_platform_version),
            "uaFullVersion" => vm.new_string(&hints.ua_full_version),
            _ => JsValue::from_bool(hints.ua_wow64),
        };
        field(vm, values, name, value);
    }
    values
}

/// `getHighEntropyValues(hints)`: a promise of the low-entropy values and the asked-for hints.
fn high_entropy_values(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        let (hints, doc) = ua_hints(cx, t)?;
        let Some(list) = cx.iterable_to_list(arg(a, 0))? else {
            return Err(cx.vm.type_error("getHighEntropyValues: the hints are not a sequence"));
        };
        let mut asked = Vec::new();
        for item in list {
            let name = cx.to_string(item)?.to_string();
            if HIGH_ENTROPY_HINTS.contains(&name.as_str()) && !asked.contains(&name) { asked.push(name); }
        }
        let allowed = with_host(cx, |_, h| Ok(h.policy_allows(doc, "ch-ua-high-entropy-values")))?;
        if !allowed { asked.clear(); }
        Ok(JsValue::from_obj(ua_values(cx.vm, &hints, &asked)))
    })
}

/// `window.chrome` as Chrome shows it to a page no extension talks to: `loadTimes()`, `csi()`
/// and `app`, and no `runtime`.
fn install_chrome(vm: &mut Vm) {
    let chrome = vm.new_object();
    method(vm, chrome, "loadTimes", 0, load_times);
    method(vm, chrome, "csi", 0, csi);
    let app = vm.new_object();
    field(vm, app, "isInstalled", JsValue::FALSE);
    for (name, states) in [
        ("InstallState", [("DISABLED", "disabled"), ("INSTALLED", "installed"), ("NOT_INSTALLED", "not_installed")]),
        ("RunningState", [("CANNOT_RUN", "cannot_run"), ("READY_TO_RUN", "ready_to_run"), ("RUNNING", "running")]),
    ] {
        let state = vm.new_object();
        strings(vm, state, &states);
        field(vm, app, name, JsValue::from_obj(state));
    }
    method(vm, app, "getDetails", 0, |_, _, _| Ok(JsValue::NULL));
    method(vm, app, "getIsInstalled", 0, |_, _, _| Ok(JsValue::FALSE));
    method(vm, app, "runningState", 0, |cx, _, _| Ok(cx.vm.new_string("cannot_run")));
    field(vm, chrome, "app", JsValue::from_obj(app));
    field(vm, vm.global, "chrome", JsValue::from_obj(chrome));
}

/// This document's navigation start and load milestones, in epoch milliseconds (0 when not
/// reached), and the protocol its response came over.
fn load_milestones(cx: &mut JsContext) -> JsResult<(f64, [f64; 3], makepad_web_net::HttpProtocol)> {
    with_host(cx, |_, h| {
        let start = h.clock.time_origin_ms();
        let marks = h.page.timing;
        let nt = marks.net_timing.unwrap_or_default();
        let at = |offset: Option<f64>| offset.map_or(0.0, |offset| start + offset);
        let commit = start + crate::perf_observer_js::net_lead_ms(&nt);
        Ok((start, [commit, at(marks.dcl_end_ms), at(marks.load_end_ms)], nt.protocol))
    })
}

/// `chrome.loadTimes()`: the legacy load timings, in seconds since the epoch.
fn load_times(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    use makepad_web_net::HttpProtocol;
    let (start, [commit, dcl, load], protocol) = load_milestones(cx)?;
    let paint = with_host(cx, |_, h| Ok(crate::perf_observer_js::first_paint_ms(h)))?.map_or(0.0, |ms| start + ms);
    let times = cx.vm.new_object();
    for (key, ms) in [("requestTime", start), ("startLoadTime", start), ("commitLoadTime", commit),
        ("finishDocumentLoadTime", dcl), ("finishLoadTime", load), ("firstPaintTime", paint), ("firstPaintAfterLoadTime", 0.0)] {
        field(cx.vm, times, key, JsValue::number(ms / 1000.0));
    }
    let (spdy, alpn) = match protocol {
        HttpProtocol::Http2 => (true, "h2"),
        HttpProtocol::Http3 => (true, "h3"),
        HttpProtocol::Http10 | HttpProtocol::Http11 => (false, "http/1.1"),
        HttpProtocol::Unknown | HttpProtocol::Local => (false, "unknown"),
    };
    let navigation = cx.vm.new_string("Other");
    field(cx.vm, times, "navigationType", navigation);
    field(cx.vm, times, "wasFetchedViaSpdy", JsValue::from_bool(spdy));
    field(cx.vm, times, "wasNpnNegotiated", JsValue::from_bool(spdy));
    let negotiated = cx.vm.new_string(if spdy { alpn } else { "" });
    field(cx.vm, times, "npnNegotiatedProtocol", negotiated);
    field(cx.vm, times, "wasAlternateProtocolAvailable", JsValue::FALSE);
    let info = cx.vm.new_string(alpn);
    field(cx.vm, times, "connectionInfo", info);
    Ok(JsValue::from_obj(times))
}

/// `chrome.csi()`: navigation start and load end in epoch milliseconds, and the time since
/// the start.
fn csi(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (start, [_, _, load], _) = load_milestones(cx)?;
    let now = with_host(cx, |_, h| Ok(h.clock.date_now()))?;
    let timings = cx.vm.new_object();
    field(cx.vm, timings, "startE", JsValue::number(start.round()));
    field(cx.vm, timings, "onloadT", JsValue::number(load.round()));
    field(cx.vm, timings, "pageT", JsValue::number(now - start));
    field(cx.vm, timings, "tran", JsValue::number(15.0));
    Ok(JsValue::from_obj(timings))
}

/// The language tags of an `Accept-Language` value, best first.
pub(crate) fn languages(accept_language: &str) -> Vec<&str> {
    let mut tags: Vec<_> = accept_language.split(',').filter_map(|t| t.split(';').next())
        .map(str::trim).filter(|t| !t.is_empty() && *t != "*").collect();
    if tags.is_empty() { tags.push("en-US"); }
    tags
}


/// The frozen `navigator.languages` array, made in the current realm.
fn language_array(vm: &mut Vm, languages: &[&str]) -> ObjId {
    let tags = languages.iter().map(|l| vm.new_string(l)).collect();
    let tags = vm.new_array(tags);
    vm.freeze_object(tags);
    tags
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    install_navigator(vm, h);
    crate::webmcp_js::install(vm, h);
    crate::webnn_js::install(vm, h);
}

const NAV_GETTERS: [makepad_js::NativeCallback; 36] = [
    nav_slot::<0>, nav_slot::<1>, nav_slot::<2>, nav_slot::<3>,
    nav_slot::<4>, nav_slot::<5>, nav_slot::<6>, nav_slot::<7>,
    nav_slot::<8>, nav_slot::<9>, nav_slot::<10>, nav_slot::<11>,
    nav_slot::<12>, nav_slot::<13>, nav_slot::<14>, nav_slot::<15>,
    nav_slot::<16>, nav_slot::<17>, nav_slot::<18>, nav_slot::<19>,
    nav_slot::<20>, nav_slot::<21>, nav_slot::<22>, nav_slot::<23>,
    nav_slot::<24>, nav_slot::<25>, nav_slot::<26>, nav_slot::<27>,
    nav_slot::<28>, nav_slot::<29>, nav_slot::<30>, nav_slot::<31>,
    nav_slot::<32>, nav_slot::<33>, nav_slot::<34>, nav_slot::<35>,
];

/// A borrowed Navigator method still uses the document that owns its receiver.
pub(crate) fn navigator_doc(vm: &mut Vm, h: &WebHost, this: JsValue) -> JsResult<NodeId> {
    let Some(obj) = this.as_obj() else { return Err(vm.type_error("Illegal invocation")) };
    if h.navigator_obj == Some(obj) { return Ok(h.page.doc); }
    if vm.host_data(obj).is_none() || vm.host_data(obj) != h.navigator_obj.and_then(|nav| vm.host_data(nav)) {
        return Err(vm.type_error("Illegal invocation"));
    }
    let current = crate::frame_proxy::current_frame_realm(vm, h);
    let mut owns = |r: &crate::frame_proxy::IsolatedRealm| {
        crate::window_attributes::value(vm, h, r.base_global, "navigator").and_then(|v| v.as_obj()) == Some(obj)
    };
    if let Some(r) = current.filter(|r| owns(r)).or_else(|| h.frames.isolated_realms.values().find(|r| owns(r))) {
        return Ok(r.doc);
    }
    Err(vm.type_error("Illegal invocation"))
}

fn nav_slot<const I: usize>(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let doc = navigator_doc(vm, h, this)?;
    let own = h.frames.isolated_realms.get(&h.doc_realm_id(doc)).and_then(|r| r.nav_slots.get(I).copied());
    Ok(own.unwrap_or(h.nav_slots[I]))
}

pub(crate) fn navigator_getter(vm: &mut Vm, h: &mut WebHost, name: &str, value: JsValue) {
    let getter = NAV_GETTERS[h.nav_slots.len()];
    h.nav_slots.push(value);
    accessor(vm, h.bootstrap_root_proto("Navigator"), name, Some(getter), None);
}

/// `navigator.hardwareConcurrency`: this machine's processors, as [`coarse_processors`] tells them.
/// A page on a deterministic clock is told the same on every machine.
fn hardware_concurrency(config: &crate::RuntimeConfig) -> u8 {
    if config.deterministic_clock { return 8; }
    static COUNT: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *COUNT.get_or_init(|| coarse_processors(std::thread::available_parallelism().map_or(1, |n| n.get())))
}

/// The largest common processor count that is no more than `count`, from 2 to 16: a page sizes
/// its worker pool by it, and an unusual count would single a machine out.
fn coarse_processors(count: usize) -> u8 {
    [16, 12, 8, 6, 4].into_iter().find(|&n| usize::from(n) <= count).unwrap_or(2)
}

fn install_navigator(vm: &mut Vm, h: &mut WebHost) {
    let worker = h.config.worker_scope.is_some();
    let name = if worker { "WorkerNavigator" } else { "Navigator" };
    let proto = interface(vm, name);
    h.install_proto("Navigator", proto);
    let class = vm.register_host_class(name);
    let navigator = vm.alloc_host_object(Some(proto), class, 0, vec![]);
    h.navigator_obj = Some(navigator);
    field(vm, vm.global, "navigator", JsValue::from_obj(navigator));
    let profile = h.config.client_profile();
    let ua = profile.user_agent.as_str();
    let chromium = h.config.wire_profile == WireProfile::ChromiumMacOs;
    let accept_language = h.config.accept_language.clone();
    let langs = languages(&accept_language);
    for (name, value) in [
        ("userAgent", ua), ("appVersion", ua.strip_prefix("Mozilla/").unwrap_or(ua)),
        ("vendor", profile.navigator_vendor()), ("vendorSub", ""), ("platform", profile.navigator_platform()), ("appName", "Netscape"),
        ("appCodeName", "Mozilla"), ("product", "Gecko"), ("productSub", "20030107"),
        ("language", langs[0]),
    ] {
        let value = vm.new_string(value);
        navigator_getter(vm, h, name, value);
    }
    let tags = language_array(vm, &langs);
    navigator_getter(vm, h, "languages", JsValue::from_obj(tags));
    for (key, on) in [("cookieEnabled", true), ("onLine", true), ("webdriver", false), ("pdfViewerEnabled", true)] {
        navigator_getter(vm, h, key, JsValue::from_bool(on));
    }
    navigator_getter(vm, h, "maxTouchPoints", JsValue::number(0.));
    navigator_getter(vm, h, "hardwareConcurrency", JsValue::number(hardware_concurrency(&h.config).into()));
    if chromium {
        install_connection(vm, h);
        if h.config.worker_scope.as_ref().map_or_else(|| crate::locks_js::secure_context(h), |w| w.secure_context) {
            navigator_getter(vm, h, "deviceMemory", JsValue::number(UaClientHints::DEVICE_MEMORY.into()));
            install_ua_data(vm, h);
            if !worker { install_battery(vm, h); }
        }
        if !worker && !profile.is_only_makepad() { install_chrome(vm); }
    }
    if worker { return; }
    crate::webauthn_js::install(vm, h);
    install_pdf_plugins(vm, h);
    install_user_activation(vm, h);
    method(vm, proto, "javaEnabled", 0, |cx, t, _| with_host(cx, |vm, h| {
        navigator_doc(vm, h, t)?;
        Ok(JsValue::FALSE)
    }));
    method(vm, proto, "sendBeacon", 1, send_beacon);
    // A tab the user opened has no opener; the realm of a child frame copies this too.
    field(vm, vm.global, "opener", JsValue::NULL);
}

/// `navigator.sendBeacon`: queues a POST that outlives the document; false
/// for a URL that is not http(s) or a body over 64 KiB.
fn send_beacon(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("sendBeacon: 1 argument required")); }
    let text = cx.to_string(arg(a, 0))?;
    let mut headers = Vec::new();
    let (body, _) = blob_js::body_from_js(cx, arg(a, 1), &mut headers)?;
    let (vm, h) = host_parts(cx)?;
    let doc = navigator_doc(vm, h, this)?;
    let mut url = Url::parse_with_base(&text, &h.document_base(doc)).map_err(|_| vm.type_error("Invalid URL"))?;
    if !matches!(url.scheme(), "http" | "https") || body.len() > 65_536 {
        return Ok(JsValue::FALSE);
    }
    let essence = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
    let safelisted = essence.as_deref().is_none_or(|e| {
        matches!(e, "text/plain" | "application/x-www-form-urlencoded" | "multipart/form-data")
    });
    h.settle_meta_policies(doc);
    h.upgrade_insecure(doc, &mut url);
    let check = crate::csp::Request::new(&url, crate::csp::Destination::Connect);
    // To script a refused beacon is one that the network lost.
    if !h.csp_allows_request(doc, &check, Some(vm)) { return Ok(JsValue::TRUE); }
    let redirects = h.csp(doc).map(|csp| crate::csp::RedirectCheck::new(csp, &check));
    let mut request = BeaconJob {
        url, origin: h.document_origin(doc), referrer: h.document_referrer_url(doc),
        referrer_policy: h.document_referrer_policy(doc), headers, body,
        mode: if safelisted { RequestMode::NoCors } else { RequestMode::Cors },
    }.into_request();
    request.redirects = redirects;
    Ok(JsValue::from_bool(h.worker.submit_lasting(request)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn processors_are_told_in_common_steps() {
        let told = [0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 24, 128].map(super::coarse_processors);
        assert_eq!(told, [2, 2, 2, 2, 4, 4, 6, 6, 8, 8, 12, 12, 16, 16, 16]);
    }

    #[test]
    fn the_profile_setting_picks_the_user_agent() {
        let default = Some(makepad_web_net::BROWSER_USER_AGENT.to_string());
        assert_eq!([None, Some("")].map(crate::user_agent_of), [default.clone(), default]);
        assert_eq!(crate::user_agent_of(Some("chromium")).as_deref(), Some(makepad_web_net::CHROMIUM_USER_AGENT));
        assert_eq!(crate::user_agent_of(Some("makepad")), Some(makepad_web_net::ClientProfile::makepad().user_agent));
        assert_eq!(crate::user_agent_of(Some("firefox")), None);
    }
}
