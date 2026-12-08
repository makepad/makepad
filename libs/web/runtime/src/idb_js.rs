#![forbid(unsafe_code)]
//! IndexedDB WebIDL wrappers and the boundary between the JS heap and stored records.
use crate::blob_js::{alloc_blob, BlobData};
use crate::events_js::{construct_event, idl};
use crate::fetch_js::option;
use crate::idb_req_js as req;
use crate::js_host::{accessor, arg, internal, method, own, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::object::{SlotValue, TypedArrayKind};
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassDef, HostClassId, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};
use makepad_web_idb::{CursorDirection, IdbAtom, IdbError, IdbKey, IdbKeyRange, IdbNode, IdbValue, KeyPath};
use makepad_web_net::Origin;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
#[derive(Default)]
pub(crate) struct IdbHost {
    pub requests: req::RequestHost,
    pub(crate) serializing: Vec<u64>,
    classes: HashMap<&'static str, HostClassId>,
    ranges: HashMap<u64, IdbKeyRange>,
    cache_slot: Option<Atom>,
    string_methods: Option<(ObjId, ObjId)>,
}
impl IdbHost {
    pub fn owns_class(&self, class: HostClassId) -> bool { self.classes.values().any(|&c| c == class) }
    pub fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.requests.mark_roots(tr);
        if let Some(slot) = self.cache_slot { tr.mark_atom(slot); }
        if let Some((a, b)) = self.string_methods { tr.mark_obj(a); tr.mark_obj(b); }
    }
    pub fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if self.classes.get("IDBKeyRange") == Some(&class) { self.ranges.remove(&id); }
        if ["IDBCursor", "IDBCursorWithValue"].iter().any(|name| self.classes.get(name) == Some(&class)) {
            self.requests.cursors.remove(&id);
        }
    }
    pub fn shutdown(&mut self) { self.requests.shutdown(); }
    pub fn has_pending_work(&self) -> bool { self.requests.has_pending_work() }
    pub fn next_wakeup(&self) -> Option<Duration> { self.requests.next_wakeup() }
}

pub(crate) fn caller_origin(vm: &Vm, h: &WebHost) -> Origin {
    let mut doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
    let mut origin = None;
    while doc != h.page.doc {
        let Some(id) = h.frames.frame_of_doc(doc) else { return Origin::opaque(); };
        let frame = &h.frames.by_iframe[&id];
        if frame.doc != doc || h.page.dom.get_attr(id, "sandbox").is_some_and(|tokens|
            !tokens.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("allow-same-origin"))) {
            return Origin::opaque();
        }
        let inherited = frame.url.scheme() == "about" && matches!(frame.url.path(), "blank" | "srcdoc");
        if !inherited && origin.is_none() { origin = Some(frame.url.origin()); }
        doc = h.owner_document(id);
    }
    origin.unwrap_or_else(|| h.page.origin.clone())
}

pub(crate) fn alloc_target(vm: &mut Vm, h: &mut WebHost, proto: &str, id: u64) -> JsValue {
    h.host_event_targets.entry(id).or_default();
    if let Some(doc) = crate::frames_nav::caller_doc(vm, h) { h.events.target_owner_frame.insert(id, doc); }
    h.alloc_with_proto(vm, HostClass::EventTargetObj, h.protos[proto], id, vec![])
}

pub(crate) fn readonly(vm: &mut Vm, obj: JsValue, name: &str, value: JsValue) {
    attr(vm, obj.as_obj().unwrap(), name, value);
}
pub(crate) fn attr(vm: &mut Vm, obj: ObjId, name: &str, value: JsValue) {
    let k = vm.atoms.intern(name);
    vm.define_value(obj, k, value, PropFlags(PropFlags::ENUMERABLE));
}

pub(crate) fn exception(vm: &mut Vm, h: &WebHost, error: IdbError) -> JsException {
    if error == IdbError::TypeError { vm.type_error("Invalid IndexedDB argument") }
    else { h.dom_exception(vm, error.name(), error.name()) }
}
pub(crate) fn exception_value(vm: &mut Vm, h: &WebHost, e: IdbError) -> JsValue {
    let JsException::Thrown(v) = exception(vm, h, e) else { unreachable!() }; v
}
fn fail<T>(cx: &mut JsContext, error: IdbError) -> JsResult<T> {
    with_host(cx, |vm, h| Err(exception(vm, h, error)))
}

fn version_event(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let event = construct_event(cx, a, "IDBVersionChangeEvent")?;
    cx.root(event);
    let old = option(cx, arg(a, 1), "oldVersion")?;
    let new = option(cx, arg(a, 1), "newVersion")?;
    let old = JsValue::number(if old.is_undefined() { 0. } else { cx.to_number(old)? });
    let new = if new.is_nullish() { JsValue::NULL } else { JsValue::number(cx.to_number(new)?) };
    attr(cx.vm, event.as_obj().unwrap(), "oldVersion", old);
    attr(cx.vm, event.as_obj().unwrap(), "newVersion", new);
    Ok(event)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    for (name, parent) in [
        ("DOMStringList", ""), ("IDBFactory", ""), ("IDBDatabase", "EventTarget"), ("IDBTransaction", "EventTarget"),
        ("IDBObjectStore", ""), ("IDBIndex", ""), ("IDBKeyRange", ""), ("IDBVersionChangeEvent", "Event"),
        ("IDBRequest", "EventTarget"), ("IDBOpenDBRequest", "IDBRequest"),
        ("IDBCursor", ""), ("IDBCursorWithValue", "IDBCursor"),
    ] {
        let base = h.protos.get(parent).copied().unwrap_or(vm.realm.object_proto);
        let proto = vm.alloc_object(Some(base), ObjectKind::Ordinary);
        let cb: NativeCallback = if name == "IDBVersionChangeEvent" { version_event }
            else { |cx, _, _| Err(cx.vm.type_error("Illegal constructor")) };
        let ctor = vm.new_native_fn(name, u16::from(name == "IDBVersionChangeEvent"), cb, true);
        if !parent.is_empty() {
            let base_ctor = own(vm, base, "constructor").as_obj();
            vm.set_object_proto(ctor, base_ctor);
        }
        let tag = vm.new_string(name);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        let atom = vm.atoms.intern(name);
        vm.define_value(vm.global, atom, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        h.frames.intrinsic_keys.push(atom);
        h.protos.insert(name, proto);
        if parent.is_empty() || name == "IDBCursorWithValue" {
            let id = HostClassId(vm.host_classes.len() as u32);
            vm.host_classes.push(HostClassDef { name: name.into() });
            h.sub.idb.classes.insert(name, id);
        }
    }
    h.sub.idb.cache_slot = Some(vm.atoms.new_private("IndexedDB schema handles".into()));
    let list = h.protos["DOMStringList"];
    let values = own(vm, vm.realm.array_proto, "values");
    vm.define_value(list, Atom::SYM_ITERATOR, values, PropFlags::HIDDEN);
    method(vm, list, "contains", 1, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let Some(entries) = list_items(vm, h, t) else { return Err(vm.type_error("Expected DOMStringList")); };
            Ok(JsValue::from_bool(entries.iter().any(|s| vm.str_of(s.as_str_id().unwrap()) == &name)))
        })
    });
    method(vm, list, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let Some(items) = list_items(vm, h, t) else { return Err(vm.type_error("Expected DOMStringList")); };
            Ok(items.get(i).copied().unwrap_or(JsValue::NULL))
        })
    });
    let str_ctor = own(vm, vm.global, "String").as_obj().unwrap();
    let from = own(vm, str_ctor, "fromCharCode").as_obj().unwrap();
    let at = own(vm, vm.realm.string_proto, "charCodeAt").as_obj().unwrap();
    h.sub.idb.string_methods = Some((from, at));
    let factory = make_wrapper(vm, h, "IDBFactory", 0, vec![]);
    let prop = vm.atoms.intern("indexedDB");
    vm.define_value(vm.global, prop, factory, PropFlags(PropFlags::CONFIGURABLE | PropFlags::ENUMERABLE));
    h.frames.intrinsic_keys.push(prop);
    macro_rules! handlers { ($proto:literal,$($kind:literal),+) => {$(
        accessor(vm,h.protos[$proto],concat!("on",$kind),
            Some(|cx,t,_| idl(cx,t,$kind,None)), Some(|cx,t,a| idl(cx,t,$kind,Some(arg(a,0)))));
    )+} }
    handlers!("IDBDatabase", "abort", "close", "error", "versionchange");
    handlers!("IDBTransaction", "abort", "complete", "error");
    handlers!("IDBRequest", "error", "success");
    handlers!("IDBOpenDBRequest", "blocked", "upgradeneeded");
    method(vm, h.protos["IDBFactory"], "cmp", 2, |cx, _, a| {
        let first = key_from_js(cx, arg(a, 0))?;
        let second = key_from_js(cx, arg(a, 1))?;
        Ok(JsValue::from_i32(first.cmp(&second) as i32))
    });
    let db = h.protos["IDBDatabase"];
    accessor(vm, db, "objectStoreNames", Some(|cx, t, _| with_host(cx, |vm, h| req::db_names(vm, h, t))), None);
    method(vm, db, "createObjectStore", 1, |cx, t, a| change_store(cx, t, a, true));
    method(vm, db, "deleteObjectStore", 1, |cx, t, a| change_store(cx, t, a, false));
    method(vm, h.protos["IDBTransaction"], "objectStore", 1, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?;
        with_host(cx, |vm, h| schema_handle(vm, h, t, t, &name, None))
    });
    let store = h.protos["IDBObjectStore"];
    method(vm, store, "createIndex", 2, |cx, t, a| change_index(cx, t, a, true));
    method(vm, store, "deleteIndex", 1, |cx, t, a| change_index(cx, t, a, false));
    method(vm, store, "index", 1, |cx, t, a| {
        let index = cx.to_string(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let src = source(vm, h, t, None)?;
            schema_handle(vm, h, src.tx, t, &src.store, Some(&index))
        })
    });
    accessor(vm, store, "indexNames", Some(|cx, t, _| with_host(cx, |vm, h| {
        let Some(obj) = t.as_obj() else { return Err(vm.type_error("Expected IDBObjectStore")); };
        if !matches!(vm.heap.obj(obj).kind,ObjectKind::Host{class_id,..} if class_id == h.sub.idb.classes["IDBObjectStore"]) {
            return Err(vm.type_error("Expected IDBObjectStore"));
        }
        Ok(internal(vm, t, 4))
    })), None);
    macro_rules! methods { ($proto:expr,$($name:literal $len:literal),+) => {$(
        method(vm,$proto,$name,$len,|cx,t,a| record_call(cx,t,a,$name));
    )+} }
    methods!(store,"put" 1,"add" 1,"delete" 1,"clear" 0);
    for proto in [store, h.protos["IDBIndex"]] {
        methods!(proto,"get" 1,"getKey" 1,"getAll" 0,"getAllKeys" 0,"count" 0,"openCursor" 0,"openKeyCursor" 0);
    }
    let range = h.protos["IDBKeyRange"];
    let ctor = own(vm, range, "constructor").as_obj().unwrap();
    macro_rules! ranges { ($($name:literal $len:literal),+) => {$(
        method(vm,ctor,$name,$len,|cx,_,a| new_range(cx,a,$name));
    )+} }
    ranges!("only" 1,"bound" 2,"lowerBound" 1,"upperBound" 1);
    method(vm, range, "includes", 1, |cx, t, a| {
        let key = key_from_js(cx, arg(a, 0))?;
        with_host(cx, |vm, h| Ok(JsValue::from_bool(range_of(vm, h, t)
            .ok_or_else(|| vm.type_error("Expected IDBKeyRange"))?.includes(&key))))
    });
    req::install(vm, h);
}

fn make_wrapper(vm: &mut Vm, h: &WebHost, name: &str, id: u64, internal: Vec<JsValue>) -> JsValue {
    JsValue::from_obj(vm.alloc_object(Some(h.protos[name]), ObjectKind::Host {
        class_id: h.sub.idb.classes[name], data_id: id, internal,
    }))
}
fn list_items<'a>(vm: &'a Vm, h: &WebHost, t: JsValue) -> Option<&'a [JsValue]> {
    match &vm.heap.obj(t.as_obj()?).kind {
        ObjectKind::Host { class_id, internal, .. } if *class_id == h.sub.idb.classes["DOMStringList"] => Some(internal),
        _ => None,
    }
}
pub(crate) fn name_list(vm: &mut Vm, h: &WebHost, mut names: Vec<String>) -> JsValue {
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let values: Vec<_> = names.into_iter().map(|n| vm.new_string(&n)).collect();
    let v = make_wrapper(vm, h, "DOMStringList", 0, values.clone());
    let o = v.as_obj().unwrap();
    vm.define_value(o, Atom::LENGTH, JsValue::number(values.len() as f64), PropFlags::NONE);
    for (i, s) in values.into_iter().enumerate() {
        let key = vm.atoms.intern(&i.to_string());
        vm.define_value(o, key, s, PropFlags(PropFlags::ENUMERABLE));
    }
    v
}

fn utf16(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<u16>> {
    let text = cx.vm.str_of(v.as_str_id().unwrap());
    let mut units: Vec<_> = text.encode_utf16().collect();
    if text.contains('\u{fffd}') {
        let at = with_host(cx, |_, h| Ok(h.sub.idb.string_methods.unwrap().1))?;
        for (i, u) in units.iter_mut().enumerate() {
            if *u == 0xfffd {
                *u = cx.call(JsValue::from_obj(at), v, &[JsValue::number(i as f64)])?.as_number().unwrap() as u16;
            }
        }
    }
    Ok(units)
}

fn js_string(vm: &mut Vm, h: &mut WebHost, units: &[u16]) -> JsResult<JsValue> {
    if let Ok(s) = String::from_utf16(units) { return Ok(vm.new_string(&s)); }
    let from = JsValue::from_obj(h.sub.idb.string_methods.unwrap().0);
    let args: Vec<_> = units.iter().map(|&u| JsValue::from_i32(u.into())).collect();
    JsContext::new(vm, Some(h)).call(from, JsValue::UNDEFINED, &args)
}

pub(crate) fn key_from_js(cx: &mut JsContext, v: JsValue) -> JsResult<IdbKey> {
    fn read(cx: &mut JsContext, v: JsValue, stack: &mut HashSet<ObjId>) -> JsResult<IdbKey> {
        if let Some(n) = v.as_number().filter(|n| !n.is_nan()) { return Ok(IdbKey::Number(if n == 0. { 0. } else { n })); }
        if v.as_str_id().is_some() { return Ok(IdbKey::String(utf16(cx, v)?)); }
        if let Some(obj) = v.as_obj() {
            match &cx.vm.heap.obj(obj).kind {
                ObjectKind::Date(n) if !n.is_nan() => return Ok(IdbKey::Date(*n)),
                ObjectKind::Array { len, .. } => {
                    let len = *len;
                    if stack.len() >= 64 || !stack.insert(obj) { return fail(cx, IdbError::DataError); }
                    cx.root(v);
                    let mut keys = Vec::new();
                    for i in 0..len {
                        cx.vm.tick()?;
                        let idx = cx.index_key(i as usize);
                        if cx.vm.own_flags(obj, idx).is_none() { return fail(cx, IdbError::DataError); }
                        let item = cx.get_v(v, idx)?;
                        keys.push(read(cx, item, stack)?);
                    }
                    stack.remove(&obj);
                    return Ok(IdbKey::Array(keys));
                }
                _ => if let Some(bytes) = cx.vm.as_bytes_view(v) { return Ok(IdbKey::Binary(bytes.to_vec())); },
            }
        }
        fail(cx, IdbError::DataError)
    }
    read(cx, v, &mut HashSet::new())
}

pub(crate) fn key_to_js(vm: &mut Vm, h: &mut WebHost, key: &IdbKey) -> JsResult<JsValue> {
    Ok(match key {
        IdbKey::Number(n) => JsValue::number(*n),
        IdbKey::Date(n) => JsValue::from_obj(vm.alloc_object(Some(vm.realm.date_proto), ObjectKind::Date(*n))),
        IdbKey::String(s) => js_string(vm, h, s)?,
        IdbKey::Binary(bytes) => JsValue::from_obj(vm.new_array_buffer(bytes.clone())),
        IdbKey::Array(keys) => {
            let mut values = Vec::with_capacity(keys.len());
            for k in keys { let v = key_to_js(vm, h, k)?; vm.temp_roots.push(v); values.push(v); }
            JsValue::from_obj(vm.new_array(values))
        }
    })
}

fn range_of<'a>(vm: &Vm, h: &'a WebHost, v: JsValue) -> Option<&'a IdbKeyRange> {
    match vm.heap.obj(v.as_obj()?).kind {
        ObjectKind::Host { class_id, data_id, .. } if class_id == h.sub.idb.classes["IDBKeyRange"] => h.sub.idb.ranges.get(&data_id),
        _ => None,
    }
}
pub(crate) fn parse_range(cx: &mut JsContext, v: JsValue) -> JsResult<IdbKeyRange> {
    if let Some(r) = with_host(cx, |vm, h| Ok(range_of(vm, h, v).cloned()))? { Ok(r) }
    else { Ok(IdbKeyRange::only(key_from_js(cx, v)?)) }
}
fn new_range(cx: &mut JsContext, a: &[JsValue], name: &str) -> JsResult<JsValue> {
    let first = key_from_js(cx, arg(a, 0))?;
    let range = match name {
        "only" => IdbKeyRange::only(first),
        "lowerBound" => IdbKeyRange::lower_bound(first, cx.vm.truthy(arg(a, 1))),
        "upperBound" => IdbKeyRange::upper_bound(first, cx.vm.truthy(arg(a, 1))),
        _ => {
            let last = key_from_js(cx, arg(a, 1))?;
            match IdbKeyRange::bound(first, last, cx.vm.truthy(arg(a, 2)), cx.vm.truthy(arg(a, 3))) {
                Ok(r) => r, Err(e) => return fail(cx, e),
            }
        }
    };
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let value = make_wrapper(vm, h, "IDBKeyRange", id, vec![]);
        vm.temp_roots.push(value);
        let obj = value.as_obj().unwrap();
        for (name, k) in [("lower", &range.lower), ("upper", &range.upper)] {
            let v = match k { Some(k) => key_to_js(vm, h, k)?, None => JsValue::UNDEFINED };
            attr(vm, obj, name, v);
        }
        attr(vm, obj, "lowerOpen", JsValue::from_bool(range.lower_open));
        attr(vm, obj, "upperOpen", JsValue::from_bool(range.upper_open));
        h.sub.idb.ranges.insert(id, range);
        Ok(value)
    })
}

pub(crate) fn alloc_cursor(vm: &mut Vm, h: &mut WebHost, proto: &str, id: u64, slots: Vec<JsValue>) -> JsValue {
    make_wrapper(vm, h, proto, id, slots)
}
pub(crate) fn cursor_id(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    if let Some(obj) = t.as_obj() {
        if let ObjectKind::Host { class_id, data_id, .. } = vm.heap.obj(obj).kind {
            if ["IDBCursor", "IDBCursorWithValue"].iter().any(|n| h.sub.idb.classes[n] == class_id) { return Ok(data_id); }
        }
    }
    Err(vm.type_error("Expected IDBCursor"))
}
fn key_path(cx: &mut JsContext, v: JsValue) -> JsResult<KeyPath> {
    if v.is_object() {
        let it = cx.get_v(v, Atom::SYM_ITERATOR)?;
        if !it.is_nullish() {
            let mut names = Vec::new();
            crate::web_apis::for_each_iterable(cx, v, |cx, item| { names.push(cx.to_string(item)?.to_string()); Ok(()) })?;
            return Ok(KeyPath::Sequence(names));
        }
    }
    Ok(KeyPath::Single(cx.to_string(v)?.to_string()))
}
fn js_path(vm: &mut Vm, path: Option<&KeyPath>) -> JsValue {
    match path {
        None => JsValue::NULL,
        Some(KeyPath::Single(s)) => vm.new_string(s),
        Some(KeyPath::Sequence(names)) => {
            let vals = names.iter().map(|s| vm.new_string(s)).collect();
            JsValue::from_obj(vm.new_array(vals))
        }
    }
}
fn change_store(cx: &mut JsContext, t: JsValue, a: &[JsValue], create: bool) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Expected object store name")); }
    let name = cx.to_string(a[0])?;
    let options = if create { arg(a, 1) } else { JsValue::UNDEFINED };
    let path = option(cx, options, "keyPath")?;
    let path = if path.is_nullish() { None } else { Some(key_path(cx, path)?) };
    let auto = option(cx, options, "autoIncrement")?;
    let auto = cx.vm.truthy(auto);
    with_host(cx, |vm, h| {
        let db = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        let (id, tx) = req::upgrade_tx(h, db).map_err(|e| exception(vm, h, e))?;
        req::check_active(h, id, true).map_err(|e| exception(vm, h, e))?;
        req::with_tx(h, id, |state, kv| if create { state.create_object_store(&name, path, auto) }
            else { state.delete_object_store(kv, &name) }).map_err(|e| exception(vm, h, e))?;
        if create { schema_handle(vm, h, tx, tx, &name, None) } else { Ok(JsValue::UNDEFINED) }
    })
}
struct Source { tx: JsValue, tx_id: u64, store: String, index: Option<String> }
fn source(vm: &mut Vm, h: &WebHost, t: JsValue, record_write: Option<bool>) -> JsResult<Source> {
    let bad = |vm: &mut Vm| vm.type_error("Expected IDBObjectStore or IDBIndex");
    let obj = t.as_obj().ok_or_else(|| bad(vm))?;
    let ObjectKind::Host { class_id, data_id, .. } = vm.heap.obj(obj).kind else { return Err(bad(vm)); };
    let is_index = class_id == h.sub.idb.classes["IDBIndex"];
    if !is_index && class_id != h.sub.idb.classes["IDBObjectStore"] { return Err(bad(vm)); }
    let tx = internal(vm, t, 0);
    let tx_id = req::tx_id(vm, h, tx)?;
    if let Some(write) = record_write {
        if write && is_index { return Err(vm.type_error("Expected IDBObjectStore")); }
        req::check_active(h, tx_id, write).map_err(|e| exception(vm, h, e))?;
    }
    let store = vm.str_of(internal(vm, t, 1).as_str_id().unwrap()).to_string();
    let index = internal(vm, t, 2).as_str_id().map(|id| vm.str_of(id).to_string());
    let schema = req::tx_schema(h, tx_id).map_err(|e| exception(vm, h, e))?;
    let live = schema.stores.get(&store).is_some_and(|s| {
        if let Some(name) = &index {
            let parent = internal(vm, t, 3).as_obj().unwrap();
            matches!(vm.heap.obj(parent).kind,ObjectKind::Host{data_id,..} if s.id == data_id)
                && s.indexes.get(name).is_some_and(|idx| idx.id == data_id)
        } else { s.id == data_id }
    });
    if !live { return Err(exception(vm, h, IdbError::InvalidStateError)); }
    Ok(Source { tx, tx_id, store, index })
}
fn schema_handle(vm: &mut Vm, h: &mut WebHost, tx: JsValue, parent: JsValue, store: &str, index: Option<&str>) -> JsResult<JsValue> {
    let tid = req::tx_id(vm, h, tx)?;
    let db = req::tx_schema(h, tid).map_err(|e| exception(vm, h, e))?;
    if !req::in_scope(h, tid, store) { return Err(exception(vm, h, IdbError::NotFoundError)); }
    let meta = db.stores.get(store)
        .ok_or_else(|| exception(vm, h, IdbError::NotFoundError))?;
    let (proto, id, path, auto, unique, multi) = if let Some(name) = index {
        let i = meta.indexes.get(name).ok_or_else(|| exception(vm, h, IdbError::NotFoundError))?;
        ("IDBIndex", i.id, Some(&i.key_path), false, i.unique, i.multi_entry)
    } else { ("IDBObjectStore", meta.id, meta.key_path.as_ref(), meta.auto_increment, false, false) };
    let slot = h.sub.idb.cache_slot.unwrap();
    let owner = parent.as_obj().unwrap();
    let cache = match vm.get_own(owner, slot) {
        Some((SlotValue::Data(v), _)) => v.as_obj().unwrap(),
        _ => { let o = vm.new_object(); vm.define_value(owner, slot, JsValue::from_obj(o), PropFlags::NONE); o }
    };
    let key = vm.atoms.intern(&id.to_string());
    if let Some((SlotValue::Data(v), _)) = vm.get_own(cache, key) { return Ok(v); }
    let path = js_path(vm, path);
    let s = vm.new_string(store);
    let i = index.map_or(JsValue::UNDEFINED, |n| vm.new_string(n));
    let names = if index.is_none() { name_list(vm, h, meta.indexes.keys().cloned().collect()) } else { JsValue::UNDEFINED };
    let wrapper = make_wrapper(vm, h, proto, id, vec![tx, s, i, parent, names]);
    let obj = wrapper.as_obj().unwrap();
    attr(vm, obj, "name", if index.is_some() { i } else { s });
    attr(vm, obj, "keyPath", path);
    if index.is_some() {
        attr(vm, obj, "objectStore", parent);
        attr(vm, obj, "multiEntry", JsValue::from_bool(multi));
        attr(vm, obj, "unique", JsValue::from_bool(unique));
    } else {
        attr(vm, obj, "transaction", tx);
        attr(vm, obj, "autoIncrement", JsValue::from_bool(auto));
    }
    vm.define_value(cache, key, wrapper, PropFlags::NONE);
    Ok(wrapper)
}
fn change_index(cx: &mut JsContext, t: JsValue, a: &[JsValue], create: bool) -> JsResult<JsValue> {
    if a.len() < if create { 2 } else { 1 } { return Err(cx.vm.type_error("Missing index argument")); }
    let name = cx.to_string(a[0])?;
    let path = if create { Some(key_path(cx, a[1])?) } else { None };
    let u = option(cx, arg(a, 2), "unique")?;
    let m = option(cx, arg(a, 2), "multiEntry")?;
    let (unique, multi) = (cx.vm.truthy(u), cx.vm.truthy(m));
    with_host(cx, |vm, h| {
        let src = source(vm, h, t, None)?;
        if src.index.is_some() { return Err(vm.type_error("Expected IDBObjectStore")); }
        let mode = own(vm, src.tx.as_obj().unwrap(), "mode");
        if !mode.as_str_id().is_some_and(|id| &**vm.str_of(id) == "versionchange") {
            return Err(exception(vm, h, IdbError::InvalidStateError));
        }
        req::check_active(h, src.tx_id, false).map_err(|e| exception(vm, h, e))?;
        req::with_tx(h, src.tx_id, |state, kv| if let Some(p) = path {
            state.create_index(kv, &src.store, &name, p, unique, multi)
        } else { state.delete_index(kv, &src.store, &name) }).map_err(|e| exception(vm, h, e))?;
        let schema = req::tx_schema(h, src.tx_id).map_err(|e| exception(vm, h, e))?;
        let names = name_list(vm, h, schema.stores[&src.store].indexes.keys().cloned().collect());
        if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(t.as_obj().unwrap()).kind { internal[4] = names; }
        if create { schema_handle(vm, h, src.tx, t, &src.store, Some(&name)) } else { Ok(JsValue::UNDEFINED) }
    })
}

pub(crate) enum Op {
    Cursor(req::CursorOp),
    Write { store: String, value: IdbValue, key: Option<IdbKey>, add: bool },
    Remove { store: String, range: Option<IdbKeyRange> },
    Read { store: String, index: Option<String>, range: Option<IdbKeyRange>, count: Option<usize>, kind: &'static str },
}
fn record_call(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &'static str) -> JsResult<JsValue> {
    let writing = matches!(kind, "add" | "put" | "delete" | "clear");
    let src = with_host(cx, |vm, h| source(vm, h, t, Some(writing)))?;
    if a.is_empty() && matches!(kind, "put" | "add" | "get" | "getKey" | "delete") {
        return Err(cx.vm.type_error("Missing required argument"));
    }
    let op = if matches!(kind, "put" | "add") {
        let key = if arg(a, 1).is_undefined() { None } else { Some(key_from_js(cx, a[1])?) };
        let value = clone_for_tx(cx, a[0], src.tx_id)?;
        with_host(cx, |vm, h| {
            let meta = req::tx_schema(h, src.tx_id).map_err(|e| exception(vm, h, e))? .stores.get(&src.store)
                .ok_or_else(|| exception(vm, h, IdbError::InvalidStateError))?;
            if let Some(path) = &meta.key_path {
                if key.is_some() { return Err(exception(vm, h, IdbError::DataError)); }
                if value.extract_key(path).map_err(|e| exception(vm, h, e))?.is_none() {
                    if !meta.auto_increment { return Err(exception(vm, h, IdbError::DataError)); }
                    if !value.can_inject_key(path) { return Err(exception(vm, h, IdbError::DataError)); }
                }
            } else if key.is_none() && !meta.auto_increment { return Err(exception(vm, h, IdbError::DataError)); }
            Ok(())
        })?;
        Op::Write { store: src.store, value, key, add: kind == "add" }
    } else {
        let query = arg(a, 0);
        let range = if kind == "clear" || (query.is_nullish() && !matches!(kind, "delete" | "get" | "getKey")) {
            None
        } else { Some(parse_range(cx, query)?) };
        if matches!(kind, "delete" | "clear") { Op::Remove { store: src.store, range } }
        else if matches!(kind, "openCursor" | "openKeyCursor") {
            let direction = if arg(a, 1).is_undefined() { CursorDirection::Next }
            else { match cx.to_string(a[1])?.as_ref() {
                "next" => CursorDirection::Next, "prev" => CursorDirection::Prev,
                "nextunique" => CursorDirection::NextUnique, "prevunique" => CursorDirection::PrevUnique,
                _ => return Err(cx.vm.type_error("Invalid cursor direction")),
            } };
            Op::Cursor(req::CursorOp::Open { store: src.store, index: src.index, range, direction, keys_only: kind == "openKeyCursor"})
        } else {
            let count = if matches!(kind, "get" | "getKey") { Some(1) }
            else if matches!(kind, "getAll" | "getAllKeys") && !arg(a, 1).is_undefined() {
                let n = cx.to_number(a[1])?.trunc();
                if !(0.0..=u32::MAX as f64).contains(&n) { return Err(cx.vm.type_error("Invalid record count")); }
                (n > 0.).then_some(n as usize)
            } else { None };
            Op::Read { store: src.store, index: src.index, range, count, kind }
        }
    };
    req::enqueue(cx, t, src.tx, op)
}
impl Op {
    pub fn execute(self, vm: &mut Vm, h: &mut WebHost, id: u64, request: JsValue) -> JsResult<JsValue> {
        if !matches!(&self, Op::Cursor(req::CursorOp::Move(..) | req::CursorOp::Write(..))) {
            source(vm, h, internal(vm, request, 0), None)?;
        }
        match self {
            Op::Cursor(op) => op.execute(vm, h, id, request),
            Op::Write { store, mut value, key, add } => {
                let key = req::with_tx(h, id, |tx, kv| tx.put(kv, &store, &mut value, key, add)).map_err(|e| exception(vm, h, e))?;
                key_to_js(vm, h, &key)
            }
            Op::Remove { store, range } => {
                req::with_tx(h, id, |tx, kv| match range {
                    Some(r) => tx.delete(kv, &store, &r), None => tx.clear(kv, &store),
                }).map_err(|e| exception(vm, h, e))?;
                Ok(JsValue::UNDEFINED)
            }
            Op::Read { store, index, range, count, kind } => {
                let rows = req::with_tx(h, id, |tx, kv| tx.rows(kv, &store, index.as_deref(), range.as_ref(),
                    CursorDirection::Next, count)).map_err(|e| exception(vm, h, e))?;
                if kind == "count" { return Ok(JsValue::number(rows.len() as f64)); }
                let mut values = Vec::with_capacity(rows.len());
                for row in rows {
                    let v = if matches!(kind, "getKey" | "getAllKeys") { key_to_js(vm, h, &row.primary_key)? }
                    else {
                        let value = req::with_tx(h, id, |tx, kv| tx.get(kv, &store, &IdbKeyRange::only(row.primary_key)))
                            .map_err(|e| exception(vm, h, e))? .ok_or_else(|| exception(vm, h, IdbError::UnknownError))?;
                        value_to_js(vm, h, &value)?
                    };
                    vm.temp_roots.push(v);
                    values.push(v);
                }
                Ok(if matches!(kind, "get" | "getKey") { values.pop().unwrap_or(JsValue::UNDEFINED) }
                else { JsValue::from_obj(vm.new_array(values)) })
            }
        }
    }
}

/// Accessor calls made by the structured serializer execute with this transaction inactive.
pub(crate) fn clone_for_tx(cx: &mut JsContext, v: JsValue, id: u64) -> JsResult<IdbValue> {
    with_host(cx, |_, h| { h.sub.idb.serializing.push(id); Ok(()) })?;
    let result = value_from_js(cx, v);
    with_host(cx, |_, h| { h.sub.idb.serializing.pop(); Ok(()) })?;
    result
}

fn primitive(cx: &mut JsContext, v: JsValue) -> JsResult<IdbAtom> {
    if v.is_undefined() { return Ok(IdbAtom::Undefined); }
    if v.is_null() { return Ok(IdbAtom::Null); }
    if let Some(b) = v.as_bool() { return Ok(IdbAtom::Bool(b)); }
    if let Some(n) = v.as_number() { return Ok(IdbAtom::Number(n)); }
    if v.as_str_id().is_some() { return Ok(IdbAtom::String(utf16(cx, v)?)); }
    if let Some(big) = cx.vm.bigint_of(v) {
        let text = big.to_string_radix(16);
        let digits = text.trim_start_matches('-').as_bytes();
        let bytes = digits.rchunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect();
        return Ok(IdbAtom::BigInt { negative: big.is_negative(), bytes });
    }
    fail(cx, IdbError::DataCloneError)
}
/// Each pending edge names its destination. Object properties are read when popped,
/// in depth-first getter order, independent of the native stack depth.
enum Edge { Root, Property(usize, Atom), Buffer(usize), Cause(usize), Set(usize), Map(usize, usize, bool) }
pub(crate) fn value_from_js(cx: &mut JsContext, v: JsValue) -> JsResult<IdbValue> {
    let mark = cx.root_mark();
    let result = serialize(cx, v);
    cx.root_reset(mark);
    result
}
fn serialize(cx: &mut JsContext, input: JsValue) -> JsResult<IdbValue> {
    let mut record = IdbValue::from(IdbAtom::Undefined);
    let mut seen = HashMap::new();
    let mut work = vec![(input, Edge::Root)];
    while let Some((mut v, edge)) = work.pop() {
        cx.vm.tick()?;
        if let Edge::Property(_, k) = edge {
            if !cx.vm.own_flags(v.as_obj().unwrap(), k).is_some_and(|f| f.enumerable()) { continue; }
            v = cx.get_v(v, k)?;
        }
        let atom = if let Some(obj) = v.as_obj() {
            if let Some(&id) = seen.get(&obj) { IdbAtom::Ref(id) } else {
                if obj == cx.vm.global { return fail(cx, IdbError::DataCloneError); }
                cx.root(v);
                let id = record.nodes.len();
                seen.insert(obj, id as u32);
                let node = match &cx.vm.heap.obj(obj).kind {
                    ObjectKind::Ordinary | ObjectKind::Array { .. } => {
                        let keys = cx.vm.own_keys(obj); cx.root_atoms(&keys);
                        for k in keys.into_iter().rev() {
                            if !cx.vm.atoms.is_private(k) && !cx.vm.atoms.is_symbol(k) { work.push((v, Edge::Property(id, k))); }
                        }
                        match cx.vm.heap.obj(obj).kind {
                            ObjectKind::Array { len, .. } => IdbNode::Array { len, entries: vec![], props: vec![] },
                            _ => IdbNode::Object(vec![]),
                        }
                    }
                    ObjectKind::Date(n) => IdbNode::Date(*n),
                    ObjectKind::ArrayBuffer { data, detached: false } => IdbNode::Buffer(data.clone()),
                    ObjectKind::TypedArray { kind, buffer, byte_offset, len } => {
                        work.push((JsValue::from_obj(*buffer), Edge::Buffer(id)));
                        IdbNode::View { kind: Some(*kind as u8), buffer: 0, offset: *byte_offset as u32, len: *len as u32}
                    }
                    ObjectKind::DataView { buffer, byte_offset, byte_len } => {
                        work.push((JsValue::from_obj(*buffer), Edge::Buffer(id)));
                        IdbNode::View { kind: None, buffer: 0, offset: *byte_offset as u32, len: *byte_len as u32 }
                    }
                    ObjectKind::Map(data) | ObjectKind::Set(data) => {
                        let rows: Vec<_> = data.entries.iter().flatten().copied().collect();
                        let is_map = matches!(cx.vm.heap.obj(obj).kind, ObjectKind::Map(_));
                        for (i, &(k, v)) in rows.iter().enumerate().rev() {
                            cx.root(k);
                            if is_map { cx.root(v); work.push((v, Edge::Map(id, i, false))); work.push((k, Edge::Map(id, i, true))); }
                            else { work.push((k, Edge::Set(id))); }
                        }
                        if is_map { IdbNode::Map(vec![(IdbAtom::Undefined, IdbAtom::Undefined); rows.len()]) }
                        else { IdbNode::Set(Vec::with_capacity(rows.len())) }
                    }
                    ObjectKind::RegExp(re) => IdbNode::RegExp { pattern: re.pattern.to_string(), flags: re.flags_str.to_string() },
                    ObjectKind::BoxedPrimitive(p) => { let p = *p; IdbNode::Boxed(primitive(cx, p)?) }
                    ObjectKind::Error => {
                        let name = cx.get_named(v, "name")?; let name = cx.to_string(name)?.to_string();
                        let message = cx.get_named(v, "message")?; let message = cx.to_string(message)?.to_string();
                        if cx.vm.own_flags(obj, Atom::CAUSE).is_some() {
                            let cause = cx.get_v(v, Atom::CAUSE)?; cx.root(cause); work.push((cause, Edge::Cause(id)));
                        }
                        IdbNode::Error { name, message, cause: None }
                    }
                    ObjectKind::Host { .. } => with_host(cx, |vm, h| {
                        let data = h.try_id(vm, v, HostClass::Blob).and_then(|id| h.host_blobs.get(&id))
                            .ok_or_else(|| exception(vm, h, IdbError::DataCloneError))?;
                        Ok(IdbNode::Blob { mime: data.mime.clone(), bytes: data.slice_bytes().to_vec(), name: data.name.clone(), last_modified: data.last_modified as i64})
                    })?,
                    _ => return fail(cx, IdbError::DataCloneError),
                };
                record.nodes.push(node); IdbAtom::Ref(id as u32)
            }
        } else { primitive(cx, v)? };
        match edge {
            Edge::Root => record.root = atom,
            Edge::Property(id, k) => match &mut record.nodes[id] {
                IdbNode::Array { entries, .. } if cx.vm.atoms.array_index(k).is_some() => entries.push((cx.vm.atoms.array_index(k).unwrap(), atom)),
                IdbNode::Array { props, .. } | IdbNode::Object(props) => props.push((cx.vm.atoms.to_rc(k).to_string(), atom)),
                _ => unreachable!(),
            },
            Edge::Buffer(id) => if let (IdbNode::View { buffer, .. }, IdbAtom::Ref(i)) = (&mut record.nodes[id], atom) { *buffer = i; },
            Edge::Cause(id) => if let IdbNode::Error { cause, .. } = &mut record.nodes[id] { *cause = Some(atom); },
            Edge::Set(id) => if let IdbNode::Set(values) = &mut record.nodes[id] { values.push(atom); },
            Edge::Map(id, i, key) => if let IdbNode::Map(rows) = &mut record.nodes[id] {
                if key { rows[i].0 = atom; } else { rows[i].1 = atom; }
            },
        }
    }
    Ok(record)
}

fn atom_to_js(vm: &mut Vm, h: &mut WebHost, a: &IdbAtom, objects: &[JsValue]) -> JsResult<JsValue> {
    Ok(match a {
        IdbAtom::Undefined => JsValue::UNDEFINED, IdbAtom::Null => JsValue::NULL,
        IdbAtom::Bool(b) => JsValue::from_bool(*b), IdbAtom::Number(n) => JsValue::number(*n),
        IdbAtom::String(s) => js_string(vm, h, s)?,
        IdbAtom::Ref(i) => *objects.get(*i as usize).ok_or_else(|| exception(vm, h, IdbError::DataError))?,
        IdbAtom::BigInt { negative, bytes } => {
            use std::fmt::Write;
            let mut hex = String::from("0x0");
            for b in bytes.iter().rev() { write!(&mut hex, "{b:02x}").unwrap(); }
            let n = makepad_js::bigint::JsBigInt::parse_literal(&hex).ok_or_else(|| exception(vm, h, IdbError::DataError))?;
            vm.new_bigint(if *negative { n.neg() } else { n })?
        }
    })
}

/// Allocate all object identities first, then link views and fill containers. A Map can
/// contain itself, and any number of views may share one buffer regardless of graph order.
pub(crate) fn value_to_js(vm: &mut Vm, h: &mut WebHost, value: &IdbValue) -> JsResult<JsValue> {
    let mark = vm.temp_roots.len();
    let result = restore(vm, h, value);
    vm.temp_roots.truncate(mark);
    result
}
fn restore(vm: &mut Vm, h: &mut WebHost, record: &IdbValue) -> JsResult<JsValue> {
    let mut objects = Vec::with_capacity(record.nodes.len());
    for node in &record.nodes {
        vm.tick()?;
        let (proto, kind) = match node {
            IdbNode::Object(_) => (vm.realm.object_proto, ObjectKind::Ordinary),
            IdbNode::Array { len, .. } => (vm.realm.array_proto, ObjectKind::Array { elements: vec![], len: *len, length_writable: true }),
            IdbNode::Date(n) => (vm.realm.date_proto, ObjectKind::Date(*n)),
            IdbNode::Buffer(data) => {
                vm.check_alloc(data.len())?;
                let v = JsValue::from_obj(vm.new_array_buffer(data.clone()));
                objects.push(v); vm.temp_roots.push(v); continue;
            }
            IdbNode::View { .. } => { objects.push(JsValue::UNDEFINED); continue; }
            IdbNode::Map(_) => (vm.realm.collection_protos[0], ObjectKind::Map(Default::default())),
            IdbNode::Set(_) => (vm.realm.collection_protos[1], ObjectKind::Set(Default::default())),
            IdbNode::RegExp { pattern, flags } => {
                let re = makepad_js::regexp::compile(pattern, flags).map_err(|_| exception(vm, h, IdbError::DataError))?;
                (vm.realm.regexp_proto, ObjectKind::RegExp(re))
            }
            IdbNode::Boxed(a) => {
                let v = atom_to_js(vm, h, a, &objects)?;
                let p = if v.is_bool() { vm.realm.boolean_proto } else if v.as_str_id().is_some() { vm.realm.string_proto }
                    else if v.is_bigint() { vm.realm.bigint_proto } else { vm.realm.number_proto };
                (p, ObjectKind::BoxedPrimitive(v))
            }
            IdbNode::Error { name, message, .. } => {
                let idx = makepad_js::ErrorKind::ALL.iter().position(|kind| kind.name() == name).unwrap_or(0);
                let obj = vm.new_error_with_proto(vm.realm.error_protos[idx], name, message);
                let val = vm.new_string(name);
                vm.define_value(obj, Atom::NAME, val, PropFlags::HIDDEN);
                let v = JsValue::from_obj(obj);
                objects.push(v); vm.temp_roots.push(v); continue;
            }
            IdbNode::Blob { mime, bytes, name, last_modified } => {
                vm.check_alloc(bytes.len())?;
                let data = BlobData { len: bytes.len(), bytes: std::sync::Arc::new(bytes.clone()), offset: 0, mime: mime.clone(), name: name.clone(), last_modified: *last_modified as f64};
                let v = alloc_blob(vm, h, data);
                objects.push(v); vm.temp_roots.push(v); continue;
            }
        };
        let v = JsValue::from_obj(vm.alloc_object(Some(proto), kind));
        objects.push(v); vm.temp_roots.push(v);
    }
    use TypedArrayKind::*;
    let kinds = [Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32, Uint32, Float32, Float64, BigInt64, BigUint64, Float16];
    for (i, node) in record.nodes.iter().enumerate() {
        if let IdbNode::View { kind, buffer, offset, len } = node {
            let buffer = objects.get(*buffer as usize).and_then(|v| v.as_obj()).ok_or_else(|| exception(vm, h, IdbError::DataError))?;
            let (byte_offset, len) = (*offset as usize, *len as usize);
            let (proto, kind) = if let Some(k) = kind {
                let kind = *kinds.get(*k as usize).ok_or_else(|| exception(vm, h, IdbError::DataError))?;
                (vm.realm.typed_protos[kind as usize], ObjectKind::TypedArray { kind, buffer, byte_offset, len })
            } else { (vm.realm.data_view_proto, ObjectKind::DataView { buffer, byte_offset, byte_len: len }) };
            let v = JsValue::from_obj(vm.alloc_object(Some(proto), kind));
            vm.temp_roots.push(v); objects[i] = v;
        }
    }
    for (node, v) in record.nodes.iter().zip(&objects) {
        let obj = v.as_obj().unwrap();
        match node {
            IdbNode::Object(props) | IdbNode::Array { props, .. } => {
                if let IdbNode::Array { entries, .. } = node {
                    for (i, a) in entries {
                        let val = atom_to_js(vm, h, a, &objects)?;
                        let k = vm.atoms.intern(&i.to_string());
                        vm.define_value(obj, k, val, PropFlags::DEFAULT);
                    }
                }
                for (s, a) in props {
                    let val = atom_to_js(vm, h, a, &objects)?;
                    let k = vm.atoms.intern(s);
                    vm.define_value(obj, k, val, PropFlags::DEFAULT);
                }
            }
            IdbNode::Map(entries) => {
                let set = JsValue::from_obj(h.intrinsics.unwrap().map_set);
                for (k, a) in entries {
                    let key = atom_to_js(vm, h, k, &objects)?;
                    vm.temp_roots.push(key);
                    let val = atom_to_js(vm, h, a, &objects)?;
                    JsContext::new(vm, Some(h)).call(set, *v, &[key, val])?;
                }
            }
            IdbNode::Set(entries) => {
                let add = JsValue::from_obj(h.intrinsics.unwrap().set_add);
                for a in entries {
                    let val = atom_to_js(vm, h, a, &objects)?;
                    JsContext::new(vm, Some(h)).call(add, *v, &[val])?;
                }
            }
            IdbNode::Error { cause: Some(a), .. } => {
                let val = atom_to_js(vm, h, a, &objects)?;
                vm.define_value(obj, Atom::CAUSE, val, PropFlags::HIDDEN);
            }
            IdbNode::RegExp { .. } => vm.define_value(obj, Atom::LAST_INDEX, JsValue::from_i32(0), PropFlags(PropFlags::WRITABLE)),
            _ => {}
        }
    }
    atom_to_js(vm, h, &record.root, &objects)
}
