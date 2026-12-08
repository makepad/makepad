//! Resizable `ArrayBuffer`s and the views that follow them (ECMA-262
//! §25.1.3, and the length rules of its TypedArray exotic objects).
//!
//! The shapes of `ObjectKind::{ArrayBuffer, TypedArray, DataView}` are fixed,
//! so what makes a buffer resizable lives beside the heap, in
//! `GcHeap::resizable`: its maximum length and a record for each view on it.
//! `resize` rewrites the stored length of every such view, which keeps these
//! true whenever script or a native runs:
//!
//! - **R0** a view's stored `len` or `byte_len` fits its buffer. A
//!   length-tracking view has the elements that fit after its offset; a
//!   fixed one has its own length while that fits, and otherwise none and
//!   `out_of_bounds`. Element reads and writes need to know nothing else.
//! - **R1** the sweep drops the records of dead views and buffers before
//!   their ids are reused (`GcHeap::sweep`). A detached buffer keeps its
//!   record, without views: it still answers `resizable`.
//! - **R3** an out-of-bounds view has no elements, so only a view of length
//!   zero is ever looked up here.
//!
//! A page that never passes `maxByteLength` keeps the map empty and pays one
//! `is_empty` test in the sweep and for a typed array of length zero.

use super::array_buffer::require_buffer;
use super::typed_array::{index, TypedArrayKind};
use super::{arg, getter, methods};
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

/// A view on a resizable buffer.
pub struct ViewRecord {
    pub view: u32,
    /// Made without a length: it reaches to the end of the buffer.
    pub tracking: bool,
    /// The length a fixed view was made with, in elements.
    pub fixed_len: usize,
    pub out_of_bounds: bool,
}

/// The state of a resizable buffer. `views` is sorted by id.
pub struct ResizableBuffer {
    pub max_len: usize,
    pub views: Vec<ViewRecord>,
}

impl GcHeap {
    fn view_record(&self, buffer: ObjId, view: ObjId) -> Option<&ViewRecord> {
        if self.resizable.is_empty() {
            return None;
        }
        let views = &self.resizable.get(&buffer.0)?.views;
        views.binary_search_by_key(&view.0, |r| r.view).ok().map(|at| &views[at])
    }

    /// Whether `view`, which has no elements, lost them to a `resize`.
    pub(crate) fn out_of_bounds(&self, buffer: ObjId, view: ObjId) -> bool {
        self.view_record(buffer, view).is_some_and(|r| r.out_of_bounds)
    }

    pub(crate) fn length_tracking(&self, buffer: ObjId, view: ObjId) -> bool {
        self.view_record(buffer, view).is_some_and(|r| r.tracking)
    }

    pub(crate) fn max_byte_length(&self, buffer: ObjId) -> Option<usize> {
        self.resizable.get(&buffer.0).map(|r| r.max_len)
    }

    /// Makes `buffer` resizable up to `max_len` bytes. It has no views yet.
    pub(crate) fn make_resizable(&mut self, buffer: ObjId, max_len: usize) {
        self.note_alloc(std::mem::size_of::<ResizableBuffer>());
        self.buffer_flags |= crate::gc::HAS_RESIZABLE;
        self.resizable.insert(buffer.0, ResizableBuffer { max_len, views: Vec::new() });
    }

    /// Records a new view of `len` elements on `buffer`, when that buffer
    /// is resizable. O(log views), plus the shift of an insertion.
    fn track_view(&mut self, buffer: ObjId, view: ObjId, tracking: bool, len: usize) {
        let Some(state) = self.resizable.get_mut(&buffer.0) else { return };
        let record = ViewRecord { view: view.0, tracking, fixed_len: len, out_of_bounds: false };
        match state.views.binary_search_by_key(&view.0, |r| r.view) {
            Ok(at) => state.views[at] = record,
            Err(at) => state.views.insert(at, record),
        }
        self.note_alloc(std::mem::size_of::<ViewRecord>());
    }

    /// R0, after the length of `buffer` changed. O(views of the buffer).
    pub(crate) fn refit(&mut self, buffer: ObjId) {
        let Some(mut state) = self.resizable.remove(&buffer.0) else { return };
        let size = if let Some(block) = self.shared_block(buffer) {
            block.byte_len()
        } else {
            match &self.obj(buffer).kind {
                ObjectKind::ArrayBuffer { data, detached: false } => data.len(),
                _ => 0,
            }
        };
        for record in &mut state.views {
            let (offset, width, len) = match &mut self.obj_mut(ObjId(record.view)).kind {
                ObjectKind::TypedArray { kind, byte_offset, len, .. } => (*byte_offset, kind.elem_size(), len),
                ObjectKind::DataView { byte_offset, byte_len, .. } => (*byte_offset, 1, byte_len),
                _ => continue,
            };
            let fit = match size.checked_sub(offset).map(|left| left / width) {
                Some(room) if record.tracking => Some(room),
                Some(room) if record.fixed_len <= room => Some(record.fixed_len),
                _ => None,
            };
            record.out_of_bounds = fit.is_none();
            *len = fit.unwrap_or(0);
        }
        self.resizable.insert(buffer.0, state);
    }
}

/// The `maxByteLength` of the options of `new ArrayBuffer(length, options)`.
pub(super) fn max_length_option(cx: &mut JsContext, options: JsValue) -> JsResult<Option<usize>> {
    if !options.is_object() {
        return Ok(None);
    }
    let key = cx.vm.atoms.intern("maxByteLength");
    let max = cx.get_v(options, key)?;
    if max.is_undefined() { Ok(None) } else { index(cx, max).map(Some) }
}

/// A new TypedArray of `kind`, or a DataView without one, over `source`
/// from `byte_offset`. Without a `len` it reaches to the end of the buffer,
/// and keeps doing so when the buffer is resizable.
pub(super) fn view_on(
    cx: &mut JsContext,
    proto: ObjId,
    kind: Option<TypedArrayKind>,
    source: JsValue,
    byte_offset: usize,
    len: Option<usize>,
) -> JsResult<ObjId> {
    let (buffer, bytes) = require_buffer(cx, source)?;
    let width = kind.map_or(1, TypedArrayKind::elem_size);
    let tracking = len.is_none() && cx.vm.heap.max_byte_length(buffer).is_some();
    let left = bytes.checked_sub(byte_offset).ok_or_else(|| cx.vm.range_error("Offset beyond buffer"))?;
    let len = match len {
        Some(n) if n > left / width => return Err(cx.vm.range_error("View beyond buffer")),
        Some(n) => n,
        None if !tracking && left % width != 0 => return Err(cx.vm.range_error("Misaligned typed array length")),
        None => left / width,
    };
    let view = match kind {
        Some(kind) => ObjectKind::TypedArray { kind, buffer, byte_offset, len },
        None => ObjectKind::DataView { buffer, byte_offset, byte_len: len },
    };
    let view = cx.vm.alloc_object(Some(proto), view);
    cx.vm.heap.track_view(buffer, view, tracking, len);
    Ok(view)
}

fn array_buffer(cx: &mut JsContext, this: JsValue) -> JsResult<ObjId> {
    match this.as_obj() {
        Some(b) if !cx.vm.heap.is_shared(b) && matches!(cx.vm.heap.obj(b).kind, ObjectKind::ArrayBuffer { .. }) => Ok(b),
        _ => Err(cx.vm.type_error("Expected an ArrayBuffer")),
    }
}

/// `ArrayBuffer.prototype.resize(newLength)`. New bytes are zero. Costs the
/// bytes grown plus the views of this buffer.
fn resize(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let b = array_buffer(cx, this)?;
    if cx.vm.heap.max_byte_length(b).is_none() {
        return Err(cx.vm.type_error("Expected a resizable ArrayBuffer"));
    }
    let n = index(cx, arg(a, 0))?;
    // The conversion ran script, which may have detached or moved the buffer.
    let (_, old) = require_buffer(cx, this)?;
    if cx.vm.heap.max_byte_length(b).is_none_or(|max| n > max) {
        return Err(cx.vm.range_error("The new length is beyond the buffer's maxByteLength"));
    }
    let growth = n.saturating_sub(old);
    cx.vm.check_alloc(growth)?;
    cx.vm.charge_fuel(growth as u64 / 64 + 1)?;
    let ObjectKind::ArrayBuffer { data, .. } = &mut cx.vm.heap.obj_mut(b).kind else { unreachable!() };
    data.resize(n, 0);
    // A buffer gives back what it no longer uses once that is the larger
    // half, so the bytes moved here stay within the growth already charged.
    if data.capacity() / 2 > n {
        data.shrink_to_fit();
    }
    cx.vm.heap.note_alloc(growth);
    cx.vm.heap.refit(b);
    Ok(JsValue::UNDEFINED)
}

fn resizable(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let b = array_buffer(cx, this)?;
    Ok(JsValue::from_bool(cx.vm.heap.max_byte_length(b).is_some()))
}

/// `get ArrayBuffer.prototype.maxByteLength`: a fixed buffer's own length,
/// and 0 once detached.
fn max_byte_length(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let b = array_buffer(cx, this)?;
    let len = cx.vm.buffer_len(b);
    Ok(JsValue::number(len.map_or(0, |len| cx.vm.heap.max_byte_length(b).unwrap_or(len)) as f64))
}

pub(super) fn install(vm: &mut Vm, buffer_proto: ObjId) {
    methods(vm, buffer_proto, &[("resize", 1, resize)]);
    let key = vm.atoms.intern("resizable");
    getter(vm, buffer_proto, key, "get resizable", resizable);
    let key = vm.atoms.intern("maxByteLength");
    getter(vm, buffer_proto, key, "get maxByteLength", max_byte_length);
}
