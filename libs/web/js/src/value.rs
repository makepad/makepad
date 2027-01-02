//! The 8-byte NaN-boxed `JsValue` and the arena ids it carries.

#[path = "value_conv.rs"]
mod value_conv;
pub(crate) use value_conv::write_number_to_buf;
pub use value_conv::{decimal_prefix, f64_to_int32, is_js_whitespace, number_to_radix_string, number_to_string, string_to_number};

/// Compact 8-byte JavaScript value using negative quiet-NaN boxing.
///
/// - Any bit pattern with `(bits & TAG_MASK) != TAG_BASE` is an `f64`.
/// - Every NaN is canonicalised to `CANON_NAN` on construction, so a number
///   can never alias a tagged value.
/// - The negative quiet-NaN prefixes `0xFFF9..=0xFFFF` are the tags, each with
///   a 32-bit payload.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct JsValue(u64);

pub const CANON_NAN: u64 = 0x7FF8_0000_0000_0000;
/// Mantissa bits that are zero in every int32 as a double, and in few results that are none.
pub const FRACTION_BITS: u64 = (1 << 21) - 1;
pub const TAG_BASE: u64 = 0xFFF8_0000_0000_0000;
pub const TAG_FULL: u64 = 0xFFFF_0000_0000_0000;

pub const TAG_INT32: u64 = 0xFFF9_0000_0000_0000;
pub const TAG_SPECIAL: u64 = 0xFFFA_0000_0000_0000;
pub const TAG_STR: u64 = 0xFFFB_0000_0000_0000;
pub const TAG_SYM: u64 = 0xFFFC_0000_0000_0000;
pub const TAG_BIGINT: u64 = 0xFFFD_0000_0000_0000;
pub const TAG_OBJ: u64 = 0xFFFE_0000_0000_0000;
pub const TAG_CATCH: u64 = 0xFFFF_0000_0000_0000;

const CATCH_SUBTAG_MASK: u64 = 0xFFFF_0000_0000;
const CATCH_SUBTAG_CATCH: u64 = 0;
const CATCH_SUBTAG_PRIVATE: u64 = 1 << 32;
const CATCH_SUBTAG_ACCESSOR: u64 = 2 << 32;

const _: () = assert!(std::mem::size_of::<JsValue>() == 8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObjId(pub u32);
impl ObjId {
    pub const NONE: ObjId = ObjId(u32::MAX);
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StrId(pub u32);
/// A symbol: the index of its entry in the atom table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SymId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BigIntId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShapeId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UpvalueId(pub u32);
/// Index of a compiled `FunctionBytecode` in the heap's function arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FuncId(pub u32);
/// Index of an `AccessorPair` (`get`/`set`) in the heap's accessor arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AccessorId(pub u32);

impl JsValue {
    pub const UNDEFINED: JsValue = JsValue(TAG_SPECIAL);
    pub const NULL: JsValue = JsValue(TAG_SPECIAL | 1);
    pub const FALSE: JsValue = JsValue(TAG_SPECIAL | 2);
    pub const TRUE: JsValue = JsValue(TAG_SPECIAL | 3);
    /// Array hole and the temporal-dead-zone marker; never visible to scripts.
    pub const HOLE: JsValue = JsValue(TAG_SPECIAL | 4);
    pub const NAN: JsValue = JsValue(CANON_NAN);
    pub const ZERO: JsValue = JsValue(TAG_INT32);

    #[inline]
    pub fn from_f64(n: f64) -> Self {
        if n.is_nan() {
            Self(CANON_NAN)
        } else {
            Self(n.to_bits())
        }
    }

    #[inline]
    pub const fn from_i32(n: i32) -> Self {
        Self(TAG_INT32 | (n as u32 as u64))
    }

    #[inline]
    pub(crate) fn from_u32(n: u32) -> Self {
        if n <= i32::MAX as u32 { Self::from_i32(n as i32) } else { Self::from_f64(n as f64) }
    }

    /// The number `n`, stored as an int32 when it is one (and not `-0`).
    #[inline]
    pub fn number(n: f64) -> Self {
        if n.to_bits() & FRACTION_BITS != 0 {
            return Self::from_f64(n);
        }
        match Self::exact_int(n) {
            Some(i) => Self::from_i32(i),
            None => Self::from_f64(n),
        }
    }

    /// The sum holds an int32 in its low bits. Comparing the complete
    /// representation on the round trip rejects minus zero as well.
    #[inline]
    pub(crate) fn exact_int(n: f64) -> Option<i32> {
        let i = (n + 6_755_399_441_055_744.0).to_bits() as i32;
        ((i as f64).to_bits() == n.to_bits()).then_some(i)
    }

    #[inline]
    pub const fn from_bool(b: bool) -> Self {
        if b {
            Self::TRUE
        } else {
            Self::FALSE
        }
    }

    #[inline]
    pub const fn from_str_id(id: StrId) -> Self {
        Self(TAG_STR | id.0 as u64)
    }

    #[inline]
    pub const fn from_sym(id: SymId) -> Self {
        Self(TAG_SYM | id.0 as u64)
    }

    #[inline]
    pub const fn from_bigint(id: BigIntId) -> Self {
        Self(TAG_BIGINT | id.0 as u64)
    }

    #[inline]
    pub const fn from_obj(id: ObjId) -> Self {
        Self(TAG_OBJ | id.0 as u64)
    }

    /// Reconstructs a `JsValue` from raw NaN-boxed bits held by the JIT stack/frame.
    #[inline]
    pub const fn from_jit_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// The VM's internal sentinel; scripts never see it.
    #[inline]
    pub const fn catch_marker(offset: u32) -> Self {
        Self(TAG_CATCH | CATCH_SUBTAG_CATCH | offset as u64)
    }

    #[inline]
    pub const fn private_key(key: Atom) -> Self {
        Self(TAG_CATCH | CATCH_SUBTAG_PRIVATE | key.0 as u64)
    }

    #[inline]
    pub const fn as_private_key(self) -> Option<Atom> {
        if self.tag() == TAG_CATCH && (self.0 & CATCH_SUBTAG_MASK) == CATCH_SUBTAG_PRIVATE {
            Some(Atom(self.0 as u32))
        } else {
            None
        }
    }

    /// Internal property-slot sentinel referencing an `AccessorPair` in `GcHeap::accessors`.
    #[inline]
    pub const fn accessor(id: AccessorId) -> Self {
        Self(TAG_CATCH | CATCH_SUBTAG_ACCESSOR | id.0 as u64)
    }

    #[inline]
    pub const fn as_accessor(self) -> Option<AccessorId> {
        if self.tag() == TAG_CATCH && (self.0 & CATCH_SUBTAG_MASK) == CATCH_SUBTAG_ACCESSOR {
            Some(AccessorId(self.0 as u32))
        } else {
            None
        }
    }

    /// Single-branch check that BOTH operands are `TAG_INT32`.
    #[inline]
    pub const fn both_ints(a: JsValue, b: JsValue) -> Option<(i32, i32)> {
        let tag = (TAG_INT32 >> 32) as u32;
        if (((a.0 >> 32) as u32 ^ tag) | ((b.0 >> 32) as u32 ^ tag)) == 0 {
            Some((a.0 as u32 as i32, b.0 as u32 as i32))
        } else {
            None
        }
    }

    /// `===`, or None when it compares the contents of two strings or BigInts.
    #[inline(always)]
    pub(crate) fn strict_equals_plain(a: JsValue, b: JsValue) -> Option<bool> {
        if a.0 == b.0 {
            return Some(a.0 != CANON_NAN);
        }
        if let (Some(a), Some(b)) = (a.as_number(), b.as_number()) {
            return Some(a == b);
        }
        let by_value = a.tag() == b.tag() && (a.is_string() || a.is_bigint());
        (!by_value).then_some(false)
    }

    /// True for values carrying a GC-traced arena id or internal tag (`>= TAG_STR`).
    #[inline]
    pub const fn needs_gc_mark(self) -> bool {
        self.0 >= TAG_STR
    }

    #[inline]
    pub const fn bits(self) -> u64 {
        self.0
    }

    #[inline]
    const fn tag(self) -> u64 {
        self.0 & TAG_FULL
    }

    #[inline]
    const fn payload(self) -> u32 {
        self.0 as u32
    }

    /// Branchless single-compare check (all NaNs are canonicalized to `CANON_NAN < TAG_BASE`).
    #[inline]
    pub const fn is_f64(self) -> bool {
        self.0 < TAG_BASE
    }

    #[inline]
    pub const fn is_int(self) -> bool {
        self.0 >> 48 == TAG_INT32 >> 48
    }

    /// Branchless single-compare check for `f64` or `i32`.
    #[inline]
    pub const fn is_number(self) -> bool {
        self.0 < TAG_SPECIAL
    }

    #[inline]
    pub const fn is_undefined(self) -> bool {
        self.0 == Self::UNDEFINED.0
    }

    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == Self::NULL.0
    }

    #[inline]
    pub const fn is_nullish(self) -> bool {
        self.0 == Self::UNDEFINED.0 || self.0 == Self::NULL.0
    }

    #[inline]
    pub const fn is_hole(self) -> bool {
        self.0 == Self::HOLE.0
    }

    #[inline]
    pub const fn is_bool(self) -> bool {
        self.0 == Self::TRUE.0 || self.0 == Self::FALSE.0
    }

    #[inline]
    pub const fn is_string(self) -> bool {
        self.0 >> 48 == TAG_STR >> 48
    }

    #[inline]
    pub const fn is_symbol(self) -> bool {
        self.0 >> 48 == TAG_SYM >> 48
    }

    #[inline]
    pub const fn is_bigint(self) -> bool {
        self.0 >> 48 == TAG_BIGINT >> 48
    }

    #[inline]
    pub const fn is_object(self) -> bool {
        self.0 >> 48 == TAG_OBJ >> 48
    }

    #[inline]
    pub const fn is_catch_marker(self) -> bool {
        self.tag() == TAG_CATCH && (self.0 & CATCH_SUBTAG_MASK) == CATCH_SUBTAG_CATCH
    }

    #[inline]
    pub const fn as_int(self) -> Option<i32> {
        if self.is_int() {
            Some(self.payload() as i32)
        } else {
            None
        }
    }

    /// The numeric value of a number (int32 or double).
    #[inline]
    pub fn as_number(self) -> Option<f64> {
        if self.is_f64() {
            Some(f64::from_bits(self.0))
        } else if self.is_int() {
            Some(self.payload() as i32 as f64)
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_bool(self) -> Option<bool> {
        if self.0 == Self::TRUE.0 {
            Some(true)
        } else if self.0 == Self::FALSE.0 {
            Some(false)
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_str_id(self) -> Option<StrId> {
        if self.is_string() {
            Some(StrId(self.payload()))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_sym(self) -> Option<SymId> {
        if self.is_symbol() {
            Some(SymId(self.payload()))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_bigint(self) -> Option<BigIntId> {
        if self.is_bigint() {
            Some(BigIntId(self.payload()))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_obj(self) -> Option<ObjId> {
        if self.is_object() {
            Some(ObjId(self.payload()))
        } else {
            None
        }
    }
}

// ---- conversions (ECMA-262 §7.1) and comparisons (§7.2) ----

use crate::atom::{Atom, AtomTable};
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::object::ObjectKind;
use crate::js_string::{format_i32_buf, StrBuf};
use crate::vm::{JsContext, Vm};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    Default,
    Number,
    String,
}

/// Indices into the realm's `typeof` result strings.
pub const TYPEOF_NAMES: [&str; 8] =
    ["undefined", "object", "boolean", "number", "string", "symbol", "function", "bigint"];

impl JsValue {
    /// Resolve primitive keys without calling script, flattening ropes or
    /// interning. An uninterned string is a known miss.
    #[inline]
    pub(crate) fn lookup_key(self, heap: &GcHeap, atoms: &AtomTable) -> Option<Option<Atom>> {
        if let Some(s) = self.as_str_id() {
            if heap.str_entry(s).unflattened_rope(&heap.ropes, true).is_some() { return None; }
            return Some(atoms.lookup_js(heap.js_str(s)));
        }
        let atom = if let Some(i) = self.as_int() {
            Atom::from_index(i as u32)?
        } else if let Some(sym) = self.as_sym() {
            Atom(sym.0)
        } else {
            self.as_private_key()?
        };
        Some(Some(atom))
    }
}

impl Vm {
    // A plain constructor inherits the fixed Function.prototype @@hasInstance.
    // Always use its current prototype. Lazy prototypes and hooks take the full path.
    #[inline]
    fn plain_instance_prototype(&self, ctor: ObjId) -> Option<ObjId> {
        if self.native_depth >= crate::vm::MAX_NATIVE_DEPTH { return None; }
        let ctor = self.heap.objects.get(ctor.0)?;
        if !matches!(ctor.kind, ObjectKind::Closure { .. } | ObjectKind::NativeFn { .. })
            || self.native_stack_remaining() == 0
        {
            return None;
        }
        if ctor.shape() == self.realm.ctor_shape && ctor.proto() == Some(self.realm.function_proto) {
            return ctor.inline_slots[2].as_obj();
        }
        // Classes and native constructors can have static properties and
        // inherit from other constructors. A hook on any of them wins.
        let shape = self.heap.shapes.get(ctor.shape());
        let prototype = ctor.get_slot_raw(shape.find(Atom::PROTOTYPE)?).as_obj()?;
        let mut current = ctor;
        loop {
            if current.is_exotic() || self.heap.shapes.get(current.shape()).find(Atom::SYM_HAS_INSTANCE).is_some() {
                return None;
            }
            let parent = current.proto()?;
            if parent == self.realm.function_proto { return Some(prototype); }
            current = self.heap.obj(parent);
        }
    }

    /// An allocation-free prototype walk. Stop at a proxy before a trap
    /// could run, so the heap part of tick stays invariant throughout.
    /// On a miss leave all fuel and operands for the ordinary operation.
    #[inline(always)]
    pub fn plain_instance_of(&self, value: JsValue, target: JsValue, fuel: &mut u64) -> Option<bool> {
        let proto = self.plain_instance_prototype(target.as_obj()?)?;
        let Some(mut obj) = value.as_obj() else { return Some(false) };
        if self.atoms.unbilled_bytes != 0 || self.tick_heap_exceeded() { return None; }
        let mut left = *fuel;
        let found = loop {
            left = left.checked_sub(1)?;
            let object = self.heap.objects.get(obj.0)?;
            if matches!(object.kind, ObjectKind::Proxy { .. }) { return None; }
            let Some(next) = object.proto() else { break false };
            if next == proto { break true; }
            obj = next;
        };
        *fuel = left;
        Some(found)
    }

    /// `ToBoolean`
    pub fn truthy(&self, v: JsValue) -> bool {
        if let Some(i) = v.as_int() {
            i != 0
        } else if let Some(n) = v.as_number() {
            n != 0.0 && !n.is_nan()
        } else if let Some(s) = v.as_str_id() {
            !self.heap.str_entry(s).is_empty()
        } else if let Some(o) = v.as_obj() {
            !self.is_html_dda(o)
        } else {
            v == JsValue::TRUE || v.is_symbol() || self.bigint_of(v).is_some_and(|b| !b.is_zero())
        }
    }

    /// `==` of operands it compares without coercion; `None` when one needs
    /// `ToPrimitive` or `ToNumber` first.
    #[inline]
    pub fn loose_equals_plain(&self, a: JsValue, b: JsValue) -> Option<bool> {
        if a.is_nullish() || b.is_nullish() {
            let dda = |v: JsValue| v.as_obj().is_some_and(|o| self.is_html_dda(o));
            return Some((a.is_nullish() || dda(a)) && (b.is_nullish() || dda(b)));
        }
        if a.is_object() && b.is_object() || a.is_symbol() && b.is_symbol() || a.is_bool() && b.is_bool() {
            return Some(a == b);
        }
        if a.is_number() && b.is_number() || a.is_string() && b.is_string() || a.is_bigint() && b.is_bigint() {
            return Some(self.strict_equals(a, b));
        }
        None
    }

    /// `===`
    #[inline]
    pub fn strict_equals(&self, a: JsValue, b: JsValue) -> bool {
        JsValue::strict_equals_plain(a, b).unwrap_or_else(|| self.strict_equals_slow(a, b))
    }

    /// Generated comparisons have already selected two strings or two BigInts.
    #[inline]
    pub fn jit_equal_contents(&self, a: JsValue, b: JsValue) -> bool {
        use crate::js_string::JsString::Inline;
        if let (Some(x), Some(y)) = (a.as_str_id(), b.as_str_id()) {
            if let (Inline { byte_len: n, bytes: l, .. }, Inline { byte_len: m, bytes: r, .. }) =
                (self.heap.str_entry(x), self.heap.str_entry(y))
            {
                // Inline bytes are zero-padded and may contain trailing NULs.
                // A lossy UTF-8 match still needs the original surrogate units.
                if n != m || l != r { return false; }
                if self.heap.ill_formed.is_empty() { return true; }
            }
        }
        self.strict_equals_slow(a, b)
    }

    #[cold]
    #[inline(never)]
    fn strict_equals_slow(&self, a: JsValue, b: JsValue) -> bool {
        if let (Some(x), Some(y)) = (a.as_bigint(), b.as_bigint()) {
            return self.heap.bigint(x) == self.heap.bigint(y);
        }
        match (a.as_str_id(), b.as_str_id()) {
            (Some(x), Some(y)) => {
                if self.heap.str_entry(x).utf16_len() != self.heap.str_entry(y).utf16_len() {
                    return false;
                }
                if self.heap.is_ill_formed(x) || self.heap.is_ill_formed(y) {
                    return self.heap.js_str(x).eq_str(self.heap.js_str(y));
                }
                self.heap.str_bytes(x) == self.heap.str_bytes(y)
            }
            _ => false,
        }
    }

    /// `SameValue`: `Object.is`.
    pub fn same_value(&self, a: JsValue, b: JsValue) -> bool {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return (x == y && x.is_sign_negative() == y.is_sign_negative()) || (x.is_nan() && y.is_nan());
        }
        self.strict_equals(a, b)
    }

    /// `SameValueZero`: `Array.prototype.includes`.
    pub fn same_value_zero(&self, a: JsValue, b: JsValue) -> bool {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return x == y || (x.is_nan() && y.is_nan());
        }
        self.strict_equals(a, b)
    }

    /// Index into `TYPEOF_NAMES` of `typeof v`.
    pub fn typeof_index(&self, v: JsValue) -> usize {
        if v.is_undefined() || v.is_hole() {
            0
        } else if v.is_number() {
            3
        } else if v.is_string() {
            4
        } else if v.is_bool() {
            2
        } else if v.is_symbol() {
            5
        } else if v.is_bigint() {
            7
        } else if v.as_obj().is_some_and(|o| self.is_html_dda(o)) {
            0
        } else if self.is_callable(v) {
            6
        } else {
            1
        }
    }
}

impl JsContext<'_> {
    /// `ToPrimitive`
    pub fn to_primitive(&mut self, v: JsValue, hint: Hint) -> JsResult<JsValue> {
        let Some(o) = v.as_obj() else { return Ok(v) };
        self.with_temp_roots(|cx| {
            cx.root(v);
            cx.object_to_primitive(o, v, hint)
        })
    }

    fn object_to_primitive(&mut self, o: ObjId, v: JsValue, hint: Hint) -> JsResult<JsValue> {
        let exotic = self.get_prop(o, Atom::SYM_TO_PRIMITIVE, v)?;
        if !exotic.is_nullish() {
            let name = match hint {
                Hint::Default => "default",
                Hint::Number => "number",
                Hint::String => "string",
            };
            let arg = self.vm.new_string(name);
            let r = self.call(exotic, v, &[arg])?;
            if r.is_object() {
                return Err(self.vm.type_error("Cannot convert object to primitive value"));
            }
            return Ok(r);
        }
        self.ordinary_to_primitive(o,v,hint)
    }

    pub(crate) fn ordinary_to_primitive(&mut self, o: ObjId, v: JsValue, hint: Hint) -> JsResult<JsValue> {
        let order = if hint == Hint::String { [Atom::TO_STRING, Atom::VALUE_OF] } else { [Atom::VALUE_OF, Atom::TO_STRING] };
        for name in order {
            let f = self.get_prop(o, name, v)?;
            if self.vm.is_callable(f) {
                let r = self.call(f, v, &[])?;
                if !r.is_object() {
                    return Ok(r);
                }
            }
        }
        Err(self.vm.type_error("Cannot convert object to primitive value"))
    }

    /// `ToNumber`
    pub fn to_number(&mut self, v: JsValue) -> JsResult<f64> {
        if let Some(n) = v.as_number() {
            Ok(n)
        } else if let Some(s) = v.as_str_id() {
            Ok(string_to_number(self.vm.heap.str(s)))
        } else if v.is_undefined() {
            Ok(f64::NAN)
        } else if v.is_null() || v == JsValue::FALSE {
            Ok(0.0)
        } else if v == JsValue::TRUE {
            Ok(1.0)
        } else if v.is_object() {
            let p = self.to_primitive(v, Hint::Number)?;
            self.to_number(p)
        } else if v.is_symbol() {
            Err(self.vm.type_error("Cannot convert a Symbol value to a number"))
        } else {
            Err(self.vm.type_error("Cannot convert a BigInt value to a number"))
        }
    }

    /// `ToIntegerOrInfinity`
    pub fn to_integer(&mut self, v: JsValue) -> JsResult<f64> {
        let n = self.to_number(v)?;
        Ok(if n.is_nan() { 0.0 } else { n.trunc() + 0.0 })
    }

    pub fn to_int32(&mut self, v: JsValue) -> JsResult<i32> {
        match v.as_int() {
            Some(i) => Ok(i),
            None => Ok(f64_to_int32(self.to_number(v)?)),
        }
    }

    pub fn to_uint32(&mut self, v: JsValue) -> JsResult<u32> {
        Ok(self.to_int32(v)? as u32)
    }

    /// `ToString`
    pub fn to_string(&mut self, v: JsValue) -> JsResult<Rc<str>> {
        let atom = if v.is_undefined() {
            Atom::UNDEFINED
        } else if v.is_null() {
            Atom::NULL
        } else if let Some(b) = v.as_bool() {
            if b { Atom::TRUE } else { Atom::FALSE }
        } else {
            return self.to_str_buf(v).map(Rc::from);
        };
        Ok(self.vm.atoms.to_rc(atom))
    }

    /// `ToString` without an allocation of its own for a string of any
    /// length, or for any other value whose text fits inline.
    pub fn to_str_buf(&mut self, v: JsValue) -> JsResult<StrBuf> {
        if let Some(s) = v.as_str_id() {
            Ok(self.vm.heap.str_buf(s))
        } else if let Some(i) = v.as_int() {
            Ok(StrBuf::from(format_i32_buf(i, &mut [0; 16])))
        } else if let Some(n) = v.as_number() {
            Ok(StrBuf::from_number(n))
        } else if v.is_undefined() {
            Ok(StrBuf::from("undefined"))
        } else if v.is_null() {
            Ok(StrBuf::from("null"))
        } else if let Some(b) = v.as_bool() {
            Ok(StrBuf::from(if b { "true" } else { "false" }))
        } else if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            self.to_str_buf(p)
        } else if v.is_symbol() {
            Err(self.vm.type_error("Cannot convert a Symbol value to a string"))
        } else if v.is_bigint() {
            Ok(StrBuf::from(self.vm.bigint_to_string(v, 10)?.as_str()))
        } else {
            Ok(StrBuf::from(""))
        }
    }

    /// `ToString` as a string value; a string is returned as it is.
    pub fn to_string_value(&mut self, v: JsValue) -> JsResult<JsValue> {
        if v.is_string() {
            return Ok(v);
        }
        if let Some(i) = v.as_int() {
            return Ok(JsValue::from_str_id(self.vm.int_to_str_id(i)));
        }
        if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            return self.to_string_value(p);
        }
        Ok(match self.to_str_buf(v)? {
            StrBuf::Shared(text) => self.vm.new_string_rc(text),
            short => self.vm.new_string(&short),
        })
    }

    /// `ToPropertyKey(v)` without interning absent string keys (still runs
    /// `ToPrimitive`/`ToString` side effects per spec).
    pub fn lookup_property_key(&mut self, v: JsValue) -> JsResult<Option<Atom>> {
        if let Some(key) = v.lookup_key(&self.vm.heap, &self.vm.atoms) { return Ok(key); }
        if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            return self.lookup_property_key(p);
        }
        let s = self.to_str_buf(v)?;
        Ok(self.vm.atoms.lookup(&s))
    }

    /// `ToPropertyKey`
    pub fn to_property_key(&mut self, v: JsValue) -> JsResult<Atom> {
        if let Some(key) = v.as_private_key() { return Ok(key); }
        if let Some(i) = v.as_int() {
            if let Some(a) = u32::try_from(i).ok().and_then(Atom::from_index) {
                return Ok(a);
            }
        }
        if let Some(s) = v.as_str_id() {
            let vm = &mut *self.vm;
            return Ok(match vm.heap.ill_formed.get(&s.0) {
                Some(u) => vm.atoms.intern_utf16(u),
                None => vm.atoms.intern(vm.heap.str(s)),
            });
        }
        if let Some(sym) = v.as_sym() {
            return Ok(Atom(sym.0));
        }
        if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            return self.to_property_key(p);
        }
        let s = self.to_str_buf(v)?;
        Ok(self.vm.atoms.intern(&s))
    }

    /// `ToObject`
    pub fn to_object(&mut self, v: JsValue) -> JsResult<ObjId> {
        if let Some(o) = v.as_obj() {
            return Ok(o);
        }
        match self.vm.proto_of_primitive(v) {
            Some(proto) => Ok(self.vm.alloc_object(Some(proto), ObjectKind::BoxedPrimitive(v))),
            None => Err(self.vm.type_error("Cannot convert undefined or null to object")),
        }
    }

    /// `==` (ECMA-262 §7.2.14)
    pub fn loose_equals(&mut self, a: JsValue, b: JsValue) -> JsResult<bool> {
        if let Some(eq) = self.vm.loose_equals_plain(a, b) {
            return Ok(eq);
        }
        if a.is_object() {
            let p = self.to_primitive(a, Hint::Default)?;
            return self.loose_equals(p, b);
        }
        if b.is_object() {
            let p = self.to_primitive(b, Hint::Default)?;
            return self.loose_equals(a, p);
        }
        if a.is_bigint() || b.is_bigint() {
            return self.bigint_loose_equals(a, b);
        }
        if a.is_symbol() || b.is_symbol() {
            return Ok(false);
        }
        // Number, string and boolean operands of different types compare as
        // numbers.
        Ok(self.to_number(a)? == self.to_number(b)?)
    }

    /// `a + b` when the operands are not both int32.
    pub fn add_slow(&mut self, a: JsValue, b: JsValue) -> JsResult<JsValue> {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return Ok(JsValue::number(x + y));
        }
        if let Some((x, y)) = self.vm.plain_strings(a, b) {
            return self.vm.concat_str_ids(x, y);
        }
        let a = self.to_primitive(a, Hint::Default)?;
        self.vm.temp_roots.push(a);
        let b = self.to_primitive(b, Hint::Default);
        self.vm.temp_roots.pop();
        let b = b?;
        if a.is_string() || b.is_string() {
            self.vm.temp_roots.push(b);
            let x = self.to_str_id(a);
            self.vm.temp_roots.pop();
            let x = x?;
            self.vm.temp_roots.push(JsValue::from_str_id(x));
            let y = self.to_str_id(b);
            self.vm.temp_roots.pop();
            let y = y?;
            return self.vm.concat_str_ids(x, y);
        }
        if a.is_bigint() || b.is_bigint() {
            return self.binary_slow(crate::reg_bytecode::Opcode::Add, a, b);
        }
        Ok(JsValue::number(self.to_number(a)? + self.to_number(b)?))
    }

    /// `a < b` (`IsLessThan`); `None` when a NaN makes it undefined.
    pub fn less_than(&mut self, a: JsValue, b: JsValue, left_first: bool) -> JsResult<Option<bool>> {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return Ok(x.partial_cmp(&y).map(|o| o.is_lt()));
        }
        let (pa, pb);
        if left_first {
            pa = self.to_primitive(a, Hint::Number)?;
            self.vm.temp_roots.push(pa);
            let r = self.to_primitive(b, Hint::Number);
            self.vm.temp_roots.pop();
            pb = r?;
        } else {
            pb = self.to_primitive(b, Hint::Number)?;
            self.vm.temp_roots.push(pb);
            let r = self.to_primitive(a, Hint::Number);
            self.vm.temp_roots.pop();
            pa = r?;
        }
        if let (Some(x), Some(y)) = (pa.as_str_id(), pb.as_str_id()) {
            return Ok(Some(self.vm.js_str(x).cmp_utf16(self.vm.js_str(y)).is_lt()));
        }
        if pa.is_bigint() || pb.is_bigint() {
            return self.bigint_less_than(pa, pb);
        }
        let x = self.to_number(pa)?;
        let y = self.to_number(pb)?;
        Ok(x.partial_cmp(&y).map(|o| o.is_lt()))
    }

    /// `v instanceof target`
    pub fn instance_of(&mut self, v: JsValue, target: JsValue) -> JsResult<bool> {
        let Some(t) = target.as_obj() else {
            return Err(self.vm.type_error("Right-hand side of 'instanceof' is not callable"));
        };
        let mut fuel = self.vm.fuel;
        if let Some(result) = self.vm.plain_instance_of(v, target, &mut fuel) {
            self.vm.fuel = fuel;
            return Ok(result);
        }
        let method = self.get_prop(t, Atom::SYM_HAS_INSTANCE, target)?;
        if !method.is_nullish() {
            let r = self.call(method, target, &[v])?;
            return Ok(self.vm.truthy(r));
        }
        if !self.vm.is_callable(target) {
            return Err(self.vm.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        self.ordinary_has_instance(target, v)
    }

    /// `OrdinaryHasInstance`
    pub fn ordinary_has_instance(&mut self, ctor: JsValue, v: JsValue) -> JsResult<bool> {
        let Some(mut c) = ctor.as_obj() else { return Ok(false) };
        if !self.vm.is_callable(ctor) { return Ok(false); }
        while let ObjectKind::BoundFn(b) = &self.vm.heap.obj(c).kind {
            c = b.target;
            self.vm.tick()?;
            let target = JsValue::from_obj(c);
            let method = self.get_prop(c, Atom::SYM_HAS_INSTANCE, target)?;
            if !method.is_nullish() {
                // Tail-call the intrinsic iteratively through long chains of bound functions.
                let intrinsic = self.vm.get_own(self.vm.realm.function_proto, Atom::SYM_HAS_INSTANCE);
                if !matches!(intrinsic, Some((crate::object::SlotValue::Data(f), _)) if f == method) {
                    let result = self.call(method, target, &[v])?;
                    return Ok(self.vm.truthy(result));
                }
            }
        }
        let Some(o) = v.as_obj() else { return Ok(false) };
        let proto = self.get_prop(c, Atom::PROTOTYPE, JsValue::from_obj(c))?;
        let Some(proto) = proto.as_obj() else {
            return Err(self.vm.type_error("Function has non-object prototype in instanceof check"));
        };
        self.prototype_chain_contains(o, proto)
    }

    pub(crate) fn prototype_chain_contains(&mut self, mut o: ObjId, proto: ObjId) -> JsResult<bool> {
        self.with_temp_roots(|cx| {
            cx.root(JsValue::from_obj(proto));
            loop {
                cx.vm.tick()?;
                let mark = cx.root_mark();
                cx.root(JsValue::from_obj(o));
                let next = cx.mop_get_proto(o)?;
                cx.root_reset(mark);
                let Some(p) = next else { return Ok(false) };
                if p == proto { return Ok(true); }
                o = p;
            }
        })
    }
}
