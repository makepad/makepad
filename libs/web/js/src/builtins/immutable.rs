//! Immutable `ArrayBuffer`s (the immutable ArrayBuffer proposal):
//! `transferToImmutable`, `sliceToImmutable` and `get immutable`.
//!
//! The shape of `ObjectKind::ArrayBuffer` is fixed, so the flag lives beside
//! the heap, in `GcHeap::immutable`, the ids of the immutable buffers. The
//! sweep drops a dead buffer's id before it is reused. An immutable buffer
//! is never detached, resized or written: `typed_store` ignores a write to
//! one, and every method that writes checks first and throws a TypeError.
//!
//! A page that makes no immutable buffer keeps the set empty and pays one
//! `is_empty` test per check.

use super::array_buffer::require_unshared_buffer;
use super::{arg, getter, methods, relative_index};
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

impl GcHeap {
    pub(crate) fn make_immutable(&mut self, buffer: ObjId) {
        self.immutable.insert(buffer.0);
        self.buffer_flags |= crate::gc::HAS_IMMUTABLE;
    }

    #[inline]
    pub(crate) fn is_immutable(&self, buffer: ObjId) -> bool {
        !self.immutable.is_empty() && self.immutable.contains(&buffer.0)
    }
}

impl Vm {
    /// A `Uint8Array` of `bytes` on an immutable `ArrayBuffer`.
    pub(crate) fn immutable_bytes(&mut self, bytes: Vec<u8>) -> JsResult<JsValue> {
        let len = bytes.len();
        self.check_alloc(len.saturating_add(2 * crate::gc::OBJECT_BYTES))?;
        self.heap.note_alloc(len);
        let buffer = self.alloc_object(Some(self.realm.buffer_proto), ObjectKind::ArrayBuffer { data: bytes, detached: false });
        self.heap.make_immutable(buffer);
        let (kind, proto) = (crate::builtins::typed_array::KINDS[1], self.realm.typed_protos[1]);
        Ok(JsValue::from_obj(self.alloc_object(Some(proto), ObjectKind::TypedArray { kind, buffer, byte_offset: 0, len })))
    }

    /// Whether `o` is a typed array or a DataView on an immutable buffer.
    #[inline]
    pub(crate) fn immutable_view(&self, o: ObjId) -> bool {
        if self.heap.immutable.is_empty() {
            return false;
        }
        match self.heap.obj(o).kind {
            ObjectKind::TypedArray { buffer, .. } | ObjectKind::DataView { buffer, .. } => self.heap.immutable.contains(&buffer.0),
            _ => false,
        }
    }

    /// The attributes of an element of the typed array `o`: one on an
    /// immutable buffer is neither writable nor configurable.
    #[inline]
    pub(crate) fn typed_element_flags(&self, o: ObjId) -> PropFlags {
        if self.immutable_view(o) { PropFlags(PropFlags::ENUMERABLE) } else { PropFlags::DEFAULT }
    }
}

/// A TypeError when `buffer` is immutable.
pub(super) fn require_mutable(cx: &mut JsContext, buffer: ObjId) -> JsResult<()> {
    if cx.vm.heap.is_immutable(buffer) {
        return Err(cx.vm.type_error("The ArrayBuffer is immutable"));
    }
    Ok(())
}

/// `ArrayBuffer.prototype.sliceToImmutable(start, end)`: a new immutable
/// buffer with a copy of the bytes. `this` may be immutable itself.
fn slice_to_immutable(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (b, len) = require_unshared_buffer(cx, t)?;
    let first = relative_index(cx, arg(a, 0), len, 0)?;
    let last = relative_index(cx, arg(a, 1), len, len)?;
    // The conversions ran script, which may have detached or shrunk `this`.
    let (_, now) = require_unshared_buffer(cx, t)?;
    if now < last {
        return Err(cx.vm.range_error("The ArrayBuffer shrank below the end of the slice"));
    }
    let n = last.saturating_sub(first);
    cx.vm.check_alloc(n.saturating_add(crate::gc::OBJECT_BYTES))?;
    cx.vm.charge_fuel(n as u64 / 64 + 1)?;
    let bytes = cx.vm.bytes(b)[first..first + n].to_vec();
    let out = cx.vm.new_array_buffer(bytes);
    cx.vm.heap.make_immutable(out);
    Ok(JsValue::from_obj(out))
}

fn immutable(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    match t.as_obj() {
        Some(b) if !cx.vm.heap.is_shared(b) && matches!(cx.vm.heap.obj(b).kind, ObjectKind::ArrayBuffer { .. }) => {
            Ok(JsValue::from_bool(cx.vm.heap.is_immutable(b)))
        }
        _ => Err(cx.vm.type_error("Expected an ArrayBuffer")),
    }
}

pub(super) fn install(vm: &mut Vm, buffer_proto: ObjId) {
    methods(vm, buffer_proto, &[("sliceToImmutable", 2, slice_to_immutable)]);
    let key = vm.atoms.intern("immutable");
    getter(vm, buffer_proto, key, "get immutable", immutable);
}
