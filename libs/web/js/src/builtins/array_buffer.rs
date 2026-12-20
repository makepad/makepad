//! `ArrayBuffer` and `DataView` (ECMA-262 §25.1, §25.3).
use super::typed_array::{element_bits, index, properties, proto, require_new, KINDS};
use super::{arg, constructor, getter, immutable, methods, resizable};
use crate::error::{try_resize, JsResult, BLOCK_FAILED};
use crate::atom::Atom;
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};

fn buffer(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx)?;
    let n = index(cx, arg(a, 0))?;
    let max = resizable::max_length_option(cx, arg(a, 1))?;
    if max.is_some_and(|max| n > max) {
        return Err(cx.vm.range_error("The length is beyond maxByteLength"));
    }
    let p = proto(cx, cx.vm.realm.buffer_proto)?;
    cx.vm.check_block_len(max.unwrap_or(n))?;
    let b = cx.allocate_buffer(p, n)?;
    if let Some(max) = max {
        cx.vm.heap.make_resizable(b, max);
    }
    Ok(JsValue::from_obj(b))
}
pub(super) fn require_buffer(cx: &mut JsContext, v: JsValue) -> JsResult<(ObjId, usize)> {
    if let Some(b) = v.as_obj() {
        if let Some(n) = cx.vm.buffer_len(b) {
            return Ok((b, n));
        }
    }
    Err(cx.vm.type_error("Expected an attached ArrayBuffer"))
}
pub(super) fn require_unshared_buffer(cx: &mut JsContext, v: JsValue) -> JsResult<(ObjId, usize)> {
    let (b, n) = require_buffer(cx, v)?;
    if cx.vm.heap.is_shared(b) {
        return Err(cx.vm.type_error("Expected an ArrayBuffer, not a SharedArrayBuffer"));
    }
    Ok((b, n))
}
fn buffer_length(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if let Some(o) = t.as_obj() {
        if !cx.vm.heap.is_shared(o) {
            if let Some(buffer) = cx.vm.heap.obj(o).kind.buffer() {
                return Ok(JsValue::number(if buffer.detached { 0. } else { buffer.data.len() as f64 }));
            }
        }
    }
    Err(cx.vm.type_error("Expected an ArrayBuffer"))
}

pub(super) fn buffer_species(cx: &mut JsContext, ctor: JsValue) -> JsResult<Option<JsValue>> {
    super::species_override(cx, ctor, "object.constructor is not an object",
        "object.constructor[Symbol.species] is not a constructor")
}

/// Construct a custom slice destination. The two buffer kinds allocate
/// intrinsic results directly and validate custom results separately.
pub(super) fn custom_slice(cx: &mut JsContext, t: JsValue, intrinsic: ObjId, len: usize) -> JsResult<Option<JsValue>> {
    let ctor = cx.get_v(t, Atom::CONSTRUCTOR)?;
    let Some(species) = buffer_species(cx, ctor)? else { return Ok(None) };
    let species = cx.root(species);
    if species.as_obj() == Some(intrinsic) {
        return Ok(None);
    }
    let made = cx.construct(species, &[JsValue::number(len as f64)], species)?;
    Ok(Some(cx.root(made)))
}

fn buffer_slice(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (b, n) = require_unshared_buffer(cx, t)?;
    let range = super::slice_range(cx, a, n)?;
    let len = range.len();
    let intrinsic = cx.vm.realm.buffer_ctor;
    let out = if let Some(made) = custom_slice(cx, t, intrinsic, len)? {
        let (out, made_len) = require_unshared_buffer(cx, made)?;
        if out == b {
            return Err(cx.vm.type_error("The species constructor returned the same ArrayBuffer"));
        }
        immutable::require_mutable(cx, out)?;
        if made_len < len {
            return Err(cx.vm.type_error("The constructed ArrayBuffer is too short"));
        }
        out
    } else {
        cx.allocate_buffer(cx.vm.realm.buffer_proto, len)?
    };
    // The constructor ran script, which may have detached or shrunk `this`.
    let (_, now) = require_unshared_buffer(cx, t)?;
    let len = len.min(now.saturating_sub(range.start));
    if len == 0 {
        return Ok(JsValue::from_obj(out));
    }
    cx.vm.charge_fuel(len as u64 / 64 + 1)?;
    let mut target = std::mem::take(&mut cx.vm.heap.obj_mut(out).kind.buffer_mut().unwrap().data);
    target[..len].copy_from_slice(&cx.vm.bytes(b)[range.start..range.start + len]);
    cx.vm.heap.obj_mut(out).kind.buffer_mut().unwrap().data = target;
    Ok(JsValue::from_obj(out))
}
/// The half-precision bits nearest to `x`, ties to even, straight from the
/// double so nothing is rounded twice.
pub(super) fn f64_to_f16_bits(x: f64) -> u16 {
    let bits = x.to_bits();
    let sign = ((bits >> 63) as u16) << 15;
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0x7FF {
        return if frac != 0 { 0x7E00 } else { sign | 0x7C00 };
    }
    // Zero and the subnormal doubles are far below half the smallest half.
    if exp == 0 {
        return sign;
    }
    let e = exp - 1023;
    // The value is `mant * 2^(e - 52)`. A normal half keeps 11 significant
    // bits; below 2^-14 the kept bits end at the subnormal step 2^-24.
    let mant = frac | (1u64 << 52);
    let shift = if e >= -14 { 42 } else { 42 + (-14 - e) as u32 };
    if shift > 54 {
        return sign;
    }
    let (kept, rest, half) = (mant >> shift, mant & ((1u64 << shift) - 1), 1u64 << (shift - 1));
    let kept = kept + u64::from(rest > half || (rest == half && kept & 1 == 1));
    // A carry out of the significand lands in the exponent field by itself.
    let half_bits = if e >= -14 { (((e + 15) as u64) << 10) + (kept - 1024) } else { kept };
    if half_bits >= 0x7C00 { sign | 0x7C00 } else { sign | half_bits as u16 }
}
/// The double a half-precision pattern stands for; every one is exact.
pub(super) fn f16_bits_to_f64(h: u16) -> f64 {
    let pow2 = |n: i32| f64::from_bits(((1023 + n) as u64) << 52);
    let (exp, frac) = (((h >> 10) & 0x1F) as i32, (h & 0x3FF) as f64);
    let magnitude = match exp {
        0 => frac * pow2(-24),
        31 if frac == 0. => f64::INFINITY,
        31 => f64::NAN,
        _ => (1024. + frac) * pow2(exp - 25),
    };
    if h & 0x8000 != 0 { -magnitude } else { magnitude }
}
fn data_view(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx)?;
    if !arg(a, 0).as_obj().is_some_and(|b| matches!(cx.vm.heap.obj(b).kind, ObjectKind::ArrayBuffer(_))) {
        return Err(cx.vm.type_error("Expected an ArrayBuffer"));
    }
    let byte_offset = index(cx, arg(a, 1))?;
    let (_, n) = require_buffer(cx, arg(a, 0))?;
    if byte_offset > n {
        return Err(cx.vm.range_error("Offset beyond buffer"));
    }
    let byte_len = if arg(a, 2).is_undefined() { None } else { Some(index(cx, arg(a, 2))?) };
    if byte_len.is_some_and(|len| len > n - byte_offset) {
        return Err(cx.vm.range_error("View beyond buffer"));
    }
    // Reading the prototype runs script: `view_on` checks the buffer again.
    let p = proto(cx, cx.vm.realm.data_view_proto)?;
    Ok(JsValue::from_obj(resizable::view_on(cx, p, None, arg(a, 0), byte_offset, byte_len)?))
}
pub(super) fn view(cx: &mut JsContext, t: JsValue) -> JsResult<(ObjId, usize, usize)> {
    if let Some(o) = t.as_obj() {
        if let Some(view) = cx.vm.heap.obj(o).kind.data_view() {
            return Ok((view.buffer, view.byte_offset, view.byte_len));
        }
    }
    Err(cx.vm.type_error("Expected a DataView"))
}
/// The parts of a DataView whose buffer is attached and still reaches it.
pub(super) fn live_view(cx: &mut JsContext, t: JsValue) -> JsResult<(ObjId, usize, usize)> {
    let (b, base, len) = view(cx, t)?;
    require_buffer(cx, JsValue::from_obj(b))?;
    if len == 0 && t.as_obj().is_some_and(|o| cx.vm.heap.out_of_bounds(b, o)) {
        return Err(cx.vm.type_error("The DataView is out of the bounds of its buffer"));
    }
    Ok((b, base, len))
}
fn view_access<const K: usize, const SET: bool>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (viewed, ..) = view(cx, t)?;
    if SET {
        immutable::require_mutable(cx, viewed)?;
    }
    let i = index(cx, arg(a, 0))?;
    let kind = KINDS[K];
    let bits = if SET { element_bits(cx, kind, arg(a, 1))? } else { 0 };
    let little = cx.vm.truthy(arg(a, if SET { 2 } else { 1 }));
    // Read after the conversions, which ran script: a `resize` moves them.
    let (b, base, len) = live_view(cx, t)?;
    if len.saturating_sub(i) < kind.elem_size() {
        return Err(cx.vm.range_error("DataView offset out of bounds"));
    }
    if SET {
        cx.vm.store_buffer_elem(b, base + i, kind, bits, little);
        Ok(JsValue::UNDEFINED)
    } else {
        let bits = cx.vm.load_buffer_elem(b, base + i, kind, little);
        Ok(cx.vm.typed_value(kind, bits))
    }
}
/// `ArrayBuffer.prototype.transfer` (`MODE` 0), `transferToFixedLength` (1)
/// and `transferToImmutable` (2): the bytes move to a new buffer of
/// `newLength` bytes and `this` is detached. No copy. `transfer` hands a
/// resizable buffer's `maxByteLength` on as well. An immutable `this` stays
/// as it is: a TypeError, after `newLength` was read.
fn transfer<const MODE: u8>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let old_len = match t.as_obj().filter(|b| !cx.vm.heap.is_shared(*b)).map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::ArrayBuffer(buffer)) => buffer.data.len(),
        _ => return Err(cx.vm.type_error("Expected an ArrayBuffer")),
    };
    let new_len = if arg(a, 0).is_undefined() { old_len } else { index(cx, arg(a, 0))? };
    let (b, old_len) = require_unshared_buffer(cx, t)?;
    immutable::require_mutable(cx, b)?;
    if cx.vm.heap.has_detach_key(b) {
        return Err(cx.vm.type_error("Cannot transfer an ArrayBuffer with a detach key"));
    }
    let max = cx.vm.heap.max_byte_length(b).filter(|_| MODE == 0);
    if max.is_some_and(|max| new_len > max) {
        return Err(cx.vm.range_error("The new length is beyond the buffer's maxByteLength"));
    }
    // AllocateArrayBuffer: past `MAX_BUFFER_BYTES` is a RangeError, so every
    // view over the result fits its `u32` range fields.
    cx.vm.check_block_len(new_len)?;
    let growth = new_len.saturating_sub(old_len);
    cx.reserve_block(growth)?;
    // `this` keeps its bytes when there is no room for the longer copy.
    if !try_resize(&mut cx.vm.heap.obj_mut(b).kind.buffer_mut().unwrap().data, new_len) {
        return Err(cx.vm.range_error(BLOCK_FAILED));
    }
    let Some(bytes) = cx.vm.take_transferable_array_buffer(b) else { unreachable!() };
    // The moved bytes are already counted; only the growth is new.
    cx.vm.heap.note_alloc(growth);
    let proto = cx.vm.realm.buffer_proto;
    let moved = cx.vm.alloc_object(Some(proto), ObjectKind::new_array_buffer(bytes));
    if let Some(max) = max {
        cx.vm.heap.make_resizable(moved, max);
    }
    if MODE == 2 {
        cx.vm.heap.make_immutable(moved);
    }
    Ok(JsValue::from_obj(moved))
}
fn detached(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if let Some(o) = t.as_obj() {
        if !cx.vm.heap.is_shared(o) {
            if let Some(buffer) = cx.vm.heap.obj(o).kind.buffer() {
                return Ok(JsValue::from_bool(buffer.detached));
            }
        }
    }
    Err(cx.vm.type_error("Expected an ArrayBuffer"))
}
pub(super) fn install(vm: &mut Vm) {
    let bp = vm.new_object();
    let dv = vm.new_object();
    vm.realm.buffer_proto = bp;
    vm.realm.data_view_proto = dv;
    let bc = constructor(vm, "ArrayBuffer", 1, buffer, bp);
    vm.realm.buffer_ctor = bc;
    constructor(vm, "DataView", 1, data_view, dv);
    methods(
        vm,
        bc,
        &[("isView", 1, |cx, _, a| {
            Ok(JsValue::from_bool(arg(a, 0).as_obj().is_some_and(|o| {
                matches!(cx.vm.heap.obj(o).kind, ObjectKind::TypedArray { .. } | ObjectKind::DataView { .. })
            })))
        })],
    );
    super::species(vm, bc);
    methods(vm, bp, &[("slice", 2, buffer_slice), ("transfer", 0, transfer::<0>), ("transferToFixedLength", 0, transfer::<1>), ("transferToImmutable", 0, transfer::<2>)]);
    resizable::install(vm, bp);
    immutable::install(vm, bp);
    let key = vm.atoms.intern("byteLength");
    getter(vm, bp, key, "get byteLength", buffer_length);
    let key = vm.atoms.intern("detached");
    getter(vm, bp, key, "get detached", detached);
    for (proto, tag) in [(bp, "ArrayBuffer"), (dv, "DataView")] {
        vm.define_tag(proto, tag);
    }
    for (name, f) in ["buffer", "byteOffset", "byteLength"].into_iter().zip([properties::<0, true> as NativeCallback, properties::<1, true>, properties::<2, true>]) {
        let key = vm.atoms.intern(name);
        getter(vm, dv, key, &format!("get {name}"), f);
    }
    macro_rules! view_methods {
        ($k:literal,$suffix:literal) => {
            methods(
                vm,
                dv,
                &[
                    (concat!("get", $suffix), 1, view_access::<$k, false>),
                    (concat!("set", $suffix), 2, view_access::<$k, true>),
                ],
            );
        };
    }
    view_methods!(0, "Int8");
    view_methods!(1, "Uint8");
    view_methods!(3, "Int16");
    view_methods!(4, "Uint16");
    view_methods!(5, "Int32");
    view_methods!(6, "Uint32");
    view_methods!(7, "Float32");
    view_methods!(8, "Float64");
    view_methods!(9, "BigInt64");
    view_methods!(10, "BigUint64");
    view_methods!(11, "Float16");
}

#[cfg(test)]
mod tests {
    use super::{f16_bits_to_f64 as wide, f64_to_f16_bits as half};

    #[test]
    fn f16_conversion_ties_and_subnormals() {
        let pow2 = |n: i32| f64::from_bits(((1023 + n) as u64) << 52);
        // Every finite pattern is exact, so it converts back to itself.
        for h in 0..=u16::MAX {
            let x = wide(h);
            if x.is_nan() {
                assert_eq!(half(x), 0x7E00, "NaN is canonical: {h:#x}");
            } else {
                assert_eq!(half(x), h, "{h:#x} = {x}");
            }
        }
        assert_eq!((wide(0x3C00), wide(0xC000), wide(0x7BFF), wide(0x0001), wide(0x0400)), (1., -2., 65504., pow2(-24), pow2(-14)));
        assert_eq!(wide(half(1.337)), 1.3369140625);
        // Overflow: 65520 is the tie between the largest half and 2^16.
        assert_eq!((half(65519.99), half(65520.), half(-65520.), half(1e300)), (0x7BFF, 0x7C00, 0xFC00, 0x7C00));
        assert_eq!((half(f64::INFINITY), half(f64::NEG_INFINITY), half(f64::NAN)), (0x7C00, 0xFC00, 0x7E00));
        // Underflow: 2^-25 is the tie between zero and the smallest half.
        assert_eq!((half(pow2(-24)), half(pow2(-25)), half(1.5 * pow2(-25)), half(-pow2(-25))), (1, 0, 1, 0x8000));
        assert_eq!((half(0.), half(-0.), half(5e-324), half(pow2(-26)), half(pow2(-60))), (0, 0x8000, 0, 0, 0));
        // Ties go to the even significand, in both ranges.
        assert_eq!((half(1. + pow2(-11)), half(1. + 3. * pow2(-11)), half(1. + pow2(-11) + pow2(-40))), (0x3C00, 0x3C02, 0x3C01));
        assert_eq!((half(1.5 * pow2(-24)), half(2.5 * pow2(-24)), half(2.5 * pow2(-24) + pow2(-70))), (2, 2, 3));
        // A carry out of the significand moves to the next exponent, and
        // out of the subnormals into the smallest normal.
        assert_eq!((half(2. - pow2(-12)), half(pow2(-14) - pow2(-26))), (0x4000, 0x0400));
    }
}
