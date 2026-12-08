//! Binary values keep immutable storage across slices, reads and structured clones.
use crate::charset::{self, Charset};
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::{option, Capability};
use crate::interaction::{form_fields_with_coords, form_owner, is_submit_button};
use crate::js_host::{accessor, arena_root, arg, field, method, own, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::web_apis::{for_each_iterable, utf8_lossy_len};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, NativeCallback, ObjId, ObjectKind};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct BlobData {
    pub bytes: Arc<Vec<u8>>,
    pub offset: usize,
    pub len: usize,
    pub mime: String,
    pub name: Option<String>,
    pub last_modified: f64,
}
impl BlobData {
    pub fn new(bytes: Vec<u8>, mime: &str) -> Self {
        Self {
            len: bytes.len(),
            bytes: Arc::new(bytes),
            offset: 0,
            mime: normalize_mime(mime),
            name: None,
            last_modified: 0.0,
        }
    }
    pub fn slice_bytes(&self) -> &[u8] {
        &self.bytes[self.offset..self.offset + self.len]
    }
}
fn normalize_mime(s: &str) -> String {
    if s.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        s.to_ascii_lowercase()
    } else {
        String::new()
    }
}
#[derive(Clone)]
pub(crate) enum FormDataEntry {
    Text(String),
    File { data: BlobData, obj: Option<ObjId> },
}
#[derive(Default)]
pub(crate) struct FormDataState {
    pub entries: Vec<(String, FormDataEntry)>,
}
impl FormDataState {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for (_, v) in &self.entries {
            if let FormDataEntry::File { obj: Some(o), .. } = v { tr.mark_obj(*o); }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum FileReaderReadyState {
    Empty,
    Loading,
    Done,
}
#[derive(Clone, Copy)]
pub(crate) enum ReadMode {
    Text(Charset),
    ArrayBuffer,
    DataUrl,
}
pub(crate) struct FileReaderState {
    pub obj: ObjId,
    ready_state: FileReaderReadyState,
    result: JsValue,
    error: JsValue,
    pending: Option<(BlobData, ReadMode)>,
    generation: u64,
}
impl FileReaderState {
    pub fn keep_alive(&self) -> bool {
        self.ready_state == FileReaderReadyState::Loading
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_value(self.result);
        tr.mark_value(self.error);
    }
}
pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    Some(match name {
        "Blob" => |cx, _, a| construct_blob(cx, a, false),
        "File" => |cx, _, a| construct_blob(cx, a, true),
        "FileReader" => construct_reader,
        "FormData" => construct_form_data,
        _ => return None,
    })
}
pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    for name in ["Blob", "File", "FormData", "FileReader"] {
        let tag = vm.new_string(name);
        vm.define_value(
            h.protos[name],
            makepad_js::Atom::SYM_TO_STRING_TAG,
            tag,
            makepad_js::PropFlags(makepad_js::PropFlags::CONFIGURABLE),
        );
    }
    let blob = h.protos["Blob"];
    accessor(vm, blob, "size", Some(|cx, t, _| Ok(JsValue::number(blob_for(cx, t)?.len as f64))), None);
    accessor(
        vm,
        blob,
        "type",
        Some(|cx, t, _| {
            let b = blob_for(cx, t)?;
            Ok(cx.vm.new_string(&b.mime))
        }),
        None,
    );
    method(vm, blob, "slice", 0, slice);
    method(vm, blob, "arrayBuffer", 0, |cx, t, _| blob_read(cx, t, "arrayBuffer"));
    method(vm, blob, "bytes", 0, |cx, t, _| blob_read(cx, t, "bytes"));
    method(vm, blob, "text", 0, |cx, t, _| blob_read(cx, t, "text"));
    let file = h.protos["File"];
    accessor(vm, file, "name", Some(|cx, t, _| file_prop(cx, t, true)), None);
    accessor(vm, file, "lastModified", Some(|cx, t, _| file_prop(cx, t, false)), None);
    let form = h.protos["FormData"];
    macro_rules! form_methods { ($($k:literal => $n:literal),*) => { $(method(vm,form,$k,$n,|cx,t,a|form_op(cx,t,a,$k));)* }; }
    form_methods!("append"=>2,"set"=>2,"get"=>1,"getAll"=>1,"has"=>1,"delete"=>1);
    let reader = h.protos["FileReader"];
    let ctor = own(vm, vm.global, "FileReader").as_obj().unwrap();
    for (name, state) in [("EMPTY", 0), ("LOADING", 1), ("DONE", 2)] {
        let key = vm.atoms.intern(name);
        for o in [reader, ctor] {
            vm.define_value(o, key, JsValue::from_i32(state), makepad_js::PropFlags(makepad_js::PropFlags::ENUMERABLE));
        }
    }
    macro_rules! reader_props { ($($k:literal),*) => { $(accessor(vm,reader,$k,Some(|cx,t,_|reader_prop(cx,t,$k)),None);)* }; }
    reader_props!("readyState", "result", "error");
    for kind in ["loadstart", "progress", "loadend"] {
        crate::events_js::install_handler(vm, reader, kind);
    }
    method(vm, reader, "readAsText", 1, |cx, t, a| start_read(cx, t, a, "text"));
    method(vm, reader, "readAsDataURL", 1, |cx, t, a| start_read(cx, t, a, "url"));
    method(vm, reader, "readAsArrayBuffer", 1, |cx, t, a| start_read(cx, t, a, "buffer"));
    method(vm, reader, "abort", 0, abort_read);
}
fn new_proto(cx: &mut JsContext, name: &str) -> JsResult<ObjId> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Constructor requires new"));
    }
    let fallback = with_host(cx, |_, h| Ok(h.protos[name]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    cx.root(JsValue::from_obj(proto));
    Ok(proto)
}
pub(crate) fn alloc_blob(vm: &mut Vm, h: &mut WebHost, data: BlobData) -> JsValue {
    let proto = h.protos[if data.name.is_some() { "File" } else { "Blob" }];
    alloc_blob_with_proto(vm, h, data, proto)
}
fn alloc_blob_with_proto(vm: &mut Vm, h: &mut WebHost, data: BlobData, proto: ObjId) -> JsValue {
    let id = h.fresh_id();
    h.host_blobs.insert(id, data);
    h.alloc_with_proto(vm, HostClass::Blob, proto, id, vec![])
}
fn blob_for(cx: &mut JsContext, value: JsValue) -> JsResult<BlobData> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, value, HostClass::Blob)?;
        Ok(h.host_blobs[&id].clone())
    })
}
fn file_prop(cx: &mut JsContext, t: JsValue, name: bool) -> JsResult<JsValue> {
    let blob = blob_for(cx, t)?;
    let Some(filename) = blob.name else {
        return Err(cx.vm.type_error("Expected a File"));
    };
    Ok(if name { cx.vm.new_string(&filename) } else { JsValue::number(blob.last_modified) })
}
fn grow_blob(vm: &mut Vm, used: usize, add: usize, limit: usize) -> JsResult<()> {
    let size = used.saturating_add(add);
    if size > limit {
        return Err(vm.range_error("Blob exceeds the document size limit"));
    }
    vm.check_alloc(size)
}
fn is_buffer(vm: &Vm, v: JsValue) -> bool {
    v.as_obj().is_some_and(|o| {
        matches!(
            vm.heap.obj(o).kind,
            ObjectKind::ArrayBuffer { .. } | ObjectKind::TypedArray { .. } | ObjectKind::DataView { .. }
        )
    })
}
fn crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n")
}

fn construct_blob(cx: &mut JsContext, a: &[JsValue], file: bool) -> JsResult<JsValue> {
    let proto = new_proto(cx, if file { "File" } else { "Blob" })?;
    if file && a.len() < 2 {
        return Err(cx.vm.type_error("File requires parts and a name"));
    }
    let name = if file { Some(cx.to_string(a[1])?.to_string()) } else { None };
    let opts = arg(a, if file { 2 } else { 1 });
    let mode = option(cx, opts, "endings")?;
    let native = if mode.is_undefined() {
        false
    } else {
        match &*cx.to_string(mode)? {
            "native" => true,
            "transparent" => false,
            _ => return Err(cx.vm.type_error("Invalid line ending mode")),
        }
    };
    let mime = option(cx, opts, "type")?;
    let mime = if mime.is_undefined() { String::new() } else { normalize_mime(&cx.to_string(mime)?) };
    let last_modified = if file {
        let val = option(cx, opts, "lastModified")?;
        if val.is_undefined() {
            with_host(cx, |_, h| Ok(h.clock.date_now().trunc()))?
        } else {
            cx.to_integer(val)? as i64 as f64
        }
    } else {
        0.0
    };
    let limit = with_host(cx, |_, h| Ok(h.config.max_blob_bytes))?;
    let mut bytes = Vec::new();
    let parts = arg(a, 0);
    if file || !parts.is_undefined() {
        if !parts.is_object() {
            return Err(cx.vm.type_error("Expected a sequence of Blob parts"));
        }
        for_each_iterable(cx, parts, |cx, part| {
            let blob =
                with_host(cx, |vm, h| Ok(h.try_id(vm, part, HostClass::Blob).map(|id| h.host_blobs[&id].clone())))?;
            if let Some(b) = blob {
                grow_blob(cx.vm, bytes.len(), b.len, limit)?;
                bytes.extend_from_slice(b.slice_bytes());
            } else if is_buffer(cx.vm, part) {
                let len =
                    cx.vm.as_bytes_view(part).map(<[u8]>::len).ok_or_else(|| cx.vm.type_error("Detached buffer"))?;
                grow_blob(cx.vm, bytes.len(), len, limit)?;
                bytes.extend_from_slice(cx.vm.as_bytes_view(part).unwrap());
            } else {
                let text = cx.to_string(part)?;
                if native && text.contains(['\r', '\n']) {
                    let s = if cfg!(windows) { crlf(&text) } else { text.replace("\r\n", "\n").replace('\r', "\n") };
                    grow_blob(cx.vm, bytes.len(), s.len(), limit)?;
                    bytes.extend_from_slice(s.as_bytes());
                } else {
                    grow_blob(cx.vm, bytes.len(), text.len(), limit)?;
                    bytes.extend_from_slice(text.as_bytes());
                }
            }
            Ok(())
        })?;
    }
    let data = BlobData { len: bytes.len(), bytes: Arc::new(bytes), offset: 0, mime, name, last_modified };
    with_host(cx, |vm, h| Ok(alloc_blob_with_proto(vm, h, data, proto)))
}
fn slice(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let b = blob_for(cx, t)?;
    let bound = |v: f64| (if v < 0.0 { b.len as f64 + v } else { v }).clamp(0.0, b.len as f64) as usize;
    let start = bound(cx.to_integer(arg(a, 0))?);
    let end = if arg(a, 1).is_undefined() { b.len } else { bound(cx.to_integer(a[1])?) };
    let mime = if arg(a, 2).is_undefined() { String::new() } else { normalize_mime(&cx.to_string(a[2])?) };
    let data = BlobData {
        bytes: b.bytes,
        offset: b.offset + start,
        len: end.saturating_sub(start),
        mime,
        name: None,
        last_modified: 0.0,
    };
    with_host(cx, |vm, h| Ok(alloc_blob(vm, h, data)))
}
fn blob_read(cx: &mut JsContext, t: JsValue, kind: &str) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = (|| {
        let b = blob_for(cx, t)?;
        let bytes = b.slice_bytes();
        if kind == "text" {
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
            cx.vm.check_string_len(utf8_lossy_len(bytes))?;
            return Ok(cx.vm.new_string(&String::from_utf8_lossy(bytes)));
        }
        cx.vm.check_alloc(b.len)?;
        Ok(JsValue::from_obj(if kind == "bytes" {
            cx.vm.new_uint8_array(bytes.to_vec())
        } else {
            cx.vm.new_array_buffer(bytes.to_vec())
        }))
    })();
    cap.settle(cx, result)
}

fn construct_form_data(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "FormData")?;
    with_host(cx, |vm, h| {
        let form = arg(a, 0);
        let mut entries = Vec::new();
        if !form.is_undefined() {
            let form = h.node(vm, form, HostClass::Node)?;
            let dom = &h.page.dom;
            if !dom.element_data(form).is_some_and(|el| el.is_html("form")) {
                return Err(vm.type_error("Expected a form element"));
            }
            let root = arena_root(dom, form);
            let submitter = if arg(a, 1).is_nullish() {
                None
            } else {
                let button = h.node(vm, a[1], HostClass::Node)?;
                if !dom.element_data(button).is_some_and(is_submit_button) {
                    return Err(vm.type_error("Expected a submit button"));
                }
                if arena_root(dom, button) != root || form_owner(dom, root, button) != Some(form) {
                    return Err(h.dom_exception(vm, "NotFoundError", "Submitter belongs to another form"));
                }
                Some(button)
            };
            let coords = submitter.and_then(|s| h.attrs.image_submit_coords.get(&s).copied());
            entries = form_fields_with_coords(dom, root, form, submitter, coords)
                .0
                .into_iter()
                .map(|(k, v)| (k, FormDataEntry::Text(v)))
                .collect();
        }
        let id = h.fresh_id();
        h.host_form_data.insert(id, FormDataState { entries });
        Ok(h.alloc_with_proto(vm, HostClass::FormData, proto, id, vec![]))
    })
}
fn entry_value(vm: &mut Vm, h: &mut WebHost, value: FormDataEntry) -> JsValue {
    match value {
        FormDataEntry::Text(s) => vm.new_string(&s),
        FormDataEntry::File { obj: Some(o), .. } => JsValue::from_obj(o),
        FormDataEntry::File { data, obj: None } => alloc_blob(vm, h, data),
    }
}
pub(crate) fn pair_values(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> JsResult<Vec<(String, JsValue)>> {
    let id = h.receiver_id(vm, t, HostClass::FormData)?;
    let count = h.host_form_data[&id].entries.len();
    vm.check_alloc(count.saturating_mul(std::mem::size_of::<(String, JsValue)>()))?;
    let mut pairs = Vec::with_capacity(count);
    for i in 0..count {
        vm.tick()?;
        let (key, value) = h.host_form_data[&id].entries[i].clone();
        pairs.push((key, entry_value(vm, h, value)));
    }
    Ok(pairs)
}
fn form_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::FormData))?;
    if a.is_empty() {
        return Err(cx.vm.type_error("A field name is required"));
    }
    let key = cx.to_string(a[0])?.to_string();
    let value = if matches!(op, "append" | "set") {
        if a.len() < 2 {
            return Err(cx.vm.type_error("A field value is required"));
        }
        let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, a[1], HostClass::Blob).map(|id| h.host_blobs[&id].clone())))?;
        Some(if let Some(mut blob) = blob {
            let reuse_file = blob.name.is_some() && a.len() <= 2;
            if blob.name.is_none() {
                blob.last_modified = with_host(cx, |_, h| Ok(h.clock.date_now().trunc()))?;
            }
            if a.len() > 2 {
                blob.name = Some(cx.to_string(a[2])?.to_string());
            }
            if blob.name.is_none() {
                blob.name = Some("blob".into());
            }
            let obj = if reuse_file {
                a[1].as_obj()
            } else {
                with_host(cx, |vm, h| Ok(alloc_blob(vm, h, blob.clone()).as_obj()))?
            };
            FormDataEntry::File { data: blob, obj }
        } else {
            if a.len() > 2 {
                return Err(cx.vm.type_error("Filename requires a Blob"));
            }
            FormDataEntry::Text(cx.to_string(a[1])?.to_string())
        })
    } else {
        None
    };
    with_host(cx, |vm, h| {
        let list = &mut h.host_form_data.get_mut(&id).unwrap().entries;
        match op {
            "append" => list.push((key, value.unwrap())),
            "set" => {
                let at = list.iter().position(|(k, _)| *k == key).unwrap_or(list.len());
                list.retain(|(k, _)| *k != key);
                list.insert(at, (key, value.unwrap()));
            }
            "delete" => list.retain(|(k, _)| *k != key),
            "has" => return Ok(JsValue::from_bool(list.iter().any(|(k, _)| *k == key))),
            "get" => {
                let found = list.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
                return Ok(found.map_or(JsValue::NULL, |v| entry_value(vm, h, v)));
            }
            _ => {
                let found: Vec<_> = list.iter().filter(|(k, _)| *k == key).map(|(_, v)| v.clone()).collect();
                let values = found.into_iter().map(|v| entry_value(vm, h, v)).collect();
                return Ok(JsValue::from_obj(vm.new_array(values)));
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn encode_multipart(vm: &mut Vm, entries: &[(String, FormDataEntry)], entropy: [u8; 8]) -> JsResult<(Vec<u8>, String)> {
    let boundary = format!("----MakepadFormBoundary{:016x}", u64::from_be_bytes(entropy));
    let mut net_entries = Vec::with_capacity(entries.len());
    let mut est = boundary.len() + 6;
    for (name, value) in entries {
        vm.tick()?;
        let val = match value {
            FormDataEntry::Text(s) => {
                est = est.saturating_add(name.len()).saturating_add(s.len()).saturating_add(64);
                makepad_web_net::FormDataValue::Text(s.clone())
            }
            FormDataEntry::File { data: b, .. } => {
                let slice = b.slice_bytes();
                est = est.saturating_add(name.len()).saturating_add(slice.len()).saturating_add(96);
                makepad_web_net::FormDataValue::File {
                    filename: b.name.as_deref().unwrap_or("blob").to_owned(),
                    content_type: b.mime.clone(),
                    bytes: slice.to_vec(),
                }
            }
        };
        vm.check_alloc(est)?;
        net_entries.push(makepad_web_net::FormDataEntry { name: name.clone(), value: val });
    }
    let out = makepad_web_net::serialize_multipart(&net_entries, &boundary);
    vm.check_alloc(out.len())?;
    Ok((out, format!("multipart/form-data; boundary={boundary}")))
}
pub(crate) fn body_from_js(
    cx: &mut JsContext,
    v: JsValue,
    headers: &mut Vec<(String, String)>,
) -> JsResult<(Vec<u8>, bool)> {
    if v.is_nullish() {
        return Ok((Vec::new(), false));
    }
    let host_body = with_host(cx, |vm, h| {
        if let Some(id) = h.try_id(vm, v, HostClass::Blob) {
            let b = &h.host_blobs[&id];
            vm.check_alloc(b.len)?;
            Ok(Some((b.slice_bytes().to_vec(), b.mime.clone())))
        } else if let Some(id) = h.try_id(vm, v, HostClass::FormData) {
            let mut entropy = [0; 8];
            (h.config.random_bytes)(&mut entropy)
                .map_err(|_| h.dom_exception(vm, "OperationError", "OS randomness unavailable"))?;
            encode_multipart(vm, &h.host_form_data[&id].entries, entropy).map(Some)
        } else if let Some(id) = h.try_id(vm, v, HostClass::UrlSearchParams) {
            let bytes = h.host_params[&id].to_string().into_bytes();
            vm.check_alloc(bytes.len())?;
            Ok(Some((bytes, "application/x-www-form-urlencoded;charset=UTF-8".into())))
        } else {
            Ok(None)
        }
    })?;
    let (bytes, mime) = if let Some(body) = host_body {
        body
    } else if is_buffer(cx.vm, v) {
        let len = cx.vm.as_bytes_view(v).map(<[u8]>::len).ok_or_else(|| cx.vm.type_error("Detached buffer"))?;
        cx.vm.check_alloc(len)?;
        (cx.vm.as_bytes_view(v).unwrap().to_vec(), String::new())
    } else {
        let s = cx.to_string(v)?;
        cx.vm.check_alloc(s.len())?;
        (s.as_bytes().to_vec(), "text/plain;charset=UTF-8".into())
    };
    if !mime.is_empty() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        headers.push(("content-type".into(), mime));
    }
    Ok((bytes, true))
}

fn construct_reader(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "FileReader")?;
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let value = h.alloc_with_proto(vm, HostClass::FileReader, proto, id, vec![]);
        h.host_event_targets.entry(id).or_default();
        h.host_readers.insert(
            id,
            FileReaderState {
                obj: value.as_obj().unwrap(),
                ready_state: FileReaderReadyState::Empty,
                result: JsValue::NULL,
                error: JsValue::NULL,
                pending: None,
                generation: 0,
            },
        );
        Ok(value)
    })
}
fn reader_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::FileReader)?;
        let r = &h.host_readers[&id];
        Ok(match key {
            "result" => r.result,
            "error" => r.error,
            _ => JsValue::from_i32(r.ready_state as i32),
        })
    })
}
fn start_read(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let blob = blob_for(cx, arg(a, 0))?;
    let mode = match kind {
        "text" => {
            let enc = if arg(a, 1).is_undefined() { None } else { charset::from_label(&cx.to_string(a[1])?) };
            let mime_enc = || {
                blob.mime
                    .split(';')
                    .skip(1)
                    .filter_map(|s| s.trim().split_once('='))
                    .find(|(name, _)| name.trim() == "charset")
                    .and_then(|(_, v)| charset::from_label(v))
            };
            ReadMode::Text(enc.or_else(mime_enc).unwrap_or(Charset::Utf8))
        }
        "buffer" => ReadMode::ArrayBuffer,
        _ => ReadMode::DataUrl,
    };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::FileReader)?;
        let r = h.host_readers.get_mut(&id).unwrap();
        if r.keep_alive() {
            return Err(h.dom_exception(vm, "InvalidStateError", "A read is in progress"));
        }
        r.generation += 1;
        r.ready_state = FileReaderReadyState::Loading;
        r.result = JsValue::NULL;
        r.error = JsValue::NULL;
        r.pending = Some((blob, mode));
        h.pending_reads.push((id, r.generation));
        if let Some(wake) = &h.config.wake {
            wake();
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn fire_progress(cx: &mut JsContext, reader: JsValue, kind: &str, loaded: usize, total: usize) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| {
        let (_, v) = h.new_event(vm, "Event", LiveEvent::new(kind, false, false, JsValue::NULL));
        let o = v.as_obj().unwrap();
        field(vm, o, "lengthComputable", JsValue::from_bool(true));
        field(vm, o, "loaded", JsValue::number(loaded as f64));
        field(vm, o, "total", JsValue::number(total as f64));
        Ok(v)
    })?;
    dispatch(cx, reader, ev).map(|_| ())
}
fn abort_read(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let canceled = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::FileReader)?;
        let r = h.host_readers.get_mut(&id).unwrap();
        r.result = JsValue::NULL;
        if !r.keep_alive() {
            return Ok(None);
        }
        r.generation += 1;
        r.pending = None;
        r.ready_state = FileReaderReadyState::Done;
        h.pending_reads.retain(|&(key, _)| key != id);
        Ok(Some((id, r.generation)))
    })?;
    if let Some((id, generation)) = canceled {
        fire_progress(cx, t, "abort", 0, 0)?;
        if with_host(cx, |_, h| Ok(h.host_readers[&id].generation == generation))? {
            fire_progress(cx, t, "loadend", 0, 0)?;
        }
    }
    Ok(JsValue::UNDEFINED)
}
pub(crate) fn cancel_file_readers(h: &mut WebHost) {
    h.pending_reads.clear();
    for reader in h.host_readers.values_mut().filter(|r| r.keep_alive()) {
        reader.generation += 1;
        reader.ready_state = FileReaderReadyState::Done;
        reader.result = JsValue::NULL;
        reader.pending = None;
    }
}
fn read_result(vm: &mut Vm, blob: &BlobData, mode: ReadMode) -> JsResult<JsValue> {
    let bytes = blob.slice_bytes();
    match mode {
        ReadMode::ArrayBuffer => {
            vm.check_alloc(bytes.len())?;
            Ok(JsValue::from_obj(vm.new_array_buffer(bytes.to_vec())))
        }
        ReadMode::Text(enc) => {
            let (bytes, enc) = [
                (b"\xef\xbb\xbf".as_slice(), Charset::Utf8),
                (b"\xff\xfe", Charset::Utf16Le),
                (b"\xfe\xff", Charset::Utf16Be),
            ]
            .into_iter()
            .find_map(|(bom, e)| bytes.strip_prefix(bom).map(|s| (s, e)))
            .unwrap_or((bytes, enc));
            let length = match enc {
                Charset::Utf8 => utf8_lossy_len(bytes),
                Charset::Windows1252 => bytes
                    .iter()
                    .map(|&b| {
                        if b < 0x80 {
                            1
                        } else if b >= 0xa0 {
                            2
                        } else {
                            3
                        }
                    })
                    .sum(),
                Charset::Utf16Le | Charset::Utf16Be => {
                    let units = bytes.chunks_exact(2).map(|p| {
                        if enc == Charset::Utf16Le {
                            u16::from_le_bytes([p[0], p[1]])
                        } else {
                            u16::from_be_bytes([p[0], p[1]])
                        }
                    });
                    char::decode_utf16(units)
                        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
                        .sum::<usize>()
                        + 3 * (bytes.len() % 2)
                }
                _ => bytes.len().saturating_mul(3),
            };
            vm.check_string_len(length)?;
            let text = charset::decode_with(bytes, enc);
            Ok(vm.new_string(&text))
        }
        ReadMode::DataUrl => {
            vm.check_string_len(
                blob.mime.len().saturating_add(13).saturating_add(bytes.len().div_ceil(3).saturating_mul(4)),
            )?;
            let b64 = makepad_base64::base64_encode(bytes, &makepad_base64::BASE64_STANDARD);
            Ok(vm.new_string(&format!("data:{};base64,{}", blob.mime, std::str::from_utf8(&b64).unwrap())))
        }
    }
}
fn complete_read(cx: &mut JsContext, id: u64, generation: u64) -> JsResult<()> {
    let current = |h: &WebHost| h.host_readers.get(&id).is_some_and(|r| r.generation == generation && r.keep_alive());
    let Some((obj, blob, mode)) = with_host(cx, |_, h| {
        Ok(h.host_readers
            .get(&id)
            .filter(|r| r.generation == generation && r.keep_alive())
            .and_then(|r| r.pending.clone().map(|(b, m)| (r.obj, b, m))))
    })?
    else {
        return Ok(());
    };
    let reader = cx.root(JsValue::from_obj(obj));
    for (kind, loaded) in [("loadstart", 0), ("progress", blob.len)] {
        fire_progress(cx, reader, kind, loaded, blob.len)?;
        if !with_host(cx, |_, h| Ok(current(h)))? {
            return Ok(());
        }
    }
    let result = read_result(cx.vm, &blob, mode)?;
    with_host(cx, |_, h| {
        let r = h.host_readers.get_mut(&id).unwrap();
        r.pending = None;
        r.result = result;
        r.ready_state = FileReaderReadyState::Done;
        Ok(())
    })?;
    fire_progress(cx, reader, "load", blob.len, blob.len)?;
    if with_host(cx, |_, h| Ok(h.host_readers[&id].generation == generation))? {
        fire_progress(cx, reader, "loadend", blob.len, blob.len)?;
    }
    Ok(())
}
impl PageSession {
    pub(crate) fn step_file_readers(&mut self, events: &mut Events) {
        let document = self.document;
        for (id, generation) in std::mem::take(&mut self.host.pending_reads) {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else {
                break;
            };
            let result = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark();
                let result = complete_read(cx, id, generation);
                cx.root_reset(mark);
                result
            });
            self.record_ops();
            if let Err(e) = result {
                if let Some(r) =
                    self.host.host_readers.get_mut(&id).filter(|r| r.generation == generation && r.keep_alive())
                {
                    r.pending = None;
                    r.ready_state = FileReaderReadyState::Done;
                    if let makepad_js::JsException::Thrown(v) = e {
                        r.error = v;
                    }
                }
                self.report_error(e);
            }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != document {
                break;
            }
        }
    }
}
