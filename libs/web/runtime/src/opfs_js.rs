#![forbid(unsafe_code)]
//! The origin private file system (File System Standard): `navigator.storage.getDirectory()`,
//! `FileSystemHandle`, `FileSystemDirectoryHandle` (with its async iterators),
//! `FileSystemFileHandle`, `FileSystemWritableFileStream` and, in dedicated workers,
//! `FileSystemSyncAccessHandle`. The storage is the profile's `OpfsStore`, shared with the
//! workers of every tab.
//!
//! A handle is a path of names from the origin's root; a removed entry makes its handles answer
//! `NotFoundError`. A writable stream is a real `WritableStream` (so `pipeTo` works) whose sink
//! writes to a private copy of the file, put in place by `close()`; while it is open the file is
//! shared-locked, and a sync access handle locks it exclusively. Every operation completes in
//! the call that starts it; promises settle on the next microtask checkpoint.
use crate::blob_js::{alloc_blob, BlobData};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, HostClass, WebHost};
use crate::locks_js::{bool_opt, bound, dom_error, is_opaque, native, secure_context};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::opfs_store::{OpfsError, OpfsKind, OpfsStore};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectKind, PropFlags};
use std::collections::HashMap;
use std::sync::Arc;

const NO_CLASS: HostClassId = HostClassId(u32::MAX);

#[derive(Clone, Copy)]
struct Classes { handle: HostClassId, sync: HostClassId, iter: HostClassId }

struct SyncRec { path: Vec<String>, open: bool, cursor: u64 }
struct WritableRec { path: Vec<String>, buf: Vec<u8>, pos: u64 }
struct IterRec { items: Vec<JsValue>, pos: usize, error: Option<JsValue> }

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct OpfsState {
    store: Option<Arc<OpfsStore>>,
    origin: String,
    classes: Option<Classes>,
    iter_proto: Option<ObjId>,
    sink_fn: Option<ObjId>,
    handles: HashMap<u64, (OpfsKind, Vec<String>)>,
    syncs: HashMap<u64, SyncRec>,
    writables: HashMap<u64, WritableRec>,
    iters: HashMap<u64, IterRec>,
}

impl OpfsState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool {
        self.classes.is_some_and(|k| [k.handle, k.sync, k.iter].contains(&c))
    }

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for o in [self.iter_proto, self.sink_fn].into_iter().flatten() { tr.mark_obj(o); }
    }

    /// An iterator's snapshot of entries lives here while its wrapper does.
    pub(crate) fn trace_object(&mut self, _: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(it) = self.iters.get(&id) {
            for o in it.items.iter().chain(&it.error).filter_map(|v| v.as_obj()) { tr.mark_obj(o); }
        }
    }

    /// A collected sync access handle gives its file lock back.
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let Some(k) = self.classes else { return };
        if class == k.handle { self.handles.remove(&id); }
        if class == k.iter { self.iters.remove(&id); }
        if class == k.sync {
            if let (Some(rec), Some(store)) = (self.syncs.remove(&id), &self.store) {
                if rec.open { store.sync_unlock(&self.origin, &rec.path); }
            }
        }
    }

    /// Gives back every file lock of the realm; idempotent.
    pub(crate) fn shutdown(&mut self) {
        if let Some(store) = self.store.take() {
            for rec in self.syncs.values().filter(|r| r.open) { store.sync_unlock(&self.origin, &rec.path); }
            for rec in self.writables.values() { store.sync_unlock(&self.origin, &rec.path); }
        }
        self.syncs.clear();
        self.writables.clear();
        self.iters.clear();
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost, store: Arc<OpfsStore>) {
    if !secure_context(h) { return; }
    let worker = h.config.worker_scope.is_some();
    let classes = Classes {
        handle: WebHost::register_dynamic_class(vm, "FileSystemHandle"),
        sync: WebHost::register_dynamic_class(vm, "FileSystemSyncAccessHandle"),
        iter: WebHost::register_dynamic_class(vm, "FileSystemDirectoryHandleIterator"),
    };
    let st = &mut h.sub.opfs;
    st.store = Some(store);
    st.origin = h.page.origin.to_string();
    st.classes = Some(classes);
    st.sink_fn = Some(native(vm, "", 3, sink));

    let base = define_interface(vm, h, "FileSystemHandle", "", illegal);
    accessor(vm, base, "kind", Some(|cx, t, _| {
        let (kind, _) = this_handle(cx, t, None)?;
        Ok(cx.vm.new_string(if kind == OpfsKind::File { "file" } else { "directory" }))
    }), None);
    accessor(vm, base, "name", Some(|cx, t, _| {
        let (_, path) = this_handle(cx, t, None)?;
        Ok(cx.vm.new_string(path.last().map_or("", String::as_str)))
    }), None);
    method(vm, base, "isSameEntry", 1, |cx, t, a| promised(cx, |cx| {
        let (mine, other) = (this_handle(cx, t, None)?, this_handle(cx, arg(a, 0), None)?);
        Ok(JsValue::from_bool(mine == other))
    }));

    let dir = define_interface(vm, h, "FileSystemDirectoryHandle", "FileSystemHandle", illegal);
    method(vm, dir, "getFileHandle", 1, |cx, t, a| get_child(cx, t, a, OpfsKind::File));
    method(vm, dir, "getDirectoryHandle", 1, |cx, t, a| get_child(cx, t, a, OpfsKind::Directory));
    method(vm, dir, "removeEntry", 1, remove_entry);
    method(vm, dir, "resolve", 1, resolve);
    method(vm, dir, "keys", 0, |cx, t, _| dir_iter(cx, t, 0));
    method(vm, dir, "values", 0, |cx, t, _| dir_iter(cx, t, 1));
    let entries = vm.new_native_fn("entries", 0, |cx, t, _| dir_iter(cx, t, 2), false);
    let key = vm.atoms.intern("entries");
    vm.define_value(dir, key, JsValue::from_obj(entries), PropFlags::HIDDEN);
    vm.define_value(dir, Atom::SYM_ASYNC_ITERATOR, JsValue::from_obj(entries), PropFlags::HIDDEN);

    let iter = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Ordinary);
    method(vm, iter, "next", 0, iter_next);
    let this_fn = vm.new_native_fn("[Symbol.asyncIterator]", 0, |_, t, _| Ok(t), false);
    vm.define_value(iter, Atom::SYM_ASYNC_ITERATOR, JsValue::from_obj(this_fn), PropFlags::HIDDEN);
    h.sub.opfs.iter_proto = Some(iter);

    let file = define_interface(vm, h, "FileSystemFileHandle", "FileSystemHandle", illegal);
    method(vm, file, "getFile", 0, get_file);
    method(vm, file, "createWritable", 0, create_writable);
    let ws = define_interface(vm, h, "FileSystemWritableFileStream", "WritableStream", illegal);
    method(vm, ws, "write", 1, |cx, t, a| stream_write(cx, t, arg(a, 0)));
    method(vm, ws, "seek", 1, |cx, t, a| stream_params(cx, t, "seek", "position", arg(a, 0)));
    method(vm, ws, "truncate", 1, |cx, t, a| stream_params(cx, t, "truncate", "size", arg(a, 0)));
    if worker {
        method(vm, file, "createSyncAccessHandle", 0, create_sync);
        let sync = define_interface(vm, h, "FileSystemSyncAccessHandle", "", illegal);
        method(vm, sync, "read", 1, |cx, t, a| sync_io(cx, t, arg(a, 0), arg(a, 1), false));
        method(vm, sync, "write", 1, |cx, t, a| sync_io(cx, t, arg(a, 0), arg(a, 1), true));
        method(vm, sync, "truncate", 1, sync_truncate);
        method(vm, sync, "getSize", 0, |cx, t, _| {
            let (_, path, _) = this_sync(cx, t)?;
            let (store, origin) = ctx(cx)?;
            store.file_size(&origin, &path).map(|n| JsValue::number(n as f64)).map_err(|e| fs_err(cx, e))
        });
        method(vm, sync, "flush", 0, |cx, t, _| {
            let (_, path, _) = this_sync(cx, t)?;
            let (store, origin) = ctx(cx)?;
            store.flush(&origin, &path).map(|_| JsValue::UNDEFINED).map_err(|e| fs_err(cx, e))
        });
        method(vm, sync, "close", 0, sync_close);
    }

    let nav = own(vm, vm.global, "navigator").as_obj();
    let existing = nav.and_then(|n| own(vm, n, "storage").as_obj());
    let storage = match existing {
        Some(s) => s,
        None => {
            let sm = define_interface(vm, h, "StorageManager", "", illegal);
            method(vm, sm, "estimate", 0, estimate);
            method(vm, sm, "persist", 0, |cx, _, _| promised(cx, |_| Ok(JsValue::TRUE)));
            method(vm, sm, "persisted", 0, |cx, _, _| promised(cx, |_| Ok(JsValue::TRUE)));
            let s = vm.alloc_object(Some(sm), ObjectKind::Ordinary);
            if nav.is_some() { crate::navigator_js::navigator_getter(vm, h, "storage", JsValue::from_obj(s)); }
            s
        }
    };
    let target = vm.object_proto(storage).filter(|_| existing.is_none()).unwrap_or(storage);
    method(vm, target, "getDirectory", 0, get_directory);
}

// ----- helpers -----

fn promised(cx: &mut JsContext, f: impl FnOnce(&mut JsContext) -> JsResult<JsValue>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let r = f(cx);
    cap.settle(cx, r)
}

fn fs_err(cx: &mut JsContext, e: OpfsError) -> JsException {
    if let OpfsError::InvalidName(_) = e { return cx.vm.type_error(&e.message()); }
    dom_error(cx, e.name(), &e.message())
}

/// The realm's store and origin; `SecurityError` in an opaque origin.
fn ctx(cx: &mut JsContext) -> JsResult<(Arc<OpfsStore>, String)> {
    with_host(cx, |vm, h| {
        if is_opaque(h) { return Err(h.dom_exception(vm, "SecurityError", "The origin private file system is not available in an opaque origin")); }
        let st = &h.sub.opfs;
        st.store.clone().map(|s| (s, st.origin.clone())).ok_or_else(|| h.dom_exception(vm, "InvalidStateError", "The document is not active"))
    })
}

/// The kind and path of handle `t`; `TypeError` unless it is one (of kind `want`).
fn this_handle(cx: &mut JsContext, t: JsValue, want: Option<OpfsKind>) -> JsResult<(OpfsKind, Vec<String>)> {
    with_host(cx, |vm, h| {
        let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.handle);
        dyn_id(vm, t, class).and_then(|id| h.sub.opfs.handles.get(&id).cloned())
            .filter(|(k, _)| want.is_none_or(|w| w == *k))
            .ok_or_else(|| vm.type_error("Illegal invocation: not a FileSystemHandle of this kind"))
    })
}

fn new_handle(vm: &mut Vm, h: &mut WebHost, kind: OpfsKind, path: Vec<String>) -> JsValue {
    let id = h.fresh_id();
    h.sub.opfs.handles.insert(id, (kind, path));
    let proto = h.protos[if kind == OpfsKind::File { "FileSystemFileHandle" } else { "FileSystemDirectoryHandle" }];
    let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.handle);
    JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Host { class_id: class, data_id: id, internal: vec![] }))
}

fn to_offset(cx: &mut JsContext, v: JsValue, what: &str) -> JsResult<u64> {
    let n = cx.to_number(v)?;
    if !n.is_finite() || n < 0. { return Err(cx.vm.type_error(&format!("'{what}' must be a non-negative number"))); }
    Ok(n as u64)
}

// ----- StorageManager -----

/// `navigator.storage.getDirectory()`: the origin's root directory.
fn get_directory(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (store, origin) = ctx(cx)?;
        store.list_entries(&origin, &[]).map_err(|e| fs_err(cx, e))?;
        with_host(cx, |vm, h| Ok(new_handle(vm, h, OpfsKind::Directory, vec![])))
    })
}

/// `navigator.storage.estimate()`: what the origin's file system uses, and its quota.
fn estimate(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (store, origin) = ctx(cx)?;
        let o = cx.vm.new_object();
        field(cx.vm, o, "usage", JsValue::number(store.usage(&origin) as f64));
        field(cx.vm, o, "quota", JsValue::number(store.quota() as f64));
        Ok(JsValue::from_obj(o))
    })
}

// ----- FileSystemDirectoryHandle -----

fn get_child(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: OpfsKind) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (_, mut path) = this_handle(cx, t, Some(OpfsKind::Directory))?;
        let name = cx.to_string(arg(a, 0))?.to_string();
        let create = bool_opt(cx, arg(a, 1), "create")?;
        let (store, origin) = ctx(cx)?;
        store.get_handle(&origin, &path, &name, kind, create).map_err(|e| fs_err(cx, e))?;
        path.push(name);
        with_host(cx, |vm, h| Ok(new_handle(vm, h, kind, path)))
    })
}

fn remove_entry(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (_, path) = this_handle(cx, t, Some(OpfsKind::Directory))?;
        let name = cx.to_string(arg(a, 0))?.to_string();
        let recursive = bool_opt(cx, arg(a, 1), "recursive")?;
        let (store, origin) = ctx(cx)?;
        store.remove_entry(&origin, &path, &name, recursive).map_err(|e| fs_err(cx, e))?;
        Ok(JsValue::UNDEFINED)
    })
}

/// `resolve(possibleDescendant)`: the names from this directory to it, or `null`.
fn resolve(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (_, base) = this_handle(cx, t, Some(OpfsKind::Directory))?;
        let (_, path) = this_handle(cx, arg(a, 0), None)?;
        if !path.starts_with(&base) { return Ok(JsValue::NULL); }
        let start = cx.vm.temp_roots.len();
        for n in &path[base.len()..] { let s = cx.vm.new_string(n); cx.vm.temp_roots.push(s); }
        let items = cx.vm.temp_roots.split_off(start);
        Ok(JsValue::from_obj(cx.vm.new_array(items)))
    })
}

/// `keys()` (0), `values()` (1), `entries()` and `[Symbol.asyncIterator]` (2): an async
/// iterator over a snapshot of the directory's children, sorted by name.
fn dir_iter(cx: &mut JsContext, t: JsValue, mode: u8) -> JsResult<JsValue> {
    let (_, path) = this_handle(cx, t, Some(OpfsKind::Directory))?;
    let (store, origin) = ctx(cx)?;
    let listed = store.list_entries(&origin, &path);
    let error = match &listed { Err(e) => { Some(fs_err(cx, e.clone())) } Ok(_) => None };
    with_host(cx, |vm, h| {
        let start = vm.temp_roots.len();
        for (name, kind) in listed.unwrap_or_default() {
            let n = vm.new_string(&name);
            vm.temp_roots.push(n);
            if mode == 0 { continue; }
            let mut p = path.clone();
            p.push(name);
            let handle = new_handle(vm, h, kind, p);
            if mode == 1 { vm.temp_roots.pop(); vm.temp_roots.push(handle); continue; }
            vm.temp_roots.push(handle);
            let pair = vm.temp_roots.split_off(vm.temp_roots.len() - 2);
            let pair = vm.new_array(pair);
            vm.temp_roots.push(JsValue::from_obj(pair));
        }
        let items = vm.temp_roots[start..].to_vec();
        let id = h.fresh_id();
        let error = error.map(|e| match e { JsException::Thrown(v) => v, _ => JsValue::UNDEFINED });
        h.sub.opfs.iters.insert(id, IterRec { items, pos: 0, error });
        vm.temp_roots.truncate(start);
        let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.iter);
        let proto = h.sub.opfs.iter_proto;
        Ok(JsValue::from_obj(vm.alloc_object(proto, ObjectKind::Host { class_id: class, data_id: id, internal: vec![] })))
    })
}

fn iter_next(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let step = with_host(cx, |vm, h| {
            let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.iter);
            let id = dyn_id(vm, t, class).ok_or_else(|| vm.type_error("Illegal invocation"))?;
            let it = h.sub.opfs.iters.get_mut(&id).ok_or_else(|| vm.type_error("Illegal invocation"))?;
            if let Some(e) = it.error.take() { return Err(JsException::Thrown(e)); }
            let v = it.items.get(it.pos).copied();
            it.pos += 1;
            Ok(v)
        })?;
        let o = cx.vm.new_object();
        field(cx.vm, o, "value", step.unwrap_or(JsValue::UNDEFINED));
        field(cx.vm, o, "done", JsValue::from_bool(step.is_none()));
        Ok(JsValue::from_obj(o))
    })
}

// ----- FileSystemFileHandle -----

/// `getFile()`: a `File` with the file's bytes now.
fn get_file(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (_, path) = this_handle(cx, t, Some(OpfsKind::File))?;
        let (store, origin) = ctx(cx)?;
        let bytes = store.read_file(&origin, &path).map_err(|e| fs_err(cx, e))?;
        with_host(cx, |vm, h| {
            let mut data = BlobData::new(bytes, "");
            data.name = path.last().cloned();
            data.last_modified = h.clock.date_now();
            Ok(alloc_blob(vm, h, data))
        })
    })
}

/// `createWritable({ keepExistingData })`: a `WritableStream` over a private copy of the file.
fn create_writable(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (_, path) = this_handle(cx, t, Some(OpfsKind::File))?;
        let keep = bool_opt(cx, arg(a, 0), "keepExistingData")?;
        let (store, origin) = ctx(cx)?;
        store.sync_lock(&origin, &path, false).map_err(|e| fs_err(cx, e))?;
        let buf = if keep { store.read_file(&origin, &path) } else { Ok(Vec::new()) };
        let buf = match buf { Ok(b) => b, Err(e) => { store.sync_unlock(&origin, &path); return Err(fs_err(cx, e)) } };
        let (id, sink_fn, proto, ctor) = with_host(cx, |vm, h| {
            let id = h.fresh_id();
            h.sub.opfs.writables.insert(id, WritableRec { path: path.clone(), buf, pos: 0 });
            let ctor = h.protos.get("WritableStream").map_or(JsValue::UNDEFINED, |&p| own(vm, p, "constructor"));
            Ok((id, h.sub.opfs.sink_fn.expect("installed"), h.protos["FileSystemWritableFileStream"], ctor))
        })?;
        let sink_obj = cx.vm.new_object();
        cx.root(JsValue::from_obj(sink_obj));
        for (key, op) in [("write", 0.), ("close", 1.), ("abort", 2.)] {
            let f = bound(cx.vm, sink_fn, vec![JsValue::number(id as f64), JsValue::number(op)]);
            field(cx.vm, sink_obj, key, f);
        }
        let stream = cx.construct(ctor, &[JsValue::from_obj(sink_obj)], ctor);
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                with_host(cx, |_, h| Ok(h.sub.opfs.writables.remove(&id)))?;
                store.sync_unlock(&origin, &path);
                return Err(e);
            }
        };
        if let Some(o) = stream.as_obj() { cx.vm.set_object_proto(o, Some(proto)); }
        Ok(stream)
    })
}

/// The writable's sink, `(writable id, op, chunk or reason)`: 0 write, 1 close, 2 abort.
fn sink(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    match arg(a, 1).as_number().unwrap_or(0.) as u8 {
        0 => write_chunk(cx, id, arg(a, 2))?,
        op => {
            let rec = with_host(cx, |_, h| Ok(h.sub.opfs.writables.remove(&id)))?;
            let (store, origin) = ctx(cx)?;
            if let Some(rec) = rec {
                let r = if op == 1 { store.replace_file(&origin, &rec.path, rec.buf) } else { Ok(()) };
                store.sync_unlock(&origin, &rec.path);
                r.map_err(|e| fs_err(cx, e))?;
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn is_buffer(vm: &Vm, v: JsValue) -> bool {
    v.as_obj().is_some_and(|o| matches!(vm.heap.obj(o).kind, ObjectKind::ArrayBuffer { .. } | ObjectKind::TypedArray { .. } | ObjectKind::DataView { .. }))
}

fn syntax(cx: &mut JsContext, message: &str) -> JsException { dom_error(cx, "SyntaxError", message) }

/// One chunk: data (string, `BufferSource`, `Blob`) or `{ type, data, position, size }`.
fn write_chunk(cx: &mut JsContext, id: u64, chunk: JsValue) -> JsResult<()> {
    let params = chunk.is_object() && !is_buffer(cx.vm, chunk)
        && !with_host(cx, |vm, h| Ok(h.try_id(vm, chunk, HostClass::Blob).is_some()))?;
    let (mut data, mut position) = (chunk, None);
    if params {
        let ty = prop(cx, chunk, "type")?;
        if ty.is_undefined() { return Err(cx.vm.type_error("WriteParams requires a 'type'")); }
        let ty = cx.to_string(ty)?.to_string();
        let key = match &*ty { "write" => "data", "seek" => "position", "truncate" => "size", _ => return Err(cx.vm.type_error(&format!("'{ty}' is not a valid write type"))) };
        let v = prop(cx, chunk, key)?;
        if v.is_nullish() { return Err(syntax(cx, &format!("'{ty}' requires '{key}'"))); }
        match &*ty {
            "write" => {
                data = v;
                let p = prop(cx, chunk, "position")?;
                if !p.is_nullish() { position = Some(to_offset(cx, p, "position")?); }
            }
            "seek" => {
                let at = to_offset(cx, v, "position")?;
                return with_host(cx, |vm, h| writable(vm, h, id).map(|w| w.pos = at));
            }
            _ => {
                let size = to_offset(cx, v, "size")?;
                return resize_writable(cx, id, size, None);
            }
        }
    }
    if data.is_nullish() { return Err(cx.vm.type_error("FileSystemWritableFileStream.write: no data")); }
    let (bytes, _) = crate::blob_js::body_from_js(cx, data, &mut Vec::new())?;
    resize_writable(cx, id, 0, Some((position, bytes)))
}

fn writable<'a>(vm: &mut Vm, h: &'a mut WebHost, id: u64) -> JsResult<&'a mut WritableRec> {
    if !h.sub.opfs.writables.contains_key(&id) { return Err(h.dom_exception(vm, "InvalidStateError", "The stream is closed")); }
    Ok(h.sub.opfs.writables.get_mut(&id).expect("checked"))
}

/// Truncates the copy to `size`, or (with `write`) writes bytes at the position or the cursor;
/// `QuotaExceededError` when the file could not be that long.
fn resize_writable(cx: &mut JsContext, id: u64, size: u64, write: Option<(Option<u64>, Vec<u8>)>) -> JsResult<()> {
    let (store, origin) = ctx(cx)?;
    with_host(cx, |vm, h| {
        let w = writable(vm, h, id)?;
        let on_disk = store.file_size(&origin, &w.path).unwrap_or(0);
        let at = write.as_ref().map_or(size, |(p, _)| p.unwrap_or(w.pos));
        let new_len = match &write { Some((_, b)) => (w.buf.len() as u64).max(at + b.len() as u64), None => size };
        if !store.fits(&origin, on_disk, new_len) {
            return Err(h.dom_exception(vm, "QuotaExceededError", "The origin's file system quota is exceeded"));
        }
        let w = h.sub.opfs.writables.get_mut(&id).expect("checked");
        match write {
            Some((_, bytes)) => {
                if (w.buf.len() as u64) < new_len { w.buf.resize(new_len as usize, 0); }
                w.buf[at as usize..at as usize + bytes.len()].copy_from_slice(&bytes);
                w.pos = at + bytes.len() as u64;
            }
            None => {
                w.buf.resize(size as usize, 0);
                w.pos = w.pos.min(size);
            }
        }
        Ok(())
    })
}

/// `stream.write(data)`: through a writer that is released right after (File System Standard).
fn stream_write(cx: &mut JsContext, t: JsValue, data: JsValue) -> JsResult<JsValue> {
    let get = prop(cx, t, "getWriter")?;
    let writer = cx.call(get, t, &[])?;
    cx.root(writer);
    let write = prop(cx, writer, "write")?;
    let p = cx.call(write, writer, &[data])?;
    cx.root(p);
    let release = prop(cx, writer, "releaseLock")?;
    cx.call(release, writer, &[])?;
    Ok(p)
}

/// `seek(position)` / `truncate(size)`: a `{ type, key: value }` write.
fn stream_params(cx: &mut JsContext, t: JsValue, ty: &str, key: &str, value: JsValue) -> JsResult<JsValue> {
    let o = cx.vm.new_object();
    cx.root(JsValue::from_obj(o));
    let ty = cx.vm.new_string(ty);
    field(cx.vm, o, "type", ty);
    field(cx.vm, o, key, value);
    stream_write(cx, t, JsValue::from_obj(o))
}

// ----- FileSystemSyncAccessHandle (dedicated workers) -----

fn create_sync(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let (_, path) = this_handle(cx, t, Some(OpfsKind::File))?;
        let (store, origin) = ctx(cx)?;
        store.sync_lock(&origin, &path, true).map_err(|e| fs_err(cx, e))?;
        with_host(cx, |vm, h| {
            let id = h.fresh_id();
            h.sub.opfs.syncs.insert(id, SyncRec { path, open: true, cursor: 0 });
            let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.sync);
            let proto = h.protos["FileSystemSyncAccessHandle"];
            Ok(JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Host { class_id: class, data_id: id, internal: vec![] })))
        })
    })
}

/// The open sync handle `t`: its id, path and cursor; `InvalidStateError` once closed.
fn this_sync(cx: &mut JsContext, t: JsValue) -> JsResult<(u64, Vec<String>, u64)> {
    with_host(cx, |vm, h| {
        let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.sync);
        let id = dyn_id(vm, t, class).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        match h.sub.opfs.syncs.get(&id) {
            Some(r) if r.open => Ok((id, r.path.clone(), r.cursor)),
            _ => Err(h.dom_exception(vm, "InvalidStateError", "The access handle is closed")),
        }
    })
}

fn set_cursor(cx: &mut JsContext, id: u64, f: impl FnOnce(u64) -> u64) -> JsResult<()> {
    with_host(cx, |_, h| { if let Some(r) = h.sub.opfs.syncs.get_mut(&id) { r.cursor = f(r.cursor); } Ok(()) })
}

/// A `Uint8Array` over the bytes of `v` (an `ArrayBuffer` or a view), and whether they are shared.
fn byte_view(cx: &mut JsContext, v: JsValue) -> JsResult<(JsValue, bool)> {
    let kind = v.as_obj().map(|o| match cx.vm.heap.obj(o).kind {
        ObjectKind::ArrayBuffer { .. } => 1,
        ObjectKind::TypedArray { .. } | ObjectKind::DataView { .. } => 2,
        _ => 0,
    });
    let (buffer, offset, len) = match kind {
        Some(1) => (v, JsValue::number(0.), prop(cx, v, "byteLength")?),
        Some(2) => (prop(cx, v, "buffer")?, prop(cx, v, "byteOffset")?, prop(cx, v, "byteLength")?),
        _ => return Err(cx.vm.type_error("The buffer is not an ArrayBuffer or ArrayBufferView")),
    };
    let shared = buffer.as_obj().is_some_and(|b| cx.vm.shared_block(b).is_some());
    let ctor = own(cx.vm, cx.vm.global, "Uint8Array");
    let view = cx.construct(ctor, &[buffer, offset, len], ctor)?;
    cx.root(view);
    Ok((view, shared))
}

/// `read(buffer, { at })` / `write(buffer, { at })`: the bytes moved, from the cursor or `at`.
fn sync_io(cx: &mut JsContext, t: JsValue, buffer: JsValue, opts: JsValue, write: bool) -> JsResult<JsValue> {
    let (id, path, cursor) = this_sync(cx, t)?;
    let (view, shared) = byte_view(cx, buffer)?;
    let at = if opts.is_object() { prop(cx, opts, "at")? } else { JsValue::UNDEFINED };
    let at = if at.is_undefined() { cursor } else { to_offset(cx, at, "at")? };
    let (store, origin) = ctx(cx)?;
    let n = if write {
        let src = if shared { let slice = prop(cx, view, "slice")?; cx.call(slice, view, &[])? } else { view };
        let bytes = cx.vm.as_bytes_view(src).map(<[u8]>::to_vec).ok_or_else(|| cx.vm.type_error("Detached buffer"))?;
        store.write_file_at(&origin, &path, at, &bytes).map_err(|e| fs_err(cx, e))?;
        bytes.len()
    } else {
        let len = cx.vm.as_bytes_view(view).map_or(0, <[u8]>::len);
        let bytes = store.read_at(&origin, &path, at, len).map_err(|e| fs_err(cx, e))?;
        let n = bytes.len();
        if n > 0 {
            let src = JsValue::from_obj(cx.vm.new_uint8_array(bytes));
            cx.root(src);
            let set = prop(cx, view, "set")?;
            cx.call(set, view, &[src])?;
        }
        n
    };
    set_cursor(cx, id, |_| at + n as u64)?;
    Ok(JsValue::number(n as f64))
}

fn sync_truncate(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (id, path, _) = this_sync(cx, t)?;
    let size = to_offset(cx, arg(a, 0), "size")?;
    let (store, origin) = ctx(cx)?;
    store.truncate_file(&origin, &path, size).map_err(|e| fs_err(cx, e))?;
    set_cursor(cx, id, |c| c.min(size))?;
    Ok(JsValue::UNDEFINED)
}

/// `close()`: gives the file lock back; later calls do nothing.
fn sync_close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let class = h.sub.opfs.classes.map_or(NO_CLASS, |c| c.sync);
        let id = dyn_id(vm, t, class).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let st = &mut h.sub.opfs;
        if let (Some(r), Some(store)) = (st.syncs.get_mut(&id), &st.store) {
            if r.open { store.sync_unlock(&st.origin, &r.path); }
            r.open = false;
        }
        Ok(JsValue::UNDEFINED)
    })
}
