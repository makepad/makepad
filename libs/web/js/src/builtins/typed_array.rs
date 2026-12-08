//! Numeric views over garbage-collected byte buffers.
use super::array_buffer::{f16_bits_to_f64, f64_to_f16_bits};
use super::{arg, constant, constructor, getter, methods, relative_index, resizable::view_on};
use crate::atom::Atom;
use crate::bigint::JsBigInt;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{f64_to_int32, number_to_string, string_to_number, JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypedArrayKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
    /// Last, so the kinds before it keep their indices.
    Float16,
}
use TypedArrayKind::*;
pub(super) const KINDS: [TypedArrayKind; 12] =
    [Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32, Uint32, Float32, Float64, BigInt64, BigUint64, Float16];
impl TypedArrayKind {
    pub const fn name(self) -> &'static str {
        match self {
            Int8 => "Int8Array",
            Uint8 => "Uint8Array",
            Uint8Clamped => "Uint8ClampedArray",
            Int16 => "Int16Array",
            Uint16 => "Uint16Array",
            Int32 => "Int32Array",
            Uint32 => "Uint32Array",
            Float32 => "Float32Array",
            Float64 => "Float64Array",
            BigInt64 => "BigInt64Array",
            BigUint64 => "BigUint64Array",
            Float16 => "Float16Array",
        }
    }
    pub const fn elem_size(self) -> usize {
        match self {
            Int8 | Uint8 | Uint8Clamped => 1,
            Int16 | Uint16 | Float16 => 2,
            Int32 | Uint32 | Float32 => 4,
            Float64 | BigInt64 | BigUint64 => 8,
        }
    }
    /// Whether the elements are BigInts; the other kinds hold Numbers.
    pub const fn is_bigint(self) -> bool {
        matches!(self, BigInt64 | BigUint64)
    }
    /// The bits of the element at the start of `bytes`.
    pub(super) fn load(self, bytes: &[u8], little: bool) -> u64 {
        let mut b = [0; 8];
        let w = self.elem_size();
        b[..w].copy_from_slice(&bytes[..w]);
        if !little {
            b[..w].reverse();
        }
        u64::from_le_bytes(b)
    }
    pub(super) fn store(self, bits: u64, bytes: &mut [u8], little: bool) {
        let w = self.elem_size();
        bytes[..w].copy_from_slice(&bits.to_le_bytes()[..w]);
        if !little {
            bytes[..w].reverse();
        }
    }
    /// The Number an element with `bits` reads as.
    pub(super) fn number_of(self, bits: u64) -> f64 {
        match self {
            Int8 => bits as i8 as f64,
            Uint8 | Uint8Clamped => bits as u8 as f64,
            Int16 => bits as i16 as f64,
            Uint16 => bits as u16 as f64,
            Int32 => bits as i32 as f64,
            Uint32 => bits as u32 as f64,
            Float32 => f32::from_bits(bits as u32) as f64,
            Float64 => f64::from_bits(bits),
            BigInt64 => bits as i64 as f64,
            BigUint64 => bits as f64,
            Float16 => f16_bits_to_f64(bits as u16),
        }
    }
    /// The bits the Number `n` is stored as.
    pub(super) fn bits_of(self, n: f64) -> u64 {
        match self {
            Uint8Clamped => n.clamp(0., 255.).round_ties_even() as u64,
            Float32 => (n as f32).to_bits() as u64,
            Float64 => n.to_bits(),
            Float16 => f64_to_f16_bits(n) as u64,
            _ => f64_to_int32(n) as u64,
        }
    }
    /// `bits` of this kind as kind `to` stores the same value; both kinds
    /// hold Numbers or both hold BigInts.
    fn recode(self, bits: u64, to: Self) -> u64 {
        if self == to || self.is_bigint() { bits } else { to.bits_of(self.number_of(bits)) }
    }
}

impl Vm {
    /// Moves owned bytes into an attached buffer with the realm's prototype.
    pub fn new_array_buffer(&mut self, data: Vec<u8>) -> ObjId {
        self.heap.note_alloc(data.len());
        self.alloc_object(Some(self.realm.buffer_proto), ObjectKind::ArrayBuffer { data, detached: false })
    }

    pub fn new_uint8_array(&mut self, data: Vec<u8>) -> ObjId {
        let len = data.len();
        let buffer = self.new_array_buffer(data);
        self.alloc_object(Some(self.realm.typed_protos[Uint8 as usize]), ObjectKind::TypedArray {
            kind: Uint8, buffer, byte_offset: 0, len,
        })
    }

    /// The byte range of an attached ArrayBuffer, TypedArray, or DataView.
    pub fn as_bytes_view(&self, v: JsValue) -> Option<&[u8]> {
        let (buffer, offset, length) = match &self.heap.obj(v.as_obj()?).kind {
            ObjectKind::ArrayBuffer { data, detached: false } => return Some(data),
            ObjectKind::TypedArray { kind, buffer, byte_offset, len } =>
                (*buffer, *byte_offset, len.checked_mul(kind.elem_size())?),
            ObjectKind::DataView { buffer, byte_offset, byte_len } => (*buffer, *byte_offset, *byte_len),
            _ => return None,
        };
        match &self.heap.obj(buffer).kind {
            ObjectKind::ArrayBuffer { data, detached: false } => data.get(offset..offset.checked_add(length)?),
            _ => None,
        }
    }

    pub(crate) fn buffer_len(&self, b: ObjId) -> Option<usize> {
        if let Some(block) = self.heap.shared_block(b) {
            return Some(block.byte_len());
        }
        match &self.heap.obj(b).kind {
            ObjectKind::ArrayBuffer { data, detached: false } => Some(data.len()),
            _ => None,
        }
    }
    pub(super) fn bytes(&self, b: ObjId) -> &[u8] {
        match &self.heap.obj(b).kind {
            ObjectKind::ArrayBuffer { data, .. } => data,
            _ => unreachable!(),
        }
    }
    pub(super) fn bytes_mut(&mut self, b: ObjId) -> &mut [u8] {
        match &mut self.heap.obj_mut(b).kind {
            ObjectKind::ArrayBuffer { data, .. } => data,
            _ => unreachable!(),
        }
    }
    pub(crate) fn typed_index(&self, o: ObjId, key: Atom) -> Option<Option<usize>> {
        let ObjectKind::TypedArray { len, buffer, .. } = self.heap.obj(o).kind else { return None };
        Some(self.numeric_key(key)?.filter(|i| *i < len && self.buffer_len(buffer).is_some()))
    }
    /// `CanonicalNumericIndexString`: `None` for a key that is no number,
    /// `Some(None)` for a number that is no integer index.
    pub(crate) fn numeric_key(&self, key: Atom) -> Option<Option<usize>> {
        Some(if let Some(i) = key.as_index() {
            Some(i as usize)
        } else {
            if self.atoms.is_symbol(key) || self.atoms.is_private(key) {
                return None;
            }
            let s = self.atoms.to_rc(key);
            if &*s == "-0" {
                return Some(None);
            }
            let n = string_to_number(&s);
            if number_to_string(n) != *s {
                return None;
            }
            (n.is_finite() && n >= 0. && n.trunc() == n).then_some(n as usize)
        })
    }
    fn typed_element(&self, o: ObjId, i: usize) -> Option<(TypedArrayKind, ObjId, std::ops::Range<usize>)> {
        let ObjectKind::TypedArray { kind, buffer, byte_offset, len } = self.heap.obj(o).kind else { return None };
        let eff_len = self.typed_effective_len(o, kind, buffer, byte_offset, len);
        if i >= eff_len { return None; }
        let start = byte_offset.checked_add(i.checked_mul(kind.elem_size())?)?;
        Some((kind, buffer, start..start.checked_add(kind.elem_size())?))
    }
    /// The kind and bits of element `i`; `None` when the buffer is detached
    /// or `i` is out of range.
    pub(super) fn typed_load(&self, o: ObjId, i: usize) -> Option<(TypedArrayKind, u64)> {
        let (kind, buffer, range) = self.typed_element(o, i)?;
        if let Some(block) = self.heap.shared_block(buffer) {
            return Some((kind, block.load_elem(range.start, kind, cfg!(target_endian = "little"))?));
        }
        let ObjectKind::ArrayBuffer { data, detached: false } = &self.heap.obj(buffer).kind else { return None };
        Some((kind, kind.load(data.get(range)?, cfg!(target_endian = "little"))))
    }
    /// Writes element `i` when the buffer is attached and `i` is in range.
    pub(crate) fn typed_store(&mut self, o: ObjId, i: usize, bits: u64) {
        let Some((kind, buffer, range)) = self.typed_element(o, i) else { return };
        if self.heap.is_immutable(buffer) { return; }
        if let Some(block) = self.heap.shared_block(buffer).cloned() {
            block.store_elem(range.start, kind, bits, cfg!(target_endian = "little"));
            return;
        }
        let ObjectKind::ArrayBuffer { data, detached: false } = &mut self.heap.obj_mut(buffer).kind else { return };
        if let Some(bytes) = data.get_mut(range) {
            kind.store(bits, bytes, cfg!(target_endian = "little"));
        }
    }
    /// The value an element of `kind` with `bits` reads as: a Number, or a
    /// new BigInt.
    pub(super) fn typed_value(&mut self, kind: TypedArrayKind, bits: u64) -> JsValue {
        match kind {
            BigInt64 => JsValue::from_bigint(self.heap.alloc_bigint(JsBigInt::from_i64(bits as i64))),
            BigUint64 => JsValue::from_bigint(self.heap.alloc_bigint(JsBigInt::from_u64(bits))),
            _ => JsValue::number(kind.number_of(bits)),
        }
    }
    pub(crate) fn typed_get(&mut self, o: ObjId, i: usize) -> Option<JsValue> {
        let (kind, bits) = self.typed_load(o, i)?;
        Some(self.typed_value(kind, bits))
    }
    /// The bits `v` is stored as in `o` when it already has the element
    /// type: a Number, or a BigInt for the two BigInt kinds.
    pub(crate) fn typed_own_bits(&self, o: ObjId, v: JsValue) -> Option<u64> {
        let ObjectKind::TypedArray { kind, .. } = self.heap.obj(o).kind else { return None };
        if kind.is_bigint() {
            self.bigint_of(v).map(JsBigInt::to_u64_wrapping)
        } else {
            v.as_number().map(|n| kind.bits_of(n))
        }
    }
    /// Copies element `i` of `from` to element `j` of `to`, whose kinds hold
    /// the same type of value.
    fn typed_copy(&mut self, from: ObjId, i: usize, to: ObjId, j: usize) {
        let Some((kind, bits)) = self.typed_load(from, i) else { return };
        let ObjectKind::TypedArray { kind: target, .. } = self.heap.obj(to).kind else { return };
        self.typed_store(to, j, kind.recode(bits, target));
    }
    /// A block the whole heap budget could not hold is a RangeError the
    /// script can catch (`CreateByteDataBlock`); one that only the heap in
    /// use leaves no room for ends the script.
    pub(super) fn allocate_buffer(&mut self, proto: ObjId, n: usize) -> JsResult<ObjId> {
        self.check_block_len(n)?;
        self.check_alloc(n.saturating_add(crate::gc::OBJECT_BYTES))?;
        let data = vec![0; n];
        self.heap.note_alloc(n);
        Ok(self.alloc_object(Some(proto), ObjectKind::ArrayBuffer { data, detached: false }))
    }
    fn new_typed(&mut self, kind: TypedArrayKind, proto: ObjId, len: usize) -> JsResult<ObjId> {
        let bytes = len.saturating_mul(kind.elem_size());
        let buffer = self.allocate_buffer(self.realm.buffer_proto, bytes)?;
        Ok(self.alloc_object(Some(proto), ObjectKind::TypedArray { kind, buffer, byte_offset: 0, len }))
    }
}

impl JsContext<'_> {
    /// `TypedArraySetElement`: converts `v` to the element type, then writes
    /// it if the buffer is still attached and `i` is an index of `o`.
    pub(crate) fn typed_set(&mut self, o: ObjId, i: Option<usize>, v: JsValue) -> JsResult<()> {
        let ObjectKind::TypedArray { kind, .. } = self.vm.heap.obj(o).kind else { return Ok(()) };
        let bits = element_bits(self, kind, v)?;
        if let Some(i) = i {
            self.vm.typed_store(o, i, bits);
        }
        Ok(())
    }
}

/// `v` converted to the bits an element of `kind` stores: `ToBigInt` for
/// the BigInt kinds, `ToNumber` for the others.
pub(super) fn element_bits(cx: &mut JsContext, kind: TypedArrayKind, v: JsValue) -> JsResult<u64> {
    if kind.is_bigint() {
        let b = cx.to_bigint(v)?;
        Ok(cx.vm.bigint_of(b).map_or(0, JsBigInt::to_u64_wrapping))
    } else {
        Ok(kind.bits_of(cx.to_number(v)?))
    }
}

/// A BigInt array never exchanges elements with a Number array.
fn same_content(cx: &mut JsContext, a: TypedArrayKind, b: TypedArrayKind) -> JsResult<()> {
    if a.is_bigint() == b.is_bigint() {
        return Ok(());
    }
    Err(cx.vm.type_error("Cannot mix BigInt and other types, use explicit conversions"))
}

pub(super) fn index(cx: &mut JsContext, v: JsValue) -> JsResult<usize> {
    let n = cx.to_integer(v)?;
    if !(0. ..=9_007_199_254_740_991.).contains(&n) {
        return Err(cx.vm.range_error("Invalid byte length or offset"));
    }
    Ok(n as usize)
}
/// The length of typed array `o` at an iterator's step, a TypeError when
/// it is detached or out of bounds; `None` for any other object.
pub(super) fn iterated_length(cx: &mut JsContext, o: ObjId) -> JsResult<Option<usize>> {
    if !matches!(cx.vm.heap.obj(o).kind, ObjectKind::TypedArray { .. }) {
        return Ok(None);
    }
    typed(cx, JsValue::from_obj(o)).map(|found| Some(found.4))
}

pub(super) fn require_new(cx: &mut JsContext) -> JsResult<()> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Constructor requires new"));
    }
    Ok(())
}

pub(super) fn proto(cx: &mut JsContext, default: ObjId) -> JsResult<ObjId> {
    require_new(cx)?;
    let nt = cx.vm.native_new_target;
    let proto = cx.prototype_for_new(nt, default)?;
    cx.root(JsValue::from_obj(proto));
    Ok(proto)
}

/// `ValidateTypedArray`: the parts of a typed array whose buffer is attached
/// and still reaches it.
fn typed(cx: &mut JsContext, t: JsValue) -> JsResult<(ObjId, TypedArrayKind, ObjId, usize, usize)> {
    let found = attached(cx, t)?;
    if found.4 == 0 && cx.vm.heap.out_of_bounds(found.2, found.0) {
        return Err(cx.vm.type_error("The typed array is out of the bounds of its buffer"));
    }
    Ok(found)
}
/// `ValidateTypedArray(t, write)`: `typed`, and the buffer is not immutable.
fn writable(cx: &mut JsContext, t: JsValue) -> JsResult<(ObjId, TypedArrayKind, ObjId, usize, usize)> {
    if t.as_obj().is_some_and(|o| cx.vm.immutable_view(o)) {
        return Err(cx.vm.type_error("The typed array's buffer is immutable"));
    }
    typed(cx, t)
}
/// The parts of a typed array on an attached buffer. One the buffer no
/// longer reaches has no elements.
fn attached(cx: &mut JsContext, t: JsValue) -> JsResult<(ObjId, TypedArrayKind, ObjId, usize, usize)> {
    if let Some(o) = t.as_obj() {
        if let ObjectKind::TypedArray { kind, buffer, byte_offset, len } = cx.vm.heap.obj(o).kind {
            if cx.vm.buffer_len(buffer).is_some() {
                return Ok((o, kind, buffer, byte_offset, len));
            }
        }
    }
    Err(cx.vm.type_error("Expected an attached typed array"))
}
fn typed_ctor<const K: usize>(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let kind = KINDS[K];
    let source = arg(a, 0);
    let Some(id) = source.as_obj() else {
        // A length is converted before the prototype is read.
        require_new(cx)?;
        let len = index(cx, source)?;
        let p = proto(cx, cx.vm.realm.typed_protos[K])?;
        return Ok(JsValue::from_obj(cx.vm.new_typed(kind, p, len)?));
    };
    let p = proto(cx, cx.vm.realm.typed_protos[K])?;
    {
        if matches!(cx.vm.heap.obj(id).kind, ObjectKind::ArrayBuffer { .. }) {
            let byte_offset = index(cx, arg(a, 1))?;

            if byte_offset % kind.elem_size() != 0 {
                return Err(cx.vm.range_error("Misaligned typed array offset"));
            }
            let explicit_len = if arg(a, 2).is_undefined() { None } else { Some(index(cx, arg(a, 2))?) };
            return Ok(JsValue::from_obj(view_on(cx, p, Some(kind), source, byte_offset, explicit_len)?));
        }
        if matches!(cx.vm.heap.obj(id).kind, ObjectKind::TypedArray { .. }) {
            let (_, from, _, _, len) = typed(cx, source)?;
            same_content(cx, from, kind)?;
            let out = cx.vm.new_typed(kind, p, len)?;
            for i in 0..len {
                cx.vm.tick()?;
                cx.vm.typed_copy(id, i, out, i);
            }
            return Ok(JsValue::from_obj(out));
        }
        let method = cx.get_v(source, Atom::SYM_ITERATOR)?;
        let mut input = source;
        if !method.is_nullish() {
            let list = cx.vm.new_array(Vec::new());
            input = cx.root(JsValue::from_obj(list));
            super::iterator::consume(cx, source, method, |cx, v, _| cx.push_literal_item(list, v))?;
        }
        let len = cx.length_of(input)?;
        let out = cx.vm.new_typed(kind, p, len)?;
        cx.root(JsValue::from_obj(out));
        for i in 0..len {
            cx.vm.tick()?;
            let v = cx.get_index(input, i)?;
            cx.typed_set(out, Some(i), v)?;
        }
        Ok(JsValue::from_obj(out))
    }
}
pub(super) fn properties<const N: usize, const VIEW: bool>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (o, b, start, len, width) = match t.as_obj().map(|o| (o, &cx.vm.heap.obj(o).kind)) {
        Some((o, ObjectKind::TypedArray { kind, buffer, byte_offset, len })) if !VIEW => (o, *buffer, *byte_offset, *len, kind.elem_size()),
        Some((o, ObjectKind::DataView { buffer, byte_offset, byte_len })) if VIEW => (o, *buffer, *byte_offset, *byte_len, 1),
        _ => return Err(cx.vm.type_error(if VIEW { "Expected a DataView" } else { "Expected a typed array" })),
    };
    // A detached or out-of-bounds TypedArray or DataView reads as empty, at
    // offset 0 (ECMA-262 get {TypedArray,DataView}.prototype.{byteLength,byteOffset}).
    if N != 0 && (cx.vm.buffer_len(b).is_none() || (len == 0 && cx.vm.heap.out_of_bounds(b, o))) {
        return Ok(JsValue::number(0.));
    }
    let bytes = len * width;
    Ok(match N {
        0 => JsValue::from_obj(b),
        1 => JsValue::number(start as f64),
        2 => JsValue::number(bytes as f64),
        _ => JsValue::number(len as f64),
    })
}
fn subarray<const COPY: bool>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    // `subarray` takes a detached or out-of-bounds array as an empty one:
    // the view it then asks for is in range or an error by itself.
    let (o, kind, buffer, base, len) = match t.as_obj().map(|o| (o, &cx.vm.heap.obj(o).kind)) {
        Some((o, ObjectKind::TypedArray { kind, buffer, byte_offset, .. })) if !COPY && cx.vm.buffer_len(*buffer).is_none() => {
            (o, *kind, *buffer, *byte_offset, 0)
        }
        _ if COPY => typed(cx, t)?,
        _ => attached(cx, t)?,
    };
    let start = relative_index(cx, arg(a, 0), len, 0)?;
    let end = relative_index(cx, arg(a, 1), len, len)?;
    let n = end.saturating_sub(start);
    let count = JsValue::number(n as f64);
    if !COPY {
        let offset = JsValue::number((base + start * kind.elem_size()) as f64);
        // Without an `end`, a view of a length-tracking array tracks too.
        let args = [JsValue::from_obj(buffer), offset, count];
        let tracks = arg(a, 1).is_undefined() && cx.vm.heap.length_tracking(buffer, o);
        return Ok(JsValue::from_obj(species_create(cx, o, kind, &args[..if tracks { 2 } else { 3 }], false)?));
    }
    let out = typed_species_create(cx, o, kind, &[count])?;
    if n > 0 {
        // The species constructor ran script: the source is validated again.
        let (_, _, _, _, now) = typed(cx, t)?;
        for i in 0..n.min(now.saturating_sub(start)) {
            cx.vm.tick()?;
            cx.vm.typed_copy(o, start + i, out, i);
        }
    }
    Ok(JsValue::from_obj(out))
}
/// Whether the intrinsic constructor `ctor` still inherits `%TypedArray%`'s
/// own `@@species` getter.
fn builtin_species(vm: &mut Vm, ctor: ObjId) -> bool {
    let base = vm.realm.typed_array_ctor;
    vm.heap.obj(ctor).proto() == Some(base)
        && vm.get_own(ctor, Atom::SYM_SPECIES).is_none()
        && matches!(vm.get_own(base, Atom::SYM_SPECIES), Some((SlotValue::Accessor { get: Some(g), .. }, _)) if g == vm.realm.typed_species)
}
/// `TypedArraySpeciesCreate(exemplar, args)`, where `args` is a length or
/// `buffer, byteOffset, length`. The result is rooted. An exemplar whose
/// `constructor` is its kind's intrinsic with the built-in `@@species`
/// getter costs two property reads and no call. Any other result is a valid
/// typed array of the same content type, and not shorter than a length asks;
/// writes to it go through `typed_set` or `typed_copy`, which ignore an
/// index its buffer no longer has.
fn typed_species_create(cx: &mut JsContext, exemplar: ObjId, kind: TypedArrayKind, args: &[JsValue]) -> JsResult<ObjId> {
    species_create(cx, exemplar, kind, args, true)
}
/// `typed_species_create`; without `write` the result may be on an
/// immutable buffer (`subarray`, which writes nothing).
fn species_create(cx: &mut JsContext, exemplar: ObjId, kind: TypedArrayKind, args: &[JsValue], write: bool) -> JsResult<ObjId> {
    let intrinsic = cx.vm.realm.typed_ctors[kind as usize];
    let ctor = cx.get_prop(exemplar, Atom::CONSTRUCTOR, JsValue::from_obj(exemplar))?;
    let mut species = JsValue::from_obj(intrinsic);
    match ctor.as_obj() {
        Some(c) if c == intrinsic && builtin_species(cx.vm, c) => {}
        Some(c) => {
            let s = cx.get_prop(c, Atom::SYM_SPECIES, ctor)?;
            if !s.is_nullish() {
                if !cx.is_constructor(s) {
                    return Err(cx.vm.type_error("object.constructor[Symbol.species] is not a constructor"));
                }
                species = s;
            }
        }
        None if ctor.is_undefined() => {}
        None => return Err(cx.vm.type_error("object.constructor is not an object")),
    }
    let number = |v: &JsValue| v.as_number().unwrap_or(0.) as usize;
    if species.as_obj() == Some(intrinsic) {
        // Constructing the intrinsic has no effect script could see.
        let proto = cx.vm.realm.typed_protos[kind as usize];
        let out = match args {
            // The range is checked here: script ran since it was derived.
            [buffer, offset, len @ ..] => view_on(cx, proto, Some(kind), *buffer, number(offset), len.first().map(number))?,
            _ => cx.vm.new_typed(kind, proto, args.first().map_or(0, number))?,
        };
        cx.root(JsValue::from_obj(out));
        return Ok(out);
    }
    cx.root(species);
    let made = cx.construct(species, args, species)?;
    cx.root(made);
    let (out, made_kind, _, _, len) = if write { writable(cx, made)? } else { typed(cx, made)? };
    same_content(cx, made_kind, kind)?;
    if args.len() == 1 && len < number(&args[0]) {
        return Err(cx.vm.type_error("The constructed typed array is too short"));
    }
    Ok(out)
}
fn set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(t_obj) = t.as_obj().filter(|&o| matches!(cx.vm.heap.obj(o).kind, ObjectKind::TypedArray { .. })) else {
        return Err(cx.vm.type_error("Expected a typed array"));
    };
    if cx.vm.immutable_view(t_obj) {
        return Err(cx.vm.type_error("The typed array's buffer is immutable"));
    }
    let source = arg(a, 0);
    let offset_f = cx.to_integer(arg(a, 1))?;
    if offset_f < 0.0 {
        return Err(cx.vm.range_error("Invalid typed array offset"));
    }
    let (out, kind, b, base, len) = writable(cx, t)?;
    let offset = if offset_f.is_infinite() { usize::MAX } else { offset_f as usize };
    if source.as_obj().is_some_and(|o| matches!(cx.vm.heap.obj(o).kind, ObjectKind::TypedArray { .. })) {
        let obj = source.as_obj().unwrap();
        let (_, from, src_buf, byte_offset, n) = typed(cx, source)?;
        if offset > len || n > len - offset {
            return Err(cx.vm.range_error("Source does not fit in typed array"));
        }
        same_content(cx, from, kind)?;
        if src_buf == b && from == kind {
            let width = kind.elem_size();
            cx.vm.copy_buffer_within(b, byte_offset, n * width, base + offset * width);
            return Ok(JsValue::UNDEFINED);
        }
        if src_buf == b {
            cx.vm.check_alloc(n.saturating_mul(8))?;
            let mut values = Vec::with_capacity(n);
            for i in 0..n {
                cx.vm.tick()?;
                values.push(cx.vm.typed_load(obj, i).map_or(0, |(_, bits)| from.recode(bits, kind)))
            }
            for (i, bits) in values.into_iter().enumerate() {
                cx.vm.tick()?;
                cx.vm.typed_store(out, i + offset, bits)
            }
            return Ok(JsValue::UNDEFINED);
        }
        for i in 0..n {
            cx.vm.tick()?;
            cx.vm.typed_copy(obj, i, out, i + offset);
        }
        return Ok(JsValue::UNDEFINED);
    }
    let obj = cx.to_object(source)?;
    let source = cx.root(JsValue::from_obj(obj));
    let n = cx.length_of(source)?;
    if offset > len || n > len - offset {
        return Err(cx.vm.range_error("Source does not fit in typed array"));
    }
    for i in 0..n {
        cx.vm.tick()?;
        let v = cx.get_index(source, i)?;
        let bits = element_bits(cx, kind, v)?;
        cx.vm.typed_store(out, i + offset, bits)
    }
    Ok(JsValue::UNDEFINED)
}
fn sort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (o, kind, _, _, n) = writable(cx, t)?;
    let f = arg(a, 0);
    if !f.is_undefined() && !cx.vm.is_callable(f) {
        return Err(cx.vm.type_error("Expected a comparison function"));
    }
    cx.vm.check_alloc(n.saturating_mul(16))?;
    let mut vals = Vec::with_capacity(n);
    for i in 0..n {
        cx.vm.tick()?;
        let v = cx.vm.typed_get(o, i).unwrap_or(JsValue::ZERO);
        // A BigInt element is a heap value the comparator could collect.
        vals.push(if kind.is_bigint() { cx.root(v) } else { v })
    }
    super::array::merge_sort(cx, &mut vals, &mut |cx, a, b| {
        if f.is_undefined() {
            Ok(match (a.as_number(), b.as_number()) {
                (Some(x), Some(y)) => !x.is_nan() && (y.is_nan() || x.total_cmp(&y).is_lt()),
                _ => matches!((cx.vm.bigint_of(a), cx.vm.bigint_of(b)), (Some(x), Some(y)) if x.cmp(y).is_lt()),
            })
        } else {
            let r = cx.call(f, JsValue::UNDEFINED, &[a, b])?;
            Ok(cx.to_number(r)? < 0.)
        }
    })?;
    for (i, v) in vals.into_iter().enumerate() {
        cx.vm.tick()?;
        if let Some(bits) = cx.vm.typed_own_bits(o, v) {
            cx.vm.typed_store(o, i, bits);
        }
    }
    Ok(t)
}
/// A new array of `t`'s kind with `t`'s elements, rooted.
fn copy_of(cx: &mut JsContext, t: JsValue) -> JsResult<ObjId> {
    let (o, kind, _, _, len) = typed(cx, t)?;
    let out = cx.vm.new_typed(kind, cx.vm.realm.typed_protos[kind as usize], len)?;
    cx.root(JsValue::from_obj(out));
    for i in 0..len {
        cx.vm.tick()?;
        cx.vm.typed_copy(o, i, out, i);
    }
    Ok(out)
}
fn to_sorted(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let f = arg(a, 0);
    if !f.is_undefined() && !cx.vm.is_callable(f) {
        return Err(cx.vm.type_error("Expected a comparison function"));
    }
    let out = copy_of(cx, t)?;
    sort(cx, JsValue::from_obj(out), a)
}
fn to_reversed(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (o, kind, _, _, len) = typed(cx, t)?;
    let out = cx.vm.new_typed(kind, cx.vm.realm.typed_protos[kind as usize], len)?;
    for i in 0..len {
        cx.vm.tick()?;
        cx.vm.typed_copy(o, len - 1 - i, out, i);
    }
    Ok(JsValue::from_obj(out))
}
fn with(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (o, kind, buffer, _, len) = typed(cx, t)?;
    let relative = cx.to_integer(arg(a, 0))?;
    let at = if relative < 0. { relative + len as f64 } else { relative };
    let bits = element_bits(cx, kind, arg(a, 1))?;
    // The conversions ran script, which may have detached or shrunk the buffer.
    let now = match cx.vm.heap.obj(o).kind {
        ObjectKind::TypedArray { len, .. } if cx.vm.buffer_len(buffer).is_some() => len,
        _ => 0,
    };
    if !(0. ..now as f64).contains(&at) {
        return Err(cx.vm.range_error("Invalid typed array index"));
    }
    // The copy has the length the array had; an element the array lost
    // reads `undefined`, which no BigInt array takes.
    let out = cx.vm.new_typed(kind, cx.vm.realm.typed_protos[kind as usize], len)?;
    for i in 0..len {
        cx.vm.tick()?;
        if i == at as usize {
            cx.vm.typed_store(out, i, bits);
        } else if i < now {
            cx.vm.typed_copy(o, i, out, i);
        } else if kind.is_bigint() {
            return Err(cx.vm.type_error("Cannot convert undefined to a BigInt"));
        } else {
            cx.vm.typed_store(out, i, kind.bits_of(f64::NAN));
        }
    }
    Ok(JsValue::from_obj(out))
}
/// `%TypedArray%.prototype.fill(value, start, end)`: the value is converted
/// once, before the range; the array must still reach its buffer after.
fn fill(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (o, kind, _, _, len) = writable(cx, t)?;
    let bits = element_bits(cx, kind, arg(a, 0))?;
    let start = relative_index(cx, arg(a, 1), len, 0)?;
    let end = relative_index(cx, arg(a, 2), len, len)?;
    for i in start..end.min(typed(cx, t)?.4) {
        cx.vm.tick()?;
        cx.vm.typed_store(o, i, bits);
    }
    Ok(t)
}
/// `%TypedArray%.prototype.copyWithin(target, start, end)`: one move of
/// bytes, so every bit pattern survives. Elements the array lost while the
/// arguments were converted are neither read nor written.
fn copy_within(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (_, kind, _, _, len) = writable(cx, t)?;
    let to = relative_index(cx, arg(a, 0), len, 0)?;
    let from = relative_index(cx, arg(a, 1), len, 0)?;
    let end = relative_index(cx, arg(a, 2), len, len)?;
    let count = end.saturating_sub(from).min(len - to);
    if count > 0 {
        let (_, _, buffer, base, now) = typed(cx, t)?;
        let count = count.min(now.saturating_sub(from)).min(now.saturating_sub(to));
        let size = kind.elem_size();
        let (from, to) = (base + from * size, base + to * size);
        cx.vm.copy_buffer_within(buffer, from, count * size, to);
    }
    Ok(t)
}
/// `TypedArrayCreate`: `new ctor(len)`, which must give an attached typed
/// array of at least `len` elements.
fn create(cx: &mut JsContext, ctor: JsValue, len: usize) -> JsResult<ObjId> {
    if !cx.is_constructor(ctor) {
        return Err(cx.vm.type_error("Expected a typed array constructor"));
    }
    let made = cx.construct(ctor, &[JsValue::number(len as f64)], ctor)?;
    cx.root(made);
    let (o, _, _, _, n) = writable(cx, made)?;
    if n < len {
        return Err(cx.vm.type_error("The constructed typed array is too short"));
    }
    Ok(o)
}
fn from(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (source, map) = (arg(a, 0), arg(a, 1));
    if !cx.is_constructor(this) {
        return Err(cx.vm.type_error("Expected a typed array constructor"));
    }
    if !map.is_undefined() && !cx.vm.is_callable(map) {
        return Err(cx.vm.type_error("Expected a mapping function"));
    }
    let method = cx.get_v(source, Atom::SYM_ITERATOR)?;
    // An iterable's values are collected before the target exists; an
    // array-like's are read after, one by one.
    let list = if method.is_nullish() {
        let object = cx.to_object(source)?;
        cx.root(JsValue::from_obj(object))
    } else {
        let list = cx.vm.new_array(Vec::new());
        cx.root(JsValue::from_obj(list));
        super::iterator::consume(cx, source, method, |cx, v, _| cx.push_literal_item(list, v))?;
        JsValue::from_obj(list)
    };
    let len = cx.length_of(list)?;
    let target = create(cx, this, len)?;
    for i in 0..len {
        cx.vm.tick()?;
        let mut v = cx.get_index(list, i)?;
        if !map.is_undefined() {
            v = cx.call(map, arg(a, 2), &[v, JsValue::number(i as f64)])?;
        }
        cx.typed_set(target, Some(i), v)?;
    }
    Ok(JsValue::from_obj(target))
}
fn of(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = create(cx, this, a.len())?;
    for (i, v) in a.iter().enumerate() {
        cx.typed_set(target, Some(i), *v)?;
    }
    Ok(JsValue::from_obj(target))
}
/// The methods `%TypedArray%.prototype` takes from `Array.prototype`, with
/// their `length`.
const GENERICS: [(&str, u16); 19] = [
    ("reduce", 1), ("reduceRight", 1), ("join", 1), ("values", 0), ("keys", 0), ("entries", 0), ("at", 1),
    ("every", 1), ("some", 1), ("find", 1), ("findIndex", 1), ("findLast", 1), ("findLastIndex", 1), ("forEach", 1),
    ("includes", 1), ("indexOf", 1), ("lastIndexOf", 1), ("reverse", 0), ("toLocaleString", 0),
];
/// `ValidateTypedArray(this)`, then `Array.prototype`'s generic method `I`.
fn generic<const I: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    // The method reads the array's [[ArrayLength]], never its `length`.
    let validated = if GENERICS[I].0 == "reverse" { writable(cx, t)? } else { typed(cx, t)? };
    cx.vm.typed_length_once = Some(validated.0);
    let done = match super::array_iter::dense(cx, GENERICS[I].0, t, a) {
        Some(done) => done,
        None => cx.call(JsValue::from_obj(cx.vm.realm.typed_generics[I]), t, a),
    };
    cx.vm.typed_length_once = None;
    done
}
/// `get %TypedArray%.prototype[@@toStringTag]`
fn to_string_tag(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    match t.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::TypedArray { kind, .. }) => {
            let name = kind.name();
            Ok(cx.vm.new_string(name))
        }
        _ => Ok(JsValue::UNDEFINED),
    }
}
fn map_filter<const FILTER: bool>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (o, k, _, _, len) = typed(cx, t)?;
    let f = arg(a, 0);
    if !cx.vm.is_callable(f) {
        return Err(cx.vm.type_error("Expected a callback"));
    }
    let mut keep = Vec::new();
    let mut out = if FILTER { None } else { Some(typed_species_create(cx, o, k, &[JsValue::number(len as f64)])?) };
    for i in 0..len {
        cx.vm.tick()?;
        let loaded = cx.vm.typed_load(o, i);
        let value = loaded.map_or(JsValue::UNDEFINED, |(_, bits)| cx.vm.typed_value(k, bits));
        let r = cx.call(f, arg(a, 1), &[value, JsValue::number(i as f64), t])?;
        if let Some(o) = out {
            cx.typed_set(o, Some(i), r)?;
        } else if cx.vm.truthy(r) {
            cx.vm.check_alloc((keep.len() + 1) * 8)?;
            keep.push(loaded.map(|(_, bits)| bits))
        }
    }
    if FILTER {
        let o = typed_species_create(cx, o, k, &[JsValue::number(keep.len() as f64)])?;
        let same_kind = matches!(cx.vm.heap.obj(o).kind, ObjectKind::TypedArray { kind, .. } if kind == k);
        for (i, bits) in keep.into_iter().enumerate() {
            cx.vm.tick()?;
            match bits {
                Some(bits) if same_kind => cx.vm.typed_store(o, i, bits),
                // An element the callback's resize took away is `undefined`.
                bits => {
                    let value = bits.map_or(JsValue::UNDEFINED, |bits| cx.vm.typed_value(k, bits));
                    cx.typed_set(o, Some(i), value)?;
                }
            }
        }
        out = Some(o)
    }
    Ok(JsValue::from_obj(out.unwrap()))
}
pub(crate) fn install(vm: &mut Vm) {
    let tp = vm.new_object();
    // %TypedArray%: the constructors' shared, abstract parent. Not a global.
    let base = vm.new_native_fn("TypedArray", 0, |cx, _, _| Err(cx.vm.type_error("Abstract class TypedArray is not constructable")), true);
    vm.define_value(base, Atom::PROTOTYPE, JsValue::from_obj(tp), PropFlags::NONE);
    vm.define_value(tp, Atom::CONSTRUCTOR, JsValue::from_obj(base), PropFlags::HIDDEN);
    vm.realm.typed_array_ctor = base;
    methods(vm, base, &[("from", 1, from), ("of", 0, of)]);
    let species = vm.new_native_fn("get [Symbol.species]", 0, |_, this, _| Ok(this), false);
    vm.define_accessor(base, Atom::SYM_SPECIES, species, true, PropFlags(PropFlags::CONFIGURABLE));
    vm.realm.typed_species = species;
    getter(vm, tp, Atom::SYM_TO_STRING_TAG, "get [Symbol.toStringTag]", to_string_tag);
    for (name, f) in ["buffer", "byteOffset", "byteLength"].into_iter().zip([properties::<0, false> as NativeCallback, properties::<1, false>, properties::<2, false>]) {
        let key = vm.atoms.intern(name);
        getter(vm, tp, key, &format!("get {name}"), f);
    }
    getter(vm, tp, Atom::LENGTH, "get length", properties::<3, false>);
    methods(
        vm,
        tp,
        &[
            ("fill", 1, fill),
            ("copyWithin", 2, copy_within),
            ("subarray", 2, subarray::<false>),
            ("slice", 2, subarray::<true>),
            ("map", 1, map_filter::<false>),
            ("filter", 1, map_filter::<true>),
            ("sort", 1, sort),
            ("set", 1, set),
            ("toReversed", 0, to_reversed),
            ("toSorted", 1, to_sorted),
            ("with", 2, with),
        ],
    );
    let arr = vm.realm.array_proto;
    let own = |vm: &mut Vm, o: ObjId, name: &str| {
        let key = vm.atoms.intern(name);
        match vm.get_own(o, key) {
            Some((crate::object::SlotValue::Data(v), _)) => v,
            _ => JsValue::UNDEFINED,
        }
    };
    let wrappers: [NativeCallback; 19] = [
        generic::<0>, generic::<1>, generic::<2>, generic::<3>, generic::<4>, generic::<5>, generic::<6>,
        generic::<7>, generic::<8>, generic::<9>, generic::<10>, generic::<11>, generic::<12>, generic::<13>,
        generic::<14>, generic::<15>, generic::<16>, generic::<17>, generic::<18>,
    ];
    for (i, ((name, length), f)) in GENERICS.into_iter().zip(wrappers).enumerate() {
        if let Some(o) = own(vm, arr, name).as_obj() {
            vm.realm.typed_generics[i] = o;
        }
        methods(vm, tp, &[(name, length, f)]);
    }
    // `toString` is `Array.prototype`'s own function, and `@@iterator` is `values`.
    let to_string = own(vm, arr, "toString");
    vm.define_value(tp, Atom::TO_STRING, to_string, PropFlags::HIDDEN);
    let values = own(vm, tp, "values");
    vm.define_value(tp, Atom::SYM_ITERATOR, values, PropFlags::HIDDEN);
    let ctors: [NativeCallback; 12] = [
        typed_ctor::<0>,
        typed_ctor::<1>,
        typed_ctor::<2>,
        typed_ctor::<3>,
        typed_ctor::<4>,
        typed_ctor::<5>,
        typed_ctor::<6>,
        typed_ctor::<7>,
        typed_ctor::<8>,
        typed_ctor::<9>,
        typed_ctor::<10>,
        typed_ctor::<11>,
    ];
    for (k, f) in KINDS.into_iter().zip(ctors) {
        let proto = vm.alloc_object(Some(tp), ObjectKind::Ordinary);
        vm.realm.typed_protos[k as usize] = proto;
        let ctor = constructor(vm, k.name(), 3, f, proto);
        vm.realm.typed_ctors[k as usize] = ctor;
        vm.set_object_proto(ctor, Some(base));
        for o in [ctor, proto] {
            constant(vm, o, "BYTES_PER_ELEMENT", JsValue::number(k.elem_size() as f64));
        }
    }
}
