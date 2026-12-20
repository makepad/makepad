//! The WebGL numeric types shared by attributes, uniforms and clear values.

use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue};
use makepad_web_types::GpuShaderVarType as T;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScalarKind { Float, Int, Uint }

impl ScalarKind {
    fn array_kind(self) -> TypedArrayKind {
        match self {
            Self::Float => TypedArrayKind::Float32,
            Self::Int => TypedArrayKind::Int32,
            Self::Uint => TypedArrayKind::Uint32,
        }
    }

    pub(crate) fn array(self, vm: &mut Vm, words: impl ExactSizeIterator<Item = u32>) -> JsValue {
        let len = words.len();
        let mut bytes = Vec::with_capacity(len * 4);
        for word in words { bytes.extend_from_slice(&word.to_le_bytes()); }
        let buffer = vm.new_array_buffer(bytes);
        JsValue::from_obj(vm.alloc_typed_array(self.array_kind(), buffer, 0, len))
    }
}

/// A non-sampler's column count and components per column.
pub(crate) fn shape(ty: T) -> Option<(usize, usize)> {
    Some(match ty {
        T::Float | T::Int | T::Uint | T::Bool => (1, 1),
        T::Vec2 | T::IVec2 | T::UVec2 | T::BVec2 => (1, 2),
        T::Vec3 | T::IVec3 | T::UVec3 | T::BVec3 => (1, 3),
        T::Vec4 | T::IVec4 | T::UVec4 | T::BVec4 => (1, 4),
        T::Mat2 => (2, 2), T::Mat3 => (3, 3), T::Mat4 => (4, 4),
        T::Mat2x3 => (2, 3), T::Mat2x4 => (2, 4), T::Mat3x2 => (3, 2),
        T::Mat3x4 => (3, 4), T::Mat4x2 => (4, 2), T::Mat4x3 => (4, 3),
        _ => return None,
    })
}

/// Boolean variables accept all three numeric input kinds.
pub(crate) fn shader_kind(ty: T) -> Option<ScalarKind> {
    match ty {
        T::Int | T::IVec2 | T::IVec3 | T::IVec4 => Some(ScalarKind::Int),
        T::Uint | T::UVec2 | T::UVec3 | T::UVec4 => Some(ScalarKind::Uint),
        T::Bool | T::BVec2 | T::BVec3 | T::BVec4 => None,
        _ => Some(ScalarKind::Float),
    }
}

/// Each component occupies one 32-bit word. Preserve its bits for GPU storage.
pub(crate) trait GlScalar: Copy + Default + Into<f64> {
    const KIND: ScalarKind;
    fn convert(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Self>;
    fn from_bytes(bytes: [u8; 4]) -> Self;
    fn word(self) -> u32;
}

impl GlScalar for f32 {
    const KIND: ScalarKind = ScalarKind::Float;
    fn convert(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Self> { Ok(cx.to_number(value)? as f32) }
    fn from_bytes(bytes: [u8; 4]) -> Self { Self::from_le_bytes(bytes) }
    fn word(self) -> u32 { self.to_bits() }
}

impl GlScalar for i32 {
    const KIND: ScalarKind = ScalarKind::Int;
    fn convert(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Self> { cx.to_int32(value) }
    fn from_bytes(bytes: [u8; 4]) -> Self { Self::from_le_bytes(bytes) }
    fn word(self) -> u32 { self as u32 }
}

impl GlScalar for u32 {
    const KIND: ScalarKind = ScalarKind::Uint;
    fn convert(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Self> { cx.to_uint32(value) }
    fn from_bytes(bytes: [u8; 4]) -> Self { Self::from_le_bytes(bytes) }
    fn word(self) -> u32 { self }
}

pub(crate) fn scalar_array<S: GlScalar>(vm: &mut Vm, values: &[S]) -> JsValue {
    S::KIND.array(vm, values.iter().copied().map(S::word))
}

/// Convert a contiguous run of arguments in WebIDL order, stopping at the first exception.
pub(crate) fn components<S: GlScalar, const N: usize>(
    cx: &mut JsContext<'_>,
    args: &[JsValue],
    start: usize,
) -> JsResult<[S; N]> {
    let mut values = [S::default(); N];
    for (i, slot) in values.iter_mut().enumerate() {
        *slot = S::convert(cx, crate::arg(args, start + i))?;
    }
    Ok(values)
}

pub(crate) enum Sequence {
    /// Vertex attributes and clears accept indexed, array-like objects.
    ArrayLike,
    /// Uniforms and multi-draw also support iterables. Zero length means the remaining elements.
    Slice { offset: usize, length: usize },
}

impl Sequence {
    pub(crate) fn bounds(&self, total: usize) -> Option<std::ops::Range<usize>> {
        let Self::Slice { offset, length } = *self else { return Some(0..total); };
        let end = if length == 0 { total } else { offset.checked_add(length)? };
        (offset <= end && end <= total).then_some(offset..end)
    }

    pub(crate) fn typed_words<S: GlScalar>(vm: &Vm, val: JsValue) -> Option<&[[u8; 4]]> {
        let view = vm.typed_array_info(val.as_obj()?)?;
        if view.kind != S::KIND.array_kind() { return None; }
        Some(vm.as_bytes_view(val)?.as_chunks::<4>().0)
    }

    pub(crate) fn read<S: GlScalar>(&self, cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Option<Vec<S>>> {
        let array_like = matches!(self, Self::ArrayLike);
        let Some(obj) = val.as_obj() else {
            if array_like { return Ok(None); }
            return Err(cx.vm.type_error("Expected TypedArray or iterable sequence"));
        };
        if let Some(words) = Self::typed_words::<S>(cx.vm, val) {
            let Some(range) = self.bounds(words.len()) else { return Ok(None); };
            return Ok(Some(words[range].iter().copied().map(S::from_bytes).collect()));
        }
        let reserve = |count: usize| if array_like { count } else { count.min(256) };
        if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
            let Some(range) = self.bounds(elems.len()) else { return Ok(None); };
            let mut out = Vec::with_capacity(reserve(range.len()));
            for &v in &elems[range] { out.push(S::convert(cx, v)?); }
            return Ok(Some(out));
        }
        if array_like || cx.vm.is_array(val) || cx.vm.typed_array_info(obj).is_some() {
            let Some(range) = self.bounds(cx.length_of(val)?) else { return Ok(None); };
            let mut out = Vec::with_capacity(reserve(range.len()));
            for i in range {
                if !array_like { cx.vm.tick()?; }
                let v = cx.get_index(val, i)?;
                out.push(S::convert(cx, v)?);
            }
            return Ok(Some(out));
        }
        let iter_fn = cx.get_v(val, Atom::SYM_ITERATOR)?;
        if !cx.vm.is_callable(iter_fn) {
            return Err(cx.vm.type_error("Expected TypedArray or iterable sequence"));
        }
        let iter = cx.call(iter_fn, val, &[])?;
        cx.root(iter);
        let next_fn = cx.get_named(iter, "next")?;
        cx.root(next_fn);
        let mut all = Vec::new();
        loop {
            cx.vm.tick()?;
            let step = cx.call(next_fn, iter, &[])?;
            cx.root(step);
            let done = cx.get_named(step, "done")?;
            if cx.vm.truthy(done) { break; }
            let item = cx.get_named(step, "value")?;
            all.push(S::convert(cx, item)?);
        }
        let Some(range) = self.bounds(all.len()) else { return Ok(None); };
        if range == (0..all.len()) { return Ok(Some(all)); }
        Ok(Some(all[range].to_vec()))
    }
}
