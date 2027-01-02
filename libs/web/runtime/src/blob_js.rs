//! Binary values keep immutable storage across slices, reads and structured clones.
#![forbid(unsafe_code)]

use crate::charset::{self, Charset};
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::{option, Capability};
use crate::frames::{with_frame, FrameTask};
use crate::interaction::{form_owner, is_submit_button};
use crate::js_host::{accessor, arena_root, arg, field, method, own, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::web_apis::{for_each_iterable, utf8_lossy_len};
use makepad_web_dom::NodeId;
use makepad_web_idb::{paged_store::StoreError, BlobPin, IdbBlob};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use std::borrow::Cow;
use std::sync::Arc;

/// One blob can have several object URLs created by different documents.
#[derive(Clone)]
pub(crate) struct BlobUrl {
    /// Reparsing a serialized `blob:null/…` cannot recover its opaque origin.
    pub url: makepad_web_net::Url,
    pub blob: BlobData,
    pub creator_csp: Arc<crate::csp::Csp>,
}

impl WebHost {
    pub(crate) fn blob_url(&self, url: &makepad_web_net::Url) -> Option<&BlobUrl> {
        self.blob_urls.get(&url.without_fragment())
    }
}

/// Both variants share immutable bytes. A pin already owns a reference-counted
/// file and the incarnation-specific registration that keeps it alive.
#[derive(Clone)]
pub(crate) enum BlobBacking {
    Memory(Arc<Vec<u8>>),
    Paged(BlobPin),
}

/// A `Blob`'s bytes are a range of an immutable backing. Slices, clones, object URLs and
/// structured clones share it; only a read that script asks for touches a paged file.
#[derive(Clone)]
pub(crate) struct BlobData {
    backing: BlobBacking,
    offset: u64,
    len: u64,
    pub mime: String,
    pub name: Option<String>,
    pub last_modified: f64,
}

impl BlobData {
    pub fn new(bytes: Vec<u8>, mime: &str) -> Self {
        let len = bytes.len() as u64;
        Self::backed(BlobBacking::Memory(Arc::new(bytes)), len, mime)
    }

    pub fn from_paged(pin: BlobPin, mime: &str) -> Self {
        let len = pin.len();
        Self::backed(BlobBacking::Paged(pin), len, mime)
    }

    fn backed(backing: BlobBacking, len: u64, mime: &str) -> Self {
        Self { backing, offset: 0, len, mime: normalize_mime(mime), name: None, last_modified: 0.0 }
    }

    /// Host-sized estimate for allocation checks. Use byte_len for file offsets.
    pub fn len(&self) -> usize { usize::try_from(self.len).unwrap_or(usize::MAX) }
    pub fn byte_len(&self) -> u64 { self.len }
    pub fn is_paged(&self) -> bool { matches!(self.backing, BlobBacking::Paged(_)) }

    /// File API slice with already resolved, non-negative endpoints. A slice
    /// starts with an empty type and loses the source File's name and timestamp.
    pub fn slice(&self, start: u64, end: u64) -> Self {
        let start = start.min(self.len);
        Self {
            backing: self.backing.clone(), offset: self.offset + start,
            len: end.min(self.len).max(start) - start,
            mime: String::new(), name: None, last_modified: 0.0,
        }
    }

    /// The bytes as one borrowed slice when they are in memory; `None` for a paged blob.
    pub fn memory_bytes(&self) -> Option<&[u8]> {
        let BlobBacking::Memory(bytes) = &self.backing else { return None };
        memory_range(bytes, self.offset, self.len()).ok()
    }

    /// The shared allocation this view keeps in memory, to count each one once.
    pub fn memory(&self) -> Option<&Arc<Vec<u8>>> {
        match &self.backing { BlobBacking::Memory(bytes) => Some(bytes), BlobBacking::Paged(_) => None }
    }

    /// Positional read into a caller-supplied chunk buffer. No cursor is shared
    /// between concurrent reads, clones or nested slices.
    pub fn read_range(&self, rel_offset: u64, dst: &mut [u8]) -> Result<usize, StoreError> {
        let n = self.len.saturating_sub(rel_offset).min(dst.len() as u64) as usize;
        if n == 0 { return Ok(0); }
        let offset = self.offset.checked_add(rel_offset).ok_or(StoreError::Overflow)?;
        match &self.backing {
            BlobBacking::Memory(bytes) => {
                dst[..n].copy_from_slice(memory_range(bytes, offset, n)?);
                Ok(n)
            }
            BlobBacking::Paged(pin) => pin.read_at(offset, &mut dst[..n]),
        }
    }

    /// Explicit materialization of just this view; callers account for the
    /// result's memory first.
    pub fn read_all_bytes(&self) -> Result<Vec<u8>, StoreError> {
        let len = usize::try_from(self.len).map_err(|_| StoreError::Overflow)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| StoreError::Overflow)?;
        if let Some(source) = self.memory_bytes() {
            bytes.extend_from_slice(source);
            return Ok(bytes);
        }
        bytes.resize(len, 0);
        self.read_into(&mut bytes)?;
        Ok(bytes)
    }

    /// Reads the whole view into `dst`, which is exactly as long.
    pub fn read_into(&self, dst: &mut [u8]) -> Result<(), StoreError> {
        if self.read_range(0, dst)? != dst.len() || dst.len() as u64 != self.len {
            return Err(StoreError::Corrupt("short blob read"));
        }
        Ok(())
    }

    /// Borrowed when in memory; a paged view is read.
    pub fn bytes(&self) -> Result<Cow<'_, [u8]>, StoreError> {
        match self.memory_bytes() {
            Some(bytes) => Ok(Cow::Borrowed(bytes)),
            None => self.read_all_bytes().map(Cow::Owned),
        }
    }
}

/// The chunk a paged read or a `Blob.stream()` pull moves at once.
pub(crate) const BLOB_CHUNK: usize = 64 << 10;

impl From<IdbBlob> for BlobData {
    fn from(blob: IdbBlob) -> Self {
        match blob {
            IdbBlob::Paged(pin) => Self::from_paged(pin, ""),
            IdbBlob::Inline(bytes) => Self::new(bytes, ""),
        }
    }
}

fn memory_range(bytes: &[u8], offset: u64, len: usize) -> Result<&[u8], StoreError> {
    let start = usize::try_from(offset).map_err(|_| StoreError::Overflow)?;
    let end = start.checked_add(len).ok_or(StoreError::Overflow)?;
    bytes.get(start..end).ok_or(StoreError::Invalid("blob range"))
}

/// The File API's `NotReadableError` for a backing that failed to read.
pub(crate) fn read_error(vm: &mut Vm, h: &WebHost, e: StoreError) -> makepad_js::JsException {
    h.dom_exception(vm, "NotReadableError", &format!("The blob could not be read: {e}"))
}

/// The bytes of `blob` for a consumer that needs them whole, counted against the heap first
/// when a paged file has to be read.
pub(crate) fn blob_bytes<'b>(vm: &mut Vm, h: &WebHost, blob: &'b BlobData) -> JsResult<Cow<'b, [u8]>> {
    if blob.is_paged() { vm.check_alloc(blob.len())?; }
    blob.bytes().map_err(|e| read_error(vm, h, e))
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
    BinaryString,
}
pub(crate) struct FileReaderState {
    pub obj: ObjId,
    ready_state: FileReaderReadyState,
    result: JsValue,
    error: JsValue,
    pending: Option<(BlobData, ReadMode)>,
    generation: u64,
    /// The document whose script made the reader; its events and result belong to it alone.
    owner: FrameTask,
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
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let blob = h.bootstrap_root_proto("Blob");
    accessor(vm, blob, "size", Some(|cx, t, _| Ok(JsValue::number(blob_for(cx, t)?.byte_len() as f64))), None);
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
    method(vm, blob, "arrayBuffer", 0, |cx, t, _| blob_read(cx, t, BlobRead::ArrayBuffer));
    method(vm, blob, "bytes", 0, |cx, t, _| blob_read(cx, t, BlobRead::Bytes));
    method(vm, blob, "text", 0, |cx, t, _| blob_read(cx, t, BlobRead::Text));
    method(vm, blob, "stream", 0, stream);
    method(vm, blob, "textStream", 0, text_stream);
    install_file_list(vm, h);
    let file = h.bootstrap_root_proto("File");
    accessor(vm, file, "name", Some(|cx, t, _| file_prop(cx, t, true)), None);
    accessor(vm, file, "lastModified", Some(|cx, t, _| file_prop(cx, t, false)), None);
    // Files here never come from a directory picker, so the relative path is empty.
    accessor(vm, file, "webkitRelativePath", Some(|cx, t, _| { file_prop(cx, t, true)?; Ok(cx.vm.new_string("")) }), None);
    let form = h.bootstrap_root_proto("FormData");
    crate::js_host::named_methods!(vm, form, form_op,
        "append": 2, "set": 2, "get": 1, "getAll": 1,
        "has": 1, "delete": 1,
    );
    let reader = h.bootstrap_root_proto("FileReader");
    let ctor = own(vm, vm.global, "FileReader").as_obj().unwrap();
    for (name, state) in [("EMPTY", 0), ("LOADING", 1), ("DONE", 2)] {
        let key = vm.atoms.intern(name);
        for o in [reader, ctor] {
            vm.define_value(o, key, JsValue::from_i32(state), makepad_js::PropFlags(makepad_js::PropFlags::ENUMERABLE));
        }
    }
    macro_rules! reader_props { ($($k:literal),*) => { $(accessor(vm,reader,$k,Some(|cx,t,_|reader_prop(cx,t,$k)),None);)* }; }
    reader_props!("readyState", "result", "error");
    crate::events_js::event_handlers!(vm, reader; "loadstart", "progress", "load", "abort", "error", "loadend");
    method(vm, reader, "readAsText", 1, |cx, t, a| start_read(cx, t, a, "text"));
    method(vm, reader, "readAsDataURL", 1, |cx, t, a| start_read(cx, t, a, "url"));
    method(vm, reader, "readAsArrayBuffer", 1, |cx, t, a| start_read(cx, t, a, "buffer"));
    method(vm, reader, "readAsBinaryString", 1, |cx, t, a| start_read(cx, t, a, "binary"));
    method(vm, reader, "abort", 0, abort_read);
}
fn new_proto(cx: &mut JsContext, name: &str) -> JsResult<ObjId> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Constructor requires new"));
    }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, name)))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    cx.root(JsValue::from_obj(proto));
    Ok(proto)
}
pub(crate) fn alloc_blob(vm: &mut Vm, h: &mut WebHost, data: BlobData) -> JsValue {
    let proto = h.proto(vm, if data.name.is_some() { "File" } else { "Blob" });
    alloc_blob_with_proto(vm, h, data, proto)
}
fn alloc_blob_with_proto(vm: &mut Vm, h: &mut WebHost, data: BlobData, proto: ObjId) -> JsValue {
    let id = h.fresh_id();
    h.host_blobs.insert(id, data);
    h.alloc_with_proto(vm, HostClass::Blob, proto, id, vec![])
}
fn blob_for(cx: &mut JsContext, value: JsValue) -> JsResult<BlobData> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, value, HostClass::Blob)?;
    Ok(h.host_blobs[&id].clone())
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
        vm.is_buffer_source(o)
    })
}
/// A converted `BlobPart`, held until the options say how to treat line endings.
enum Part {
    Blob(BlobData),
    Bytes(Vec<u8>),
    Text(String),
}
impl Part {
    fn len(&self) -> usize {
        match self {
            Self::Blob(b) => b.len(),
            Self::Bytes(b) => b.len(),
            Self::Text(s) => s.len(),
        }
    }
}

pub(crate) fn construct_blob(cx: &mut JsContext, a: &[JsValue], file: bool) -> JsResult<JsValue> {
    let proto = new_proto(cx, if file { "File" } else { "Blob" })?;
    if file && a.len() < 2 {
        return Err(cx.vm.type_error("File requires parts and a name"));
    }
    let limit = with_host(cx, |_, h| Ok(h.config.max_blob_bytes))?;
    let parts = arg(a, 0);
    let mut collected = Vec::new();
    if file || !parts.is_undefined() {
        if !parts.is_object() {
            return Err(cx.vm.type_error("Expected a sequence of Blob parts"));
        }
        // Copied parts count as they come; a Blob part only once the parts are joined.
        let mut size = 0;
        for_each_iterable(cx, parts, |cx, part| {
            let blob =
                with_host(cx, |vm, h| Ok(h.try_id(vm, part, HostClass::Blob).map(|id| h.host_blobs[&id].clone())))?;
            let part = if let Some(b) = blob {
                collected.push(Part::Blob(b));
                return Ok(());
            } else if is_buffer(cx.vm, part) {
                let bytes = cx.vm.as_bytes_view(part).map(<[u8]>::to_vec).ok_or_else(|| cx.vm.type_error("Detached buffer"))?;
                grow_blob(cx.vm, size, bytes.len(), limit)?;
                Part::Bytes(bytes)
            } else {
                let text = cx.to_string(part)?.to_string();
                grow_blob(cx.vm, size, text.len(), limit)?;
                Part::Text(text)
            };
            size += part.len();
            collected.push(part);
            Ok(())
        })?;
    }
    let name = if file { Some(cx.to_string(a[1])?.to_string()) } else { None };
    let opts = arg(a, if file { 2 } else { 1 });
    if !opts.is_nullish() && !opts.is_object() {
        return Err(cx.vm.type_error("Blob options must be an object"));
    }
    // Dictionary members convert in IDL order: the base dictionary's, then `lastModified`.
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
    // One Blob part shares its bytes, paged or not, as `slice()` does.
    if let [Part::Blob(b)] = &collected[..] {
        let mut data = b.slice(0, b.byte_len());
        (data.mime, data.name, data.last_modified) = (mime, name, last_modified);
        return with_host(cx, |vm, h| Ok(alloc_blob_with_proto(vm, h, data, proto)));
    }
    let size = collected.iter().fold(0usize, |size, part| size.saturating_add(part.len()));
    grow_blob(cx.vm, 0, size, limit)?;
    let mut bytes = Vec::new();
    for part in &collected {
        match part {
            Part::Blob(b) => match b.memory_bytes() {
                Some(part) => bytes.extend_from_slice(part),
                None => {
                    let start = bytes.len();
                    bytes.resize(start + b.len(), 0);
                    if let Err(e) = b.read_into(&mut bytes[start..]) {
                        return with_host(cx, |vm, h| Err(read_error(vm, h, e)));
                    }
                }
            },
            Part::Bytes(b) => bytes.extend_from_slice(b),
            Part::Text(s) if native && s.contains(['\r', '\n']) => {
                let lf = s.replace("\r\n", "\n").replace('\r', "\n");
                let s = if cfg!(windows) { lf.replace('\n', "\r\n") } else { lf };
                grow_blob(cx.vm, bytes.len(), s.len(), limit)?;
                bytes.extend_from_slice(s.as_bytes());
            }
            Part::Text(s) => bytes.extend_from_slice(s.as_bytes()),
        }
    }
    let mut data = BlobData::new(bytes, "");
    (data.mime, data.name, data.last_modified) = (mime, name, last_modified);
    with_host(cx, |vm, h| Ok(alloc_blob_with_proto(vm, h, data, proto)))
}
fn slice(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let b = blob_for(cx, t)?;
    let len = b.byte_len() as f64;
    let bound = |v: f64| (if v < 0.0 { len + v } else { v }).clamp(0.0, len) as u64;
    let start = bound(cx.to_integer(arg(a, 0))?);
    let end = if arg(a, 1).is_undefined() { b.byte_len() } else { bound(cx.to_integer(a[1])?) };
    let mime = if arg(a, 2).is_undefined() { String::new() } else { normalize_mime(&cx.to_string(a[2])?) };
    let mut data = b.slice(start, end);
    data.mime = mime;
    with_host(cx, |vm, h| Ok(alloc_blob(vm, h, data)))
}
/// `blob.stream()`: a byte stream that reads one chunk of the blob per pull, so neither a paged
/// nor an in-memory blob is copied whole.
fn stream(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let b = blob_for(cx, t)?;
    with_host(cx, |vm, h| Ok(JsValue::from_obj(crate::streams_js::blob_stream(vm, h, b))))
}
/// `blob.textStream()`: the bytes of `stream()` decoded as UTF-8.
fn text_stream(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let bytes = stream(cx, t, &[])?;
    cx.root(bytes);
    let (decoder, pipe) = with_host(cx, |vm, h| {
        let decoder = own(vm, h.proto(vm, "TextDecoderStream"), "constructor");
        Ok((decoder, own(vm, h.proto(vm, "ReadableStream"), "pipeThrough")))
    })?;
    let decoder = cx.construct(decoder, &[], decoder)?;
    cx.root(decoder);
    cx.call(pipe, bytes, &[decoder])
}
fn install_file_list(vm: &mut Vm, h: &mut WebHost) {
    h.file_list_slot = Some(vm.atoms.new_private("FileList files".into()));
    let list = h.bootstrap_root_proto("FileList");
    let values = own(vm, vm.realm.array_proto, "values");
    vm.define_value(list, makepad_js::Atom::SYM_ITERATOR, values, makepad_js::PropFlags::HIDDEN);
    accessor(vm, list, "length", Some(|cx, t, _| Ok(JsValue::number(files_of(cx, t)?.len() as f64))), None);
    method(vm, list, "item", 1, |cx, t, a| {
        let files = files_of(cx, t)?;
        if a.is_empty() { return Err(cx.vm.type_error("Missing required argument")); }
        let index = cx.to_uint32(a[0])? as usize;
        Ok(files.get(index).copied().unwrap_or(JsValue::NULL))
    });
}
/// What a file input holds: its `FileList`, and the files in it as a form sends them.
pub(crate) struct ChosenFiles {
    list: ObjId,
    files: Vec<(ObjId, BlobData)>,
}
impl ChosenFiles {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) { tr.mark_obj(self.list); }
    pub(crate) fn is_empty(&self) -> bool { self.files.is_empty() }
    pub(crate) fn first_name(&self) -> Option<&str> { self.files.first()?.1.name.as_deref() }
    pub(crate) fn entries(&self) -> impl Iterator<Item = FormDataEntry> + '_ {
        self.files.iter().map(|(obj, data)| FormDataEntry::File { data: data.clone(), obj: Some(*obj) })
    }
}
/// A new `FileList` of `files`.
pub(crate) fn file_list(vm: &mut Vm, h: &WebHost, files: &[ObjId]) -> ObjId {
    let list = vm.alloc_ordinary(Some(h.proto(vm, "FileList")));
    let mark = vm.temp_roots.len();
    vm.temp_roots.push(JsValue::from_obj(list));
    let held = vm.new_array(files.iter().map(|&f| JsValue::from_obj(f)).collect());
    vm.define_value(list, h.file_list_slot.unwrap(), JsValue::from_obj(held), makepad_js::PropFlags::NONE);
    for (i, &file) in files.iter().enumerate() {
        let key = vm.atoms.intern(&i.to_string());
        vm.define_value(list, key, JsValue::from_obj(file), makepad_js::PropFlags(makepad_js::PropFlags::ENUMERABLE | makepad_js::PropFlags::CONFIGURABLE));
    }
    vm.temp_roots.truncate(mark);
    list
}
/// The file `value` is, when it is a `File`.
pub(crate) fn as_file(vm: &Vm, h: &WebHost, value: JsValue) -> Option<(ObjId, BlobData)> {
    let data = &h.host_blobs[&h.try_id(vm, value, HostClass::Blob)?];
    Some((value.as_obj()?, data.clone())).filter(|(_, data)| data.name.is_some())
}
/// The `files` of the file input `n`: the same list until others are chosen.
pub(crate) fn input_files(vm: &mut Vm, h: &mut WebHost, n: NodeId) -> JsValue {
    if !h.attrs.chosen_files.contains_key(&n) {
        let list = file_list(vm, h, &[]);
        h.attrs.chosen_files.insert(n, ChosenFiles { list, files: Vec::new() });
    }
    JsValue::from_obj(h.attrs.chosen_files[&n].list)
}
/// `input.files = list`.
pub(crate) fn choose_files(cx: &mut JsContext, n: NodeId, list: JsValue) -> JsResult<()> {
    let files = files_of(cx, list)?;
    let (vm, h) = host_parts(cx)?;
    let files = files.into_iter().filter_map(|f| as_file(vm, h, f)).collect();
    h.attrs.chosen_files.insert(n, ChosenFiles { list: list.as_obj().unwrap(), files });
    h.dirty.style = true;
    Ok(())
}
/// The files of a `FileList` receiver.
fn files_of(cx: &mut JsContext, t: JsValue) -> JsResult<Vec<JsValue>> {
    let (vm, h) = host_parts(cx)?;
    file_list_contents(vm, h, t).ok_or_else(|| vm.type_error("Expected a FileList"))
}
pub(crate) fn file_list_contents(vm: &mut Vm, h: &WebHost, t: JsValue) -> Option<Vec<JsValue>> {
    let slot = h.file_list_slot?;
    let files = match t.as_obj().and_then(|o| vm.get_own(o, slot)) {
        Some((SlotValue::Data(v), _)) => v.as_obj().filter(|&a| vm.is_array(JsValue::from_obj(a))),
        _ => None,
    };
    let files = files?;
    let len = vm.array_len(files)?;
    Some((0..len).filter_map(|i| {
        let key = vm.atoms.intern(&i.to_string());
        match vm.get_own(files, key) { Some((SlotValue::Data(v), _)) => Some(v), _ => None }
    }).collect())
}
/// The charset a text read uses: the caller's label, then the blob type's parameter, then UTF-8.
fn text_charset(cx: &mut JsContext, blob: &BlobData, label: JsValue) -> JsResult<Charset> {
    let explicit = if label.is_undefined() { None } else { charset::from_label(&cx.to_string(label)?) };
    Ok(explicit
        .or_else(|| charset::charset_parameter(&blob.mime).and_then(charset::from_label))
        .unwrap_or(Charset::Utf8))
}
/// `FileReaderSync.readAs*`: the same conversions as `FileReader`, returned at once.
pub(crate) fn read_now(cx: &mut JsContext, value: JsValue, kind: &str, label: JsValue) -> JsResult<JsValue> {
    let blob = blob_for(cx, value)?;
    let mode = read_mode(cx, &blob, kind, label)?;
    read_blob(cx, &blob, mode)
}
/// `read_result` over a blob's bytes; a paged blob is read here, within the heap budget.
fn read_blob(cx: &mut JsContext, blob: &BlobData, mode: ReadMode) -> JsResult<JsValue> {
    let paged;
    let bytes = match blob.memory_bytes() {
        Some(bytes) => bytes,
        None => {
            paged = with_host(cx, |vm, h| blob_bytes(vm, h, blob).map(Cow::into_owned))?;
            &paged[..]
        }
    };
    read_result(cx.vm, &blob.mime, bytes, mode)
}
fn read_mode(cx: &mut JsContext, blob: &BlobData, kind: &str, label: JsValue) -> JsResult<ReadMode> {
    Ok(match kind {
        "text" => ReadMode::Text(text_charset(cx, blob, label)?),
        "buffer" => ReadMode::ArrayBuffer,
        "binary" => ReadMode::BinaryString,
        _ => ReadMode::DataUrl,
    })
}
/// What `blob.text()`, `blob.arrayBuffer()` or `blob.bytes()` resolves with.
#[derive(Clone, Copy)]
pub(crate) enum BlobRead {
    Text,
    ArrayBuffer,
    Bytes,
}
/// An in-memory blob settles at once; a paged one is read on the codec worker, so the page's
/// thread never waits on storage, and settles in its caller's document or not at all.
fn blob_read(cx: &mut JsContext, t: JsValue, kind: BlobRead) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let b = match blob_for(cx, t) {
        Ok(b) => b,
        Err(e) => return cap.settle(cx, Err(e)),
    };
    let Some(bytes) = b.memory_bytes() else {
        if let Err(e) = cx.vm.check_alloc(b.len()) {
            return cap.settle(cx, Err(e));
        }
        crate::webcodecs_js::submit_blob_read(cx, cap.value(), crate::webcodecs_js::Notice::BlobRead(cap, kind), b)?;
        return Ok(cap.value());
    };
    let result = blob_value(cx.vm, kind, Cow::Borrowed(bytes));
    cap.settle(cx, result)
}
fn blob_value(vm: &mut Vm, kind: BlobRead, bytes: Cow<'_, [u8]>) -> JsResult<JsValue> {
    if let BlobRead::Text = kind {
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        vm.check_string_len(utf8_lossy_len(bytes))?;
        return Ok(vm.new_string(&String::from_utf8_lossy(bytes)));
    }
    vm.check_alloc(bytes.len())?;
    Ok(JsValue::from_obj(match kind {
        BlobRead::Bytes => vm.new_uint8_array(bytes.into_owned()),
        _ => vm.new_array_buffer(bytes.into_owned()),
    }))
}
/// A paged `blob_read` finished on the codec worker: its value is made in the caller's realm.
pub(crate) fn blob_read_done(cx: &mut JsContext, cap: Capability, kind: BlobRead, result: Result<Vec<u8>, String>) -> JsResult<()> {
    let owner = cap.owner();
    if !with_host(cx, |_, h| Ok(h.frame_task_live(owner)))? {
        return Ok(());
    }
    crate::frames::with_frame(cx, Some(owner.frame), |cx| {
        let value = match result {
            Ok(bytes) => blob_value(cx.vm, kind, Cow::Owned(bytes)),
            Err(msg) => with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotReadableError", &msg))),
        };
        cap.settle(cx, value).map(|_| ())
    })
}

pub(crate) fn construct_form_data(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "FormData")?;
    let mut entries = Vec::new();
    if !arg(a, 0).is_undefined() {
        let (form, submitter) = with_host(cx, |vm, h| {
            let form = h.node(vm, a[0], HostClass::Node)?;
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
            Ok((form, submitter))
        })?;
        entries = match crate::form_entries::construct_entry_list(cx, form, submitter, Charset::Utf8)? {
            Some(entries) => entries,
            None => return with_host(cx, |vm, h| Err(h.dom_exception(vm, "InvalidStateError", "The form's entries are being listed"))),
        };
    }
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    h.host_form_data.insert(id, FormDataState { entries });
    Ok(h.alloc_with_proto(vm, HostClass::FormData, proto, id, vec![]))
}
pub(crate) fn entry_value(vm: &mut Vm, h: &mut WebHost, id: u64, index: usize) -> JsValue {
    match &h.host_form_data[&id].entries[index].1 {
        FormDataEntry::Text(s) => vm.new_string(s),
        FormDataEntry::File { obj: Some(o), .. } => JsValue::from_obj(*o),
        FormDataEntry::File { data, obj: None } => {
            let data = data.clone();
            alloc_blob(vm, h, data)
        }
    }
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
    let (vm, h) = host_parts(cx)?;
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
            let found = list.iter().position(|(k, _)| *k == key);
            return Ok(found.map_or(JsValue::NULL, |i| entry_value(vm, h, id, i)));
        }
        _ => {
            let found: Vec<_> = list.iter().enumerate().filter_map(|(i, (k, _))| (*k == key).then_some(i)).collect();
            let values = found.into_iter().map(|i| entry_value(vm, h, id, i)).collect();
            return Ok(JsValue::from_obj(vm.new_array(values)));
        }
    }
    Ok(JsValue::UNDEFINED)
}
fn encode_multipart(vm: &mut Vm, h: &WebHost, entries: &[(String, FormDataEntry)], entropy: [u8; 16]) -> JsResult<(Vec<u8>, String)> {
    let mut est = 0usize;
    for (name, value) in entries {
        vm.tick()?;
        est = est.saturating_add(name.len()).saturating_add(96).saturating_add(match value {
            FormDataEntry::Text(s) => s.len(),
            FormDataEntry::File { data, .. } => data.len(),
        });
        vm.check_alloc(est)?;
    }
    let out = multipart(entries, entropy, |e| Err(read_error(vm, h, e)))?;
    vm.check_alloc(out.0.len())?;
    Ok(out)
}

/// A JS request fails on a read error. A form navigation can report it and send an empty part.
/// Keep at most one paged file in memory in addition to the resulting body.
pub(crate) fn multipart<E>(
    entries: &[(String, FormDataEntry)], entropy: [u8; 16],
    mut on_error: impl FnMut(StoreError) -> Result<(), E>,
) -> Result<(Vec<u8>, String), E> {
    let boundary = format!("----MakepadFormBoundary{:032x}", u128::from_be_bytes(entropy));
    let mut body = makepad_web_net::form_data::Multipart::new(&boundary);
    for (name, value) in entries {
        match value {
            FormDataEntry::Text(text) => body.text(name, text),
            FormDataEntry::File { data, .. } => {
                let bytes = match data.bytes() {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        on_error(error)?;
                        Cow::default()
                    }
                };
                body.file(name, data.name.as_deref().unwrap_or("blob"), &data.mime, &bytes);
            }
        }
    }
    Ok((body.finish(), format!("multipart/form-data; boundary={boundary}")))
}

pub(crate) fn body_from_js(
    cx: &mut JsContext,
    v: JsValue,
    headers: &mut makepad_web_net::Headers,
) -> JsResult<(Vec<u8>, bool)> {
    if v.is_nullish() {
        return Ok((Vec::new(), false));
    }
    let host_body = with_host(cx, |vm, h| {
        if let Some(id) = h.try_id(vm, v, HostClass::Blob) {
            let b = &h.host_blobs[&id];
            vm.check_alloc(b.len())?;
            let bytes = b.bytes().map_err(|e| read_error(vm, h, e))?.into_owned();
            Ok(Some((bytes, b.mime.clone())))
        } else if let Some(id) = h.try_id(vm, v, HostClass::FormData) {
            let mut entropy = [0; 16];
            (h.config.random_bytes)(&mut entropy)
                .map_err(|_| h.dom_exception(vm, "OperationError", "OS randomness unavailable"))?;
            encode_multipart(vm, h, &h.host_form_data[&id].entries, entropy).map(Some)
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
        // `BodyInit` takes no `[AllowResizable]` buffers.
        if v.as_obj().is_some_and(|o| cx.vm.is_resizable_buffer_source(o)) {
            return Err(cx.vm.type_error("The buffer must not be resizable"));
        }
        let len = cx.vm.as_bytes_view(v).map(<[u8]>::len).ok_or_else(|| cx.vm.type_error("Detached buffer"))?;
        cx.vm.check_alloc(len)?;
        (cx.vm.as_bytes_view(v).unwrap().to_vec(), String::new())
    } else {
        let s = cx.to_string(v)?;
        cx.vm.check_alloc(s.len())?;
        (s.as_bytes().to_vec(), "text/plain;charset=UTF-8".into())
    };
    if !mime.is_empty() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        headers.push(("content-type".into(), mime.into()));
    }
    Ok((bytes, true))
}

pub(crate) fn construct_reader(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "FileReader")?;
    let (vm, h) = host_parts(cx)?;
    let owner = FrameTask::of_receiver(vm, h, JsValue::UNDEFINED);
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
            owner,
        },
    );
    Ok(value)
}
fn reader_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::FileReader)?;
    let r = &h.host_readers[&id];
    Ok(match key {
        "result" => r.result,
        "error" => r.error,
        _ => JsValue::from_i32(r.ready_state as i32),
    })
}
/// A paged blob within the heap budget is read on the codec worker before the reader's task;
/// any other read happens in that task.
fn start_read(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let blob = blob_for(cx, arg(a, 0))?;
    let mode = read_mode(cx, &blob, kind, arg(a, 1))?;
    let offload = blob.is_paged() && cx.vm.check_alloc(blob.len()).is_ok();
    let source = offload.then(|| blob.clone());
    let started = with_host(cx, |vm, h| {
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
        let generation = r.generation;
        if !offload {
            h.pending_reads.push((id, generation));
            if let Some(wake) = &h.config.wake {
                wake();
            }
        }
        Ok((id, generation))
    })?;
    if let Some(blob) = source {
        crate::webcodecs_js::submit_blob_read(cx, t, crate::webcodecs_js::Notice::ReaderRead(started.0, started.1), blob)?;
    }
    Ok(JsValue::UNDEFINED)
}
/// A paged `FileReader` read finished on the codec worker. Its bytes wait for the reader's
/// task; a failed read fires `error` in the reader's document, or nothing once that is gone.
pub(crate) fn reader_read_done(cx: &mut JsContext, id: u64, generation: u64, result: Result<Vec<u8>, String>) -> JsResult<()> {
    let failed = with_host(cx, |_, h| {
        let Some(r) = h.host_readers.get_mut(&id).filter(|r| r.generation == generation && r.keep_alive()) else {
            return Ok(None);
        };
        let msg = match result {
            Ok(bytes) => {
                if let Some((blob, _)) = &mut r.pending {
                    *blob = BlobData::new(bytes, &blob.mime);
                }
                h.pending_reads.push((id, generation));
                if let Some(wake) = &h.config.wake {
                    wake();
                }
                return Ok(None);
            }
            Err(msg) => msg,
        };
        r.pending = None;
        r.ready_state = FileReaderReadyState::Done;
        let (obj, owner) = (r.obj, r.owner);
        Ok(h.frame_task_live(owner).then_some((obj, owner, msg)))
    })?;
    let Some((obj, owner, msg)) = failed else { return Ok(()) };
    with_frame(cx, Some(owner.frame), |cx| {
        let reader = cx.root(JsValue::from_obj(obj));
        let error = with_host(cx, |vm, h| Ok(match h.dom_exception(vm, "NotReadableError", &msg) {
            makepad_js::JsException::Thrown(v) => v,
            _ => JsValue::NULL,
        }))?;
        with_host(cx, |_, h| {
            h.host_readers.get_mut(&id).unwrap().error = error;
            Ok(())
        })?;
        fire_progress(cx, reader, "error", 0, 0)?;
        if with_host(cx, |_, h| Ok(h.host_readers[&id].generation == generation))? {
            fire_progress(cx, reader, "loadend", 0, 0)?;
        }
        Ok(())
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
fn read_result(vm: &mut Vm, mime: &str, bytes: &[u8], mode: ReadMode) -> JsResult<JsValue> {
    match mode {
        ReadMode::ArrayBuffer => {
            vm.check_alloc(bytes.len())?;
            Ok(JsValue::from_obj(vm.new_array_buffer(bytes.to_vec())))
        }
        ReadMode::Text(enc) => {
            let (bytes, enc) = Charset::strip_bom(bytes).unwrap_or((bytes, enc));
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
            let mime = if mime.is_empty() { "application/octet-stream" } else { mime };
            vm.check_string_len(
                mime.len().saturating_add(13).saturating_add(bytes.len().div_ceil(3).saturating_mul(4)),
            )?;
            let b64 = makepad_base64::base64_encode(bytes, &makepad_base64::BASE64_STANDARD);
            Ok(vm.new_string(&format!("data:{mime};base64,{}", String::from_utf8_lossy(&b64))))
        }
        ReadMode::BinaryString => {
            // Each byte is one code unit, at most two bytes of UTF-8.
            vm.check_string_len(bytes.len().saturating_mul(2))?;
            Ok(vm.new_string(&bytes.iter().map(|&b| b as char).collect::<String>()))
        }
    }
}
/// The reader's task: its events and result, in its own document's realm. A reader whose
/// document has gone ends without either.
fn complete_read(cx: &mut JsContext, id: u64, generation: u64) -> JsResult<()> {
    let Some((obj, blob, mode, owner)) = with_host(cx, |_, h| {
        let current = h.host_readers.get(&id).filter(|r| r.generation == generation && r.keep_alive());
        let Some(owner) = current.map(|r| r.owner) else { return Ok(None) };
        let live = h.frame_task_live(owner);
        let r = h.host_readers.get_mut(&id).unwrap();
        if !live {
            r.pending = None;
            r.ready_state = FileReaderReadyState::Done;
            return Ok(None);
        }
        Ok(r.pending.clone().map(|(b, m)| (r.obj, b, m, owner)))
    })?
    else {
        return Ok(());
    };
    with_frame(cx, Some(owner.frame), |cx| fire_read(cx, id, generation, obj, &blob, mode))
}
fn fire_read(cx: &mut JsContext, id: u64, generation: u64, obj: ObjId, blob: &BlobData, mode: ReadMode) -> JsResult<()> {
    let current = |h: &WebHost| h.host_readers.get(&id).is_some_and(|r| r.generation == generation && r.keep_alive());
    let reader = cx.root(JsValue::from_obj(obj));
    let total = blob.len();
    for (kind, loaded) in [("loadstart", 0), ("progress", total)] {
        fire_progress(cx, reader, kind, loaded, total)?;
        if !with_host(cx, |_, h| Ok(current(h)))? {
            return Ok(());
        }
    }
    let result = read_blob(cx, blob, mode)?;
    with_host(cx, |_, h| {
        let r = h.host_readers.get_mut(&id).unwrap();
        r.pending = None;
        r.result = result;
        r.ready_state = FileReaderReadyState::Done;
        Ok(())
    })?;
    fire_progress(cx, reader, "load", total, total)?;
    if with_host(cx, |_, h| Ok(h.host_readers[&id].generation == generation))? {
        fire_progress(cx, reader, "loadend", total, total)?;
    }
    Ok(())
}
impl PageSession {
    pub(crate) fn step_file_readers(&mut self, events: &mut Events) {
        let document = self.document;
        for (id, generation) in std::mem::take(&mut self.host.pending_reads) {
            let Some(result) = self.script_entry(|cx| complete_read(cx, id, generation)) else { break };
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

#[cfg(test)]
mod tests {
    use super::{Arc, BlobData, IdbBlob, StoreError};
    use makepad_web_idb::{
        decode_pinned_value, paged_store::{Fault, FaultInjectingFs, Op, StorageFs},
        IdbAtom, IdbEngine, IdbError, IdbKeyRange, IdbNode, IdbValue, OpenResult, TxMode,
    };
    use makepad_web_net::Origin;

    #[test]
    fn w10c_memory_blob_shares_and_bounds_nested_views() -> Result<(), StoreError> {
        let mut file = BlobData::new(b"abcdefgh".to_vec(), "TEXT/PLAIN");
        file.name = Some("file".into());
        file.last_modified = 57.0;
        let slice = file.slice(1, 7).slice(3, u64::MAX);
        assert!(Arc::ptr_eq(file.memory().unwrap(), slice.memory().unwrap()));
        assert_eq!(slice.memory_bytes(), Some(&b"efg"[..]));
        assert_eq!(slice.read_all_bytes()?, b"efg");
        let mut tail = [0; 3];
        assert_eq!(slice.read_range(1, &mut tail)?, 2);
        assert_eq!(tail, [b'f', b'g', 0]);
        assert_eq!((slice.mime.as_str(), slice.name, slice.last_modified), ("", None, 0.0));
        let inline = BlobData::from(IdbBlob::Inline(file.read_all_bytes()?));
        assert!(inline.memory().is_some() && !inline.is_paged());
        assert_eq!(inline.slice(4, 7).read_all_bytes()?, b"efg");
        Ok(())
    }

    #[test]
    fn w10c_paged_blob_slices_are_lazy_across_idb_record_deletion() -> Result<(), IdbError> {
        const SIZE: usize = (2 << 20) + 99;
        const CHUNK: usize = 64 << 10;
        let byte = |i: usize| (i % 251) as u8;
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = IdbEngine::with_filesystem(fs.clone(), None, Default::default(), Default::default())?;
        let site = Origin::Tuple { scheme: "https".into(), host: "blob.example".into(), port: 443 };
        let kv = engine.store(&site)?;
        let ticket = engine.open(&site, "db", Some(1))?;
        let OpenResult::Upgrade { connection, mut tx, .. } = engine.poll_open(ticket)? else { panic!("upgrade") };
        tx.create_object_store("s", None, true)?;
        let key = tx.add(kv.as_ref(), "s", &mut IdbValue {
            root: IdbAtom::Ref(0),
            nodes: vec![IdbNode::Blob {
                bytes: (0..SIZE).map(byte).collect(), mime: "TEXT/PLAIN".into(), name: None, last_modified: 0,
            }],
        }, None)?;
        tx.commit(kv.as_ref(), engine.limits.quota_bytes)?;
        let db = kv.snapshot()?.database(&"db".into())?.unwrap();
        let snapshot = db.snapshot()?;
        let (_, record) = snapshot.seek_ge(&[2])?.unwrap();
        let mut value = decode_pinned_value(&record, &snapshot)?;
        let Some(IdbNode::Blob { bytes: IdbBlob::Paged(pin), mime, .. }) = value.nodes.pop() else {
            panic!("expected a pinned sidecar")
        };
        drop((snapshot, value));
        let dir = format!("o/{}/b", fs.list_dir("o")?[0]);
        let id = pin.id();
        fs.clear_events();
        let blob = BlobData::from_paged(pin, &mime);
        assert_eq!((blob.len(), blob.byte_len(), blob.mime.as_str()), (SIZE, SIZE as u64, "text/plain"));
        let view = blob.clone().slice(13, u64::MAX).slice(17, SIZE as u64 - 28);
        let last = view.slice(65500, 65599).clone();
        assert_eq!(view.byte_len(), (SIZE - 45) as u64);
        assert_eq!(view.slice(8, 3).len(), 0);
        assert_eq!(view.slice(u64::MAX, u64::MAX).len(), 0);
        let mut buf = vec![0; CHUNK];
        assert_eq!(view.read_range(u64::MAX, &mut buf)?, 0);
        let read_calls = || fs.events().iter().filter(|e| e.op == Op::Read && e.path.contains("/b/")).count();
        assert_eq!(read_calls(), 0);
        drop(blob);

        let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadWrite)?;
        let mut tx = engine.poll_transaction(ticket)?.unwrap();
        tx.delete(kv.as_ref(), "s", &IdbKeyRange::only(key))?;
        tx.commit(kv.as_ref(), engine.limits.quota_bytes)?;
        db.checkpoint()?;
        assert_eq!(db.snapshot()?.blob_info(id)?, None);
        assert_eq!(fs.list_dir(&dir)?.len(), 1);
        fs.clear_events();
        for offset in (0..view.len()).step_by(CHUNK) {
            let n = view.read_range(offset as u64, &mut buf)?;
            assert_eq!(n, CHUNK.min(view.len() - offset));
            assert!(buf[..n].iter().copied().eq((30 + offset..30 + offset + n).map(byte)));
        }
        assert_eq!(read_calls(), view.len().div_ceil(CHUNK));
        drop(view);
        db.checkpoint()?;
        assert_eq!(fs.list_dir(&dir)?.len(), 1);
        fs.inject(Op::Read, "/b/", 0, Fault::Eio);
        assert!(matches!(last.read_all_bytes(), Err(StoreError::Io(_))));
        assert_eq!(last.read_all_bytes()?, (65530..65629).map(byte).collect::<Vec<_>>());
        drop(last);
        db.checkpoint()?;
        assert!(fs.list_dir(&dir)?.is_empty());
        engine.close_connection(connection);
        Ok(())
    }
}
