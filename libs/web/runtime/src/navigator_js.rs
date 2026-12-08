//! The browser's identity as script sees it: `navigator` (a desktop Safari 18.3 on a
//! Mac, with its built-in PDF viewer's `plugins` and `mimeTypes`), `navigator.sendBeacon`,
//! `window.opener`, `performance.timing` and the fallback `Intl.DateTimeFormat`.
//!
//! Cost: install-time objects; `performance.timing` builds one small object per read.
#![forbid(unsafe_code)]

use crate::blob_js;
use crate::fetch_worker::BeaconJob;
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, WebHost};
use crate::platform_js::{interface, strings};
use crate::WireProfile;
use makepad_js::error::JsResult;
use makepad_js::object::{ObjectKind, PropFlags};
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId};
use makepad_web_net::{RequestMode, Url};

/// The five PDF viewer plugins every current desktop browser lists when it shows PDFs
/// itself (HTML §8.9.1.6 "PDF viewer plugins"), each for the two PDF types.
const PDF_PLUGINS: [&str; 5] = ["PDF Viewer", "Chrome PDF Viewer", "Chromium PDF Viewer", "Microsoft Edge PDF Viewer", "WebKit built-in PDF"];
const PDF_TYPES: [&str; 2] = ["application/pdf", "text/pdf"];

/// An array-like `PluginArray` / `MimeTypeArray` / `Plugin`: indexed and named entries,
/// `length`, `item()` and `namedItem()`.
fn array_like(vm: &mut Vm, proto: ObjId, entries: &[(String, JsValue)]) -> ObjId {
    let obj = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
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
        let m = vm.alloc_object(Some(mime), ObjectKind::Ordinary);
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
    let proto = interface(vm, "NetworkInformation");
    let connection = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    strings(vm, connection, &[("effectiveType", "4g"), ("type", "wifi")]);
    for (key, value) in [("downlink", 10.0), ("rtt", 50.0), ("downlinkMax", f64::INFINITY)] {
        field(vm, connection, key, JsValue::number(value));
    }
    field(vm, connection, "saveData", JsValue::FALSE);
    field(vm, connection, "onchange", JsValue::NULL);
    navigator_getter(vm, h, "connection", JsValue::from_obj(connection));
}

/// `performance.timing` (Navigation Timing 1): the milestones of this document's load as
/// epoch milliseconds, in order, starting at `timeOrigin`; a milestone not reached yet is 0.
fn install_timing(vm: &mut Vm, h: &WebHost) {
    let Some(&perf) = h.protos.get("Performance") else { return };
    accessor(vm, perf, "timing", Some(|cx, _, _| {
        let (epoch, marks) = with_host(cx, |_, h| {
            Ok(((h.clock.date_now() - h.clock.now()).round(), h.page.timing))
        })?;
        let timing = cx.vm.new_object();
        let nt = marks.net_timing.unwrap_or_default();
        let ms = |us: u32| f64::from(us) / 1000.0;
        let phases = ms(nt.dns_us) + ms(nt.tcp_us) + ms(nt.tls_us) + ms(nt.ttfb_us) + ms(nt.download_us);
        let start = (epoch - ms(nt.total_us).max(phases)).round();
        let next = |at: f64, duration: f64| (at + duration).round().max(at);
        let dns_end = next(start, ms(nt.dns_us));
        let secure = if nt.connection_reused || nt.tls_us == 0 { 0.0 } else { next(dns_end, ms(nt.tcp_us)) };
        let connect_end = next(dns_end, ms(nt.tcp_us) + ms(nt.tls_us));
        let response = next(connect_end, ms(nt.ttfb_us));
        let response_end = next(response, ms(nt.download_us));
        let loading = epoch.max(response_end);
        let redirect = if marks.redirect_count == 0 { 0.0 } else { start };
        for (key, at) in [
            ("navigationStart", start), ("unloadEventStart", 0.0), ("unloadEventEnd", 0.0),
            ("redirectStart", redirect), ("redirectEnd", redirect), ("fetchStart", start),
            ("domainLookupStart", start), ("domainLookupEnd", dns_end), ("connectStart", dns_end),
            ("secureConnectionStart", secure), ("connectEnd", connect_end), ("requestStart", connect_end),
            ("responseStart", response), ("responseEnd", response_end), ("domLoading", loading),
        ] {
            field(cx.vm, timing, key, JsValue::number(at));
        }
        let mut previous = loading;
        for (key, offset) in [
            ("domInteractive", marks.dom_interactive_ms), ("domContentLoadedEventStart", marks.dcl_start_ms),
            ("domContentLoadedEventEnd", marks.dcl_end_ms), ("domComplete", marks.dom_complete_ms),
            ("loadEventStart", marks.load_start_ms), ("loadEventEnd", marks.load_end_ms),
        ] {
            let at = offset.map_or(0.0, |offset| {
                previous = (epoch + offset).round().max(previous);
                previous
            });
            field(cx.vm, timing, key, JsValue::number(at));
        }
        method(cx.vm, timing, "toJSON", 0, |cx, t, _| {
            let copy = cx.vm.new_object();
            let Some(obj) = t.as_obj() else { return Ok(JsValue::from_obj(copy)) };
            let keys = cx.vm.own_keys(obj);
            cx.root_atoms(&keys);
            for key in keys {
                if cx.vm.atoms.is_symbol(key) { continue; }
                let name = cx.vm.atoms.to_rc(key).to_string();
                let v = own(cx.vm, obj, &name);
                if v.is_number() { field(cx.vm, copy, &name, v); }
            }
            Ok(JsValue::from_obj(copy))
        });
        Ok(JsValue::from_obj(timing))
    }), None);
}

/// The language tags of an `Accept-Language` value, best first.
fn languages(accept_language: &str) -> Vec<&str> {
    accept_language.split(',').filter_map(|t| t.split(';').next()).map(str::trim).filter(|t| !t.is_empty()).collect()
}


pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    install_navigator(vm, h);
    install_timing(vm, h);
    install_intl(vm);
}

const NAV_GETTERS: [makepad_js::NativeCallback; 32] = [
    nav_slot::<0>, nav_slot::<1>, nav_slot::<2>, nav_slot::<3>,
    nav_slot::<4>, nav_slot::<5>, nav_slot::<6>, nav_slot::<7>,
    nav_slot::<8>, nav_slot::<9>, nav_slot::<10>, nav_slot::<11>,
    nav_slot::<12>, nav_slot::<13>, nav_slot::<14>, nav_slot::<15>,
    nav_slot::<16>, nav_slot::<17>, nav_slot::<18>, nav_slot::<19>,
    nav_slot::<20>, nav_slot::<21>, nav_slot::<22>, nav_slot::<23>,
    nav_slot::<24>, nav_slot::<25>, nav_slot::<26>, nav_slot::<27>,
    nav_slot::<28>, nav_slot::<29>, nav_slot::<30>, nav_slot::<31>,
];

fn nav_slot<const I: usize>(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let mut cur = this.as_obj();
        while let Some(obj) = cur {
            cur = vm.heap.obj(obj).proto();
            if h.navigator_obj == Some(obj) || cur == Some(h.protos["Navigator"]) { return Ok(h.nav_slots[I]); }
        }
        Err(vm.type_error("Illegal invocation"))
    })
}

pub(crate) fn navigator_getter(vm: &mut Vm, h: &mut WebHost, name: &str, value: JsValue) {
    let getter = NAV_GETTERS[h.nav_slots.len()];
    h.nav_slots.push(value);
    accessor(vm, h.protos["Navigator"], name, Some(getter), None);
}

fn install_navigator(vm: &mut Vm, h: &mut WebHost) {
    let proto = interface(vm, "Navigator");
    h.protos.insert("Navigator", proto);
    let navigator = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    h.navigator_obj = Some(navigator);
    field(vm, vm.global, "navigator", JsValue::from_obj(navigator));
    let ua = h.config.effective_user_agent().to_owned();
    let ua = ua.as_str();
    let chromium = h.config.wire_profile == WireProfile::ChromiumMacOs;
    let vendor = if chromium { "Google Inc." } else { "Apple Computer, Inc." };
    let accept_language = h.config.accept_language.clone();
    let langs = languages(&accept_language);
    for (name, value) in [
        ("userAgent", ua), ("appVersion", ua.strip_prefix("Mozilla/").unwrap_or(ua)),
        ("vendor", vendor), ("vendorSub", ""), ("platform", "MacIntel"), ("appName", "Netscape"),
        ("appCodeName", "Mozilla"), ("product", "Gecko"), ("productSub", "20030107"),
        ("language", langs.first().copied().unwrap_or("en-US")),
    ] {
        let value = vm.new_string(value);
        navigator_getter(vm, h, name, value);
    }
    let tags = langs.iter().map(|l| vm.new_string(l)).collect();
    let tags = vm.new_array(tags);
    vm.freeze_object(tags);
    navigator_getter(vm, h, "languages", JsValue::from_obj(tags));
    for (key, on) in [("cookieEnabled", true), ("onLine", true), ("webdriver", false), ("pdfViewerEnabled", true)] {
        navigator_getter(vm, h, key, JsValue::from_bool(on));
    }
    navigator_getter(vm, h, "maxTouchPoints", JsValue::number(0.));
    navigator_getter(vm, h, "hardwareConcurrency", JsValue::number(8.));
    if chromium {
        navigator_getter(vm, h, "deviceMemory", JsValue::number(8.));
        install_connection(vm, h);
    }
    install_pdf_plugins(vm, h);
    method(vm, proto, "javaEnabled", 0, |_, _, _| Ok(JsValue::FALSE));
    method(vm, proto, "sendBeacon", 1, send_beacon);
    // A tab the user opened has no opener; the realm of a child frame copies this too.
    field(vm, vm.global, "opener", JsValue::NULL);
}

/// `navigator.sendBeacon`: queues a POST that outlives the document; false
/// for a URL that is not http(s) or a body over 64 KiB.
fn send_beacon(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("sendBeacon: 1 argument required")); }
    let text = cx.to_string(arg(a, 0))?;
    let mut headers = Vec::new();
    let (body, _) = blob_js::body_from_js(cx, arg(a, 1), &mut headers)?;
    with_host(cx, |vm, h| {
        let url = Url::parse_with_base(&text, &h.page.base).map_err(|_| vm.type_error("Invalid URL"))?;
        if !matches!(url.scheme(), "http" | "https") || body.len() > 65_536 {
            return Ok(JsValue::FALSE);
        }
        let essence = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
        let safelisted = essence.as_deref().is_none_or(|e| {
            matches!(e, "text/plain" | "application/x-www-form-urlencoded" | "multipart/form-data")
        });
        let job = BeaconJob {
            url, origin: h.page.origin.clone(), referrer: Some(h.page.url.clone()),
            referrer_policy: h.page.referrer_policy, headers, body,
            mode: if safelisted { RequestMode::NoCors } else { RequestMode::Cors },
        };
        Ok(JsValue::from_bool(h.worker.submit_beacon(job)))
    })
}


/// `Intl.DateTimeFormat`, when the engine has no `Intl`: the time zone the
/// host runs in and a numeric `M/D/YYYY` date (in UTC).
fn install_intl(vm: &mut Vm) {
    let global = vm.global;
    let intl = match own(vm, global, "Intl").as_obj() {
        Some(intl) => intl,
        None => {
            let intl = vm.new_object();
            let key = vm.atoms.intern("Intl");
            vm.define_value(global, key, JsValue::from_obj(intl), PropFlags::HIDDEN);
            intl
        }
    };
    if !own(vm, intl, "DateTimeFormat").is_undefined() { return; }
    let proto = vm.new_object();
    let ctor = vm.new_native_fn("DateTimeFormat", 0, |cx, _, a| {
        let locale = arg(a, 0);
        let locale = if locale.is_undefined() { None } else { Some(cx.to_string(locale)?.to_string()) };
        let intl = prop(cx, JsValue::from_obj(cx.vm.global), "Intl")?;
        let ctor = prop(cx, intl, "DateTimeFormat")?;
        let proto = prop(cx, ctor, "prototype")?.as_obj().ok_or_else(|| cx.vm.type_error("DateTimeFormat.prototype"))?;
        let format = cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary);
        let locale = match locale {
            Some(l) => l,
            None => with_host(cx, |_, h| Ok(languages(&h.config.accept_language).first().unwrap_or(&"en-US").to_string()))?,
        };
        let locale = cx.vm.new_string(&locale);
        let key = cx.vm.atoms.intern("__locale");
        cx.vm.define_value(format, key, locale, PropFlags::HIDDEN);
        Ok(JsValue::from_obj(format))
    }, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    let key = vm.atoms.intern("constructor");
    vm.define_value(proto, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern("DateTimeFormat");
    vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    method(vm, proto, "resolvedOptions", 0, |cx, t, _| {
        let locale = prop(cx, t, "__locale")?;
        let options = cx.vm.new_object();
        let locale = if locale.is_undefined() { cx.vm.new_string("en-US") } else { locale };
        field(cx.vm, options, "locale", locale);
        let zone = time_zone();
        strings(cx.vm, options, &[("calendar", "gregory"), ("numberingSystem", "latn"), ("timeZone", zone.as_str())]);
        Ok(JsValue::from_obj(options))
    });
    method(vm, proto, "format", 1, |cx, _, a| {
        let date = arg(a, 0);
        let ms = match date.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
            Some(ObjectKind::Date(ms)) => *ms,
            _ if date.is_undefined() => with_host(cx, |_, h| Ok(h.clock.date_now()))?,
            _ => cx.to_number(date)?,
        };
        if !ms.is_finite() || ms.abs() > 8.64e15 { return Err(cx.vm.throw_error(makepad_js::error::ErrorKind::RangeError, "Invalid time value")); }
        let (y, m, d) = civil_from_days((ms / 86_400_000.).floor() as i64);
        Ok(cx.vm.new_string(&format!("{m}/{d}/{y}")))
    });
}

/// The IANA zone the host runs in: `TZ`, else the zone `/etc/localtime` links to, else UTC.
fn time_zone() -> String {
    crate::PageSession::detect_host_timezone().unwrap_or_else(|| "UTC".into())
}

/// The Gregorian (year, month, day) of a day count from 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}
