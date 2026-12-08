//! Host bindings for addresses, session history, origin storage and byte encodings.
use crate::charset::{self, Charset};
use crate::events_js::EventInit;
use crate::history::HistoryEntry;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, with_host, HostAction, HostClass, WebHost};
use crate::session::{page_event, Events, PageSession, Restore};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind, GcTracer};
use makepad_web_net::{Origin, Url, UrlSearchParams};
use makepad_web_types::PageEvent;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct HistorySnapshot {
    length: usize,
    cursor: usize,
    state_json: Option<String>,
}

pub(crate) struct Decoder {
    charset: Charset,
    fatal: bool,
    ignore_bom: bool,
}

fn string(cx: &mut JsContext, a: &[JsValue], i: usize, default: &str) -> JsResult<String> {
    let v = arg(a, i);
    if v.is_undefined() {
        Ok(default.to_owned())
    } else {
        Ok(cx.to_string(v)?.to_string())
    }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    Some(match name {
        "URL" => new_url,
        "URLSearchParams" => new_params,
        "TextEncoder" => |cx, _, _| with_host(cx, |vm, h| Ok(h.alloc(vm, HostClass::TextEncoder, 0, vec![]))),
        "TextDecoder" => new_decoder,
        "DOMException" => |cx, _, a| {
            if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("DOMException requires new")); }
            let msg = string(cx, a, 0, "")?;
            let name = string(cx, a, 1, "Error")?;
            let fallback = with_host(cx, |_,h| Ok(h.protos["DOMException"]))?;
            let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
            with_host(cx, |vm, h| match h.dom_exception(vm, &name, &msg) {
                JsException::Thrown(v) => { vm.set_object_proto(v.as_obj().unwrap(), Some(proto)); Ok(v) },
                e => Err(e),
            })
        },
        _ => return None,
    })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    install_window(vm,h);
    for (name,class,id) in [("localStorage",HostClass::Storage,0),("sessionStorage",HostClass::Storage,1),
        ("location",HostClass::Location,0),("history",HostClass::History,0)] {
        let v = h.alloc(vm,class,id,vec![]);
        if name == "location" {
            h.location = v.as_obj();
            accessor(vm,vm.global,"location",Some(|cx,_,_| with_host(cx,|_,h| Ok(JsValue::from_obj(h.location.unwrap())))),
                Some(|cx,t,a| set_location(cx,t,arg(a,0),"href",false)));
        } else { field(vm,vm.global,name,v); }
    }
    for (class, location) in [("URL",false),("Location",true)] {
        let p = h.protos[class];
        macro_rules! parts { ($($key:literal),*) => { $(if location {
            accessor(vm,p,$key,Some(|cx,t,_| part(cx,t,$key,true)),Some(|cx,t,a| set_location(cx,t,arg(a,0),$key,false)));
        } else {
            accessor(vm,p,$key,Some(|cx,t,_| part(cx,t,$key,false)),Some(|cx,t,a| set_url(cx,t,arg(a,0),$key)));
        })* }; }
        parts!("href","protocol","host","hostname","port","pathname","search","hash");
        if location {
            accessor(vm,p,"origin",Some(|cx,t,_| part(cx,t,"origin",true)),None);
            method(vm,p,"assign",1,|cx,t,a| set_location(cx,t,arg(a,0),"href",false));
            method(vm,p,"replace",1,|cx,t,a| set_location(cx,t,arg(a,0),"href",true));
            method(vm,p,"reload",0,|cx,_,_| with_host(cx,|_,h| {h.actions.push(HostAction::LocationReload);Ok(JsValue::UNDEFINED)}));
            method(vm,p,"toString",0,|cx,t,_| part(cx,t,"href",true));
        } else {
            accessor(vm,p,"origin",Some(|cx,t,_| part(cx,t,"origin",false)),None);
            accessor(vm,p,"searchParams",Some(|cx,t,_| with_host(cx,|vm,h| {h.receiver_id(vm,t,HostClass::Url)?;Ok(internal(vm,t,0))})),None);
            method(vm,p,"toString",0,|cx,t,_| part(cx,t,"href",false));
            method(vm,p,"toJSON",0,|cx,t,_| part(cx,t,"href",false));
            accessor(vm,p,"username",Some(|cx,t,_| part(cx,t,"username",false)),Some(|cx,t,a| set_url(cx,t,arg(a,0),"username")));
            accessor(vm,p,"password",Some(|cx,t,_| part(cx,t,"password",false)),Some(|cx,t,a| set_url(cx,t,arg(a,0),"password")));
        }
    }
    let url = own(vm, vm.global, "URL").as_obj().unwrap();
    method(vm, url, "createObjectURL", 1, |cx, _, a| with_host(cx, |vm, h| {
        if let Some(u) = crate::mse_js::try_create_media_source_url(vm, h, arg(a, 0))? { return Ok(u); }
        let id = h.receiver_id(vm, arg(a, 0), HostClass::Blob)?;
        if h.blob_urls.len() >= h.config.max_blob_urls {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Object URL quota exceeded"));
        }
        let blob = h.host_blobs[&id].clone();
        vm.check_alloc(blob.len)?;
        let url = h.worker.register_blob(&h.page.origin, &blob.mime, blob.slice_bytes().to_vec())
            .map_err(|_| vm.type_error("Could not register object URL"))?.to_string();
        h.blob_urls.insert(url.clone(), blob);
        Ok(vm.new_string(&url))
    }));
    method(vm, url, "revokeObjectURL", 1, |cx, _, a| {
        let raw = cx.to_string(arg(a, 0))?;
        with_host(cx, |_, h| {
            crate::mse_js::revoke_media_source_url(h, &raw);
            if let Ok(url) = Url::parse(&raw) {
                let key = url.to_string();
                if h.blob_urls.remove(key.split('#').next().unwrap()).is_some() {
                    h.worker.revoke_blob(&h.page.origin, &url);
                }
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    let p = h.protos["URLSearchParams"];
    macro_rules! params { ($($k:literal => $n:literal),*) => { $(method(vm,p,$k,$n,|cx,t,a| params_op(cx,t,a,$k));)* }; }
    params!("get"=>1,"getAll"=>1,"has"=>1,"append"=>2,"set"=>2,"delete"=>1,"sort"=>0,"toString"=>0);
    accessor(vm,p,"size",Some(|cx,t,a| params_op(cx,t,a,"size")),None);
    let p = h.protos["History"];
    accessor(vm,p,"length",Some(|cx,_,_| with_host(cx,|_,h| Ok(JsValue::number(h.history_snapshot.length as f64)))),None);
    accessor(vm,p,"state",Some(|cx,_,_| {
        let json = with_host(cx,|_,h| Ok(h.history_snapshot.state_json.clone()))?;
        parse_state(cx,json.as_deref())
    }),None);
    method(vm,p,"pushState",2,|cx,_,a| state_change(cx,a,false));
    method(vm,p,"replaceState",2,|cx,_,a| state_change(cx,a,true));
    method(vm,p,"back",0,|cx,_,_| go(cx,-1));
    method(vm,p,"forward",0,|cx,_,_| go(cx,1));
    method(vm,p,"go",1,|cx,_,a| {let delta = cx.to_integer(arg(a,0))? as isize;go(cx,delta)});
    let p = h.protos["Storage"];
    macro_rules! storage { ($($k:literal => $n:literal),*) => { $(method(vm,p,$k,$n,|cx,t,a| storage_op(cx,t,a,$k));)* }; }
    storage!("key"=>1,"getItem"=>1,"setItem"=>2,"removeItem"=>1,"clear"=>0);
    accessor(vm,p,"length",Some(|cx,t,a| storage_op(cx,t,a,"length")),None);
    method(vm,vm.global,"atob",1,|cx,_,a| base64(cx,a,false));
    method(vm,vm.global,"btoa",1,|cx,_,a| base64(cx,a,true));
    let p = h.protos["TextEncoder"];
    accessor(vm,p,"encoding",Some(|cx,_,_| Ok(cx.vm.new_string("utf-8"))),None);
    method(vm,p,"encode",0,|cx,t,a| {
        with_host(cx,|vm,h| h.receiver_id(vm,t,HostClass::TextEncoder))?;
        let text = if arg(a,0).is_undefined() { "".into() } else { cx.to_string(a[0])? };
        cx.vm.check_alloc(text.len())?;
        Ok(JsValue::from_obj(cx.vm.new_uint8_array(text.as_bytes().to_vec())))
    });
    let p = h.protos["TextDecoder"];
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

fn new_url(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let input = cx.to_string(arg(a,0))?;
    let url = if arg(a,1).is_undefined() { Url::parse(&input) } else {
        Url::parse(&cx.to_string(a[1])?).and_then(|base| Url::parse_with_base(&input,&base))
    }.map_err(|_| cx.vm.type_error("Invalid URL"))?;
    with_host(cx,|vm,h| {
        let id = h.fresh_id();
        let obj = h.alloc(vm,HostClass::Url,id,vec![]);
        let params = h.alloc(vm,HostClass::UrlSearchParams,id,vec![obj]);
        if let ObjectKind::Host {internal,..} = &mut vm.heap.obj_mut(obj.as_obj().unwrap()).kind {internal.push(params);}
        h.host_params.insert(id,UrlSearchParams(url.search_params()));
        h.host_urls.insert(id,url);
        Ok(obj)
    })
}

impl WebHost {
    pub fn revoke_document_blobs(&mut self) {
        for (raw, _) in self.blob_urls.drain() {
            if let Ok(url) = Url::parse(&raw) { self.worker.revoke_blob(&self.page.origin, &url); }
        }
    }
}

pub(crate) fn for_each_iterable(cx: &mut JsContext, source: JsValue,
    visit: impl FnMut(&mut JsContext, JsValue) -> JsResult<()>) -> JsResult<()> {
    let method = cx.get_v(source, makepad_js::Atom::SYM_ITERATOR)?;
    visit_iterator(cx, source, method, visit)
}
fn visit_iterator(cx: &mut JsContext, source: JsValue, method: JsValue,
    mut visit: impl FnMut(&mut JsContext, JsValue) -> JsResult<()>) -> JsResult<()> {
    use makepad_js::Atom;
    let mark = cx.root_mark();
    let result = (|| {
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
    })();
    cx.root_reset(mark);
    result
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
            let mut fields = Vec::new();
            for_each_iterable(cx, pair, |cx, item| {
                if fields.len() == 2 { return Err(cx.vm.type_error("Expected a pair")); }
                fields.push(cx.to_string(item)?.to_string());
                Ok(())
            })?;
            let [key, val]: [String; 2] = fields.try_into().map_err(|_| cx.vm.type_error("Expected a pair"))?;
            pairs.push((key, val));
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
            let name = cx.vm.atoms.to_rc(key).to_string();
            if byte_string && name.chars().any(|c| c as u32 > 255) { return Err(cx.vm.type_error("Invalid ByteString")); }
            let value = cx.get_v(v, key)?;
            let val = cx.to_string(value)?.to_string();
            if byte_string && val.chars().any(|c| c as u32 > 255) { return Err(cx.vm.type_error("Invalid ByteString")); }
            pairs.push((name, val));
        }
    }
    Ok(pairs)
}

fn new_params(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a,0);
    let params = if v.is_object() {
        let existing = with_host(cx,|vm,h| Ok(h.try_id(vm,v,HostClass::UrlSearchParams).map(|id| h.host_params[&id].clone())))?;
        match existing { Some(p) => p, None => UrlSearchParams(init_pairs(cx,v)?) }
    } else { UrlSearchParams::parse(&string(cx,a,0,"")?) };
    with_host(cx,|vm,h| { let id = h.fresh_id();h.host_params.insert(id,params);Ok(h.alloc(vm,HostClass::UrlSearchParams,id,vec![])) })
}

pub(crate) fn component(u: &Url, key: &str) -> String {
    let host = || u.host().map(|h| h.to_string()).unwrap_or_default();
    match key {
        "protocol" => format!("{}:", u.scheme()),
        "hostname" => host(),
        "host" => u.port().map_or_else(host, |p| format!("{}:{p}", host())),
        "port" => u.port().map(|p| p.to_string()).unwrap_or_default(),
        "origin" => u.origin().to_string(),
        "pathname" => u.path().into(),
        "username" => u.username().into(),
        "password" => u.password().into(),
        "search" => u.query().filter(|s| !s.is_empty()).map(|s| format!("?{s}")).unwrap_or_default(),
        "hash" => u.fragment().filter(|s| !s.is_empty()).map(|s| format!("#{s}")).unwrap_or_default(),
        _ => u.to_string(),
    }
}

fn part(cx: &mut JsContext, t: JsValue, key: &str, location: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let u = if location {
            let id = h.receiver_id(vm, t, HostClass::Location)?;
            h.frames.location_url(id).unwrap_or(&h.page.url)
        } else {
            let id = h.receiver_id(vm, t, HostClass::Url)?;
            &h.host_urls[&id]
        };
        Ok(vm.new_string(&component(u, key)))
    })
}

pub(crate) fn rebuild_url(old: &Url, key: &str, input: &str) -> Option<Url> {
    if key == "href" {
        return Url::parse(input).ok();
    }
    let mut raw = old.to_string();
    if key == "hash" {
        // Relative fragment parsing retains an opaque document's origin.
        if !input.is_empty() && input != "#" {
            return Url::parse_with_base(&format!("#{}", input.strip_prefix('#').unwrap_or(input)), old).ok();
        }
        raw.truncate(raw.find('#').unwrap_or(raw.len()));
    } else if key == "search" {
        raw.truncate(raw.find(['?', '#']).unwrap_or(raw.len()));
        if !input.is_empty() && input != "?" {
            raw.push('?');
            raw.push_str(&input.strip_prefix('?').unwrap_or(input).replace('#', "%23"));
        }
        if let Some(hash) = old.fragment() {
            raw.push('#');
            raw.push_str(hash);
        }
    } else {
        let pick = |k: &str, default: String| if key == k { input.to_owned() } else { default };
        let scheme = pick("protocol", old.scheme().into());
        let scheme = scheme.strip_suffix(':').unwrap_or(&scheme).to_ascii_lowercase();
        let special = |s: &str| matches!(s, "http" | "https" | "ftp" | "file" | "ws" | "wss");
        if key == "protocol" && (special(&scheme) != special(old.scheme()) || scheme.contains(':')) {
            return None;
        }
        if key == "pathname" && old.host().is_none() && !old.path().starts_with('/') {
            return None;
        }
        raw = format!("{scheme}:");
        if old.host().is_some() {
            raw.push_str("//");
            let user = pick("username", old.username().into());
            let pass = pick("password", old.password().into());
            if !user.is_empty() || !pass.is_empty() {
                // Escape authority delimiters before the URL parser handles the userinfo encode set.
                let escape = |s: &str| {
                    s.replace('@', "%40")
                        .replace(':', "%3A")
                        .replace('/', "%2F")
                        .replace('\\', "%5C")
                        .replace('?', "%3F")
                        .replace('#', "%23")
                };
                raw.push_str(&escape(&user));
                if !pass.is_empty() {
                    raw.push(':');
                    raw.push_str(&escape(&pass));
                }
                raw.push('@');
            }
            if matches!(key, "host" | "hostname" | "port") && input.contains(['@', '/', '?', '#', '\\']) {
                return None;
            }
            let host = if key == "host" || key == "hostname" { input.to_owned() } else { component(old, "hostname") };
            let tail = host.strip_prefix('[').and_then(|s| s.split_once(']')).map_or(host.as_str(), |(_, tail)| tail);
            let has_port = tail.contains(':');
            if key == "hostname" && has_port {
                return None;
            }
            raw.push_str(&host);
            if !has_port {
                let port = pick("port", component(old, "port"));
                if !port.is_empty() {
                    raw.push(':');
                    raw.push_str(&port);
                }
            }
        }
        let path = pick("pathname", old.path().into());
        if old.host().is_some() && !path.starts_with('/') {
            raw.push('/');
        }
        raw.push_str(&path.replace('?', "%3F").replace('#', "%23"));
        if let Some(q) = old.query() {
            raw.push('?');
            raw.push_str(q);
        }
        if let Some(f) = old.fragment() {
            raw.push('#');
            raw.push_str(f);
        }
    }
    Url::parse(&raw).ok()
}

fn set_url(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str) -> JsResult<JsValue> {
    let input = cx.to_string(v)?;
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Url)?;
        if let Some(url) = rebuild_url(&h.host_urls[&id], key, &input) {
            h.host_params.insert(id, UrlSearchParams(url.search_params()));
            h.host_urls.insert(id, url);
        } else if key == "href" {
            return Err(vm.type_error("Invalid URL"));
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn params_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let required = match op {"sort"|"toString"|"size"=>0,"append"|"set"=>2,_=>1};
    if a.len()<required{return Err(cx.vm.type_error("Missing URLSearchParams argument"));}
    let filter=if matches!(op,"delete"|"has") && !arg(a,1).is_undefined(){Some(cx.to_string(a[1])?)}else{None};
    let k = if matches!(op, "sort" | "toString" | "size") { String::new() } else { cx.to_string(arg(a, 0))?.to_string() };
    let val = if matches!(op, "append" | "set") { cx.to_string(arg(a, 1))?.to_string() } else { String::new() };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::UrlSearchParams)?;
        let p = h.host_params.get_mut(&id).unwrap();
        match op {
            "get" => return Ok(p.get(&k).map_or(JsValue::NULL, |s| vm.new_string(s))),
            "getAll" => {
                let values = p.get_all(&k).map(|s| vm.new_string(s)).collect();
                return Ok(JsValue::from_obj(vm.new_array(values)));
            }
            "has" => return Ok(JsValue::from_bool(p.get_all(&k).any(|s|filter.as_deref().is_none_or(|v|v==s)))),
            "size" => return Ok(JsValue::number(p.0.len() as f64)),
            "toString" => return Ok(vm.new_string(&p.to_string())),
            "append" => p.append(&k, &val),
            "set" => p.set(&k, &val),
            "delete" if filter.is_some()=>p.0.retain(|(key,value)|key!=&k || Some(value.as_str())!=filter.as_deref()),
            "delete" => p.delete(&k),
            _ => p.sort(),
        }
        if let Some(url) = h.host_urls.get_mut(&id) {
            if let Some(new) = rebuild_url(url, "search", &p.to_string()) {
                *url = new;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn go(cx: &mut JsContext, delta: isize) -> JsResult<JsValue> {
    with_host(cx, |_, h| {
        h.actions.push(if delta == 0 { HostAction::LocationReload } else { HostAction::HistoryGo(delta) });
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn parse_state(cx: &mut JsContext, json: Option<&str>) -> JsResult<JsValue> {
    let Some(json) = json else { return Ok(JsValue::NULL) };
    let f = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().json_parse))?;
    let text = cx.vm.new_string(json);
    cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[text])
}

fn state_change(cx: &mut JsContext, a: &[JsValue], replace: bool) -> JsResult<JsValue> {
    let path = if arg(a, 2).is_nullish() { None } else { Some(cx.to_string(a[2])?) };
    let f = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().json_stringify))?;
    let json = cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[arg(a, 0)])?;
    let state = if json.is_undefined() { None } else { Some(cx.to_string(json)?.to_string()) };
    with_host(cx, |vm, h| {
        let url = if let Some(path) = path.filter(|s| !s.is_empty()) {
            Url::parse_with_base(&path, &h.page.base).map_err(|_| h.dom_exception(vm, "SecurityError", "Invalid history URL"))?
        } else {
            h.page.url.clone()
        };
        if !url.origin().same_origin(&h.page.origin) {
            return Err(h.dom_exception(vm, "SecurityError", "History URL belongs to another origin"));
        }
        h.set_document_url(url.clone());
        if !replace {
            h.history_snapshot.cursor += 1;
            h.history_snapshot.length = h.history_snapshot.cursor + 1;
        }
        h.history_snapshot.state_json = state.clone();
        h.actions.push(if replace { HostAction::ReplaceState(url, state) } else { HostAction::PushState(url, state) });
        Ok(JsValue::UNDEFINED)
    })
}

fn set_location(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str, replace: bool) -> JsResult<JsValue> {
    let text = cx.to_string(v)?;
    if let Some(fid) = with_host(cx, |vm, h| Ok(crate::frames_nav::location_frame_id(vm, h, t)))? {
        return crate::frames_nav::set_frame_location(cx, fid, &text, key);
    }
    with_host(cx, |vm, h| {
        let old = h.page.url.clone();
        let u = if key == "href" { Url::parse_with_base(&text, &h.page.base).ok() } else { rebuild_url(&old, key, &text) };
        let Some(u) = u else { return Err(vm.type_error("Invalid location")) };
        if u.scheme() == "file" && (!h.page.is_file || !h.config.allow_file_urls) {
            return Err(h.dom_exception(vm, "SecurityError", "Local file navigation is disallowed"));
        }
        if key == "href" && u.to_string() == old.to_string() {
            h.actions.push(HostAction::LocationReload);
            return Ok(JsValue::UNDEFINED);
        }
        let fragment_only = old.to_string().split('#').next() == u.to_string().split('#').next()
            && old.fragment() != u.fragment();
        if key == "hash" || fragment_only {
            if u.fragment() != old.fragment() {
                h.set_document_url(u.clone());
                if !replace {
                    h.history_snapshot.cursor += 1;
                    h.history_snapshot.length = h.history_snapshot.cursor + 1;
                }
                h.history_snapshot.state_json = None;
                h.actions.push(HostAction::LocationHash(old, u, replace));
            }
        } else {
            h.actions.push(HostAction::LocationNavigate { url: u, replace, user_activated: h.has_user_activation() });
        }
        Ok(JsValue::UNDEFINED)
    })
}

impl PageSession {
    pub(crate) fn sync_history_snapshot(&mut self) {
        self.host.history_snapshot = HistorySnapshot {
            length: self.history.len(),
            cursor: self.history.cursor(),
            state_json: self.history.current().and_then(|e| e.state_json.clone()),
        };
    }
    pub(crate) fn fire_popstate(&mut self, state: Option<&str>, events: &mut Events) {
        self.fire(None, "popstate", "Event", false, false, EventInit { state: Some(state), ..Default::default() }, events);
    }
    pub(crate) fn traversal_events(&mut self, old: &str, entry: &HistoryEntry, events: &mut Events) {
        let doc = self.document;
        self.fire_popstate(entry.state_json.as_deref(), events);
        if self.document == doc && old.split_once('#').map(|s| s.1) != entry.url.split_once('#').map(|s| s.1) {
            self.hash_event(old, &entry.url, events);
        }
    }
    pub(crate) fn hash_event(&mut self, old: &str, new: &str, events: &mut Events) {
        self.fire(
            None,
            "hashchange",
            "Event",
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
            HostAction::HistoryGo(delta) => return self.traverse(delta, events),
            HostAction::LocationReload => return self.reload(events),
            HostAction::LocationNavigate { url: u, .. } if u.scheme() == "javascript" => {
                let raw = u.to_string();
                let code = crate::events_extra::percent_decode(raw.strip_prefix("javascript:").unwrap_or(""));
                return self.eval_javascript_url(&code, events);
            }
            HostAction::LocationNavigate { url, replace, user_activated } => return self.navigate_location(url, replace, user_activated, events),
            _ => unreachable!(),
        };
        self.save_scroll();
        let address = url.to_string();
        let prior = self.history.current().cloned();
        let entry = HistoryEntry {
            url: address.clone(),
            state_json: state,
            document: self.document,
            html: prior.and_then(|e| e.html),
            scroll: self.host.paint_tree.viewport_scroll,
        };
        if let Some(prev) = self.history.current_mut().filter(|_| replace) {
            *prev = entry;
        } else {
            self.history.push(entry);
        }
        self.url = address.clone();
        self.host.set_document_url(url.clone());
        self.history_changed(events);
        page_event(events, PageEvent::UrlChanged(address.clone()));
        if let Some(old) = hash {
            self.restore = Some(Restore::Fragment(url.fragment().unwrap_or("").into()));
            self.host.dirty.paint = true;
            self.hash_event(&old, &address, events);
        }
    }
}

fn storage_op(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    let key=if matches!(op,"getItem"|"setItem"|"removeItem") {cx.to_string(arg(a,0))?.to_string()} else {String::new()};
    let index=if op=="key" {cx.to_uint32(arg(a,0))? as usize} else {0};
    let value=if op=="setItem" {cx.to_string(arg(a,1))?.to_string()} else {String::new()};
    with_host(cx,|vm,h| {
        let which=h.receiver_id(vm,t,HostClass::Storage)? as usize;
        let limit=h.config.storage_quota_bytes;
        let apply=|map: &mut BTreeMap<String,String>| -> Option<JsValue> {
            Some(match op {
                "getItem"=>map.get(&key).map_or(JsValue::NULL,|s|vm.new_string(s)),
                "key"=>map.keys().nth(index).map_or(JsValue::NULL,|s|vm.new_string(s)),
                "length"=>JsValue::number(map.len() as f64),
                "setItem"=>{
                    let used:usize=map.iter().map(|(k,v)|k.len()+v.len()).sum();
                    let previous=map.get(&key).map_or(0,|v|key.len()+v.len());
                    if (used-previous).saturating_add(key.len()).saturating_add(value.len())>limit {return None;}
                    map.insert(key,value);JsValue::UNDEFINED
                }
                "removeItem"=>{map.remove(&key);JsValue::UNDEFINED}
                _=>{map.clear();JsValue::UNDEFINED}
            })
        };
        let result=if matches!(h.page.origin,Origin::Tuple {..}) {
            let store=if which==0 {&h.local_storage} else {&h.session_storage};
            let mut origins=store.0.lock().unwrap_or_else(|e|e.into_inner());
            apply(origins.entry(h.page.origin.to_string()).or_default())
        } else {apply(&mut h.opaque_storage[which])};
        result.ok_or_else(||h.dom_exception(vm,"QuotaExceededError","Storage quota exceeded"))
    })
}

fn base64(cx: &mut JsContext,a: &[JsValue],encode: bool) -> JsResult<JsValue> {
    let text=cx.to_string(arg(a,0))?;
    let invalid=|cx: &mut JsContext| with_host(cx,|vm,h|Err(h.dom_exception(vm,"InvalidCharacterError","Invalid base64 or Latin-1 input")));
    if encode {
        cx.vm.check_alloc(text.len())?;
        let Some(bytes)=text.chars().map(|c|u8::try_from(c as u32).ok()).collect::<Option<Vec<_>>>() else {return invalid(cx)};
        cx.vm.check_string_len(bytes.len().div_ceil(3).saturating_mul(4))?;
        let encoded=makepad_base64::base64_encode(&bytes,&makepad_base64::BASE64_STANDARD);
        Ok(cx.vm.new_string(std::str::from_utf8(&encoded).unwrap()))
    } else {
        cx.vm.check_alloc(text.len().saturating_add(2))?;
        let mut bytes:Vec<_>=text.bytes().filter(|b|!matches!(b,b' '|b'\t'|b'\n'|b'\r'|12)).collect();
        let len=bytes.len();
        let data=bytes.iter().position(|&b|b==b'=').unwrap_or(len);
        if bytes[..data].iter().any(|b|!b.is_ascii_alphanumeric() && !matches!(b,b'+'|b'/')) ||
            bytes[data..].iter().any(|&b|b!=b'=') || len-data>2 || (data!=len && len%4!=0) || data%4==1 {return invalid(cx);}
        if len%4!=0 {bytes.resize(len.next_multiple_of(4),b'=');}
        cx.vm.check_string_len(data.saturating_mul(6)/4)?;
        let Ok(raw)=makepad_base64::base64_decode(&bytes) else {return invalid(cx)};
        let out:String=raw.into_iter().map(char::from).collect();
        Ok(cx.vm.new_string(&out))
    }
}

fn new_decoder(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let charset=charset::from_label(&string(cx,a,0,"utf-8")?).ok_or_else(||cx.vm.range_error("Unsupported encoding"))?;
    let opts=arg(a,1);
    let mut flag=|name| {if opts.is_nullish() {Ok(false)} else {let v=prop(cx,opts,name)?;Ok(cx.vm.truthy(v))}};
    let decoder=Decoder {charset,fatal:flag("fatal")?,ignore_bom:flag("ignoreBOM")?};
    with_host(cx,|vm,h| {let id=h.fresh_id();h.host_decoders.insert(id,decoder);Ok(h.alloc(vm,HostClass::TextDecoder,id,vec![]))})
}
fn decoder_get(cx: &mut JsContext,t: JsValue,key: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id=h.receiver_id(vm,t,HostClass::TextDecoder)?;let d=&h.host_decoders[&id];
        Ok(match key {"fatal"=>JsValue::from_bool(d.fatal),"ignoreBOM"=>JsValue::from_bool(d.ignore_bom),
            _=>vm.new_string(d.charset.encoding_name())})
    })
}
pub(crate) fn utf8_lossy_len(bytes: &[u8]) -> usize {
    bytes.utf8_chunks().map(|c|c.valid().len() + if c.invalid().is_empty() {0} else {3}).sum()
}
fn decode(cx: &mut JsContext,t: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id=h.receiver_id(vm,t,HostClass::TextDecoder)?;
        let d=&h.host_decoders[&id];let v=arg(a,0);
        if !v.is_undefined() && vm.as_bytes_view(v).is_none() {return Err(vm.type_error("Expected a buffer"));}
        let charset = d.charset;
        let fatal = d.fatal;
        let bom = charset.bom();
        let skip = {
            let bytes = vm.as_bytes_view(v).unwrap_or_default();
            let skip = if !d.ignore_bom && !bom.is_empty() && bytes.starts_with(bom) {bom.len()} else {0};
            let slice = &bytes[skip..];
            let required = match charset {
                Charset::Utf8 => utf8_lossy_len(slice),
                Charset::Utf16Le | Charset::Utf16Be => slice.len().saturating_mul(2).saturating_add(3),
                _ => slice.len().saturating_mul(3),
            };
            (skip, required)
        };
        vm.check_string_len(skip.1)?;
        let decoded = charset::decode_with_fatal(&vm.as_bytes_view(v).unwrap_or_default()[skip.0..], charset, fatal)
            .map_err(|_| vm.type_error("The encoded data was not valid"))?;
        Ok(vm.new_string(&decoded))
    })
}

pub(crate) struct LiveMediaQuery {
    pub media: String,
    pub list: makepad_web_css::MediaQueryList,
    pub last_matches: bool,
    pub obj: ObjId,
    pub onchange: Option<ObjId>,
    pub listeners: Vec<ObjId>,
}
impl LiveMediaQuery {
    pub fn trace(&self,tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        for &f in self.listeners.iter().chain(&self.onchange) { tr.mark_obj(f); }
    }
}

fn media_viewport(h: &WebHost) -> makepad_web_css::ViewportCtx {
    makepad_web_css::ViewportCtx { width:h.viewport.width,height:h.viewport.height,dpi:h.dpi,dark_mode:h.dark_mode }
}

fn install_window(vm: &mut Vm,h: &WebHost) {
    let win = h.protos["Window"];
    macro_rules! metric { ($($k:literal),*) => { $(accessor(vm,win,$k,Some(|cx,_,_| window_metric(cx,$k)),None);)* }; }
    metric!("innerWidth","innerHeight","devicePixelRatio","scrollX","scrollY");
    method(vm,win,"scrollTo",0,|cx,_,a| window_scroll(cx,a,false));
    method(vm,win,"scroll",0,|cx,_,a| window_scroll(cx,a,false));
    method(vm,win,"scrollBy",0,|cx,_,a| window_scroll(cx,a,true));
    method(vm,win,"matchMedia",1,|cx,_,a| {
        let media = cx.to_string(arg(a,0))?.to_string();
        let list = makepad_web_css::parse_media_query_list(&makepad_web_css::tokenizer::tokenize(&media));
        with_host(cx,|vm,h| {
            let last_matches = list.matches(&media_viewport(h));
            let id = h.fresh_id();
            let value = h.alloc(vm,HostClass::MediaQueryList,id,vec![]);
            h.media_queries.insert(id,LiveMediaQuery { media,list,last_matches,obj:value.as_obj().unwrap(),
                onchange:None,listeners:vec![] });
            Ok(value)
        })
    });
    let proto = h.protos["MediaQueryList"];
    for (name,cb) in [("matches", (|cx,t,_| query_prop(cx,t,"matches",None)) as NativeCallback),
        ("media", |cx,t,_| query_prop(cx,t,"media",None))] {
        accessor(vm,proto,name,Some(cb),None);
    }
    accessor(vm,proto,"onchange",Some(|cx,t,_| query_prop(cx,t,"onchange",None)),
        Some(|cx,t,a| query_prop(cx,t,"onchange",Some(arg(a,0)))));
    method(vm,proto,"addEventListener",2,|cx,t,a| query_listener(cx,t,a,true,false));
    method(vm,proto,"removeEventListener",2,|cx,t,a| query_listener(cx,t,a,false,false));
    method(vm,proto,"addListener",1,|cx,t,a| query_listener(cx,t,a,true,true));
    method(vm,proto,"removeListener",1,|cx,t,a| query_listener(cx,t,a,false,true));
    let crypto = vm.new_object();
    method(vm,crypto,"getRandomValues",1,random_values);
    method(vm,crypto,"randomUUID",0,random_uuid);
    field(vm,vm.global,"crypto",JsValue::from_obj(crypto));
}

fn window_metric(cx: &mut JsContext,key: &str) -> JsResult<JsValue> {
    with_host(cx,|_,h| Ok(JsValue::number(f64::from(match key {
        "innerWidth" => h.viewport.width, "innerHeight" => h.viewport.height, "devicePixelRatio" => h.dpi,
        "scrollX" => h.paint_tree.viewport_scroll.x, _ => h.paint_tree.viewport_scroll.y,
    }))))
}

pub(crate) fn smooth_scroll_requested(cx: &mut JsContext, options: JsValue) -> JsResult<bool> {
    let behavior = prop(cx, options, "behavior")?;
    if behavior.is_undefined() { return Ok(false); }
    match &*cx.to_string(behavior)? {
        "auto"|"instant" => Ok(false), "smooth" => Ok(true),
        _ => Err(cx.vm.type_error("Unknown scroll behavior")),
    }
}

fn scroll_coordinate(cx: &mut JsContext, value: JsValue) -> JsResult<f32> {
    let n = cx.to_number(value)?;
    Ok(if n.is_finite() { n.clamp(f32::MIN.into(), f32::MAX.into()) as f32 } else { 0. })
}

fn window_scroll(cx: &mut JsContext,a: &[JsValue],relative: bool) -> JsResult<JsValue> {
    let (x,y,smooth) = if a.len() >= 2 {
        (Some(scroll_coordinate(cx, a[0])?), Some(scroll_coordinate(cx, a[1])?), false)
    } else if arg(a, 0).is_nullish() {
        (None, None, false)
    } else {
        let options = arg(a, 0);
        if !options.is_object() { return Err(cx.vm.type_error("Expected ScrollToOptions or two coordinates")); }
        let smooth = smooth_scroll_requested(cx, options)?;
        let mut coord = |key| -> JsResult<Option<f32>> {
            let v = prop(cx, options, key)?;
            if v.is_undefined() { Ok(None) } else { scroll_coordinate(cx, v).map(Some) }
        };
        (coord("left")?, coord("top")?, smooth)
    };
    with_host(cx,|_,h| {
        h.ensure_layout_for_js();
        let old = h.paint_tree.viewport_scroll;
        let axis = |p,v:Option<f32>| if relative {p+v.unwrap_or(0.)} else {v.unwrap_or(p)};
        let next = makepad_web_types::Point::new(axis(old.x,x),axis(old.y,y));
        h.scroll_to(None, next, smooth);
        Ok(JsValue::UNDEFINED)
    })
}

fn query_prop(cx: &mut JsContext,t: JsValue,key: &str,set: Option<JsValue>) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
        let vp = media_viewport(h);
        let q = h.media_queries.get_mut(&id).unwrap();
        if let Some(v) = set { q.onchange = v.as_obj().filter(|_| vm.is_callable(v)); return Ok(JsValue::UNDEFINED); }
        Ok(match key { "matches" => JsValue::from_bool(q.list.matches(&vp)), "media" => vm.new_string(&q.media),
            _ => q.onchange.map_or(JsValue::NULL,JsValue::from_obj) })
    })
}

fn query_listener(cx: &mut JsContext,t: JsValue,a: &[JsValue],add: bool,legacy: bool) -> JsResult<JsValue> {
    if !legacy && cx.to_string(arg(a,0))?.as_ref() != "change" { return Ok(JsValue::UNDEFINED); }
    let cb = arg(a,usize::from(!legacy));
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
        let list = &mut h.media_queries.get_mut(&id).unwrap().listeners;
        if let Some(f) = cb.as_obj().filter(|_| vm.is_callable(cb)) {
            if add && !list.contains(&f) { list.push(f); }
            if !add { list.retain(|&other| other != f); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

impl PageSession {
    pub(crate) fn notify_media(&mut self,events: &mut Events) {
        let vp = media_viewport(&self.host);
        let changed: Vec<_> = self.host.media_queries.iter_mut().filter_map(|(&id,q)| {
            let matches = q.list.matches(&vp);
            (std::mem::replace(&mut q.last_matches,matches) != matches).then_some(id)
        }).collect();
        let doc = self.document;
        for id in changed {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            let result = js.with_context(Some(&mut self.host),|cx| {
                let Some((target,event,callbacks)) = with_host(cx,|vm,h| {
                    let Some(q) = h.media_queries.get(&id) else { return Ok(None) };
                    let target = JsValue::from_obj(q.obj);
                    let media = vm.new_string(&q.media);
                    let matches = q.last_matches;
                    let callbacks = q.listeners.iter().chain(&q.onchange).copied().collect::<Vec<_>>();
                    let mut e = crate::events_js::LiveEvent::new("change",false,false,JsValue::NULL);
                    e.target = target; e.current = target;
                    let (_,event) = h.new_event(vm,"Event",e);
                    field(vm,event.as_obj().unwrap(),"matches",JsValue::from_bool(matches));
                    field(vm,event.as_obj().unwrap(),"media",media);
                    Ok(Some((target,event,callbacks)))
                })? else { return Ok(()) };
                let mark = cx.root_mark();
                cx.root(event); cx.root(target);
                for f in &callbacks { cx.root(JsValue::from_obj(*f)); }
                let result = (|| {
                    for f in callbacks {
                        if with_host(cx,|_,h| Ok(h.media_queries.get(&id).is_some_and(|q|
                            q.listeners.contains(&f) || q.onchange == Some(f))))? {
                            match cx.call(JsValue::from_obj(f),target,&[event]) {
                                Err(JsException::Thrown(e)) => { cx.root(e); crate::js_host::report_throw(cx,e)?; }
                                r => { r?; }
                            }
                        }
                    }
                    Ok(())
                })();
                with_host(cx,|vm,h| {
                    let eid = h.receiver_id(vm,event,HostClass::Event)?;
                    h.live_events.get_mut(&eid).unwrap().current = JsValue::NULL;
                    Ok(())
                })?;
                cx.root_reset(mark);
                result
            });
            self.record_ops();
            if let Err(e) = result { self.report_error(e); }
            self.microtasks(events); self.after_turn(events);
            if self.document != doc { break; }
        }
    }
}

#[cfg(unix)]
pub(crate) fn system_random(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

// Native hosts supply the platform's bulk OS RNG. Standalone runtimes on other
// targets can still use web-net's OS-generated blob UUIDs. Skip both bytes
// containing fixed version/variant bits when extracting entropy.
#[cfg(not(unix))]
pub(crate) fn system_random(buf: &mut [u8]) -> std::io::Result<()> {
    use makepad_web_net::BlobRegistry;
    let origin = Origin::Opaque(0);
    for chunk in buf.chunks_mut(14) {
        let url = BlobRegistry::default().register(&origin,"",vec![]).map_err(std::io::Error::other)?;
        let id = url.path().rsplit('/').next().unwrap_or("").replace('-', "");
        let bytes = u128::from_str_radix(&id,16).map_err(std::io::Error::other)?.to_be_bytes();
        for (out,byte) in chunk.iter_mut().zip(bytes[..6].iter().chain(&bytes[7..8]).chain(&bytes[9..])) {
            *out = *byte;
        }
    }
    Ok(())
}

fn random_values(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    use makepad_js::object::TypedArrayKind::{BigInt64,BigUint64,Int16,Int32,Int8,Uint16,Uint32,Uint8,Uint8Clamped};
    let value = arg(a,0);
    with_host(cx,|vm,h| {
        // The integer kinds are named, so a float view of any width is refused (Web Crypto §10.1.1).
        let view = match value.as_obj().map(|o| &vm.heap.obj(o).kind) {
            Some(&ObjectKind::TypedArray {kind:kind @ (Int8|Uint8|Uint8Clamped|Int16|Uint16|Int32|Uint32|BigInt64|BigUint64),buffer,byte_offset,len}) =>
                (buffer,byte_offset,len.saturating_mul(kind.elem_size())),
            Some(ObjectKind::TypedArray {..} | ObjectKind::DataView {..}) =>
                return Err(h.dom_exception(vm,"TypeMismatchError","Expected an integer TypedArray")),
            _ => return Err(vm.type_error("Expected an integer TypedArray")),
        };
        let (buffer,start,len) = view;
        if len > 65_536 { return Err(h.dom_exception(vm,"QuotaExceededError","Random byte quota exceeded")); }
        let ObjectKind::ArrayBuffer {data,detached:false} = &mut vm.heap.obj_mut(buffer).kind else {
            return Err(vm.type_error("Detached buffer"));
        };
        let bytes = data.get_mut(start..start.saturating_add(len)).ok_or_else(|| std::io::Error::other("Invalid view"));
        if bytes.and_then(h.config.random_bytes).is_err() { return Err(h.dom_exception(vm,"OperationError","OS randomness unavailable")); }
        Ok(value)
    })
}
fn random_uuid(cx: &mut JsContext,_: JsValue,_: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let mut bytes = [0;16];
        (h.config.random_bytes)(&mut bytes).map_err(|_| h.dom_exception(vm,"OperationError","OS randomness unavailable"))?;
        bytes[6] = 0x40 | (bytes[6] & 15); bytes[8] = 0x80 | (bytes[8] & 63);
        let digits = format!("{:032x}",u128::from_be_bytes(bytes));
        Ok(vm.new_string(&format!("{}-{}-{}-{}-{}",&digits[..8],&digits[8..12],&digits[12..16],&digits[16..20],&digits[20..])))
    })
}
