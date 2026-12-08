#![forbid(unsafe_code)]
//! Iframe MIME sniffing, `javascript:` / `location` navigation, `beforeunload`,
//! and per-frame `AbortSignal.timeout` realm binding.
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_worker::NavFetchJob;
use crate::frames::{switch_frame, wrap_frame_globals, FrameState, MAX_IFRAME_DEPTH};
use crate::js_host::{field, report_throw, with_host, HostAction, HostClass, WebHost};
use crate::scripts::ReadyState;
use crate::session::{about_blank, Events, PageSession};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, JsContext, JsException, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_dom::{Dom, Namespace, NodeId};
use makepad_web_net::Url;

#[derive(Clone, Copy)]
pub(crate) struct FrameJsRealm {
    pub window: ObjId,
    pub location: ObjId,
    pub parent_window: ObjId,
}

pub(crate) fn make_blank_doc_nodes(h: &mut WebHost) -> NodeId {
    let dom = &mut h.page.dom;
    let doc = dom.create_document();
    let html = dom.create_element(Namespace::Html, "html");
    let head = dom.create_element(Namespace::Html, "head");
    let body = dom.create_element(Namespace::Html, "body");
    for (p, c) in [(doc, html), (html, head), (html, body)] {
        let _ = dom.append_child(p, c);
    }
    h.detached_roots.insert(doc);
    doc
}

/// The document and load state exist even when scripts are disabled.
pub(crate) fn ensure_frame_static(h: &mut WebHost, iframe: NodeId) -> bool {
    if !h.is_in_active_doc(iframe) { return false; }
    if h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active) { return true; }
    let parent_doc = h.owner_document(iframe);
    if h.frame_depth(parent_doc) >= MAX_IFRAME_DEPTH
        || h.page.dom.node_count().saturating_add(4) > h.config.max_dom_nodes { return false; }
    let doc = make_blank_doc_nodes(h);
    let url = about_blank();
    h.documents.urls.insert(doc, url.clone());
    h.documents.about_bases.insert(doc, h.document_base(parent_doc));
    let referrer_source = h.frame_referrer_source(Some(iframe), parent_doc);
    let referrer = referrer_source.0.as_ref().and_then(|u| makepad_web_net::compute_referrer(u, u, referrer_source.1));
    let mut load_id = 0;
    if let Some(old) = h.frames.by_iframe.remove(&iframe) {
        h.frames.by_doc.remove(&old.doc);
        if let Some(win) = old.window() { h.frames.by_window.remove(&win); }
        load_id = old.load_id;
    }
    let state = FrameState {
        iframe, doc, js: None, url, referrer, referrer_source, active: true,
        referrer_policy: h.document_referrer_policy(parent_doc), load_id, counting_load: false,
        global_lex: Default::default(), parser: None, blocking_script: None, charset_name: "UTF-8",
        ready_state: ReadyState::Complete, trampolines: Default::default(), loaded_key: None,
        render: Default::default(),
    };
    h.frames.by_doc.insert(doc, iframe);
    h.frames.by_iframe.insert(iframe, state);
    true
}

pub(crate) fn reset_frame_doc_static(h: &mut WebHost, iframe: NodeId, load_id: u64,
    url: Url, mime: &str, charset_name: &'static str, is_xml: bool) -> Option<NodeId> {
    let old = h.frames.by_iframe.get(&iframe)?;
    if !old.active || old.load_id != load_id || h.page.dom.node_count() >= h.config.max_dom_nodes { return None; }
    let parent_doc = h.owner_document(iframe);
    let policy = h.document_referrer_policy(parent_doc);
    let referrer = old.referrer_source.0.as_ref().and_then(|source| {
        let target = if url.scheme() == "about" { source } else { &url };
        makepad_web_net::compute_referrer(source, target, old.referrer_source.1)
    });
    h.frames.by_doc.remove(&old.doc);
    if let Some(win) = old.window() { h.frames.by_window.remove(&win); }
    h.events.detached_frame_docs.insert(old.doc);
    h.events.forget_frame(&mut h.page.dom, iframe);
    let doc = h.page.dom.create_document();
    h.detached_roots.insert(doc);
    h.documents.urls.insert(doc, url.clone());
    if url.scheme() == "about" {
        h.documents.about_bases.insert(doc, h.document_base(parent_doc));
    }
    if !mime.is_empty() { h.documents.types.insert(doc, mime.to_owned()); }
    if is_xml { h.documents.xml.insert(doc); h.documents.xml_documents.insert(doc); }
    h.frames.by_doc.insert(doc, iframe);
    let frame = h.frames.by_iframe.get_mut(&iframe)?;
    frame.doc = doc;
    frame.url = url;
    frame.referrer = referrer;
    frame.referrer_policy = policy;
    frame.charset_name = charset_name;
    frame.ready_state = ReadyState::Loading;
    frame.js = None;
    frame.global_lex = Default::default();
    frame.trampolines.clear();
    frame.parser = None;
    frame.blocking_script = None;
    frame.render = Default::default();
    Some(doc)
}

pub(crate) fn navigate_iframe_job(session: &mut PageSession, iframe: NodeId, job: NavFetchJob, events: &mut Events) {
    if session.pending.is_some() || !session.ensure_frame_for_navigation(iframe) { return; }
    session.release_frame_load(iframe);
    let frame = session.host.frames.by_iframe.get_mut(&iframe).unwrap();
    frame.load_id = frame.load_id.wrapping_add(1);
    frame.parser = None;
    frame.blocking_script = None;
    frame.loaded_key = None;
    frame.referrer_source = (job.referrer.clone(), job.referrer_policy);
    let load_id = frame.load_id;
    if job.method == "GET" && job.url.as_str().eq_ignore_ascii_case("about:blank") {
        session.install_frame_doc(iframe, load_id, "", job.url, "text/html", "UTF-8", false, None, events);
    } else {
        session.submit_frame_doc(iframe, load_id, job, events);
    }
}

pub(crate) fn sniff_mime(content_type: Option<&str>, url: &Url) -> String {
    let raw = content_type
        .map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !raw.is_empty() && raw != "application/octet-stream" {
        return raw;
    }
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".xhtml") || path.ends_with(".xht") {
        "application/xhtml+xml".into()
    } else if path.ends_with(".xml") {
        "application/xml".into()
    } else if path.ends_with(".svg") {
        "image/svg+xml".into()
    } else if path.ends_with(".png") {
        "image/png".into()
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg".into()
    } else if path.ends_with(".gif") {
        "image/gif".into()
    } else if path.ends_with(".bmp") {
        "image/bmp".into()
    } else if path.ends_with(".css") {
        "text/css".into()
    } else if path.ends_with(".txt") {
        "text/plain".into()
    } else if raw.is_empty() || path.ends_with(".html") || path.ends_with(".htm") {
        "text/html".into()
    } else {
        raw
    }
}

pub(crate) fn frame_base(dom: &Dom, doc: NodeId, url: &Url) -> Url {
    dom.descendants(doc)
        .filter(|&n| dom.is_element(n, Namespace::Html, "base"))
        .find_map(|n| dom.get_attr(n, "href"))
        .and_then(|href| Url::parse_with_base(href, url).ok())
        .unwrap_or_else(|| url.clone())
}

/// Evaluates classic script source inside `iframe`'s realm, returning `Some(s)`
/// when the script evaluates to a JS string value (used for `javascript:` URLs).
pub(crate) fn eval_in_frame_value(
    cx: &mut JsContext<'_>,
    iframe: NodeId,
    source: &str,
    filename: &str,
) -> JsResult<Option<String>> {
    let _ = wrap_frame_globals(cx, None);
    let (prev, frame_realm) = with_host(cx, |vm, h| {
        let realm = h.frames.by_iframe.get(&iframe).and_then(|f| Some((f.doc, f.window()?)));
        Ok((switch_frame(vm, h, Some(iframe)), realm))
    })?;
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(filename.into());
    let compiled = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name));
    let value = match compiled {
        Ok(func) => {
            if let Some((doc, win)) = frame_realm {
                let _ = with_host(cx, |vm, h| { tag_func_tree(h, vm, func, doc, win); Ok(()) });
            }
            let vm = &mut *cx.vm;
            let script = vm.alloc_object(
                Some(vm.realm.function_proto),
                ObjectKind::Closure {
                    func,
                    upvalues: vec![],
                    home_object: None,
                    field_init: None,
                    is_arrow: false,
                },
            );
            let global = JsValue::from_obj(vm.global);
            cx.call(JsValue::from_obj(script), global, &[])
        }
        Err(e) => Err(vm.throw_error(ErrorKind::SyntaxError, &e.message)),
    };
    let report = match value {
        Err(JsException::Thrown(e)) => {
            let mark = cx.root_mark();
            cx.root(e);
            let r = report_throw(cx, e);
            cx.root_reset(mark);
            r.map(|()| None)
        }
        Ok(v) => Ok(v.as_str_id().map(|s| cx.vm.str_of(s).to_string())),
        Err(e) => Err(e),
    };
    let wrap_res = if report.is_ok() { wrap_frame_globals(cx, Some(iframe)) } else { Ok(()) };
    let _ = with_host(cx, |vm, h| {
        switch_frame(vm, h, prev);
        Ok(())
    });
    let out = report?;
    wrap_res?;
    Ok(out)
}

/// Fires a cancelable `beforeunload` event on `iframe`'s window before location navigation.
pub(crate) fn fire_frame_beforeunload(cx: &mut JsContext<'_>, iframe: NodeId) -> JsResult<()> {
    let setup = with_host(cx, |vm, h| {
        let Some(frame) = h.frames.by_iframe.get(&iframe).filter(|f| f.active) else {
            return Ok(None);
        };
        let Some(win) = frame.window().map(JsValue::from_obj) else { return Ok(None) };
        let (_, ev) = h.new_event(vm, "Event", LiveEvent::new("beforeunload", false, true, JsValue::NULL));
        let empty = vm.new_string("");
        field(vm, ev.as_obj().unwrap(), "returnValue", empty);
        Ok(Some((win, ev)))
    })?;
    let Some((win, ev)) = setup else { return Ok(()) };
    let mark = cx.root_mark();
    cx.root(win);
    cx.root(ev);
    let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, Some(iframe))))?;
    let res = dispatch(cx, win, ev);
    let _ = with_host(cx, |vm, h| {
        switch_frame(vm, h, prev);
        Ok(())
    });
    cx.root_reset(mark);
    res.map(|_| ())
}

/// Handles `iframe.contentWindow.location.href = ...` / `assign` / `replace`.
pub(crate) fn set_frame_location(
    cx: &mut JsContext<'_>,
    loc_id: u64,
    text: &str,
    key: &str,
) -> JsResult<JsValue> {
    let iframe = node_id(loc_id);
    let target_url = with_host(cx, |vm, h| {
        let Some(frame) = h.frames.by_iframe.get(&iframe).filter(|f| f.active) else {
            return Ok(None);
        };
        let old = frame.url.clone();
        let base = h.document_base(frame.doc);
        let u = if key == "href" {
            Url::parse_with_base(text, &base).ok()
        } else {
            crate::web_apis::rebuild_url(&old, key, text)
        };
        let Some(u) = u else {
            return Err(vm.type_error("Invalid location"));
        };
        if u.scheme() == "file" && (!h.page.is_file || !h.config.allow_file_urls) {
            return Err(h.dom_exception(vm, "SecurityError", "Local file navigation is disallowed"));
        }
        Ok(Some((old, u)))
    })?;
    let Some((old, u)) = target_url else { return Ok(JsValue::UNDEFINED) };
    let fragment_only = old.to_string().split('#').next() == u.to_string().split('#').next()
        && old.fragment() != u.fragment();
    if key == "hash" || fragment_only {
        with_host(cx, |_, h| {
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                frame.url = u.clone();
                h.documents.urls.insert(frame.doc, u);
            }
            Ok(())
        })?;
        return Ok(JsValue::UNDEFINED);
    }
    fire_frame_beforeunload(cx, iframe)?;
    with_host(cx, |_, h| {
        h.actions.push(HostAction::FrameNavigateUrl(iframe, u));
        Ok(JsValue::UNDEFINED)
    })
}

/// Installs per-frame constructor facades (`AbortSignal`, `EventTarget`, `Text`, `Comment`,
/// `Request`, `Response`, `ArrayBuffer`, `Uint8Array`) on a child iframe window.
pub(crate) fn install_frame_constructors(vm: &mut Vm, h: &mut WebHost, root: ObjId, window: ObjId, iframe: NodeId, doc: NodeId) {
    let mark = vm.temp_roots.len();
    if let Some(root_obj) = crate::js_host::own(vm, root, "AbortSignal").as_obj() {
        let facade = vm.alloc_object(Some(root_obj), ObjectKind::Ordinary);
        vm.temp_roots.push(JsValue::from_obj(facade));
        let k = vm.atoms.intern("__makepadFrameId");
        vm.define_value(facade, k, JsValue::number(u64::from(iframe.0.get()) as f64), PropFlags::HIDDEN);
        let as_key = vm.atoms.intern("AbortSignal");
        vm.define_value(window, as_key, JsValue::from_obj(facade), PropFlags::HIDDEN);
    }
    let doc_id = u64::from(doc.0.get()) as f64;
    let doc_atom = vm.atoms.intern("__makepadDocId");
    let iframe_atom = vm.atoms.intern("__makepadFrameId");
    let win_atom = vm.atoms.intern("__makepadWinObj");
    let iframe_num = JsValue::number(u64::from(iframe.0.get()) as f64);
    let win_val = JsValue::from_obj(window);
    for (name, proto_name, cb) in [
        ("EventTarget", "EventTarget", frame_new_event_target as makepad_js::NativeCallback),
        ("Text", "Text", frame_new_text as makepad_js::NativeCallback),
        ("Comment", "Comment", frame_new_comment as makepad_js::NativeCallback),
        ("Request", "Request", crate::fetch_js::new_request_pub as makepad_js::NativeCallback),
        ("Response", "Response", crate::fetch_js::new_response_pub as makepad_js::NativeCallback),
    ] {
        let ctor = vm.new_native_fn(name, 0, cb, true);
        vm.temp_roots.push(JsValue::from_obj(ctor));
        if matches!(name, "Request" | "Response") {
            if let Some(rc) = crate::js_host::own(vm, root, name).as_obj() {
                vm.set_object_proto(ctor, Some(rc));
            }
        }
        if name == "Response" {
            let src = format!("(function(u, s) {{ return __fRedir({}, u, s); }})", u64::from(doc.0.get()));
            let name_s = vm.heap.alloc_string("<redirect>".into());
            if let Ok(func) = makepad_js::parser::parse_script(&src, &mut vm.atoms)
                .and_then(|(ast, r)| makepad_js::compiler::compile_script(&ast, r, &vm.atoms, &mut vm.heap, name_s))
            {
                let child = vm.heap.func(func).children.first().copied().unwrap_or(func);
                let redir = vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::Closure {
                    func: child, upvalues: vec![], home_object: None, field_init: None, is_arrow: false,
                });
                vm.temp_roots.push(JsValue::from_obj(redir));
                let rk = vm.atoms.intern("redirect");
                vm.define_value(ctor, rk, JsValue::from_obj(redir), PropFlags::HIDDEN);
            }
        }
        vm.define_value(ctor, doc_atom, JsValue::number(doc_id), PropFlags::HIDDEN);
        if let Some(&proto) = h.protos.get(proto_name) {
            let pk = vm.atoms.intern("prototype");
            vm.define_value(ctor, pk, JsValue::from_obj(proto), PropFlags(0));
        }
        let k = vm.atoms.intern(name);
        vm.define_value(window, k, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
    let root_obj_ctor = crate::js_host::own(vm, root, "Object").as_obj();
    let root_fn_ctor = crate::js_host::own(vm, root, "Function").as_obj();
    let root_proxy_ctor = crate::js_host::own(vm, root, "Proxy").as_obj();
    for (name, root_ctor, proto_obj, cb) in [
        ("Function", root_fn_ctor, vm.realm.function_proto, frame_new_function as makepad_js::NativeCallback),
        ("Object", root_obj_ctor, vm.realm.object_proto, frame_new_object as makepad_js::NativeCallback),
    ] {
        let ctor = vm.new_native_fn(name, 1, cb, true);
        vm.temp_roots.push(JsValue::from_obj(ctor));
        if let Some(rc) = root_ctor {
            vm.set_object_proto(ctor, Some(rc));
        }
        vm.define_value(ctor, doc_atom, JsValue::number(doc_id), PropFlags(0));
        vm.define_value(ctor, iframe_atom, iframe_num, PropFlags(0));
        vm.define_value(ctor, win_atom, win_val, PropFlags(0));
        let pk = vm.atoms.intern("prototype");
        vm.define_value(ctor, pk, JsValue::from_obj(proto_obj), PropFlags(0));
        let k = vm.atoms.intern(name);
        vm.define_value(window, k, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
    if let Some(rc) = root_proxy_ctor {
        let ctor = vm.new_native_fn("Proxy", 2, frame_new_proxy, true);
        vm.temp_roots.push(JsValue::from_obj(ctor));
        vm.set_object_proto(ctor, Some(rc));
        vm.define_value(ctor, doc_atom, JsValue::number(doc_id), PropFlags(0));
        vm.define_value(ctor, win_atom, win_val, PropFlags(0));
        let rev = vm.new_native_fn("revocable", 2, frame_proxy_revocable, false);
        vm.temp_roots.push(JsValue::from_obj(rev));
        vm.define_value(rev, doc_atom, JsValue::number(doc_id), PropFlags(0));
        vm.define_value(rev, win_atom, win_val, PropFlags(0));
        let rk = vm.atoms.intern("revocable");
        vm.define_value(ctor, rk, JsValue::from_obj(rev), PropFlags::HIDDEN);
        let k = vm.atoms.intern("Proxy");
        vm.define_value(window, k, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
    install_frame_binary_ctors(vm, h, root, window, doc, doc_atom, doc_id);
    vm.temp_roots.truncate(mark);
}

fn install_frame_binary_ctors(
    vm: &mut Vm,
    h: &mut WebHost,
    root: ObjId,
    window: ObjId,
    doc: NodeId,
    doc_atom: makepad_js::Atom,
    doc_id: f64,
) {
    let ab_proto = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Ordinary);
    vm.temp_roots.push(JsValue::from_obj(ab_proto));
    if let Some(root_ab) = crate::js_host::own(vm, root, "ArrayBuffer").as_obj() {
        if let Some(root_ab_proto) = crate::js_host::own(vm, root_ab, "prototype").as_obj() {
            copy_proto_slots(vm, root_ab_proto, ab_proto);
        }
    }
    h.frames.frame_protos.insert((doc, "ArrayBuffer"), ab_proto);
    let ab_ctor = vm.new_native_fn("ArrayBuffer", 1, frame_new_array_buffer, true);
    vm.temp_roots.push(JsValue::from_obj(ab_ctor));
    if let Some(rc) = crate::js_host::own(vm, root, "ArrayBuffer").as_obj() {
        vm.set_object_proto(ab_ctor, Some(rc));
    }
    vm.define_value(ab_ctor, doc_atom, JsValue::number(doc_id), PropFlags(0));
    let pk = vm.atoms.intern("prototype");
    vm.define_value(ab_ctor, pk, JsValue::from_obj(ab_proto), PropFlags(0));
    vm.define_value(ab_proto, makepad_js::Atom::CONSTRUCTOR, JsValue::from_obj(ab_ctor), PropFlags::HIDDEN);
    let ab_k = vm.atoms.intern("ArrayBuffer");
    vm.define_value(window, ab_k, JsValue::from_obj(ab_ctor), PropFlags::HIDDEN);

    let root_u8_proto = crate::js_host::own(vm, root, "Uint8Array")
        .as_obj()
        .and_then(|c| crate::js_host::own(vm, c, "prototype").as_obj());
    let ta_base = root_u8_proto
        .and_then(|p| vm.object_proto(p))
        .unwrap_or(vm.realm.object_proto);
    let u8_proto = vm.alloc_object(Some(ta_base), ObjectKind::Ordinary);
    vm.temp_roots.push(JsValue::from_obj(u8_proto));
    if let Some(p) = root_u8_proto {
        copy_proto_slots(vm, p, u8_proto);
    }
    h.frames.frame_protos.insert((doc, "Uint8Array"), u8_proto);
    let u8_ctor = vm.new_native_fn("Uint8Array", 3, frame_new_uint8_array, true);
    vm.temp_roots.push(JsValue::from_obj(u8_ctor));
    if let Some(rc) = crate::js_host::own(vm, root, "Uint8Array").as_obj() {
        vm.set_object_proto(u8_ctor, Some(rc));
    }
    vm.define_value(u8_ctor, doc_atom, JsValue::number(doc_id), PropFlags(0));
    vm.define_value(u8_ctor, pk, JsValue::from_obj(u8_proto), PropFlags(0));
    vm.define_value(u8_proto, makepad_js::Atom::CONSTRUCTOR, JsValue::from_obj(u8_ctor), PropFlags::HIDDEN);
    let u8_k = vm.atoms.intern("Uint8Array");
    vm.define_value(window, u8_k, JsValue::from_obj(u8_ctor), PropFlags::HIDDEN);
}

fn copy_proto_slots(vm: &mut Vm, src: ObjId, dst: ObjId) {
    for key in vm.own_keys(src) {
        if let Some((slot, flags)) = vm.get_own(src, key) {
            match slot {
                makepad_js::object::SlotValue::Data(v) => {
                    vm.define_value(dst, key, v, flags);
                }
                makepad_js::object::SlotValue::Accessor { get, set } => {
                    if let Some(g) = get {
                        vm.define_accessor(dst, key, g, true, flags);
                    }
                    if let Some(s) = set {
                        vm.define_accessor(dst, key, s, false, flags);
                    }
                }
            }
        }
    }
}

fn frame_new_array_buffer(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc = cx.vm.native_new_target.as_obj()
        .and_then(|o| crate::js_host::own(cx.vm, o, "__makepadDocId").as_number())
        .filter(|&n| n > 0.0)
        .map(|n| node_id(n as u64));
    let root_ab = with_host(cx, |vm, h| Ok(crate::js_host::own(vm, h.frames.root_global_or(vm), "ArrayBuffer")))?;
    let res = cx.construct(root_ab, a, root_ab)?;
    if let (Some(doc), Some(obj)) = (doc, res.as_obj()) {
        let _ = with_host(cx, |vm, h| {
            if let Some(&proto) = h.frames.frame_protos.get(&(doc, "ArrayBuffer")) {
                vm.set_object_proto(obj, Some(proto));
            }
            Ok(())
        });
    }
    Ok(res)
}

fn frame_new_uint8_array(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc = cx.vm.native_new_target.as_obj()
        .and_then(|o| crate::js_host::own(cx.vm, o, "__makepadDocId").as_number())
        .filter(|&n| n > 0.0)
        .map(|n| node_id(n as u64));
    let root_u8 = with_host(cx, |vm, h| Ok(crate::js_host::own(vm, h.frames.root_global_or(vm), "Uint8Array")))?;
    let res = cx.construct(root_u8, a, root_u8)?;
    if let (Some(doc), Some(obj)) = (doc, res.as_obj()) {
        let _ = with_host(cx, |vm, h| {
            if let Some(&proto) = h.frames.frame_protos.get(&(doc, "Uint8Array")) {
                vm.set_object_proto(obj, Some(proto));
            }
            Ok(())
        });
    }
    Ok(res)
}

/// Discovers `<img>` elements inside an iframe document, starts fetching them,
/// and returns `true` when the iframe must wait for pending images before firing `load`.
pub(crate) fn discover_frame_images(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    doc: NodeId,
    load_id: u64,
    events: &mut Events,
) -> bool {
    let base = session.host.document_base(doc);
    let imgs: Vec<(NodeId, String)> = session
        .host
        .page
        .dom
        .descendants(doc)
        .filter_map(|n| {
            let e = session.host.page.dom.element_data(n)?;
            if !e.is_html("img") {
                return None;
            }
            let src = e.attr("src")?.to_owned();
            Some((n, src))
        })
        .collect();
    let mut pending = std::collections::HashSet::new();
    for (img, raw) in imgs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(url) = Url::parse_with_base(trimmed, &base) else {
            continue;
        };
        if Url::contains_dangling_markup(&raw) && matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let key = url.to_string();
        let idx = session.host.page.request_image(url, &mut session.host.actions);
        session.host.media.node_image.insert(img, idx);
        crate::media_js::register_img_waiter(&mut session.host, img, idx, &key);
        if matches!(
            session.host.page.pictures.states.get(idx),
            Some(crate::tree_build::ImageState::Pending)
        ) {
            pending.insert(idx);
        }
    }
    if pending.is_empty() {
        return false;
    }
    session.host.frames.pending_images.insert(iframe, (load_id, pending));
    session.after_turn(events);
    true
}

/// Notifies iframes waiting on `image_idx` when that image finishes decoding or fails.
pub(crate) fn frame_image_arrived(
    session: &mut crate::session::PageSession,
    image_idx: usize,
    events: &mut Events,
) {
    let mut ready = Vec::new();
    for (&iframe, (load_id, set)) in &mut session.host.frames.pending_images {
        if set.remove(&image_idx) && set.is_empty() {
            ready.push((iframe, *load_id));
        }
    }
    let page_doc = session.document;
    for (iframe, load_id) in ready {
        session.host.frames.pending_images.remove(&iframe);
        if session.document != page_doc {
            break;
        }
        let win = session
            .host
            .frames
            .by_iframe
            .get(&iframe)
            .filter(|f| f.active && f.load_id == load_id)
            .map(|f| f.window());
        if let Some(win) = win {
            complete_frame_load(session, iframe, load_id, win, page_doc, events);
        }
    }
}

pub(crate) fn complete_frame_load(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    load_id: u64,
    win: Option<ObjId>,
    page_doc: u64,
    events: &mut Events,
) {
    if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active && f.load_id == load_id) {
        f.ready_state = crate::scripts::ReadyState::Complete;
    } else { return; }
    if let Some(win) = win { fire_frame_window_load(session, iframe, win, events); }
    if session.document != page_doc { return; }
    if session.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load_id) {
        session.release_frame_load(iframe);
        session.fire(Some(iframe), "load", "Event", false, false, crate::events_js::EventInit::default(), events);
    }
}

fn fire_frame_window_load(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    win: ObjId,
    events: &mut Events,
) {
    session.set_fuel(session.config.turn_ops_budget);
    let Some(js) = &mut session.js else { return };
    let result = js.with_context(Some(&mut session.host), |cx| {
        let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, Some(iframe))))?;
        let res = (|| {
            let ev = with_host(cx, |vm, h| {
                Ok(h.new_event(vm, "Event", LiveEvent::new("load", false, false, JsValue::NULL)).1)
            })?;
            dispatch(cx, JsValue::from_obj(win), ev)
        })();
        let _ = with_host(cx, |vm, h| { switch_frame(vm, h, prev); Ok(()) });
        res
    });
    session.record_ops();
    if let Err(e) = result { session.report_error(e); }
    session.microtasks(events);
    session.after_turn(events);
}

pub(crate) fn tag_func_tree(h: &mut WebHost, vm: &Vm, root: makepad_js::value::FuncId, doc: NodeId, win: ObjId) {
    let mut stack = vec![root];
    while let Some(fid) = stack.pop() {
        if h.frames.func_realms.insert(fid, (doc, win)).is_none() {
            stack.extend_from_slice(&vm.heap.func(fid).children);
        }
    }
}

pub(crate) fn callback_realm(vm: &Vm, h: &WebHost, mut obj: ObjId) -> Option<(NodeId, ObjId)> {
    for _ in 0..8 {
        if let Some(&r) = h.frames.obj_realms.get(&obj) {
            return Some(r);
        }
        match vm.heap.obj(obj).kind {
            ObjectKind::Closure { func, .. } => {
                if let Some(&r) = h.frames.func_realms.get(&func) {
                    return Some(r);
                }
                return None;
            }
            ObjectKind::BoundFn { target, .. } => { obj = target; }
            ObjectKind::Proxy { target, .. } => { obj = target?; }
            _ => return None,
        }
    }
    None
}

/// Resolves the relevant `(doc, window)` realm of an event listener (function or `{ handleEvent }` object)
/// without invoking getters.
pub(crate) fn listener_realm(vm: &mut Vm, h: &WebHost, cb: ObjId) -> Option<(NodeId, ObjId)> {
    if let Some(r) = callback_realm(vm, h, cb) {
        return Some(r);
    }
    if !vm.is_callable(JsValue::from_obj(cb)) && !vm.is_proxy(cb) {
        let atom = vm.atoms.intern("handleEvent");
        if let Some((makepad_js::object::SlotValue::Data(v), _)) = vm.get_own(cb, atom) {
            if let Some(he) = v.as_obj() {
                if let Some(r) = callback_realm(vm, h, he) {
                    return Some(r);
                }
            }
        }
    }
    None
}

/// Returns the document of the innermost JS caller frame (if running inside an iframe closure),
/// falling back to the active iframe.
pub(crate) fn caller_doc(vm: &Vm, h: &WebHost) -> Option<NodeId> {
    for frame in vm.frames.iter().rev() {
        if let Some(&(doc, _)) = h.frames.func_realms.get(&frame.func) {
            return Some(doc);
        }
    }
    h.frames.active_frame.and_then(|f| h.frames.by_iframe.get(&f).map(|st| st.doc))
}

fn ctor_realm(vm: &mut Vm, obj: Option<ObjId>) -> Option<(NodeId, Option<NodeId>, ObjId)> {
    let o = obj?;
    let doc_id = crate::js_host::own(vm, o, "__makepadDocId").as_number().filter(|&n| n > 0.0)?;
    let win = crate::js_host::own(vm, o, "__makepadWinObj").as_obj()?;
    let iframe = crate::js_host::own(vm, o, "__makepadFrameId").as_number().filter(|&n| n > 0.0).map(|n| node_id(n as u64));
    Some((node_id(doc_id as u64), iframe, win))
}

fn frame_new_object(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let realm = ctor_realm(cx.vm, cx.vm.native_new_target.as_obj());
    let root_obj = with_host(cx, |vm, h| Ok(crate::js_host::own(vm, h.frames.root_global_or(vm), "Object")))?;
    let res = if !cx.vm.native_new_target.is_undefined() && a.is_empty() {
        let proto = cx.vm.realm.object_proto;
        JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary))
    } else {
        cx.call(root_obj, JsValue::UNDEFINED, a)?
    };
    if let (Some((doc, _, win)), Some(obj)) = (realm, res.as_obj()) {
        with_host(cx, |_, h| { h.frames.obj_realms.insert(obj, (doc, win)); Ok(()) })?;
    }
    Ok(res)
}

fn frame_new_proxy(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let realm = ctor_realm(cx.vm, cx.vm.native_new_target.as_obj());
    let root_proxy = with_host(cx, |vm, h| Ok(crate::js_host::own(vm, h.frames.root_global_or(vm), "Proxy")))?;
    let res = cx.construct(root_proxy, a, root_proxy)?;
    if let (Some((doc, _, win)), Some(obj)) = (realm, res.as_obj()) {
        with_host(cx, |_, h| { h.frames.obj_realms.insert(obj, (doc, win)); Ok(()) })?;
    }
    Ok(res)
}

fn frame_proxy_revocable(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let realm = ctor_realm(cx.vm, t.as_obj());
    let root_proxy = with_host(cx, |vm, h| Ok(crate::js_host::own(vm, h.frames.root_global_or(vm), "Proxy")))?;
    let revocable = cx.get_named(root_proxy, "revocable")?;
    let res = cx.call(revocable, root_proxy, a)?;
    if let Some((doc, _, win)) = realm {
        let mark = cx.root_mark();
        cx.root(res);
        let p = cx.get_named(res, "proxy")?;
        if let Some(p_obj) = p.as_obj() {
            with_host(cx, |_, h| { h.frames.obj_realms.insert(p_obj, (doc, win)); Ok(()) })?;
        }
        cx.root_reset(mark);
    }
    Ok(res)
}

fn frame_new_function(cx: &mut JsContext<'_>, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let realm = ctor_realm(cx.vm, cx.vm.native_new_target.as_obj());
    let realm = with_host(cx, |_, h| Ok(realm.or_else(|| {
        let win = this.as_obj()?;
        let &iframe = h.frames.by_window.get(&win)?;
        Some((h.frames.by_iframe.get(&iframe)?.doc, Some(iframe), win))
    })))?;
    let intrinsic = JsValue::from_obj(cx.vm.realm.function_ctor);
    let raw_fn = cx.call(intrinsic, JsValue::UNDEFINED, a)?;
    let Some((doc, Some(iframe), win)) = realm else { return Ok(raw_fn) };
    if let ObjectKind::Closure { func, .. } = cx.vm.heap.obj(raw_fn.as_obj().unwrap()).kind {
        with_host(cx, |vm, h| { tag_func_tree(h, vm, func, doc, win); Ok(()) })?;
    }
    let factory = with_host(cx, |_, h| Ok(h.frames.wrap_factory))?;
    let Some(factory) = factory else { return Ok(raw_fn) };
    let mark = cx.root_mark();
    cx.root(raw_fn);
    let id_val = JsValue::number(u64::from(iframe.0.get()) as f64);
    let wrapped = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &[id_val, raw_fn])?;
    if let Some(obj) = wrapped.as_obj() {
        with_host(cx, |_, h| { h.frames.obj_realms.insert(obj, (doc, win)); Ok(()) })?;
    }
    cx.root_reset(mark);
    Ok(wrapped)
}

fn ctor_doc(vm: &mut Vm, fallback: NodeId) -> NodeId {
    vm.native_new_target
        .as_obj()
        .and_then(|o| crate::js_host::own(vm, o, "__makepadDocId").as_number())
        .filter(|&n| n > 0.0)
        .map_or(fallback, |n| node_id(n as u64))
}

fn frame_new_event_target(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let fallback = with_host(cx, |_, h| Ok(h.protos["EventTarget"]))?;
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("EventTarget requires new"));
    }
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    with_host(cx, |vm, h| {
        let doc = ctor_doc(vm, h.page.doc);
        let id = h.fresh_id();
        h.host_event_targets.insert(id, Vec::new());
        h.events.target_owner_frame.insert(id, doc);
        Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, vec![]))
    })
}

fn frame_new_text(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = if a.is_empty() || a[0].is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    with_host(cx, |vm, h| {
        let doc = ctor_doc(vm, h.page.doc);
        crate::dom_bindings::reserve(vm, h, 1)?;
        let n = h.page.dom.create_text(&text);
        h.set_owner(n, doc);
        h.detached_roots.insert(n);
        Ok(h.wrap_node(vm, n))
    })
}

fn frame_new_comment(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = if a.is_empty() || a[0].is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    with_host(cx, |vm, h| {
        let doc = ctor_doc(vm, h.page.doc);
        crate::dom_bindings::reserve(vm, h, 1)?;
        let n = h.page.dom.create_comment(&text);
        h.set_owner(n, doc);
        h.detached_roots.insert(n);
        Ok(h.wrap_node(vm, n))
    })
}

/// Installs `window.location` as an accessor on a child iframe window so
/// `frames[0].location = "..."` navigates the iframe instead of overwriting the property.
pub(crate) fn install_frame_location_accessor(vm: &mut Vm, window: ObjId, location: JsValue, iframe: NodeId) {
    let loc_atom = vm.atoms.intern("__makepadFrameLoc");
    let id_atom = vm.atoms.intern("__makepadFrameLocId");
    vm.define_value(window, loc_atom, location, PropFlags(0));
    vm.define_value(window, id_atom, JsValue::number(u64::from(iframe.0.get()) as f64), PropFlags(0));
    crate::js_host::accessor(
        vm,
        window,
        "location",
        Some(|cx, t, _| {
            let Some(obj) = t.as_obj() else { return Ok(JsValue::UNDEFINED) };
            Ok(crate::js_host::own(cx.vm, obj, "__makepadFrameLoc"))
        }),
        Some(|cx, t, a| {
            let Some(obj) = t.as_obj() else { return Ok(JsValue::UNDEFINED) };
            let loc_id = crate::js_host::own(cx.vm, obj, "__makepadFrameLocId").as_number().unwrap_or(0.0) as u64;
            let text = cx.to_string(crate::js_host::arg(a, 0))?.to_string();
            if loc_id != 0 {
                set_frame_location(cx, loc_id, &text, "href")
            } else {
                Ok(JsValue::UNDEFINED)
            }
        }),
    );
}

/// Checks whether a `Location` receiver belongs to a child iframe (nonzero id).
pub(crate) fn location_frame_id(vm: &Vm, h: &WebHost, receiver: JsValue) -> Option<u64> {
    h.try_id(vm, receiver, HostClass::Location).filter(|&id| id != 0)
}

/// Cancels pending loads/fetches for `window.stop()`.
pub(crate) fn stop_window(session: &mut crate::session::PageSession, _events: &mut Events) {
    session.host.page.parser = None;
    session.host.page.parser_blocked_on = None;
    session.host.page.blocking_script = None;
    session.host.page.written_scripts.clear();
    session.host.page.defer_queue.clear();
    session.host.page.ordered_scripts.clear();
    session.host.page.async_scripts.clear();
    session.host.page.pending_script_errors.clear();
    session.host.xhrs.abort_inflight_on_stop(&session.worker);
}

/// A style sheet (or `@import`) of an iframe's document arrived: the frame restyles.
pub(crate) fn complete_frame_stylesheet(
    session: &mut crate::session::PageSession,
    iframe_id: u64,
    load_id: u64,
    requested: &Url,
    result: Result<crate::fetch_worker::DecodedPayload, String>,
    events: &mut Events,
) {
    session.outstanding = session.outstanding.saturating_sub(1);
    let sheet = match result {
        Ok(crate::fetch_worker::DecodedPayload::Bytes { bytes, content_type, final_url, .. }) => {
            session.stats.stylesheets_loaded += 1;
            Some((crate::charset::decode_css(&bytes, content_type.as_deref()), final_url))
        }
        Err(err) => {
            crate::session::console(events, format!("{requested}: {err}"));
            None
        }
        Ok(_) => None,
    };
    let iframe = node_id(iframe_id);
    let Some(frame) = session.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active && f.load_id == load_id) else { return };
    frame.render.sheet_arrived(requested, sheet);
    session.host.dirty.layout = true;
}
