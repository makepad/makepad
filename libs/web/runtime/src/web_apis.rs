#![forbid(unsafe_code)]
//! Host bindings for addresses, session history, origin storage and byte encodings.
use crate::charset;
use crate::custom_elements_js::{mutated, set_attr};
use crate::events_js::EventInit;
use crate::transform_stream_js::TextDecoder;
use crate::history::HistoryEntry;
use crate::storage_broker::{StorageError, StorageOp, StorageValue};
use crate::js_host::{accessor, arg, field, internal, method, own, prop, node_parts, with_dom_node, host_parts, with_host, HostAction, HostClass, WebHost};
use crate::session::{page_event, Events, PageSession, Restore};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, NativeCallback, ObjId, GcTracer, PropFlags};
use makepad_web_dom::NodeId;
use makepad_web_net::{Host, Origin, Url, UrlSearchParams};
use makepad_web_types::PageEvent;
use std::borrow::Cow;

#[derive(Default)]
pub(crate) struct HistorySnapshot {
    pub(crate) length: usize,
    pub(crate) cursor: usize,
    state_json: Option<String>,
    /// Bytes retained by the page's object URLs across same-document history changes.
    blob_url_bytes: usize,
}

fn string(cx: &mut JsContext, a: &[JsValue], i: usize, default: &str) -> JsResult<String> {
    let v = arg(a, i);
    if v.is_undefined() {
        Ok(default.to_owned())
    } else {
        Ok(cx.to_string(v)?.to_string())
    }
}

pub(crate) fn new_encoder(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("TextEncoder requires new")); }
    with_host(cx, |vm, h| Ok(h.alloc(vm, HostClass::TextEncoder, 0, vec![])))
}

pub(crate) fn new_dom_exception(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("DOMException requires new")); }
    let msg = string(cx, a, 0, "")?;
    let name = string(cx, a, 1, "Error")?;
    let fallback = with_host(cx, |vm,h| Ok(h.proto(vm, "DOMException")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
    with_host(cx, |vm, h| match h.dom_exception(vm, &name, &msg) {
        JsException::Thrown(v) => { vm.set_object_proto(v.as_obj().unwrap(), Some(proto)); Ok(v) },
        e => Err(e),
    })
}

/// `window.location`, of whichever same-origin window it is called on.
pub(crate) fn get_location(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = crate::window_attributes::receiver(cx, t, true)?;
    let (vm, h) = host_parts(cx)?;
    let frame = h.frames.by_window.get(&window).copied();
    let caller = crate::frame_proxy::caller_context(vm, h);
    Ok(crate::frame_proxy::location_ref_for(vm, h, frame, caller).map_or(JsValue::UNDEFINED, JsValue::from_obj))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    crate::eventsource_js::install(vm, h);
    vm.compile_strings_hook = Some(crate::trusted_types_js::compile_strings_hook);
    crate::csp::install(vm, h);
    install_window(vm,h);
    crate::window_ai_js::install(vm, h);
    crate::media_recorder_js::install(vm, h);
    crate::speech_js::install(vm, h);
    for (name,class,id) in [("localStorage",HostClass::Storage,0),("sessionStorage",HostClass::Storage,1),
        ("location",HostClass::Location,0),("history",HostClass::History,0)] {
        let v = if class == HostClass::Storage { new_storage(vm,h,id) } else { h.alloc(vm,class,id,vec![]) };
        if name == "location" {
            h.location = v.as_obj();
            make_location_unforgeable(vm, v.as_obj().unwrap());
            accessor(vm,vm.global,"location",Some(get_location),
                Some(|cx,t,a| set_location(cx,t,arg(a,0),"href",false)));
        } else { field(vm,vm.global,name,v); }
    }
    {
        let p = h.bootstrap_root_proto("URL");
        macro_rules! parts { ($($key:literal),*) => { $(
            accessor(vm,p,$key,Some(|cx,t,_| part(cx,t,$key,false)),Some(|cx,t,a| set_url(cx,t,arg(a,0),$key)));
        )* }; }
        parts!("href","protocol","host","hostname","port","pathname","search","hash");
        {
            accessor(vm,p,"origin",Some(|cx,t,_| part(cx,t,"origin",false)),None);
            accessor(vm,p,"searchParams",Some(|cx,t,_| with_host(cx,|vm,h| {h.receiver_id(vm,t,HostClass::Url)?;Ok(internal(vm,t,0))})),None);
            method(vm,p,"toString",0,|cx,t,_| part(cx,t,"href",false));
            method(vm,p,"toJSON",0,|cx,t,_| part(cx,t,"href",false));
            accessor(vm,p,"username",Some(|cx,t,_| part(cx,t,"username",false)),Some(|cx,t,a| set_url(cx,t,arg(a,0),"username")));
            accessor(vm,p,"password",Some(|cx,t,_| part(cx,t,"password",false)),Some(|cx,t,a| set_url(cx,t,arg(a,0),"password")));
        }
    }
    let url = own(vm, vm.global, "URL").as_obj().unwrap();
    // `webkitURL` is the legacy window alias of the same interface object.
    let alias = vm.atoms.intern("webkitURL");
    vm.define_value(vm.global, alias, JsValue::from_obj(url), PropFlags::HIDDEN);
    method(vm, url, "canParse", 1, |cx, _, a| {
        Ok(JsValue::from_bool(parse_arguments(cx, a)?.is_some()))
    });
    method(vm, url, "parse", 1, |cx, _, a| match parse_arguments(cx, a)? {
        Some(url) => with_host(cx, |vm, h| Ok(wrap_url(vm, h, url))),
        None => Ok(JsValue::NULL),
    });
    install_hyperlink_utils(vm, h);
    crate::html_interfaces::install_svg_animated(vm, h);
    method(vm, url, "createObjectURL", 1, |cx, _, a| with_host(cx, |vm, h| {
        if let Some(u) = crate::mse_js::try_create_media_source_url(vm, h, arg(a, 0))? { return Ok(u); }
        let id = h.receiver_id(vm, arg(a, 0), HostClass::Blob)?;
        let blob = h.host_blobs[&id].clone();
        // Each URL keeps a copy of its blob in the fetch pool until it is revoked, outside the JS
        // heap: together they may take as much as that may.
        let Some(held) = h.history_snapshot.blob_url_bytes.checked_add(blob.object_url_bytes())
            .filter(|&bytes| bytes <= h.config.max_js_heap_bytes) else {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Object URLs hold too much memory"));
        };
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        let origin = h.document_origin(doc);
        // The fetch pool's registry owns plain bytes, so a paged blob is read for it here.
        let bytes = crate::blob_js::blob_bytes(vm, h, &blob)?.into_owned();
        let registered = h.worker.register_blob(&origin, &blob.mime, bytes)
            .map_err(|_| vm.type_error("Could not register object URL"))?;
        let url = registered.to_string();
        h.settle_written_metas();
        let creator_csp = h.doc_policy(doc).csp;
        let text = vm.new_string(&url);
        let replaced = h.blob_urls.insert(url, crate::blob_js::BlobUrl { url: registered, blob, creator_csp });
        h.history_snapshot.blob_url_bytes = held.saturating_sub(replaced.map_or(0, |old| old.blob.object_url_bytes()));
        Ok(text)
    }));
    method(vm, url, "revokeObjectURL", 1, |cx, _, a| {
        let raw = cx.to_string(arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        crate::mse_js::revoke_media_source_url(h, &raw);
        if let Ok(url) = Url::parse(&raw) {
            let origin = crate::frames_nav::realm_origin(vm, h);
            // The store refuses another origin's address, which then stays.
            if h.worker.revoke_blob(&origin, &url) {
                let key = url.to_string();
                if let Some(old) = h.blob_urls.remove(key.split('#').next().unwrap()) {
                    let held = &mut h.history_snapshot.blob_url_bytes;
                    *held = held.saturating_sub(old.blob.object_url_bytes());
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    });
    let p = h.bootstrap_root_proto("URLSearchParams");
    crate::js_host::named_methods!(vm, p, params_op,
        "get": 1, "getAll": 1, "has": 1, "append": 2,
        "set": 2, "delete": 1, "sort": 0, "toString": 0,
    );
    accessor(vm,p,"size",Some(|cx,t,a| params_op(cx,t,a,"size")),None);
    let p = h.bootstrap_root_proto("History");
    accessor(vm,p,"length",Some(|cx,t,_| with_host(cx,|vm,h| {
        let frame = history_frame(vm,h,t)?.map(|(frame,_)| frame);
        Ok(JsValue::number(h.history_length(frame) as f64))
    })),None);
    accessor(vm,p,"state",Some(|cx,t,_| {
        let (vm, h) = host_parts(cx)?;
        let json = match history_frame(vm,h,t)? {
            Some((_,doc)) => h.frames.joint.state(doc),
            None => h.history_snapshot.state_json.as_deref(),
        };
        // Reading a state again copies none of its text.
        if let Some(kept) = kept_state(vm,t,json) { return Ok(kept); }
        let json = json.map(str::to_owned);
        shared_state(cx,t,json.as_deref())
    }),None);
    accessor(vm,p,"scrollRestoration",Some(|cx,t,_| with_host(cx,|vm,h| {
        history_frame(vm,h,t)?;
        let id = h.receiver_id(vm,t,HostClass::History)?;
        Ok(vm.new_string(if h.frames.joint.manual_scroll.contains(&id) {"manual"} else {"auto"}))
    })),Some(|cx,t,a| {
        let value = cx.to_string(arg(a,0))?;
        let (vm, h) = host_parts(cx)?;
        history_frame(vm,h,t)?;
        let id = h.receiver_id(vm,t,HostClass::History)?;
        match &*value {
            "manual" => { h.frames.joint.manual_scroll.insert(id); }
            "auto" => { h.frames.joint.manual_scroll.remove(&id); }
            _ => {}
        }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm,p,"pushState",2,|cx,t,a| state_change(cx,t,a,false));
    method(vm,p,"replaceState",2,|cx,t,a| state_change(cx,t,a,true));
    method(vm,p,"back",0,|cx,t,_| go(cx,t,-1));
    method(vm,p,"forward",0,|cx,t,_| go(cx,t,1));
    method(vm,p,"go",0,|cx,t,a| {let delta = cx.to_integer(arg(a,0))? as isize;go(cx,t,delta)});
    let p = h.bootstrap_root_proto("Storage");
    crate::js_host::named_methods!(vm, p, storage_op,
        "key": 1, "getItem": 1, "setItem": 2, "removeItem": 1,
        "clear": 0,
    );
    accessor(vm,p,"length",Some(|cx,t,a| storage_op(cx,t,a,"length")),None);
    method(vm,vm.global,"atob",1,|cx,t,a| base64(cx,t,a,false));
    method(vm,vm.global,"btoa",1,|cx,t,a| base64(cx,t,a,true));
    let p = h.bootstrap_root_proto("TextEncoder");
    accessor(vm,p,"encoding",Some(|cx,t,_| {
        with_host(cx,|vm,h| h.receiver_id(vm,t,HostClass::TextEncoder))?;
        Ok(cx.vm.new_string("utf-8"))
    }),None);
    method(vm,p,"encode",0,|cx,t,a| {
        with_host(cx,|vm,h| h.receiver_id(vm,t,HostClass::TextEncoder))?;
        let text = if arg(a,0).is_undefined() { "".into() } else { cx.to_string(a[0])? };
        cx.vm.check_alloc(text.len())?;
        Ok(JsValue::from_obj(cx.vm.new_uint8_array(text.as_bytes().to_vec())))
    });
    method(vm,p,"encodeInto",2,encode_into);
    let p = h.bootstrap_root_proto("TextDecoder");
    macro_rules! decoder { ($($k:literal),*) => { $(accessor(vm,p,$k,Some(|cx,t,_| decoder_get(cx,t,$k)),None);)* }; }
    decoder!("encoding","fatal","ignoreBOM");
    method(vm,p,"decode",0,decode);
}

impl WebHost {
    pub(crate) fn set_document_url(&mut self, url: Url) {
        self.page.url = url;
        self.page.base = self
            .page
            .dom
            .descendants(self.page.doc)
            .find_map(|n| {
                self.page
                    .dom
                    .is_element(n, makepad_web_dom::Namespace::Html, "base")
                    .then(|| self.page.dom.get_attr(n, "href"))
                    .flatten()
            })
            .and_then(|s| Url::parse_with_base(s, &self.page.url).ok())
            .unwrap_or_else(|| self.page.url.clone());
    }
}

/// The `(url, optional base)` arguments of the constructor and the statics:
/// `None` when either string does not parse.
fn parse_arguments(cx: &mut JsContext, a: &[JsValue]) -> JsResult<Option<Url>> {
    if a.is_empty() { return Err(cx.vm.type_error("Missing URL argument")); }
    let input = cx.to_string(a[0])?;
    let url = if arg(a,1).is_undefined() { Url::parse(&input) } else {
        Url::parse(&cx.to_string(a[1])?).and_then(|base| Url::parse_with_base(&input,&base))
    };
    Ok(url.ok())
}

fn wrap_url(vm: &mut Vm, h: &mut WebHost, url: Url) -> JsValue {
    let id = h.fresh_id();
    let obj = h.alloc(vm,HostClass::Url,id,vec![]);
    let params = h.alloc(vm,HostClass::UrlSearchParams,id,vec![obj]);
    if let Some(internal) = vm.host_internal_mut(obj.as_obj().unwrap()) {internal.push(params);}
    h.host_params.insert(id,UrlSearchParams(url.search_params()));
    h.host_urls.insert(id,url);
    obj
}

pub(crate) fn new_url(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("URL requires new")); }
    let url = parse_arguments(cx, a)?.ok_or_else(|| cx.vm.type_error("Invalid URL"))?;
    with_host(cx,|vm,h| Ok(wrap_url(vm,h,url)))
}

/// What an object URL takes besides its blob, roughly.
pub(crate) const OBJECT_URL_BYTES: usize = 512;

impl crate::blob_js::BlobData {
    fn object_url_bytes(&self) -> usize { self.len().saturating_add(OBJECT_URL_BYTES) }
}

impl WebHost {
    pub fn revoke_document_blobs(&mut self) {
        // Each goes under the origin of the frame or page that made it, which its address names
        // unless that is opaque.
        let opaque: Vec<&Origin> = std::iter::once(&self.page.origin)
            .chain(self.frames.by_iframe.values().map(|f| &f.origin))
            .filter(|origin| matches!(origin, Origin::Opaque(_))).collect();
        for (raw, _) in self.blob_urls.drain() {
            let Ok(url) = Url::parse(&raw) else { continue };
            if self.worker.revoke_blob(&url.origin(), &url) { continue; }
            opaque.iter().any(|origin| self.worker.revoke_blob(origin, &url));
        }
        self.history_snapshot.blob_url_bytes = 0;
    }
}

#[test]
fn object_url_bytes_follow_registration_revocation_and_clear() {
    use makepad_web_net::MockTransport;
    use makepad_web_types::Size;

    let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), MockTransport::default());
    page.js.as_mut().unwrap().eval_with_host("
        const url = URL.createObjectURL(new Blob(['abc']));
        URL.createObjectURL(new Blob(['defgh']));
    ", "test", &mut page.host).unwrap();
    page.sync_history_snapshot();
    assert_eq!(page.host.history_snapshot.blob_url_bytes, 2 * OBJECT_URL_BYTES + 8);
    page.js.as_mut().unwrap().eval_with_host("
        URL.revokeObjectURL(url + '#fragment');
        URL.revokeObjectURL(url);
    ", "test", &mut page.host).unwrap();
    assert_eq!(page.host.history_snapshot.blob_url_bytes, OBJECT_URL_BYTES + 5);
    page.host.revoke_document_blobs();
    assert_eq!(page.host.history_snapshot.blob_url_bytes, 0);
    assert!(page.host.blob_urls.is_empty());
}

#[test]
fn an_address_is_compared_without_being_written_out() {
    let url = Url::parse("https://u@t.test:8443/a?b#c").unwrap();
    let text = url.as_str();
    assert!(shows_as(&url, &text));
    for other in ["", &text[..text.len() - 1], &format!("{text}d"), "https://t.test/"] { assert!(!shows_as(&url, other), "{other}"); }
    assert!(shows_as(&url.origin(), "https://t.test:8443"));
    assert!(shows_as(&"", ""));
}

#[cfg(test)]
fn history_page() -> (PageSession, impl Fn(&mut PageSession, &str) -> String) {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
    let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), makepad_web_net::MockTransport::default());
    let html = "<iframe id=f srcdoc='<p>x'></iframe>".into();
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    let run = |page: &mut PageSession, source: &str| {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(3));
        events.into_iter().find_map(|event| match event {
            crate::RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
            _ => None,
        }).expect("a script result")
    };
    run(&mut page, "0");
    (page, run)
}

#[test]
fn history_state_is_one_object_until_the_entry_changes() {
    let (mut page, run) = history_page();
    for window in ["window", "f.contentWindow"] {
        assert_eq!(run(&mut page, &format!("var w = {window}, h = w.history, seen = [], first, second;
            h.pushState({{ a: 1 }}, ''); first = h.state; first.b = 2; [h.state === first, h.state.b].join()")), "true,2", "{window}");
        assert_eq!(run(&mut page, "var refused; try { h.pushState({ a: 3 }, '', 'https://other.test/') } catch (e) { refused = e.name }
            [refused, h.state === first].join()"), "SecurityError,true", "{window}: a refused push changes nothing");
        assert_eq!(run(&mut page, "h.replaceState({ a: 1 }, ''); second = h.state; [second === first, second.b].join()"), "false,", "{window}");
        assert_eq!(run(&mut page, "second.b = 3; h.pushState({ a: 1 }, ''); [h.state === second, h.state.b].join()"), "false,", "{window}");
        run(&mut page, "w.onpopstate = e => { seen.push(e.state === h.state, JSON.stringify(e.state)); e.state.c = 4; first = e.state }; h.back()");
        assert_eq!(run(&mut page, "[...seen, h.state === first, h.state.c, first === second].join()"), "true,{\"a\":1},true,4,false", "{window}");
        run(&mut page, "w.onpopstate = null; w.dispatchEvent(new Event('pagehide'))");
        assert_eq!(run(&mut page, "h.state === first"), "true", "{window}");
    }
}

#[test]
fn script_cannot_reach_what_history_state_keeps() {
    let (mut page, run) = history_page();
    assert_eq!(run(&mut page, "history.pushState({ a: 1 }, ''); var h = history, first = h.state;
        Reflect.ownKeys(h).length + '' + h['\\0state']"), "0undefined");
    for poke in ["delete h['\\0state']", "h['\\0state'] = [,,]; delete h['\\0state'][1]", "Object.freeze(h['\\0state'])",
        "Object.defineProperty(h, '\\0state', { value: ['{\"a\":1}', 5] })", "Object.freeze(h)"] {
        assert_eq!(run(&mut page, &format!("{poke}; [h.state === first, h.state.a].join()")), "true,1", "{poke}");
    }
    assert_eq!(run(&mut page, "h.pushState({ a: 2 }, ''); first = h.state; [first.a, h.state === first].join()"), "2,true", "a frozen History");
    // Another host object in the place of `window.history` keeps its own slots.
    run(&mut page, "var url = new URL('https://t.test/?q=1'), params = url.searchParams, seen = [];
        Object.defineProperty(window, 'history', { value: url, configurable: true });
        onpopstate = e => seen.push(e.state === h.state, e.state.a); h.back()");
    assert_eq!(run(&mut page, "[...seen, url.searchParams === params, params.get('q')].join()"), "true,1,true,1");
}

pub(crate) fn for_each_iterable(cx: &mut JsContext, source: JsValue,
    visit: impl FnMut(&mut JsContext, JsValue) -> JsResult<()>) -> JsResult<()> {
    let method = cx.get_v(source, makepad_js::Atom::SYM_ITERATOR)?;
    visit_iterator(cx, source, method, visit)
}
fn visit_iterator(cx: &mut JsContext, source: JsValue, method: JsValue,
    mut visit: impl FnMut(&mut JsContext, JsValue) -> JsResult<()>) -> JsResult<()> {
    use makepad_js::Atom;
    cx.with_temp_roots(|cx| {
        let iter = cx.call(method, source, &[])?;
        if !iter.is_object() { return Err(cx.vm.type_error("Expected an iterator object")); }
        cx.root(iter);
        let next = cx.get_v(iter, Atom::NEXT)?;
        cx.root(next);
        loop {
            cx.vm.tick()?;
            let step = cx.call(next, iter, &[])?;
            if !step.is_object() { return Err(cx.vm.type_error("Expected an iterator result")); }
            let entry_mark = cx.root_mark();
            cx.root(step);
            let done = cx.get_v(step, Atom::DONE)?;
            if cx.vm.truthy(done) { return Ok(()); }
            let item = cx.get_v(step, Atom::VALUE)?;
            cx.root(item);
            let visited = visit(cx, item);
            if let Err(JsException::Thrown(error)) = visited {
                cx.root(error);
                let closed = cx.get_v(iter, Atom::RETURN).and_then(|f| {
                    if f.is_nullish() { Ok(JsValue::UNDEFINED) } else { cx.call(f, iter, &[]) }
                });
                if let Err(JsException::BudgetExceeded) = closed { return Err(JsException::BudgetExceeded); }
            }
            cx.root_reset(entry_mark);
            visited?;
        }
    })
}

pub(crate) fn init_pairs(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<(String,String)>> {
    init_pairs_checked(cx, v, false)
}
pub(crate) fn init_pairs_checked(cx: &mut JsContext, v: JsValue, byte_string: bool) -> JsResult<Vec<(String,String)>> {
    let Some(o) = v.as_obj() else { return Err(cx.vm.type_error("Expected a sequence or record")); };
    let mut pairs = Vec::new();
    let method = cx.get_v(v, makepad_js::Atom::SYM_ITERATOR)?;
    if !method.is_nullish() {
        visit_iterator(cx, v, method, |cx, pair| {
            if !pair.is_object() { return Err(cx.vm.type_error("Expected a pair")); }
            let (mut key, mut val) = (None, None);
            for_each_iterable(cx, pair, |cx, item| {
                if val.is_some() { return Err(cx.vm.type_error("Expected a pair")); }
                let text = cx.to_string(item)?.to_string();
                *if key.is_none() { &mut key } else { &mut val } = Some(text);
                Ok(())
            })?;
            let Some(pair) = key.zip(val) else { return Err(cx.vm.type_error("Expected a pair")) };
            pairs.push(pair);
            Ok(())
        })?;
    } else {
        let keys = cx.mop_own_keys(o)?;
        cx.root_atoms(&keys);
        let is_proxy = cx.vm.is_proxy(o);
        for key in keys {
            cx.vm.tick()?;
            let is_sym = cx.vm.atoms.is_symbol(key);
            let enumerable = if is_proxy {
                let obj_ctor = crate::js_host::own(cx.vm, cx.vm.global, "Object");
                let gopd = obj_ctor.as_obj().map(|oo| crate::js_host::own(cx.vm, oo, "getOwnPropertyDescriptor")).unwrap_or(JsValue::UNDEFINED);
                let k_val = if is_sym { JsValue::from_sym(makepad_js::value::SymId(key.0)) } else { cx.vm.new_string(&cx.vm.atoms.to_rc(key)) };
                let desc = cx.call(gopd, obj_ctor, &[v, k_val])?;
                desc.is_object() && { let e = cx.get_named(desc, "enumerable")?; cx.vm.truthy(e) }
            } else {
                cx.vm.own_flags(o, key).is_some_and(|f| f.0 & makepad_js::PropFlags::ENUMERABLE != 0)
            };
            if !enumerable { continue; }
            if is_sym { return Err(cx.vm.type_error("Cannot convert a Symbol value to a string")); }
            let name = cx.vm.atoms.to_rc(key);
            if byte_string && name.chars().any(|c| c as u32 > 255) { return Err(cx.vm.type_error("Invalid ByteString")); }
            let value = cx.get_v(v, key)?;
            let val = cx.to_string(value)?.to_string();
            if byte_string && val.chars().any(|c| c as u32 > 255) { return Err(cx.vm.type_error("Invalid ByteString")); }
            // Keys that differ only in unpaired surrogates become one record key.
            match name.contains('\u{fffd}').then(|| pairs.iter_mut().find(|(k, _)| **k == *name)).flatten() {
                Some((_, old)) => *old = val,
                None => pairs.push((name.to_string(), val)),
            }
        }
    }
    Ok(pairs)
}

pub(crate) fn new_params(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("URLSearchParams requires new")); }
    let v = arg(a,0);
    // Another URLSearchParams is read through its iterator, like any sequence.
    let params = if v.is_object() {
        UrlSearchParams(init_pairs(cx,v)?.into_iter().map(|(k, v)| (k.into(), v.into())).collect())
    } else if v.is_undefined() { UrlSearchParams::parse("") } else { UrlSearchParams::parse(&cx.to_string(v)?) };
    with_host(cx,|vm,h| { let id = h.fresh_id();h.host_params.insert(id,params);Ok(h.alloc(vm,HostClass::UrlSearchParams,id,vec![])) })
}

/// Whether `text` is what `value` displays, without writing it out.
pub(crate) fn shows_as(value: &impl std::fmt::Display, text: &str) -> bool {
    struct Rest<'a>(&'a str);
    impl std::fmt::Write for Rest<'_> {
        fn write_str(&mut self, part: &str) -> std::fmt::Result {
            self.0 = self.0.strip_prefix(part).ok_or(std::fmt::Error)?;
            Ok(())
        }
    }
    let mut rest = Rest(text);
    std::fmt::write(&mut rest, format_args!("{value}")).is_ok() && rest.0.is_empty()
}

pub(crate) fn component<'a>(u: &'a Url, key: &str) -> Cow<'a, str> {
    let host = || match u.host() {
        Some(Host::Domain(name)) => Cow::Borrowed(&**name),
        Some(address) => address.to_string().into(),
        None => "".into(),
    };
    let marked = |mark: char, part: Option<&str>| part.filter(|s| !s.is_empty()).map_or("".into(), |s| format!("{mark}{s}").into());
    match key {
        "protocol" => format!("{}:", u.scheme()).into(),
        "hostname" => host(),
        "host" => u.port().map_or_else(host, |p| format!("{}:{p}", host()).into()),
        "port" => u.port().map_or("".into(), |p| p.to_string().into()),
        "origin" => u.origin().to_string().into(),
        "pathname" => u.path().into(),
        "username" => u.username().into(),
        "password" => u.password().into(),
        "search" => marked('?', u.query()),
        "hash" => marked('#', u.fragment()),
        _ => u.to_string().into(),
    }
}

fn part(cx: &mut JsContext, t: JsValue, key: &str, location: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let u = if location {
        let target = crate::frame_proxy::resolve_location_ctx(vm, h, t)
            .ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let caller = crate::frame_proxy::caller_context(vm, h);
        if !crate::frame_proxy::contexts_same_origin_domain(h, caller, target) {
            return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked reading a cross-origin Location property"));
        }
        match target {
            Some(iframe) => h.frames.by_iframe.get(&iframe).map(|f| &f.url).unwrap_or(&h.page.url),
            None => &h.page.url,
        }
    } else {
        let id = h.receiver_id(vm, t, HostClass::Url)?;
        &h.host_urls[&id]
    };
    Ok(vm.new_string(&component(u, key)))
}

/// Runs the `key` setter of the URL standard; `false` when it leaves the URL alone.
fn apply_setter(url: &mut Url, key: &str, input: &str) -> bool {
    match key {
        "protocol" => url.set_protocol(input),
        "username" => url.set_username(input),
        "password" => url.set_password(input),
        "host" => url.set_host(input),
        "hostname" => url.set_hostname(input),
        "port" => url.set_port(input),
        "pathname" => url.set_pathname(input),
        "search" => { url.set_search(input); true }
        "hash" => { url.set_hash(input); true }
        _ => false,
    }
}

/// `old` with one component replaced, as `URL` and `Location` assign it. `None`
/// for an `href` that does not parse or a refused `protocol`.
pub(crate) fn rebuild_url(old: &Url, key: &str, input: &str) -> Option<Url> {
    if key == "href" {
        return Url::parse(input).ok();
    }
    let mut url = old.clone();
    (apply_setter(&mut url, key, input) || key != "protocol").then_some(url)
}

/// The URL a `Location` setter leads to; `None` when it leaves the document alone.
pub(crate) fn location_target(vm: &mut Vm, h: &WebHost, old: &Url, base: &Url, key: &str, text: &str)
    -> JsResult<Option<Url>> {
    let invalid = |vm: &mut Vm| h.dom_exception(vm, "SyntaxError", "Invalid location");
    if key == "href" {
        let mut url = Url::parse_with_base(text, base).map_err(|_| invalid(vm))?;
        // The query is written in the encoding of the document whose script asked.
        let caller = crate::frame_proxy::caller_context(vm, h);
        let doc = crate::frame_proxy::context_doc(h, caller).unwrap_or(h.page.doc);
        charset::encode_url_query(&mut url, text, h.document_charset(doc));
        return Ok(Some(url));
    }
    // Emptying a fragment keeps the `#`, where `URL.hash = ""` drops it; an address with nothing
    // to empty stays as it is.
    if key == "hash" && matches!(text, "" | "#") {
        if old.fragment().is_none_or(str::is_empty) { return Ok(None); }
        let mut bare = old.without_fragment();
        bare.push('#');
        return Ok(Url::parse(&bare).ok());
    }
    let mut url = old.clone();
    if key != "protocol" {
        apply_setter(&mut url, key, text);
        return Ok(Some(url));
    }
    let cleaned: String = text.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let scheme = cleaned.split(':').next().unwrap_or("");
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return Err(invalid(vm));
    }
    Ok((url.set_protocol(&cleaned) && matches!(url.scheme(), "http" | "https")).then_some(url))
}

/// `location.reload()`.
fn reload_location(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let target = crate::frame_proxy::resolve_location_ctx(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation"))?;
    let caller = crate::frame_proxy::caller_context(vm, h);
    if !crate::frame_proxy::contexts_same_origin_domain(h, caller, target) {
        return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked cross-origin Location.reload()"));
    }
    h.actions.push(target.map_or(HostAction::LocationReload, HostAction::FrameReload));
    Ok(JsValue::UNDEFINED)
}

/// The members of `Location` belong to each object itself ([LegacyUnforgeable]), so a page cannot
/// change what its address reads as.
pub(crate) fn make_location_unforgeable(vm: &mut Vm, location: ObjId) {
    let flags = PropFlags(PropFlags::ENUMERABLE);
    let attribute = |vm: &mut Vm, name: &str, get: NativeCallback, set: Option<NativeCallback>| {
        let key = vm.atoms.intern(name);
        let get = vm.new_native_fn(&format!("get {name}"), 0, get, false);
        vm.define_accessor(location, key, get, true, flags);
        if let Some(set) = set {
            let set = vm.new_native_fn(&format!("set {name}"), 1, set, false);
            vm.define_accessor(location, key, set, false, flags);
        }
    };
    macro_rules! parts { ($($key:literal),*) => { $(attribute(vm, $key, |cx, t, _| part(cx, t, $key, true),
        Some(|cx, t, a| set_location(cx, t, arg(a, 0), $key, false)));)* }; }
    parts!("href", "protocol", "host", "hostname", "port", "pathname", "search", "hash");
    attribute(vm, "origin", |cx, t, _| part(cx, t, "origin", true), None);
    attribute(vm, "ancestorOrigins", crate::frame_proxy::get_ancestor_origins, None);
    let operations: [(&str, u16, NativeCallback); 4] = [
        ("assign", 1, |cx, t, a| set_location_inner(cx, t, arg(a, 0), "href", false, false)),
        ("replace", 1, |cx, t, a| set_location_inner(cx, t, arg(a, 0), "href", true, true)),
        ("reload", 0, reload_location),
        ("toString", 0, |cx, t, _| part(cx, t, "href", true)),
    ];
    for (name, length, call) in operations {
        let key = vm.atoms.intern(name);
        let function = vm.new_native_fn(name, length, call, false);
        vm.define_value(location, key, JsValue::from_obj(function), flags);
    }
    let value_of = own(vm, vm.realm.object_proto, "valueOf");
    let key = vm.atoms.intern("valueOf");
    vm.define_value(location, key, value_of, PropFlags::NONE);
    vm.define_value(location, makepad_js::Atom::SYM_TO_PRIMITIVE, JsValue::UNDEFINED, PropFlags::NONE);
    // HTML §7.10.5.3: a Location's prototype cannot be replaced.
    vm.set_immutable_prototype(location);
    vm.set_always_extensible(location);
}

/// An SVG <a>'s link, however either href attribute was set.
pub(crate) fn svg_link(h: &WebHost, n: NodeId) -> Option<String> {
    h.svg_href(n).map(str::to_owned)
}

/// The `HTMLHyperlinkElementUtils` mixin of `<a>` and `<area>`; `href` itself
/// is the reflected attribute.
fn install_hyperlink_utils(vm: &mut Vm, h: &WebHost) {
    for interface in ["HTMLAnchorElement", "HTMLAreaElement"] {
        let p = h.bootstrap_root_proto(interface);
        accessor(vm, p, "origin", Some(|cx, t, _| hyperlink_get(cx, t, "origin")), None);
        macro_rules! parts { ($($key:literal),*) => { $(accessor(vm, p, $key,
            Some(|cx, t, _| hyperlink_get(cx, t, $key)),
            Some(|cx, t, a| hyperlink_set(cx, t, arg(a, 0), $key)));)* }; }
        parts!("protocol", "username", "password", "host", "hostname", "port", "pathname", "search", "hash");
        method(vm, p, "toString", 0, |cx, t, _| {
            let (vm, h, n) = node_parts(cx, t)?;
            if !h.page.dom.element_data(n).is_some_and(|e| e.is_html("a") || e.is_html("area")) {
                return Err(vm.type_error("Not a hyperlink element"));
            }
            // The `href` value itself, whatever script put over the property.
            let value = match hyperlink_url(h, n) {
                Some(url) => url.to_string(),
                None => h.page.dom.get_attr(n, "href").unwrap_or("").to_owned(),
            };
            Ok(vm.new_string(&value))
        });
    }
}

fn hyperlink_url(h: &WebHost, n: NodeId) -> Option<Url> {
    let href = h.page.dom.get_attr(n, "href")?;
    let doc = h.owner_document(n);
    let mut url = Url::parse_with_base(href, &h.document_base(doc)).ok()?;
    charset::encode_url_query(&mut url, href, h.document_charset(doc));
    Some(url)
}

fn hyperlink_get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    Ok(match hyperlink_url(h, n) {
        Some(url) => vm.new_string(&component(&url, key)),
        None => vm.new_string(if key == "protocol" { ":" } else { "" }),
    })
}

fn hyperlink_set(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str) -> JsResult<JsValue> {
    let input = cx.to_string(v)?;
    let changed = with_dom_node(cx, t, |_, h, n| {
        let Some(mut url) = hyperlink_url(h, n) else { return Ok(false) };
        if !apply_setter(&mut url, key, &input) { return Ok(false); }
        set_attr(h, n, "href", Some(&url.to_string()));
        Ok(true)
    })?;
    if changed { mutated(cx, JsValue::UNDEFINED) } else { Ok(JsValue::UNDEFINED) }
}

fn set_url(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Url))?;
    let input = cx.to_string(v)?;
    let (vm, h) = host_parts(cx)?;
    if let Some(url) = rebuild_url(&h.host_urls[&id], key, &input) {
        h.host_params.insert(id, UrlSearchParams(url.search_params()));
        h.host_urls.insert(id, url);
    } else if key == "href" {
        return Err(vm.type_error("Invalid URL"));
    }
    Ok(JsValue::UNDEFINED)
}

fn params_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::UrlSearchParams))?;
    let required = match op {"sort"|"toString"|"size"=>0,"append"|"set"=>2,_=>1};
    if a.len()<required{return Err(cx.vm.type_error("Missing URLSearchParams argument"));}
    let k = if required == 0 { None } else { Some(cx.to_string(a[0])?) };
    let filter = if matches!(op, "delete" | "has") && !arg(a, 1).is_undefined() { Some(cx.to_string(a[1])?) } else { None };
    let val = if matches!(op, "append" | "set") { Some(cx.to_string(arg(a, 1))?) } else { None };
    let (k, val) = (k.as_deref().unwrap_or(""), val.as_deref().unwrap_or(""));
    let (vm, h) = host_parts(cx)?;
    let p = h.host_params.get_mut(&id).unwrap();
    match op {
        "get" => return Ok(p.get(k).map_or(JsValue::NULL, |s| vm.new_string(s))),
        "getAll" => {
            let values = p.get_all(k).map(|s| vm.new_string(s)).collect();
            return Ok(JsValue::from_obj(vm.new_array(values)));
        }
        "has" => return Ok(JsValue::from_bool(p.get_all(k).any(|s|filter.as_deref().is_none_or(|v|v==s)))),
        "size" => return Ok(JsValue::number(p.0.len() as f64)),
        "toString" => return Ok(vm.new_string(&p.to_string())),
        "append" => p.append(k, val),
        "set" => p.set(k, val),
        "delete" if filter.is_some()=>p.0.retain(|(key,value)|key!=k || Some(value.as_str())!=filter.as_deref()),
        "delete" => p.delete(k),
        _ => p.sort(),
    }
    if let Some(url) = h.host_urls.get_mut(&id) {
        url.set_form_query(p.to_string());
    }
    Ok(JsValue::UNDEFINED)
}

/// The child browsing context `history` object `t` belongs to (`None` = the page's), with
/// its document. Throws once that document is no longer fully active.
fn history_frame(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Option<(NodeId, NodeId)>> {
    let id = h.receiver_id(vm, t, HostClass::History)?;
    if id == 0 { return Ok(None); }
    let (frame, doc) = (crate::shadow_js::node_id(id & u64::from(u32::MAX)), crate::shadow_js::node_id(id >> 32));
    if h.frames.by_iframe.get(&frame).is_some_and(|f| f.active && f.doc == doc) && h.is_in_active_doc(frame) {
        return Ok(Some((frame, doc)));
    }
    Err(h.dom_exception(vm, "SecurityError", "The document is not fully active"))
}

fn go(cx: &mut JsContext, t: JsValue, delta: isize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let frame = history_frame(vm, h, t)?.map(|(f, _)| f);
    // A document that is being left for another stays with that navigation.
    if frame.is_some_and(|f| h.frames.in_beforeunload.contains(&f)) { return Ok(JsValue::UNDEFINED); }
    match (delta, frame) {
        (0, Some(f)) => h.actions.push(HostAction::FrameReload(f)),
        (0, None) => h.actions.push(HostAction::LocationReload),
        _ => {
            let window = crate::frame_proxy::top_context_of(h, frame);
            h.actions.push(HostAction::HistoryGo(window, delta));
        }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn parse_state(cx: &mut JsContext, json: Option<&str>) -> JsResult<JsValue> {
    let Some(json) = json else { return Ok(JsValue::NULL) };
    let f = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).json_parse))?;
    let text = cx.vm.new_string(json);
    cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[text])
}

/// The object `history` last gave out, if it was made of `json`. A `History` keeps the two in
/// its internal slots, as the JSON and the object, where script can neither read nor change them.
fn kept_state(vm: &Vm, history: JsValue, json: Option<&str>) -> Option<JsValue> {
    let &[of, state] = vm.host_internal(history.as_obj()?)? else { return None };
    (vm.str_slice(of.as_str_id()?) == json?).then_some(state)
}

/// The state whose JSON is `json`, made anew; reads of `history.state` give the same object
/// ([`kept_state`]) until the next. `history` is a `History`.
fn shared_state(cx: &mut JsContext, history: JsValue, json: Option<&str>) -> JsResult<JsValue> {
    let (Some(text), Some(history)) = (json, history.as_obj()) else { return parse_state(cx, json) };
    let mark = cx.root_mark();
    let state = parse_state(cx, json)?;
    cx.root(state);
    let of = cx.vm.new_string(text);
    if let Some(slots) = cx.vm.host_internal_mut(history) {
        slots.clear();
        slots.extend([of, state]);
    }
    cx.root_reset(mark);
    Ok(state)
}

/// The `state` of an event at `window`. With `json`, that of a `popstate`, it is what the
/// window's `history.state` is from now; other events have none and leave that as it is.
pub(crate) fn arrived_state(cx: &mut JsContext, window: ObjId, json: Option<&str>) -> JsResult<JsValue> {
    if json.is_none() { return Ok(JsValue::NULL); }
    // The window's own `History`, whatever script defined as `window.history`.
    let history = with_host(cx, |vm, h| Ok(h.window_slots.atoms().iter().find_map(|&slot| match vm.get_own(window, slot) {
        Some((SlotValue::Data(v), _)) => h.try_id(vm, v, HostClass::History).map(|_| v),
        _ => None,
    })))?;
    shared_state(cx, history.unwrap_or(JsValue::UNDEFINED), json)
}

fn state_change(cx: &mut JsContext, t: JsValue, a: &[JsValue], replace: bool) -> JsResult<JsValue> {
    let frame = with_host(cx, |vm, h| history_frame(vm, h, t))?;
    let path = if arg(a, 2).is_nullish() { None } else { Some(cx.to_string(a[2])?) };
    // State must be structured-cloneable (`DataCloneError`); it is then kept as JSON.
    let payload = crate::structured_wire::serialize_with_transfer(cx, arg(a, 0), JsValue::UNDEFINED, None)?;
    if payload.nodes.iter().any(|node| matches!(node, crate::structured_wire::WireNode::WasmModule(_))) {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "DataCloneError", "A WebAssembly.Module cannot be stored")));
    }
    let f = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).json_stringify))?;
    let json = cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[arg(a, 0)])?;
    let state = if json.is_undefined() { None } else { Some(cx.to_string(json)?.to_string()) };
    let (vm, h) = host_parts(cx)?;
    // The document may have gone while the state was serialized.
    history_frame(vm, h, t)?;
    let (old, base) = match frame {
        Some((f, _)) => {
            let state = &h.frames.by_iframe[&f];
            (state.url.clone(), h.document_base(state.doc))
        }
        None => (h.page.url.clone(), h.page.base.clone()),
    };
    let url = if let Some(path) = path.filter(|s| !s.is_empty()) {
        Url::parse_with_base(&path, &base).map_err(|_| h.dom_exception(vm, "SecurityError", "Invalid history URL"))?
    } else {
        old.clone()
    };
    // HTML "can have its URL rewritten": the address is compared with the document's, so an
    // `about:blank` of any origin may change its query or fragment.
    let shown = match frame {
        Some((f, _)) => &h.document_url(h.frames.by_iframe[&f].doc),
        None => &h.page.url,
    };
    let rewritable = url.same_scheme_and_authority(shown) && match url.scheme() {
        "http" | "https" => true,
        "file" => url.path() == shown.path(),
        _ => url.path() == shown.path() && url.query() == shown.query(),
    };
    if !rewritable && url != old {
        return Err(h.dom_exception(vm, "SecurityError", "History URL belongs to another origin"));
    }
    // The next read makes the new state; one that was refused above leaves the old as it is.
    if let Some(slots) = t.as_obj().and_then(|history| vm.host_internal_mut(history)) { slots.clear(); }
    if let Some((f, doc)) = frame {
        let replace = replace || h.frames.by_iframe[&f].initial_document;
        h.documents.urls.insert(doc, url.clone());
        h.frames.by_iframe.get_mut(&f).unwrap().url = url.clone();
        h.change_frame_state(f, old, state, !replace);
        return Ok(JsValue::UNDEFINED);
    }
    h.set_document_url(url.clone());
    if !replace { h.history_pushed(); }
    h.history_snapshot.state_json = state.clone();
    h.actions.push(if replace { HostAction::ReplaceState(url, state) } else { HostAction::PushState(url, state) });
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn set_location(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str, replace: bool) -> JsResult<JsValue> {
    set_location_inner(cx, t, v, key, replace, key == "href")
}

fn set_location_inner(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str, replace: bool, allow_cross_origin: bool) -> JsResult<JsValue> {
    let text = cx.to_string(v)?;
    if let Some(fid) = with_host(cx, |vm, h| {
        if let Some(target) = crate::frame_proxy::resolve_location_ctx(vm, h, t) {
            let caller = crate::frame_proxy::caller_context(vm, h);
            if !crate::frame_proxy::contexts_same_origin_domain(h, caller, target) && !allow_cross_origin {
                return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked cross-origin Location navigation"));
            }
            let destination = (key == "href").then(|| Url::parse_with_base(&text, &crate::frame_proxy::entry_base(vm, h)).ok()).flatten();
            if target.is_some() && !crate::frame_proxy::may_navigate(h, caller, target, destination.as_ref()) {
                return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked navigating an ancestor frame of another origin"));
            }
            return Ok(target.map(|f| u64::from(f.0.get())));
        }
        Ok(None)
    })? {
        return crate::frames_nav::set_frame_location(cx, fid, &text, key, replace);
    }
    let moved_within = with_host(cx, |vm, h| {
        let caller = crate::frame_proxy::caller_context(vm, h);
        let same_origin = crate::frame_proxy::contexts_same_origin_domain(h, caller, None);
        if !same_origin && !allow_cross_origin {
            return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked cross-origin Location modification"));
        }
        let destination = (key == "href").then(|| Url::parse_with_base(&text, &crate::frame_proxy::entry_base(vm, h)).ok()).flatten();
        if !crate::frame_proxy::may_navigate(h, caller, None, destination.as_ref()) {
            return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked top navigation without user activation"));
        }
        let base = crate::frame_proxy::entry_base(vm, h);
        let Some(u) = location_target(vm, h, &h.page.url, &base, key, &text)? else { return Ok(false) };
        // Script of another origin runs no code here, and is not told.
        if !same_origin && u.scheme() == "javascript" { return Ok(false); }
        if u.scheme() == "file" && (!h.page.is_file || !h.config.allow_file_urls) {
            return Err(h.dom_exception(vm, "SecurityError", "Local file navigation is disallowed"));
        }
        if key == "href" && u.fragment().is_none() && u == h.page.url {
            h.actions.push(HostAction::LocationReload);
            return Ok(false);
        }
        let fragment_only = u.fragment().is_some() && h.page.url.eq_excluding_fragment(&u);
        if key == "hash" || fragment_only {
            if u.fragment() != h.page.url.fragment() {
                let old = h.page.url.clone();
                h.set_document_url(u.clone());
                if !replace { h.history_pushed(); }
                h.history_snapshot.state_json = None;
                h.scroll_to_fragment(u.fragment().unwrap_or(""));
                h.actions.push(HostAction::LocationHash(old, u, replace));
                return Ok(true);
            }
        } else {
            h.actions.push(HostAction::LocationNavigate { url: u, replace, user_activated: h.has_user_activation() });
        }
        Ok(false)
    })?;
    // `popstate` belongs to the assignment itself; `hashchange` follows as a task.
    if moved_within { fire_fragment_popstate(cx, None)?; }
    Ok(JsValue::UNDEFINED)
}

/// A script-clicked link to a place in the top document: there when `click` returns.
/// `false` when `url` leads elsewhere.
pub(crate) fn follow_fragment_link(cx: &mut JsContext, url: &Url) -> JsResult<bool> {
    let within = with_host(cx, |_, h| {
        let Some(fragment) = url.fragment() else { return Ok(false) };
        if !h.page.url.eq_excluding_fragment(url) { return Ok(false); }
        let old = h.page.url.clone();
        // The address it already has adds no entry and no `hashchange`.
        let same = old.fragment() == url.fragment();
        if !same {
            h.set_document_url(url.clone());
            h.history_pushed();
            h.history_snapshot.state_json = None;
        }
        h.scroll_to_fragment(fragment);
        h.actions.push(HostAction::LocationHash(old, url.clone(), same));
        Ok(true)
    })?;
    if within { fire_fragment_popstate(cx, None)?; }
    Ok(within)
}

/// The `popstate` of a fragment navigation in `frame`, where `None` is the page.
pub(crate) fn fire_fragment_popstate(cx: &mut JsContext, frame: Option<NodeId>) -> JsResult<()> {
    crate::frames::with_frame(cx, Some(frame), |cx| {
        let (target, event) = with_host(cx, |vm, h| {
            let (_, event) = h.new_event(vm, "PopStateEvent", crate::events_js::LiveEvent::new("popstate", false, false, JsValue::NULL));
            field(vm, event.as_obj().unwrap(), "state", JsValue::NULL);
            field(vm, event.as_obj().unwrap(), "hasUAVisualTransition", JsValue::FALSE);
            Ok((JsValue::from_obj(vm.global), event))
        })?;
        crate::events_js::dispatch(cx, target, event).map(|_| ())
    })
}

impl WebHost {
    /// Script sees the entry it is about to add at once.
    pub(crate) fn history_pushed(&mut self) {
        self.history_snapshot.cursor += 1;
        self.history_snapshot.length = self.history_snapshot.cursor + 1;
    }
}

impl PageSession {
    pub(crate) fn sync_history_snapshot(&mut self) {
        let snapshot = &mut self.host.history_snapshot;
        (snapshot.length, snapshot.cursor) = (self.history.len(), self.history.cursor());
        match self.history.current() {
            Some(entry) => snapshot.state_json.clone_from(&entry.state_json),
            None => snapshot.state_json = None,
        }
    }
    pub(crate) fn fire_popstate(&mut self, state: Option<&str>, events: &mut Events) {
        self.fire(None, "popstate", "PopStateEvent", false, false, EventInit { state: Some(state), flags: &[("hasUAVisualTransition", false)], ..Default::default() }, events);
    }
    pub(crate) fn traversal_events(&mut self, old: &str, entry: &HistoryEntry, events: &mut Events) {
        let doc = self.document;
        if self.host.frames.joint.manual_scroll.contains(&0) { self.restore = None; }
        if self.traverse_frames(events) { return; }
        self.fire_popstate(entry.state_json.as_deref(), events);
        if self.document == doc && old.split_once('#').map(|s| s.1) != entry.url.split_once('#').map(|s| s.1) {
            self.hash_event(old, &entry.url, events);
        }
    }
    pub(crate) fn hash_event(&mut self, old: &str, new: &str, events: &mut Events) {
        self.fire(
            None,
            "hashchange",
            "HashChangeEvent",
            false,
            false,
            EventInit { strings: &[("oldURL", old), ("newURL", new)], ..Default::default() },
            events,
        );
    }
    pub(crate) fn apply_history_action(&mut self, action: HostAction, events: &mut Events) {
        let replace = matches!(action, HostAction::ReplaceState(..) | HostAction::LocationHash(_, _, true));
        let hash = if let HostAction::LocationHash(old, _, _) = &action { Some(old.to_string()) } else { None };
        let (url, state) = match action {
            HostAction::PushState(u, s) | HostAction::ReplaceState(u, s) => (u, s),
            HostAction::LocationHash(_, u, _) => (u, None),
            HostAction::HistoryGo(None, delta) => return self.traverse(delta, events),
            HostAction::HistoryGo(Some(popup), delta) => return self.traverse_popup(popup, delta, events),
            HostAction::LocationReload => return self.reload(events),
            HostAction::LocationNavigate { url: u, .. } if u.scheme() == "javascript" => {
                let raw = u.to_string();
                let code = crate::events_extra::percent_decode(raw.strip_prefix("javascript:").unwrap_or(""));
                let doc = self.host.page.doc;
                let Some(code) = self.allowed_navigation_code(doc, None, code) else { return self.report_violations(events) };
                return self.eval_javascript_url(&code, events);
            }
            HostAction::LocationNavigate { url, replace, user_activated } => return self.navigate_location(url, replace, user_activated, events),
            _ => unreachable!(),
        };
        self.save_scroll();
        let address = url.to_string();
        let html = self.history.current().and_then(|e| e.html.clone());
        let entry = HistoryEntry {
            url: address.clone(),
            state_json: state,
            document: self.document,
            html,
            scroll: self.host.paint_tree.viewport_scroll,
        };
        if replace && !self.history.is_empty() {
            self.history.set_entry(self.history.cursor(), entry);
        } else {
            self.history.push(entry);
            self.host.frames.joint.truncate(self.history.cursor());
        }
        self.url.clone_from(&address);
        let hash = hash.map(|old| (old, address.clone(), url.fragment().unwrap_or("").to_owned()));
        self.host.set_document_url(url);
        self.history_changed(events);
        page_event(events, PageEvent::UrlChanged(address));
        if let Some((old, address, fragment)) = hash {
            // While the document loads, the target may not be there yet.
            if self.loading { self.restore = Some(Restore::Fragment(fragment)); }
            self.host.dirty.paint = true;
            if old != address { self.hash_event(&old, &address, events); }
        }
    }
}

/// The document and area of the Storage receiver, independent of the calling realm.
#[derive(Clone, Copy)]
struct StorageArea {
    doc: Option<NodeId>,
    kind: crate::DevToolsStorageKind,
}

fn storage_area(cx: &mut JsContext, t: JsValue) -> JsResult<StorageArea> {
    let (vm, h) = host_parts(cx)?;
    // The id carries the document (`raw >> 1`, `0` = top-level) and the area (`raw & 1`).
    let raw=h.receiver_id(vm,t,HostClass::Storage)?;
    let doc=(raw>>1!=0).then(|| crate::shadow_js::node_id(raw>>1));
    let kind = if raw&1 == 0 { crate::DevToolsStorageKind::Local } else { crate::DevToolsStorageKind::Session };
    Ok(StorageArea { doc, kind })
}

fn storage_request(cx: &mut JsContext, area: StorageArea, op: StorageOp) -> JsResult<StorageValue> {
    let (vm, h) = host_parts(cx)?;
    h.storage_request(area.doc, area.kind, op).map_err(|e| match e {
        StorageError::Denied => h.dom_exception(vm, "SecurityError", "Storage access denied"),
        StorageError::Quota => h.dom_exception(vm, "QuotaExceededError", "Storage quota exceeded"),
    })
}
fn storage_value(cx: &mut JsContext,value: StorageValue) -> JsValue {
    match value {
        StorageValue::Text(s) => s.map_or(JsValue::NULL, |s| cx.vm.new_string(&s)),
        StorageValue::Length(len) => JsValue::number(len as f64),
        StorageValue::Changed(_) => JsValue::UNDEFINED,
        StorageValue::Entries(_) => unreachable!(),
    }
}
fn storage_op(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    let area = storage_area(cx, t)?;
    let request = match (op, a) {
        ("length", _) => StorageOp::Length,
        ("clear", _) => StorageOp::Clear,
        ("key", &[index, ..]) => StorageOp::Key(cx.to_uint32(index)? as usize),
        ("getItem", &[key, ..]) => StorageOp::Get(cx.to_string(key)?.to_string()),
        ("removeItem", &[key, ..]) => StorageOp::Remove(cx.to_string(key)?.to_string()),
        ("setItem", &[key, value, ..]) => StorageOp::Set(cx.to_string(key)?.to_string(), cx.to_string(value)?.to_string()),
        _ => return Err(cx.vm.type_error("Missing required Storage argument")),
    };
    let result=storage_mutation(cx,area,request)?;
    Ok(storage_value(cx,result))
}

/// Runs a storage operation, queueing a `storage` event for each other window that shares
/// the area when it changed something (HTML §12.2.4).
fn storage_mutation(cx: &mut JsContext, area: StorageArea, op: StorageOp) -> JsResult<StorageValue> {
    // With no other window of the area there is nobody to tell.
    if !matches!(op, StorageOp::Set(..) | StorageOp::Remove(_) | StorageOp::Clear)
        || with_host(cx, |_, h| Ok(h.storage_targets(area).is_empty()))? { return storage_request(cx, area, op); }
    let (key,new) = match &op {
        StorageOp::Set(key,value) => (Some(key.clone()),Some(value.clone())),
        StorageOp::Remove(key) => (Some(key.clone()),None),
        StorageOp::Clear => (None,None),
        _ => return storage_request(cx,area,op),
    };
    let old = match &key {
        Some(key) => match storage_request(cx,area,StorageOp::Get(key.clone()))? {
            StorageValue::Text(old) => old,
            _ => None,
        },
        _ => None,
    };
    let result = storage_request(cx,area,op)?;
    if result == StorageValue::Changed(true) {
        with_host(cx,|_,h| {
            h.queue_storage_events(area,StorageChange { key,old,new,url: String::new() });
            Ok(())
        })?;
    }
    Ok(result)
}

/// What one `storage` event reports; `url` is the changing document's address.
#[derive(Clone)]
pub(crate) struct StorageChange {
    pub(crate) key: Option<String>,
    pub(crate) old: Option<String>,
    pub(crate) new: Option<String>,
    pub(crate) url: String,
}

impl WebHost {
    fn queue_storage_events(&mut self,area: StorageArea,mut change: StorageChange) {
        change.url = self.document_url(area.doc.unwrap_or(self.page.doc)).as_str();
        let session = area.kind == crate::DevToolsStorageKind::Session;
        let mut targets = self.storage_targets(area);
        let last = targets.pop();
        for target in targets {
            self.timers.schedule_storage_event(crate::frames::FrameTask::of(self,target),session,change.clone());
        }
        if let Some(target) = last {
            self.timers.schedule_storage_event(crate::frames::FrameTask::of(self,target),session,change);
        }
    }

    /// The other windows that share the area, in document order.
    fn storage_targets(&self,area: StorageArea) -> Vec<Option<NodeId>> {
        if self.frames.by_iframe.is_empty() { return Vec::new(); }
        let session = area.kind == crate::DevToolsStorageKind::Session;
        let source_doc = area.doc.unwrap_or(self.page.doc);
        let source = self.frames.frame_of_doc(source_doc);
        let origin = self.document_origin(source_doc);
        let top = crate::frame_proxy::top_context_of(self,source);
        let mut targets: Vec<_> = std::iter::once(None)
            .chain(self.frames.by_iframe.iter().filter(|(_,f)| f.active).map(|(&id,_)| Some(id)))
            .filter(|&ctx| ctx != source
                // A session area belongs to one top-level browsing context.
                && (!session || crate::frame_proxy::top_context_of(self,ctx) == top)
                && crate::frame_proxy::context_doc(self,ctx).is_some_and(|doc| self.is_active_doc(doc) && self.document_origin(doc).same_origin(&origin)))
            .collect();
        targets.sort_by_key(|ctx| ctx.map(|n| n.0));
        targets
    }
}

/// The script object of a storage area: the platform object behind the proxy that gives it
/// named properties (HTML §12.2).
pub(crate) fn new_storage(vm: &mut Vm,h: &mut WebHost,id: u64) -> JsValue {
    let target=h.alloc(vm,HostClass::Storage,id,vec![]);
    vm.temp_roots.push(target);
    let handler=h.realm_intrinsics(vm).storage_handler;
    let proxy=vm.alloc_proxy(target.as_obj(),Some(handler),false,false);
    vm.temp_roots.pop();
    JsValue::from_obj(proxy)
}

/// The item a property name stands for, when no property of the object or its prototypes
/// shadows it (Web IDL named property visibility).
fn named_item(cx: &mut JsContext,target: JsValue,key: JsValue) -> JsResult<Option<JsValue>> {
    if key.is_symbol() {return Ok(None)}
    let property=cx.to_property_key(key)?;
    if cx.mop_has(target.as_obj().unwrap(),property)? {return Ok(None)}
    let name=cx.to_string(key)?.to_string();
    let area = storage_area(cx, target)?;
    Ok(match storage_request(cx,area,StorageOp::Get(name))? {
        StorageValue::Text(Some(value)) => Some(cx.vm.new_string(&value)),
        _ => None,
    })
}
fn set_item(cx: &mut JsContext,target: JsValue,key: JsValue,value: JsValue) -> JsResult<()> {
    let name=cx.to_string(key)?.to_string();
    let value=cx.to_string(value)?.to_string();
    let area = storage_area(cx, target)?;
    storage_mutation(cx,area,StorageOp::Set(name,value)).map(|_| ())
}

/// The proxy traps of a `Storage` object: its items are its properties.
pub(crate) fn build_storage_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    // The original operations, for symbol properties.
    let reflect = own(vm,vm.global,"Reflect").as_obj().unwrap();
    for (name,slot) in [("defineProperty","define"),("getOwnPropertyDescriptor","descriptor")] {
        let f = own(vm,reflect,name);
        field(vm,handler,slot,f);
    }
    method(vm,handler,"get",3,|cx,_,a| {
        if let Some(value) = named_item(cx,a[0],a[1])? { return Ok(value); }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(a[0].as_obj().unwrap(),key,a[2])
    });
    method(vm,handler,"set",4,|cx,_,a| {
        let ours = a[3].as_obj().and_then(|o| cx.vm.proxy_info(o)).is_some_and(|p| p.target == a[0].as_obj());
        if ours && !a[1].is_symbol() {
            set_item(cx,a[0],a[1],a[2])?;
            return Ok(JsValue::TRUE);
        }
        let key = cx.to_property_key(a[1])?;
        cx.set_prop(a[0].as_obj().unwrap(),key,a[2],a[3]).map(JsValue::from_bool)
    });
    method(vm,handler,"has",2,|cx,_,a| {
        if named_item(cx,a[0],a[1])?.is_some() { return Ok(JsValue::TRUE); }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(),key).map(JsValue::from_bool)
    });
    method(vm,handler,"deleteProperty",2,|cx,_,a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if a[1].is_symbol() || cx.mop_has(target,key)? {
            return cx.mop_delete(target,key).map(JsValue::from_bool);
        }
        // Removing an absent item is already a no-op, so no need to read it first.
        let name = cx.to_string(a[1])?.to_string();
        let area = storage_area(cx, a[0])?;
        storage_mutation(cx,area,StorageOp::Remove(name))?;
        Ok(JsValue::TRUE)
    });
    method(vm,handler,"getOwnPropertyDescriptor",2,|cx,t,a| {
        let Some(value) = named_item(cx,a[0],a[1])? else {
            let f = own(cx.vm,t.as_obj().unwrap(),"descriptor");
            return cx.call(f,t,a);
        };
        let desc = cx.vm.new_object();
        field(cx.vm,desc,"value",value);
        for k in ["configurable","enumerable","writable"] { field(cx.vm,desc,k,JsValue::TRUE); }
        Ok(JsValue::from_obj(desc))
    });
    method(vm,handler,"defineProperty",3,|cx,t,a| {
        if a[1].is_symbol() {
            let f = own(cx.vm,t.as_obj().unwrap(),"define");
            return cx.call(f,t,a);
        }
        let desc = a[2].as_obj().unwrap();
        for k in ["get","set"] {
            let key = cx.vm.atoms.intern(k);
            if cx.mop_has(desc,key)? { return Ok(JsValue::FALSE); }
        }
        let key = cx.vm.atoms.intern("value");
        if !cx.mop_has(desc,key)? { return Ok(JsValue::FALSE); }
        let value = cx.get_prop(desc,key,a[2])?;
        set_item(cx,a[0],a[1],value)?;
        Ok(JsValue::TRUE)
    });
    method(vm,handler,"ownKeys",1,|cx,_,a| {
        let target = a[0].as_obj().unwrap();
        let mut keys = Vec::new();
        let area = storage_area(cx, a[0])?;
        if let StorageValue::Entries(entries) = storage_request(cx,area,StorageOp::Entries)? {
            for (name,_) in entries {
                let key = cx.vm.atoms.intern(&name);
                if !cx.mop_has(target,key)? { keys.push(cx.vm.new_string(&name)); }
            }
        }
        for atom in cx.vm.own_keys(target) { keys.push(cx.vm.atom_to_value(atom)); }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    method(vm,handler,"preventExtensions",1,|_,_,_| Ok(JsValue::FALSE));
    handler
}

fn base64(cx: &mut JsContext,t: JsValue,a: &[JsValue],encode: bool) -> JsResult<JsValue> {
    crate::window_attributes::receiver(cx, t, true)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let text=cx.to_string(a[0])?;
    let invalid=|cx: &mut JsContext| with_host(cx,|vm,h|Err(h.dom_exception(vm,"InvalidCharacterError","Invalid base64 or Latin-1 input")));
    if encode {
        cx.vm.check_alloc(text.len())?;
        let Some(bytes)=text.chars().map(|c|u8::try_from(c as u32).ok()).collect::<Option<Vec<_>>>() else {return invalid(cx)};
        cx.vm.check_string_len(bytes.len().div_ceil(3).saturating_mul(4))?;
        let encoded=makepad_base64::base64_encode(&bytes,&makepad_base64::BASE64_STANDARD);
        Ok(cx.vm.new_string(std::str::from_utf8(&encoded).unwrap()))
    } else {
        cx.vm.check_alloc(text.len().saturating_add(2))?;
        let mut bytes: Vec<_> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let Ok(data) = makepad_web_net::schemes::prepare_base64(&mut bytes) else { return invalid(cx); };
        cx.vm.check_string_len(data.saturating_mul(6)/4)?;
        let Ok(raw)=makepad_base64::base64_decode(&bytes) else {return invalid(cx)};
        let out:String=raw.into_iter().map(char::from).collect();
        Ok(cx.vm.new_string(&out))
    }
}

pub(crate) fn new_decoder(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("TextDecoder requires new")); }
    let charset=charset::from_label(&string(cx,a,0,"utf-8")?)
        .filter(|c|c.supports_text_decoder())
        .ok_or_else(||cx.vm.range_error("Unsupported encoding"))?;
    let opts=arg(a,1);
    let mut flag=|name| {if opts.is_nullish() {Ok(false)} else {let v=prop(cx,opts,name)?;Ok(cx.vm.truthy(v))}};
    let decoder=TextDecoder::new(charset,flag("fatal")?,flag("ignoreBOM")?);
    with_host(cx,|vm,h| {let id=h.fresh_id();h.host_decoders.insert(id,decoder);Ok(h.alloc(vm,HostClass::TextDecoder,id,vec![]))})
}
fn decoder_get(cx: &mut JsContext,t: JsValue,key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id=h.receiver_id(vm,t,HostClass::TextDecoder)?;let d=&h.host_decoders[&id];
    Ok(match key {"fatal"=>JsValue::from_bool(d.fatal()),"ignoreBOM"=>JsValue::from_bool(d.ignore_bom()),
        _=>vm.new_string(d.charset().encoding_name())})
}
pub(crate) fn utf8_lossy_len(bytes: &[u8]) -> usize {
    bytes.utf8_chunks().map(|c|c.valid().len() + if c.invalid().is_empty() {0} else {3}).sum()
}
/// Web IDL BufferSource without AllowShared or AllowResizable. Detachment
/// affects the bytes copied later, not the result of the brand check.
pub(crate) fn is_buffer_source(vm: &Vm, v: JsValue) -> bool {
    let Some(obj) = v.as_obj() else { return false };
    let backing = vm.typed_array_info(obj).map(|view| view.buffer)
        .or_else(|| vm.data_view_info(obj).map(|view| view.buffer)).unwrap_or(obj);
    vm.is_array_buffer(backing) && !vm.is_resizable_buffer_source(obj)
}

fn decode(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let input=arg(a,0);
    let id=with_host(cx,|vm,h| {
        let id=h.receiver_id(vm,t,HostClass::TextDecoder)?;
        if !input.is_undefined() && !vm.is_fixed_buffer_source(input) {return Err(vm.type_error("Expected a fixed-length BufferSource"));}
        Ok(id)
    })?;
    let opts=arg(a,1);
    let stream=!opts.is_nullish() && {let v=prop(cx,opts,"stream")?;cx.vm.truthy(v)};
    let (vm, h) = host_parts(cx)?;
    let decoder=h.host_decoders.get_mut(&id).unwrap();
    // Reading the options can detach the buffer, which then holds nothing.
    let text=decoder.decode(vm,(!input.is_undefined()).then_some(input),!stream)?;
    Ok(vm.new_string(&text))
}
/// `TextEncoder.encodeInto(source, destination)`: as many whole code points as fit, with the
/// UTF-16 units read and the bytes written.
fn encode_into(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| h.receiver_id(vm,t,HostClass::TextEncoder))?;
    if a.len()<2 {return Err(cx.vm.type_error("encodeInto requires a source and a destination"))}
    let text=cx.to_string(a[0])?;
    let target=a[1].as_obj().and_then(|o|cx.vm.typed_array_info(o).map(|view|(o,view)));
    let Some((obj,view))=target.filter(|(_,v)|v.kind==makepad_js::object::TypedArrayKind::Uint8) else {
        return Err(cx.vm.type_error("Expected a Uint8Array"));
    };
    if cx.vm.is_resizable_buffer_source(obj) {return Err(cx.vm.type_error("The buffer must not be resizable"))}
    // A detached view holds nothing.
    let room=if cx.vm.view_range_valid(obj) {view.len} else {0};
    let (mut read,mut written)=(0,0);
    for c in text.chars() {
        if written+c.len_utf8()>room {break}
        read+=c.len_utf16();
        written+=c.len_utf8();
    }
    if written>0 {
        let bytes=&text.as_bytes()[..written];
        if let Some(block)=cx.vm.shared_block(view.buffer) {
            block.write_range(view.byte_offset,bytes);
        } else {
            let range=view.byte_offset..view.byte_offset+written;
            let Some(data)=cx.vm.array_buffer_bytes_mut(view.buffer).and_then(|d|d.get_mut(range)) else {
                return Err(cx.vm.type_error("Detached or immutable buffer"));
            };
            data.copy_from_slice(bytes);
        }
    }
    let result=cx.vm.new_object();
    field(cx.vm,result,"read",JsValue::number(read as f64));
    field(cx.vm,result,"written",JsValue::number(written as f64));
    Ok(JsValue::from_obj(result))
}

#[path = "web_apis_window.rs"]
mod win_apis;
use win_apis::install_window;
pub(crate) use win_apis::{LiveMediaQuery, smooth_scroll_requested, system_random, window_metric};
