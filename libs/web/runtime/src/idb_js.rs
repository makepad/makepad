#![forbid(unsafe_code)]
//! IndexedDB WebIDL wrappers and the boundary between the JS heap and stored records.
use crate::blob_js::{alloc_blob, BlobData};
use crate::events_js::{construct_event, event_handlers};
use crate::fetch_js::option;
use crate::idb_req_js as req;
use crate::js_host::{accessor, arg, internal, method, own, host_parts, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::object::{SlotValue, TypedArrayKind};
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectClass, PropFlags};
use makepad_web_idb::{
    CursorDirection, CursorOp, DbMetadata, IdbAtom, IdbBlob, IdbError, IdbKey, IdbKeyRange, IdbName, IdbNode, IdbValue, IndexMeta,
    KeyPath, ReadKind, RequestOp as Op, RequestResult, SchemaChange, StorageKey,
};
use makepad_web_net::Origin;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

crate::js_host::class_group!(Classes {
    list STRING_LIST: "DOMStringList", factory FACTORY: "IDBFactory",
    store OBJECT_STORE: "IDBObjectStore", index INDEX: "IDBIndex", range KEY_RANGE: "IDBKeyRange",
    cursor CURSOR: "IDBCursor", value_cursor VALUE_CURSOR: "IDBCursorWithValue", record RECORD: "IDBRecord",
});

impl Classes {
    fn is_cursor(&self, class: HostClassId) -> bool {
        class == self.cursor || class == self.value_cursor
    }
}

#[derive(Default)]
pub(crate) struct IdbHost {
    pub requests: req::RequestHost,
    pub(crate) serializing: Vec<u64>,
    classes: Classes,
    ranges: HashMap<u64, IdbKeyRange>,
    cache_slot: Option<Atom>,
    /// The private slot behind each prototype attribute getter, by attribute name.
    attr_slots: HashMap<&'static str, Atom>,
}
impl IdbHost {
    pub fn owns_class(&self, class: HostClassId) -> bool { self.classes.contains(class) }
    pub fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.requests.mark_roots(tr);
        if let Some(slot) = self.cache_slot { tr.mark_atom(slot); }
        for &slot in self.attr_slots.values() { tr.mark_atom(slot); }
    }
    pub fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if class == self.classes.range { self.ranges.remove(&id); }
        if self.classes.is_cursor(class) {
            self.requests.cursors.remove(&id);
        }
    }
    pub fn shutdown(&mut self) { self.requests.shutdown(); }
    pub fn has_pending_work(&self) -> bool { self.requests.has_pending_work() }
    pub fn next_wakeup(&self) -> Option<Duration> { self.requests.next_wakeup() }
}

pub(crate) fn caller_origin(vm: &Vm, h: &WebHost) -> Origin {
    h.document_origin(crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc))
}

/// The databases the calling document sees: those of its origin, kept apart under each site that
/// embeds it.
pub(crate) fn storage_key(vm: &Vm, h: &WebHost) -> Result<StorageKey, IdbError> {
    h.context_storage_key(crate::frame_proxy::caller_context(vm, h), &caller_origin(vm, h)).ok_or(IdbError::SecurityError)
}

pub(crate) fn alloc_target(vm: &mut Vm, h: &mut WebHost, proto: &str, id: u64) -> JsValue {
    h.host_event_targets.entry(id).or_default();
    if let Some(doc) = crate::frames_nav::caller_doc(vm, h) { h.events.target_owner_frame.insert(id, doc); }
    h.alloc_with_proto(vm, HostClass::EventTargetObj, h.proto(vm, proto), id, vec![])
}

/// Sets the value the `name` getter of `obj`'s prototype answers with.
pub(crate) fn readonly(vm: &mut Vm, h: &mut WebHost, obj: JsValue, name: &'static str, value: JsValue) {
    let slot = *h.sub.idb.attr_slots.entry(name).or_insert_with(|| vm.atoms.new_private(name.into()));
    vm.define_value(obj.as_obj().unwrap(), slot, value, PropFlags(PropFlags::CONFIGURABLE));
}
fn attr(vm: &mut Vm, h: &WebHost, t: JsValue, name: &str) -> Option<JsValue> {
    match vm.get_own(t.as_obj()?, *h.sub.idb.attr_slots.get(name)?) { Some((SlotValue::Data(v), _)) => Some(v), _ => None }
}
fn read_attr(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| attr(vm, h, t, name).ok_or_else(|| vm.type_error("Illegal invocation")))
}
/// `indexedDB`: one factory for each global object.
fn indexed_db(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let global = if t.is_nullish() { Some(vm.global) } else { t.as_obj() };
    let Some(global) = global.filter(|&g| g == vm.global
        || vm.object_proto(g).is_some_and(|p| h.is_proto_any_realm("Window", p)))
    else {
        return Err(vm.type_error("Expected a global object"));
    };
    let slot = *h.sub.idb.attr_slots.entry("indexedDB").or_insert_with(|| vm.atoms.new_private("indexedDB".into()));
    if let Some((SlotValue::Data(v), _)) = vm.get_own(global, slot) { return Ok(v); }
    let factory = make_wrapper(vm, h, FACTORY, 0, vec![]);
    vm.define_value(global, slot, factory, PropFlags::NONE);
    Ok(factory)
}
pub(crate) fn is_factory(vm: &Vm, h: &WebHost, t: JsValue) -> bool {
    t.as_obj().and_then(|o| vm.host_data(o)).is_some_and(|(class, _)| class == h.sub.idb.classes.factory)
}
/// Web IDL's check that the required arguments are there.
pub(crate) fn require(cx: &mut JsContext, a: &[JsValue], count: usize) -> JsResult<()> {
    if a.len() < count { return Err(cx.vm.type_error("Missing required argument")); }
    Ok(())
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
    with_host(cx, |vm, h| {
        readonly(vm, h, event, "oldVersion", old);
        readonly(vm, h, event, "newVersion", new);
        Ok(())
    })?;
    Ok(event)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    for (name, parent) in [
        (STRING_LIST, ""), (FACTORY, ""), ("IDBDatabase", "EventTarget"), ("IDBTransaction", "EventTarget"),
        (OBJECT_STORE, ""), (INDEX, ""), (KEY_RANGE, ""), ("IDBVersionChangeEvent", "Event"),
        ("IDBRequest", "EventTarget"), ("IDBOpenDBRequest", "IDBRequest"),
        (CURSOR, ""), (VALUE_CURSOR, CURSOR), (RECORD, ""),
    ] {
        let (length, callback): (_, NativeCallback) = if name == "IDBVersionChangeEvent" {
            (1, version_event)
        } else {
            (0, crate::js_host::illegal)
        };
        let (_, key) = crate::js_host::install_interface(vm, h, name, parent, length, callback);
        h.frames.intrinsic_keys.push(key);
    }
    h.sub.idb.classes = Classes::register(vm);
    h.sub.idb.cache_slot = Some(vm.atoms.new_private("IndexedDB schema handles".into()));
    let list = h.bootstrap_root_proto(STRING_LIST);
    let values = own(vm, vm.realm.array_proto, "values");
    vm.define_value(list, Atom::SYM_ITERATOR, values, PropFlags::HIDDEN);
    accessor(vm, list, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let Some(items) = list_items(vm, h, t) else { return Err(vm.type_error("Expected DOMStringList")); };
        Ok(JsValue::number(items.len() as f64))
    })), None);
    method(vm, list, "contains", 1, |cx, t, a| {
        require(cx, a, 1)?;
        let name = cx.to_string_value(arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        let Some(entries) = list_items(vm, h, t) else { return Err(vm.type_error("Expected DOMStringList")); };
        Ok(JsValue::from_bool(entries.iter().any(|&s| vm.strict_equals(s, name))))
    });
    method(vm, list, "item", 1, |cx, t, a| {
        require(cx, a, 1)?;
        let i = cx.to_uint32(arg(a, 0))? as usize;
        let (vm, h) = host_parts(cx)?;
        let Some(items) = list_items(vm, h, t) else { return Err(vm.type_error("Expected DOMStringList")); };
        Ok(items.get(i).copied().unwrap_or(JsValue::NULL))
    });
    accessor(vm, vm.global, "indexedDB", Some(indexed_db), None);
    let prop = vm.atoms.intern("indexedDB");
    h.frames.intrinsic_keys.push(prop);
    macro_rules! getters { ($proto:expr,$($name:literal),+) => {$(
        accessor(vm, h.bootstrap_root_proto($proto), $name, Some(|cx, t, _| read_attr(cx, t, $name)), None);
    )+} }
    getters!("IDBDatabase", "name");
    getters!("IDBTransaction", "mode", "db", "durability");
    getters!(OBJECT_STORE, "keyPath", "transaction", "autoIncrement");
    getters!(INDEX, "objectStore", "keyPath", "multiEntry", "unique");
    getters!(KEY_RANGE, "lower", "upper", "lowerOpen", "upperOpen");
    getters!("IDBVersionChangeEvent", "oldVersion", "newVersion");
    getters!(RECORD, "key", "primaryKey", "value");
    event_handlers!(vm, h.bootstrap_root_proto("IDBDatabase"); "abort", "close", "error", "versionchange");
    event_handlers!(vm, h.bootstrap_root_proto("IDBTransaction"); "abort", "complete", "error");
    event_handlers!(vm, h.bootstrap_root_proto("IDBRequest"); "error", "success");
    event_handlers!(vm, h.bootstrap_root_proto("IDBOpenDBRequest"); "blocked", "upgradeneeded");
    method(vm, h.bootstrap_root_proto(FACTORY), "cmp", 2, |cx, t, a| {
        with_host(cx, |vm, h| if is_factory(vm, h, t) { Ok(()) } else { Err(vm.type_error("Expected IDBFactory")) })?;
        require(cx, a, 2)?;
        let first = key_from_js(cx, arg(a, 0))?;
        let second = key_from_js(cx, arg(a, 1))?;
        Ok(JsValue::from_i32(first.cmp(&second) as i32))
    });
    let db = h.bootstrap_root_proto("IDBDatabase");
    accessor(vm, db, "objectStoreNames", Some(|cx, t, _| with_host(cx, |vm, h| req::db_names(vm, h, t))), None);
    method(vm, db, "createObjectStore", 1, |cx, t, a| change_store(cx, t, a, true));
    method(vm, db, "deleteObjectStore", 1, |cx, t, a| change_store(cx, t, a, false));
    method(vm, h.bootstrap_root_proto("IDBTransaction"), "objectStore", 1, |cx, t, a| {
        let name = name_from_js(cx, arg(a, 0))?;
        with_host(cx, |vm, h| schema_handle(vm, h, t, t, &name, None))
    });
    let store = h.bootstrap_root_proto(OBJECT_STORE);
    method(vm, store, "createIndex", 2, |cx, t, a| change_index(cx, t, a, true));
    method(vm, store, "deleteIndex", 1, |cx, t, a| change_index(cx, t, a, false));
    method(vm, store, "index", 1, |cx, t, a| {
        let index = name_from_js(cx, arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        let src = source(vm, h, t)?;
        schema_handle(vm, h, src.tx, t, &src.store, Some(&index))
    });
    accessor(vm, store, "indexNames", Some(|cx, t, _| with_host(cx, |vm, h| {
        if is_index(vm, h, t)? { return Err(vm.type_error("Expected IDBObjectStore")); }
        Ok(internal(vm, t, NAMES))
    })), None);
    accessor(vm, store, "name", Some(|cx, t, _| handle_name(cx, t, false)), Some(|cx, t, a| rename(cx, t, arg(a, 0), false)));
    accessor(vm, h.bootstrap_root_proto(INDEX), "name", Some(|cx, t, _| handle_name(cx, t, true)), Some(|cx, t, a| rename(cx, t, arg(a, 0), true)));
    for proto in [store, h.bootstrap_root_proto(INDEX)] {
        method(vm, proto, "getAllRecords", 0, |cx, t, a| record_call(cx, t, a, "getAllRecords"));
    }
    crate::js_host::named_methods!(vm, store, record_call, "put": 1, "add": 1, "delete": 1, "clear": 0);
    for proto in [store, h.bootstrap_root_proto(INDEX)] {
        crate::js_host::named_methods!(vm, proto, record_call,
            "get": 1, "getKey": 1, "getAll": 0, "getAllKeys": 0,
            "count": 0, "openCursor": 0, "openKeyCursor": 0,
        );
    }
    let range = h.bootstrap_root_proto(KEY_RANGE);
    let ctor = own(vm, range, "constructor").as_obj().unwrap();
    macro_rules! ranges { ($($name:literal $len:literal),+) => {$(
        method(vm,ctor,$name,$len,|cx,_,a| new_range(cx,a,$name));
    )+} }
    ranges!("only" 1,"bound" 2,"lowerBound" 1,"upperBound" 1);
    method(vm, range, "includes", 1, |cx, t, a| {
        with_host(cx, |vm, h| range_of(vm, h, t).map(|_| ()).ok_or_else(|| vm.type_error("Expected IDBKeyRange")))?;
        require(cx, a, 1)?;
        let key = key_from_js(cx, arg(a, 0))?;
        with_host(cx, |vm, h| Ok(JsValue::from_bool(range_of(vm, h, t)
            .ok_or_else(|| vm.type_error("Expected IDBKeyRange"))?.includes(&key))))
    });
    req::install(vm, h);
}

fn make_wrapper(vm: &mut Vm, h: &WebHost, name: &str, id: u64, internal: Vec<JsValue>) -> JsValue {
    JsValue::from_obj(vm.alloc_host_object(Some(h.proto(vm, name)), h.sub.idb.classes.named(name), id, internal))
}
fn list_items<'a>(vm: &'a Vm, h: &WebHost, t: JsValue) -> Option<&'a [JsValue]> {
    let obj = t.as_obj()?;
    let (class_id, _) = vm.host_data(obj)?;
    if class_id == h.sub.idb.classes.list { vm.host_internal(obj) } else { None }
}
pub(crate) fn name_list(vm: &mut Vm, h: &WebHost, names: Vec<IdbName>) -> JsValue {
    let values: Vec<_> = names.into_iter().map(|n| vm.new_string_utf16(n.as_utf16())).collect();
    let proto = h.proto(vm, STRING_LIST);
    JsValue::from_obj(string_list(vm, h, proto, values))
}

pub(crate) fn string_list(vm: &mut Vm, h: &WebHost, proto: ObjId, values: Vec<JsValue>) -> ObjId {
    let o = vm.alloc_host_object(Some(proto), h.sub.idb.classes.list, 0, values.clone());
    for (i, s) in values.into_iter().enumerate() {
        let key = vm.atoms.intern(&i.to_string());
        vm.define_value(o, key, s, PropFlags(PropFlags::ENUMERABLE));
    }
    o
}

pub(crate) fn name_from_js(cx: &mut JsContext, v: JsValue) -> JsResult<IdbName> {
    let name = cx.to_string_value(v)?;
    Ok(IdbName(cx.vm.str_to_utf16(name.as_str_id().unwrap()).into_owned()))
}

pub(crate) fn key_from_js(cx: &mut JsContext, v: JsValue) -> JsResult<IdbKey> {
    fn read(cx: &mut JsContext, v: JsValue, stack: &mut HashSet<ObjId>) -> JsResult<IdbKey> {
        if let Some(n) = v.as_number().filter(|n| !n.is_nan()) { return Ok(IdbKey::Number(if n == 0. { 0. } else { n })); }
        if let Some(id) = v.as_str_id() { return Ok(IdbKey::String(cx.vm.str_to_utf16(id).into_owned())); }
        if let Some(obj) = v.as_obj() {
            match cx.vm.object_class(obj) {
                ObjectClass::Date => {
                    if let Some(n) = cx.vm.date_value(obj).filter(|n| !n.is_nan()) { return Ok(IdbKey::Date(n)); }
                }
                ObjectClass::Array => {
                    let len = cx.vm.array_len(obj).unwrap();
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
                _ => if let Some(bytes) = key_bytes(cx, v, obj)? { return Ok(IdbKey::Binary(bytes)); },
            }
        }
        fail(cx, IdbError::DataError)
    }
    read(cx, v, &mut HashSet::new())
}

/// Copy the exact byte range. The intrinsic typed-array copy reads the shared storage directly,
/// without invoking the page's constructor, iterator or indexed properties.
fn key_bytes(cx: &mut JsContext, v: JsValue, obj: ObjId) -> JsResult<Option<Vec<u8>>> {
    let vm = &mut *cx.vm;
    let part = vm.typed_array_info(obj).map(|view| (view.buffer, view.byte_offset, view.len * view.kind.elem_size()))
        .or_else(|| vm.data_view_info(obj).map(|view| (view.buffer, view.byte_offset, view.byte_len)));
    let Some(block) = vm.shared_block(part.map_or(obj, |p| p.0)) else { return Ok(vm.as_bytes_view(v).map(<[u8]>::to_vec)) };
    let (buffer, offset, len) = part.unwrap_or((obj, 0, block.byte_len()));
    let Some(bytes) = vm.try_alloc_typed_array(TypedArrayKind::Uint8, buffer, offset, len) else { return Ok(None) };
    let ctor = JsValue::from_obj(vm.realm.typed_ctors[TypedArrayKind::Uint8 as usize]);
    let mark = cx.root_mark();
    let bytes = cx.root(JsValue::from_obj(bytes));
    let copy = cx.construct(ctor, &[bytes], ctor);
    cx.root_reset(mark);
    let view = copy?.as_obj().and_then(|o| cx.vm.typed_array_info(o));
    Ok(view.and_then(|v| cx.vm.take_transferable_array_buffer(v.buffer)))
}

pub(crate) fn key_to_js(vm: &mut Vm, key: &IdbKey) -> JsValue {
    match key {
        IdbKey::Number(n) => JsValue::number(*n),
        IdbKey::Date(n) => JsValue::from_obj(vm.alloc_date(*n)),
        IdbKey::String(s) => vm.new_string_utf16(s),
        IdbKey::Binary(bytes) => JsValue::from_obj(vm.new_array_buffer(bytes.clone())),
        IdbKey::Array(keys) => {
            let mut values = Vec::with_capacity(keys.len());
            for k in keys { let v = key_to_js(vm, k); vm.temp_roots.push(v); values.push(v); }
            JsValue::from_obj(vm.new_array(values))
        }
    }
}

fn range_of<'a>(vm: &Vm, h: &'a WebHost, v: JsValue) -> Option<&'a IdbKeyRange> {
    let (class_id, data_id) = vm.host_data(v.as_obj()?)?;
    if class_id == h.sub.idb.classes.range { h.sub.idb.ranges.get(&data_id) } else { None }
}
pub(crate) fn parse_range(cx: &mut JsContext, v: JsValue) -> JsResult<IdbKeyRange> {
    if let Some(r) = with_host(cx, |vm, h| Ok(range_of(vm, h, v).cloned()))? { Ok(r) }
    else { Ok(IdbKeyRange::only(key_from_js(cx, v)?)) }
}
fn new_range(cx: &mut JsContext, a: &[JsValue], name: &str) -> JsResult<JsValue> {
    require(cx, a, if name == "bound" { 2 } else { 1 })?;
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
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let value = make_wrapper(vm, h, KEY_RANGE, id, vec![]);
    vm.temp_roots.push(value);
    for (name, k) in [("lower", &range.lower), ("upper", &range.upper)] {
        let v = match k { Some(k) => key_to_js(vm, k), None => JsValue::UNDEFINED };
        readonly(vm, h, value, name, v);
    }
    readonly(vm, h, value, "lowerOpen", JsValue::from_bool(range.lower_open));
    readonly(vm, h, value, "upperOpen", JsValue::from_bool(range.upper_open));
    h.sub.idb.ranges.insert(id, range);
    Ok(value)
}

pub(crate) fn alloc_cursor(vm: &mut Vm, h: &WebHost, keys_only: bool, id: u64, slots: Vec<JsValue>) -> JsValue {
    make_wrapper(vm, h, if keys_only { CURSOR } else { VALUE_CURSOR }, id, slots)
}
pub(crate) fn cursor_id(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    if let Some((class, id)) = t.as_obj().and_then(|obj| vm.host_data(obj)) {
        if h.sub.idb.classes.is_cursor(class) { return Ok(id); }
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
    let name = name_from_js(cx, a[0])?;
    let options = if create { arg(a, 1) } else { JsValue::UNDEFINED };
    let path = option(cx, options, "keyPath")?;
    let path = if path.is_nullish() { None } else { Some(key_path(cx, path)?) };
    let auto = option(cx, options, "autoIncrement")?;
    let auto = cx.vm.truthy(auto);
    let (vm, h) = host_parts(cx)?;
    let db = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
    let (id, tx) = req::upgrade_tx(h, db).map_err(|e| exception(vm, h, e))?;
    req::check_active(h, id, true).map_err(|e| exception(vm, h, e))?;
    if create {
        let change = SchemaChange::CreateStore { name: name.clone(), key_path: path, auto_increment: auto };
        req::change_schema(h, id, change).map_err(|e| exception(vm, h, e))?;
        return schema_handle(vm, h, tx, tx, &name, None);
    }
    let store = req::tx_schema(h, id).map_err(|e| exception(vm, h, e))?.stores.get(&name).map(|s| s.id);
    req::change_schema(h, id, SchemaChange::DeleteStore { name }).map_err(|e| exception(vm, h, e))?;
    if let Some(handle) = store.and_then(|id| known_handle(vm, h, tx, id)) {
        update_store_handle(vm, h, handle, None, vec![]);
    }
    Ok(JsValue::UNDEFINED)
}

/// The slots of a store or index handle: its transaction, the store's handle for an index, the
/// list of a store's index names, and whether what it stands for is deleted.
const TX: usize = 0;
const STORE: usize = 1;
const NAMES: usize = 2;
const DELETED: usize = 3;

fn is_index(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<bool> {
    let class = t.as_obj().and_then(|o| vm.host_data(o)).map(|(class, _)| class);
    if class == Some(h.sub.idb.classes.index) { Ok(true) }
    else if class == Some(h.sub.idb.classes.store) { Ok(false) }
    else { Err(vm.type_error("Expected IDBObjectStore or IDBIndex")) }
}
fn name_of(vm: &mut Vm, h: &WebHost, handle: JsValue) -> IdbName {
    attr(vm, h, handle, "name").and_then(|v| v.as_str_id()).map_or_else(IdbName::default, |id| IdbName(vm.str_to_utf16(id).into_owned()))
}
fn handle_name(cx: &mut JsContext, t: JsValue, index: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if is_index(vm, h, t)? != index { return Err(vm.type_error("Illegal invocation")); }
    Ok(attr(vm, h, t, "name").unwrap())
}
/// Whether the transaction is an upgrade, which it stays when it is over.
fn upgrades(vm: &mut Vm, h: &WebHost, tx: JsValue) -> bool {
    attr(vm, h, tx, "mode").and_then(|v| v.as_str_id()).is_some_and(|mode| vm.str_of(mode) == "versionchange")
}
/// The handle of the store or index `id` that script got from `owner`, the transaction or the store.
fn known_handle(vm: &mut Vm, h: &WebHost, owner: JsValue, id: u64) -> Option<JsValue> {
    let cache = match vm.get_own(owner.as_obj()?, h.sub.idb.cache_slot?) { Some((SlotValue::Data(v), _)) => v.as_obj()?, _ => return None };
    let key = vm.atoms.intern(&id.to_string());
    match vm.get_own(cache, key) { Some((SlotValue::Data(v), _)) => Some(v), _ => None }
}
fn known_handles(vm: &mut Vm, h: &WebHost, owner: JsValue) -> Vec<JsValue> {
    let Some(slot) = h.sub.idb.cache_slot else { return vec![] };
    let cache = match vm.get_own(owner.as_obj().unwrap(), slot) { Some((SlotValue::Data(v), _)) => v.as_obj().unwrap(), _ => return vec![] };
    vm.own_keys(cache).into_iter().filter_map(|k| match vm.get_own(cache, k) { Some((SlotValue::Data(v), _)) => Some(v), _ => None }).collect()
}
/// Shows what is left of a store or index: its name, or `None` once it is deleted, when the last name stays.
fn update_handle(vm: &mut Vm, h: &mut WebHost, handle: JsValue, name: Option<&IdbName>) {
    vm.host_internal_mut(handle.as_obj().unwrap()).unwrap()[DELETED] = JsValue::from_bool(name.is_none());
    if let Some(name) = name { let name = vm.new_string_utf16(name.as_utf16()); readonly(vm, h, handle, "name", name); }
}
fn update_store_handle(vm: &mut Vm, h: &mut WebHost, store: JsValue, name: Option<&IdbName>, indexes: Vec<IdbName>) {
    update_handle(vm, h, store, name);
    let names = name_list(vm, h, indexes);
    vm.host_internal_mut(store.as_obj().unwrap()).unwrap()[NAMES] = names;
}
/// Puts the handles of an upgrade back to the schema from before it. What the upgrade made is deleted.
pub(crate) fn revert_handles(vm: &mut Vm, h: &mut WebHost, tx: JsValue, meta: &DbMetadata) {
    let stores: HashMap<u64, _> = meta.stores.iter().map(|(name, store)| (store.id, (name, store))).collect();
    for store in known_handles(vm, h, tx) {
        let known = vm.host_data(store.as_obj().unwrap()).and_then(|(_, id)| stores.get(&id));
        let names = known.map_or_else(Vec::new, |(_, meta)| meta.indexes.keys().cloned().collect());
        update_store_handle(vm, h, store, known.map(|(name, _)| *name), names);
        for index in known_handles(vm, h, store) {
            let id = vm.host_data(index.as_obj().unwrap()).map(|(_, id)| id);
            let name = known.and_then(|(_, meta)| meta.indexes.iter().find(|(_, i)| Some(i.id) == id)).map(|(name, _)| name);
            update_handle(vm, h, index, name);
        }
    }
}

/// What a store or index handle stands for, under the names in use now.
pub(crate) struct Source { tx: JsValue, tx_id: u64, pub store: IdbName, index: Option<IdbName> }
pub(crate) fn source(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Source> {
    let index = is_index(vm, h, t)?;
    let store = if index { internal(vm, t, STORE) } else { t };
    if internal(vm, t, DELETED) == JsValue::TRUE || internal(vm, store, DELETED) == JsValue::TRUE {
        return Err(exception(vm, h, IdbError::InvalidStateError));
    }
    let tx = internal(vm, t, TX);
    Ok(Source { tx, tx_id: req::tx_id(vm, h, tx)?, store: name_of(vm, h, store), index: index.then(|| name_of(vm, h, t)) })
}
fn schema_handle(vm: &mut Vm, h: &mut WebHost, tx: JsValue, parent: JsValue, store: &IdbName, index: Option<&IdbName>) -> JsResult<JsValue> {
    let tid = req::tx_id(vm, h, tx)?;
    if req::is_finished(h, tid) { return Err(exception(vm, h, IdbError::InvalidStateError)); }
    let db = req::tx_schema(h, tid).map_err(|e| exception(vm, h, e))?;
    if !req::in_scope(h, tid, store) { return Err(exception(vm, h, IdbError::NotFoundError)); }
    let meta = db.stores.get(store)
        .ok_or_else(|| exception(vm, h, IdbError::NotFoundError))?;
    let (proto, id, path, auto, unique, multi) = if let Some(name) = index {
        let i = meta.indexes.get(name).ok_or_else(|| exception(vm, h, IdbError::NotFoundError))?;
        (INDEX, i.id, Some(&i.key_path), false, i.unique, i.multi_entry)
    } else { (OBJECT_STORE, meta.id, meta.key_path.as_ref(), meta.auto_increment, false, false) };
    if let Some(handle) = known_handle(vm, h, parent, id) { return Ok(handle); }
    let path = js_path(vm, path);
    let name = vm.new_string_utf16(index.unwrap_or(store).as_utf16());
    let names = if index.is_none() { name_list(vm, h, meta.indexes.keys().cloned().collect()) } else { JsValue::UNDEFINED };
    let wrapper = make_wrapper(vm, h, proto, id, vec![tx, parent, names, JsValue::FALSE]);
    readonly(vm, h, wrapper, "name", name);
    readonly(vm, h, wrapper, "keyPath", path);
    if index.is_some() {
        readonly(vm, h, wrapper, "objectStore", parent);
        readonly(vm, h, wrapper, "multiEntry", JsValue::from_bool(multi));
        readonly(vm, h, wrapper, "unique", JsValue::from_bool(unique));
    } else {
        readonly(vm, h, wrapper, "transaction", tx);
        readonly(vm, h, wrapper, "autoIncrement", JsValue::from_bool(auto));
    }
    let slot = h.sub.idb.cache_slot.unwrap();
    let owner = parent.as_obj().unwrap();
    let cache = match vm.get_own(owner, slot) {
        Some((SlotValue::Data(v), _)) => v.as_obj().unwrap(),
        _ => { let o = vm.new_object(); vm.define_value(owner, slot, JsValue::from_obj(o), PropFlags::NONE); o }
    };
    let key = vm.atoms.intern(&id.to_string());
    vm.define_value(cache, key, wrapper, PropFlags::NONE);
    Ok(wrapper)
}
/// What `createIndex`, `deleteIndex` and a new name ask of a handle first, in this order.
fn changeable(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Source> {
    let src = source(vm, h, t)?;
    if !upgrades(vm, h, src.tx) { return Err(exception(vm, h, IdbError::InvalidStateError)); }
    req::check_active(h, src.tx_id, false).map_err(|e| exception(vm, h, e))?;
    Ok(src)
}
fn indexes<'a>(vm: &mut Vm, h: &'a WebHost, src: &Source) -> JsResult<&'a BTreeMap<IdbName, IndexMeta>> {
    req::tx_schema(h, src.tx_id).map(|db| &db.stores[&src.store].indexes).map_err(|e| exception(vm, h, e))
}
fn change_index(cx: &mut JsContext, t: JsValue, a: &[JsValue], create: bool) -> JsResult<JsValue> {
    if a.len() < if create { 2 } else { 1 } { return Err(cx.vm.type_error("Missing index argument")); }
    let name = name_from_js(cx, a[0])?;
    let path = if create { Some(key_path(cx, a[1])?) } else { None };
    let u = option(cx, arg(a, 2), "unique")?;
    let m = option(cx, arg(a, 2), "multiEntry")?;
    let (unique, multi) = (cx.vm.truthy(u), cx.vm.truthy(m));
    let (vm, h) = host_parts(cx)?;
    if is_index(vm, h, t)? { return Err(vm.type_error("Expected IDBObjectStore")); }
    let src = changeable(vm, h, t)?;
    let store = src.store.clone();
    if let Some(key_path) = path {
        let change = SchemaChange::CreateIndex { store, name: name.clone(), key_path, unique, multi_entry: multi };
        req::change_schema(h, src.tx_id, change).map_err(|e| exception(vm, h, e))?;
    } else {
        let known = indexes(vm, h, &src)?.get(&name).map(|i| i.id);
        let change = SchemaChange::DeleteIndex { store, name: name.clone() };
        req::change_schema(h, src.tx_id, change).map_err(|e| exception(vm, h, e))?;
        if let Some(index) = known.and_then(|id| known_handle(vm, h, t, id)) { update_handle(vm, h, index, None); }
    }
    let names = indexes(vm, h, &src)?.keys().cloned().collect();
    update_store_handle(vm, h, t, Some(&src.store), names);
    if create { schema_handle(vm, h, src.tx, t, &src.store, Some(&name)) } else { Ok(JsValue::UNDEFINED) }
}
/// `store.name = to` or `index.name = to`.
fn rename(cx: &mut JsContext, t: JsValue, to: JsValue, index: bool) -> JsResult<JsValue> {
    handle_name(cx, t, index)?;
    let to = name_from_js(cx, to)?;
    let (vm, h) = host_parts(cx)?;
    let src = changeable(vm, h, t)?;
    let from = src.index.clone().unwrap_or_else(|| src.store.clone());
    if from == to { return Ok(JsValue::UNDEFINED); }
    let change = if index { SchemaChange::RenameIndex { store: src.store.clone(), from, to: to.clone() } }
        else { SchemaChange::RenameStore { from, to: to.clone() } };
    req::change_schema(h, src.tx_id, change).map_err(|e| exception(vm, h, e))?;
    update_handle(vm, h, t, Some(&to));
    if index {
        let names = indexes(vm, h, &src)?.keys().cloned().collect();
        let store = internal(vm, t, STORE);
        update_store_handle(vm, h, store, Some(&src.store), names);
    }
    Ok(JsValue::UNDEFINED)
}

fn read_kind(method: &str) -> ReadKind {
    match method {
        "get" => ReadKind::Get,
        "getKey" => ReadKind::GetKey,
        "getAll" => ReadKind::GetAll,
        "getAllKeys" => ReadKind::GetAllKeys,
        "getAllRecords" => ReadKind::GetAllRecords,
        "count" => ReadKind::Count,
        _ => unreachable!("not a registered read method"),
    }
}
fn record_call(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &'static str) -> JsResult<JsValue> {
    let writing = matches!(kind, "add" | "put" | "delete" | "clear");
    let src = with_host(cx, |vm, h| {
        let src = source(vm, h, t)?;
        if writing && src.index.is_some() { return Err(vm.type_error("Expected IDBObjectStore")); }
        req::check_active(h, src.tx_id, writing).map_err(|e| exception(vm, h, e))?;
        Ok(src)
    })?;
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
                if value.extract_key(path, h.config.shared_idb.limits.quota_bytes).map_err(|e| exception(vm, h, e))?.is_none() {
                    if !meta.auto_increment { return Err(exception(vm, h, IdbError::DataError)); }
                    if !value.can_inject_key(path) { return Err(exception(vm, h, IdbError::DataError)); }
                }
            } else if key.is_none() && !meta.auto_increment { return Err(exception(vm, h, IdbError::DataError)); }
            Ok(())
        })?;
        Op::Write { store: src.store, value, key, add: kind == "add" }
    } else if kind == "getAllRecords" || (matches!(kind, "getAll" | "getAllKeys") && with_host(cx, |vm, h| Ok(is_options(vm, h, arg(a, 0))))?) {
        records_op(cx, arg(a, 0), src.store, src.index, read_kind(kind))?
    } else {
        let query = arg(a, 0);
        let range = if kind == "clear" || (query.is_nullish() && !matches!(kind, "delete" | "get" | "getKey")) {
            None
        } else { Some(parse_range(cx, query)?) };
        if matches!(kind, "delete" | "clear") { Op::Remove { store: src.store, range } }
        else if matches!(kind, "openCursor" | "openKeyCursor") {
            let direction = direction(cx, arg(a, 1))?;
            let id = with_host(cx, |_, h| Ok(h.fresh_id()))?;
            Op::Cursor(CursorOp::Open { id, store: src.store, index: src.index, range, direction, keys_only: kind == "openKeyCursor"})
        } else {
            let count = if matches!(kind, "get" | "getKey") { Some(1) }
            else if matches!(kind, "getAll" | "getAllKeys") && !arg(a, 1).is_undefined() {
                let n = cx.to_number(a[1])?.trunc();
                if !(0.0..=u32::MAX as f64).contains(&n) { return Err(cx.vm.type_error("Invalid record count")); }
                (n > 0.).then_some(n as usize)
            } else { None };
            Op::Read { store: src.store, index: src.index, range, direction: CursorDirection::Next, count, kind: read_kind(kind) }
        }
    };
    req::enqueue(cx, t, src.tx, op)
}
fn direction(cx: &mut JsContext, v: JsValue) -> JsResult<CursorDirection> {
    if v.is_undefined() { return Ok(CursorDirection::Next); }
    Ok(match cx.to_string(v)?.as_ref() {
        "next" => CursorDirection::Next, "prev" => CursorDirection::Prev,
        "nextunique" => CursorDirection::NextUnique, "prevunique" => CursorDirection::PrevUnique,
        _ => return Err(cx.vm.type_error("Invalid cursor direction")),
    })
}
/// An object that is neither an `IDBKeyRange` nor shaped like a key is an `IDBGetAllOptions` dictionary.
fn is_options(vm: &Vm, h: &WebHost, v: JsValue) -> bool {
    let Some(obj) = v.as_obj() else { return false };
    range_of(vm, h, v).is_none() && !matches!(vm.object_class(obj),
        ObjectClass::Date | ObjectClass::Array | ObjectClass::ArrayBuffer | ObjectClass::TypedArray | ObjectClass::DataView)
}
/// The `IDBGetAllOptions` form of `getAll`, `getAllKeys` and `getAllRecords`.
fn records_op(cx: &mut JsContext, options: JsValue, store: IdbName, index: Option<IdbName>, kind: ReadKind) -> JsResult<Op> {
    if !options.is_nullish() && !options.is_object() { return Err(cx.vm.type_error("Options must be an object")); }
    let count = option(cx, options, "count")?;
    let count = if count.is_undefined() { None } else {
        let n = cx.to_number(count)?.trunc();
        if !(0.0..=u32::MAX as f64).contains(&n) { return Err(cx.vm.type_error("Invalid record count")); }
        (n > 0.).then_some(n as usize)
    };
    let order = option(cx, options, "direction")?;
    let direction = direction(cx, order)?;
    let query = option(cx, options, "query")?;
    let range = if query.is_nullish() { None } else { Some(parse_range(cx, query)?) };
    Ok(Op::Read { store, index, range, direction, count, kind })
}
/// Reconstruct results in the request's realm. The worker has already read every row.
pub(crate) fn request_result(cx: &mut JsContext, request: JsValue, result: RequestResult) -> JsResult<JsValue> {
    match result {
        RequestResult::Undefined => Ok(JsValue::UNDEFINED),
        RequestResult::Key(key) => Ok(key_to_js(cx.vm, &key)),
        RequestResult::Count(n) => Ok(JsValue::number(n as f64)),
        RequestResult::Cursor(reply) => req::cursor_result(cx, request, reply),
        RequestResult::Rows(kind, rows) => {
            let mut values = Vec::with_capacity(rows.len());
            for (row, value) in rows {
                let v = if matches!(kind, ReadKind::GetKey | ReadKind::GetAllKeys) { key_to_js(cx.vm, &row.primary_key) }
                else {
                    let Some(value) = value else { return fail(cx, IdbError::UnknownError) };
                    let value = value_to_js(cx, value)?;
                    if matches!(kind, ReadKind::GetAllRecords) {
                        cx.root(value);
                        let (vm, h) = host_parts(cx)?;
                        record(vm, h, &row.key, &row.primary_key, value)
                    } else { value }
                };
                cx.root(v);
                values.push(v);
            }
            Ok(if matches!(kind, ReadKind::Get | ReadKind::GetKey) { values.pop().unwrap_or(JsValue::UNDEFINED) }
            else { JsValue::from_obj(cx.vm.new_array(values)) })
        }
    }
}

fn record(vm: &mut Vm, h: &mut WebHost, key: &IdbKey, primary: &IdbKey, value: JsValue) -> JsValue {
    let record = make_wrapper(vm, h, RECORD, 0, vec![]);
    vm.temp_roots.push(record);
    let key = key_to_js(vm, key);
    readonly(vm, h, record, "key", key);
    let primary = key_to_js(vm, primary);
    readonly(vm, h, record, "primaryKey", primary);
    readonly(vm, h, record, "value", value);
    record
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
    if let Some(id) = v.as_str_id() { return Ok(IdbAtom::String(cx.vm.str_to_utf16(id).into_owned())); }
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
enum Edge { Root, Property(usize, Atom), Buffer(usize), Pixels(usize), File(usize), Cause(usize), Set(usize), Map(usize, usize, bool) }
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
                let class = cx.vm.object_class(obj);
                let geometry = if class == ObjectClass::Ordinary { crate::cssom_extra::geometry::serialize(cx, obj)? } else { None };
                let node = match class {
                    ObjectClass::Ordinary | ObjectClass::Array => {
                        let files = if class == ObjectClass::Ordinary && geometry.is_none() {
                            with_host(cx, |vm, h| Ok(crate::blob_js::file_list_contents(vm, h, v)))?
                        } else { None };
                        if let Some((kind, values)) = geometry {
                            IdbNode::Geometry { kind, values }
                        } else if let Some(files) = files {
                            let count = files.len();
                            for file in files.into_iter().rev() { work.push((file, Edge::File(id))); }
                            IdbNode::FileList(Vec::with_capacity(count))
                        } else {
                            let keys = cx.vm.own_keys(obj); cx.root_atoms(&keys);
                            for k in keys.into_iter().rev() {
                                if !cx.vm.atoms.is_private(k) && !cx.vm.atoms.is_symbol(k) { work.push((v, Edge::Property(id, k))); }
                            }
                            match cx.vm.array_len(obj) {
                                Some(len) => IdbNode::Array { len, entries: vec![], props: vec![] },
                                _ => IdbNode::Object(vec![]),
                            }
                        }
                    }
                    ObjectClass::Date => IdbNode::Date(cx.vm.date_value(obj).unwrap()),
                    // A shared or detached buffer cannot be stored.
                    ObjectClass::ArrayBuffer => match cx.vm.array_buffer_bytes(obj) {
                        Some(bytes) => IdbNode::Buffer(bytes.to_vec()),
                        None => return fail(cx, IdbError::DataCloneError),
                    },
                    ObjectClass::TypedArray | ObjectClass::DataView if !cx.vm.view_range_valid(obj) => {
                        return fail(cx, IdbError::DataCloneError);
                    }
                    ObjectClass::TypedArray => {
                        let view = cx.vm.typed_array_info(obj).unwrap();
                        work.push((JsValue::from_obj(view.buffer), Edge::Buffer(id)));
                        IdbNode::View { kind: Some(view.kind as u8), buffer: 0, offset: view.byte_offset as u32, len: view.len as u32 }
                    }
                    ObjectClass::DataView => {
                        let view = cx.vm.data_view_info(obj).unwrap();
                        work.push((JsValue::from_obj(view.buffer), Edge::Buffer(id)));
                        IdbNode::View { kind: None, buffer: 0, offset: view.byte_offset as u32, len: view.byte_len as u32 }
                    }
                    class @ (ObjectClass::Map | ObjectClass::Set) => {
                        let rows: Vec<_> = cx.vm.collection_entries(obj).unwrap().iter().flatten().copied().collect();
                        let is_map = class == ObjectClass::Map;
                        for (i, &(k, v)) in rows.iter().enumerate().rev() {
                            cx.root(k);
                            if is_map { cx.root(v); work.push((v, Edge::Map(id, i, false))); work.push((k, Edge::Map(id, i, true))); }
                            else { work.push((k, Edge::Set(id))); }
                        }
                        if is_map { IdbNode::Map(vec![(IdbAtom::Undefined, IdbAtom::Undefined); rows.len()]) }
                        else { IdbNode::Set(Vec::with_capacity(rows.len())) }
                    }
                    ObjectClass::RegExp => {
                        let re = cx.vm.regexp_compiled(obj).unwrap();
                        IdbNode::RegExp { pattern: re.pattern.to_string(), flags: re.flags_str.to_string() }
                    }
                    ObjectClass::BoxedPrimitive => {
                        let p = cx.vm.boxed_primitive(obj).unwrap();
                        IdbNode::Boxed(primitive(cx, p)?)
                    }
                    ObjectClass::Error => {
                        let name = cx.get_named(v, "name")?; let name = cx.to_string(name)?.to_string();
                        let message = cx.get_named(v, "message")?; let message = cx.to_string(message)?.to_string();
                        if cx.vm.own_flags(obj, Atom::CAUSE).is_some() {
                            let cause = cx.get_v(v, Atom::CAUSE)?; cx.root(cause); work.push((cause, Edge::Cause(id)));
                        }
                        IdbNode::Error { name, message, cause: None }
                    }
                    ObjectClass::Host => with_host(cx, |vm, h| {
                        if let Some((data, width, height, space)) = crate::structured_wire::image_parts(vm, v) {
                            work.push((data, Edge::Pixels(id)));
                            return Ok(IdbNode::ImageData { width, height, space: space.name().to_owned(), pixels: 0 });
                        }
                        let data = h.try_id(vm, v, HostClass::Blob).and_then(|id| h.host_blobs.get(&id))
                            .ok_or_else(|| exception(vm, h, IdbError::DataCloneError))?;
                        // A paged blob is read whole here: the store writes its own copy.
                        let bytes = crate::blob_js::blob_bytes(vm, h, data)?.into_owned();
                        Ok(IdbNode::Blob { mime: data.mime.clone(), bytes, name: data.name.clone(), last_modified: data.last_modified as i64})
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
            Edge::Pixels(id) => if let (IdbNode::ImageData { pixels, .. }, IdbAtom::Ref(i)) = (&mut record.nodes[id], atom) { *pixels = i; },
            Edge::File(id) => if let (IdbNode::FileList(files), IdbAtom::Ref(i)) = (&mut record.nodes[id], atom) { files.push(i); },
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
        IdbAtom::String(s) => vm.new_string_utf16(s),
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
pub(crate) fn value_to_js(cx: &mut JsContext, value: IdbValue<IdbBlob>) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    let result = restore(cx, value);
    cx.root_reset(mark);
    result
}
fn restore(cx: &mut JsContext, mut record: IdbValue<IdbBlob>) -> JsResult<JsValue> {
    let mut objects = Vec::with_capacity(record.nodes.len());
    for node in &mut record.nodes {
        cx.vm.tick()?;
        if let IdbNode::Geometry { kind, values } = node {
            let v = crate::cssom_extra::geometry::deserialize(cx, *kind, values)?;
            objects.push(cx.root(v));
            continue;
        }
        let (vm, h) = host_parts(cx)?;
        let obj = match node {
            IdbNode::Object(_) => vm.alloc_ordinary(Some(vm.realm.object_proto)),
            IdbNode::Array { len, .. } => vm.new_array_with_len(*len),
            IdbNode::Date(n) => vm.alloc_date(*n),
            IdbNode::Buffer(data) => {
                vm.check_alloc(data.len())?;
                vm.new_array_buffer(std::mem::take(data))
            }
            IdbNode::Geometry { .. } => unreachable!(),
            IdbNode::View { .. } | IdbNode::ImageData { .. } | IdbNode::FileList(_) => { objects.push(JsValue::UNDEFINED); continue; }
            IdbNode::Map(_) => vm.alloc_map(Some(vm.realm.collection_protos[0])),
            IdbNode::Set(_) => vm.alloc_set(Some(vm.realm.collection_protos[1])),
            IdbNode::RegExp { pattern, flags } => {
                let re = makepad_js::regexp::compile(pattern, flags).map_err(|_| exception(vm, h, IdbError::DataError))?;
                vm.alloc_regexp(re)
            }
            IdbNode::Boxed(a) => {
                let v = atom_to_js(vm, h, a, &objects)?;
                let p = if v.is_bool() { vm.realm.boolean_proto } else if v.as_str_id().is_some() { vm.realm.string_proto }
                    else if v.is_bigint() { vm.realm.bigint_proto } else { vm.realm.number_proto };
                vm.alloc_boxed_primitive(Some(p), v)
            }
            IdbNode::Error { name, message, .. } => {
                let idx = makepad_js::ErrorKind::ALL.iter().position(|kind| kind.name() == name.as_str()).unwrap_or(0);
                let obj = vm.new_error_with_proto(vm.realm.error_protos[idx], name, message);
                let val = vm.new_string(name);
                vm.define_value(obj, Atom::NAME, val, PropFlags::HIDDEN);
                obj
            }
            IdbNode::Blob { mime, bytes, name, last_modified } => {
                // A sidecar stays in its file, pinned, until script reads it.
                let bytes = std::mem::replace(bytes, IdbBlob::Inline(Vec::new()));
                if let IdbBlob::Inline(bytes) = &bytes { vm.check_alloc(bytes.len())?; }
                let mut data = BlobData::from(bytes);
                (data.mime, data.name, data.last_modified) = (std::mem::take(mime), name.take(), *last_modified as f64);
                let v = alloc_blob(vm, h, data);
                objects.push(v); vm.temp_roots.push(v); continue;
            }
        };
        let v = JsValue::from_obj(obj);
        objects.push(v); vm.temp_roots.push(v);
    }
    let (vm, h) = host_parts(cx)?;
    use TypedArrayKind::*;
    let kinds = [Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32, Uint32, Float32, Float64, BigInt64, BigUint64, Float16];
    for (i, node) in record.nodes.iter().enumerate() {
        if let IdbNode::View { kind, buffer, offset, len } = node {
            let buffer = objects.get(*buffer as usize).and_then(|v| v.as_obj()).ok_or_else(|| exception(vm, h, IdbError::DataError))?;
            let (byte_offset, len) = (*offset as usize, *len as usize);
            let obj = if let Some(k) = kind {
                let kind = *kinds.get(*k as usize).ok_or_else(|| exception(vm, h, IdbError::DataError))?;
                vm.try_alloc_typed_array(kind, buffer, byte_offset, len)
            } else {
                vm.try_alloc_data_view(buffer, byte_offset, len)
            };
            let obj = obj.ok_or_else(|| exception(vm, h, IdbError::DataError))?;
            let v = JsValue::from_obj(obj);
            vm.temp_roots.push(v); objects[i] = v;
        }
    }
    // Views and files must exist before the wrappers that reference them.
    for (i, node) in record.nodes.iter().enumerate() {
        let v = match node {
            IdbNode::ImageData { width, height, space, pixels } => {
                let data = objects[*pixels as usize];
                let float = data.as_obj().and_then(|p| vm.typed_array_info(p)).is_some_and(|v| v.kind == Float16);
                let space = crate::canvas2d::ColorSpace::from_name(space).ok_or_else(|| exception(vm, h, IdbError::DataCloneError))?;
                if h.try_proto(vm, "ImageData").is_none() { return Err(exception(vm, h, IdbError::DataCloneError)); }
                crate::structured_wire::image_wrapper(vm, h, *width, *height, data, space, float)
            }
            IdbNode::FileList(files) => {
                if h.file_list_slot.is_none() || h.try_proto(vm, "FileList").is_none() {
                    return Err(exception(vm, h, IdbError::DataCloneError));
                }
                let mut ids = Vec::with_capacity(files.len());
                for &index in files {
                    let file = objects[index as usize];
                    let Some((obj, _)) = crate::blob_js::as_file(vm, h, file) else {
                        return Err(exception(vm, h, IdbError::DataCloneError));
                    };
                    ids.push(obj);
                }
                JsValue::from_obj(crate::blob_js::file_list(vm, h, &ids))
            }
            _ => continue,
        };
        vm.temp_roots.push(v);
        objects[i] = v;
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
            _ => {}
        }
    }
    atom_to_js(vm, h, &record.root, &objects)
}
