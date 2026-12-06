//! The 8-byte NaN-boxed `JsValue` and the arena ids it carries.

use std::fmt;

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

const CANON_NAN: u64 = 0x7FF8_0000_0000_0000;
const TAG_MASK: u64 = 0xFFF8_0000_0000_0000;
const TAG_BASE: u64 = 0xFFF8_0000_0000_0000;
const TAG_FULL: u64 = 0xFFFF_0000_0000_0000;

const TAG_INT32: u64 = 0xFFF9_0000_0000_0000;
const TAG_SPECIAL: u64 = 0xFFFA_0000_0000_0000;
const TAG_STR: u64 = 0xFFFB_0000_0000_0000;
const TAG_SYM: u64 = 0xFFFC_0000_0000_0000;
const TAG_BIGINT: u64 = 0xFFFD_0000_0000_0000;
const TAG_OBJ: u64 = 0xFFFE_0000_0000_0000;
const TAG_CATCH: u64 = 0xFFFF_0000_0000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObjId(pub u32);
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

    /// The number `n`, stored as an int32 when it is one (and not `-0`).
    #[inline]
    pub fn number(n: f64) -> Self {
        let i = n as i32;
        if i as f64 == n && (i != 0 || n.is_sign_positive()) {
            Self::from_i32(i)
        } else {
            Self::from_f64(n)
        }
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

    /// The VM's internal sentinel; scripts never see it.
    #[inline]
    pub const fn catch_marker(offset: u32) -> Self {
        Self(TAG_CATCH | offset as u64)
    }

    pub const fn private_key(key: Atom) -> Self {
        Self(TAG_CATCH | (1 << 32) | key.0 as u64)
    }

    pub const fn as_private_key(self) -> Option<Atom> {
        if self.tag() == TAG_CATCH && self.0 & (1 << 32) != 0 {
            Some(Atom(self.0 as u32))
        } else {
            None
        }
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

    #[inline]
    pub const fn is_f64(self) -> bool {
        (self.0 & TAG_MASK) != TAG_BASE
    }

    #[inline]
    pub const fn is_int(self) -> bool {
        self.tag() == TAG_INT32
    }

    #[inline]
    pub const fn is_number(self) -> bool {
        self.is_f64() || self.is_int()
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
        self.tag() == TAG_STR
    }

    #[inline]
    pub const fn is_symbol(self) -> bool {
        self.tag() == TAG_SYM
    }

    #[inline]
    pub const fn is_bigint(self) -> bool {
        self.tag() == TAG_BIGINT
    }

    #[inline]
    pub const fn is_object(self) -> bool {
        self.tag() == TAG_OBJ
    }

    #[inline]
    pub const fn is_catch_marker(self) -> bool {
        self.tag() == TAG_CATCH && self.0 & (1 << 32) == 0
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

impl fmt::Debug for JsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(n) = self.as_number() {
            write!(f, "{n}")
        } else if self.is_undefined() {
            write!(f, "undefined")
        } else if self.is_null() {
            write!(f, "null")
        } else if let Some(b) = self.as_bool() {
            write!(f, "{b}")
        } else if self.is_hole() {
            write!(f, "<hole>")
        } else if let Some(id) = self.as_str_id() {
            write!(f, "str#{}", id.0)
        } else if let Some(id) = self.as_sym() {
            write!(f, "sym#{}", id.0)
        } else if let Some(id) = self.as_bigint() {
            write!(f, "bigint#{}", id.0)
        } else if let Some(id) = self.as_obj() {
            write!(f, "obj#{}", id.0)
        } else {
            write!(f, "<internal {:#x}>", self.0)
        }
    }
}

/// `Number::toString(10)` (ECMA-262 §6.1.6.1.20): the shortest digits that
/// round-trip, laid out the way scripts expect.
pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{}", n as i64);
    }
    // Rust's `{:e}` prints the shortest round-trip digits: `d.ddde±x`.
    let sci = format!("{:e}", n.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let point = exp.parse::<i32>().unwrap_or(0) + 1; // the spec's `n`
    let mut out = String::new();
    if n < 0.0 {
        out.push('-');
    }
    if k <= point && point <= 21 {
        out.push_str(&digits);
        out.extend(std::iter::repeat('0').take((point - k) as usize));
    } else if 0 < point && point <= 21 {
        out.push_str(&digits[..point as usize]);
        out.push('.');
        out.push_str(&digits[point as usize..]);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat('0').take((-point) as usize));
        out.push_str(&digits);
    } else {
        let e = point - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if e < 0 { '-' } else { '+' });
        out.push_str(&e.abs().to_string());
    }
    out
}

/// `Number::toString(radix)` for a radix other than 10.
pub fn number_to_radix_string(n: f64, radix: u32) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let negative = n < 0.0;
    let n = n.abs();
    let mut int = n.trunc();
    let mut frac = n - int;
    let mut buf = Vec::new();
    if int == 0.0 {
        buf.push(b'0');
    }
    while int > 0.0 {
        let d = (int % radix as f64) as usize;
        buf.push(DIGITS[d]);
        int = (int / radix as f64).trunc();
    }
    if negative {
        buf.push(b'-');
    }
    buf.reverse();
    if frac > 0.0 {
        buf.push(b'.');
        // 52 bits of fraction is all a double holds.
        let mut left = 52;
        while frac > 0.0 && left > 0 {
            frac *= radix as f64;
            let d = frac.trunc();
            buf.push(DIGITS[d as usize]);
            frac -= d;
            left -= 1;
        }
    }
    String::from_utf8(buf).unwrap_or_default()
}

/// `StringToNumber` (ECMA-262 §7.1.4.1.1): whitespace is trimmed, the empty
/// string is `0`, anything unparsable is `NaN`.
pub fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    let radix_literal = |prefix: [&str; 2], radix: u32| -> Option<f64> {
        let rest = t.strip_prefix(prefix[0]).or_else(|| t.strip_prefix(prefix[1]))?;
        if rest.is_empty() {
            return Some(f64::NAN);
        }
        let mut v = 0.0f64;
        for c in rest.chars() {
            match c.to_digit(radix) {
                Some(d) => v = v * radix as f64 + d as f64,
                None => return Some(f64::NAN),
            }
        }
        Some(v)
    };
    if let Some(v) = radix_literal(["0x", "0X"], 16)
        .or_else(|| radix_literal(["0o", "0O"], 8))
        .or_else(|| radix_literal(["0b", "0B"], 2))
    {
        return v;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust's parser also takes "inf", "nan" and friends; scripts must not.
    if !t.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// WhiteSpace and LineTerminator code points (ECMA-262 §12.2, §12.3).
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{A}' | '\u{B}' | '\u{C}' | '\u{D}' | ' ' | '\u{A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}'
            | '\u{3000}' | '\u{FEFF}'
    )
}

/// `ToInt32` on a double (ECMA-262 §7.1.6).
#[inline]
pub fn f64_to_int32(n: f64) -> i32 {
    if n.is_finite() && n.abs() < 2147483648.0 {
        return n as i32;
    }
    if !n.is_finite() {
        return 0;
    }
    let m = n.trunc() % 4294967296.0;
    let m = if m < 0.0 { m + 4294967296.0 } else { m };
    m as u32 as i32
}

// ---- conversions (ECMA-262 §7.1) and comparisons (§7.2) ----

use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::ObjectKind;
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

impl Vm {
    /// `ToBoolean`
    pub fn truthy(&self, v: JsValue) -> bool {
        if let Some(i) = v.as_int() {
            i != 0
        } else if let Some(n) = v.as_number() {
            n != 0.0 && !n.is_nan()
        } else if let Some(s) = v.as_str_id() {
            !self.heap.str(s).is_empty()
        } else {
            v == JsValue::TRUE || v.is_object() || v.is_symbol() || self.bigint_of(v).is_some_and(|b| !b.is_zero())
        }
    }

    /// `===`
    pub fn strict_equals(&self, a: JsValue, b: JsValue) -> bool {
        if let (Some(x), Some(y)) = (a.as_number(), b.as_number()) {
            return x == y;
        }
        if a == b {
            return true;
        }
        if let (Some(x), Some(y)) = (a.as_bigint(), b.as_bigint()) {
            return self.heap.bigint(x) == self.heap.bigint(y);
        }
        match (a.as_str_id(), b.as_str_id()) {
            (Some(x), Some(y)) => self.heap.str(x) == self.heap.str(y),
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
        let mark = self.root_mark();
        self.root(v);
        let result = self.object_to_primitive(o, v, hint);
        self.root_reset(mark);
        result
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
        if let Some(s) = v.as_str_id() {
            Ok(self.vm.heap.str(s).clone())
        } else if let Some(n) = v.as_number() {
            Ok(Rc::from(number_to_string(n)))
        } else if v.is_undefined() {
            Ok(self.vm.atoms.to_rc(Atom::UNDEFINED))
        } else if v.is_null() {
            Ok(self.vm.atoms.to_rc(Atom::NULL))
        } else if let Some(b) = v.as_bool() {
            Ok(self.vm.atoms.to_rc(if b { Atom::TRUE } else { Atom::FALSE }))
        } else if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            self.to_string(p)
        } else if v.is_symbol() {
            Err(self.vm.type_error("Cannot convert a Symbol value to a string"))
        } else if v.is_bigint() {
            Ok(Rc::from(self.vm.bigint_to_string(v, 10)?))
        } else {
            Ok(Rc::from(""))
        }
    }

    /// `ToString` as a string value; a string is returned as it is.
    pub fn to_string_value(&mut self, v: JsValue) -> JsResult<JsValue> {
        if v.is_string() {
            return Ok(v);
        }
        let s = self.to_string(v)?;
        Ok(self.vm.new_string_rc(s))
    }

    /// `ToPropertyKey(v)` without interning absent string keys (still runs
    /// `ToPrimitive`/`ToString` side effects per spec).
    pub fn lookup_property_key(&mut self, v: JsValue) -> JsResult<Option<Atom>> {
        if let Some(key) = v.as_private_key() { return Ok(Some(key)); }
        if let Some(i) = v.as_int() {
            if let Some(a) = u32::try_from(i).ok().and_then(Atom::from_index) {
                return Ok(Some(a));
            }
        }
        if let Some(s) = v.as_str_id() {
            let vm = &*self.vm;
            return Ok(vm.atoms.lookup(vm.heap.str(s)));
        }
        if let Some(sym) = v.as_sym() {
            return Ok(Some(Atom(sym.0)));
        }
        if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            return self.lookup_property_key(p);
        }
        let s = self.to_string(v)?;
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
            return Ok(vm.atoms.intern_rc(vm.heap.str(s)));
        }
        if let Some(sym) = v.as_sym() {
            return Ok(Atom(sym.0));
        }
        if v.is_object() {
            let p = self.to_primitive(v, Hint::String)?;
            return self.to_property_key(p);
        }
        let s = self.to_string(v)?;
        Ok(self.vm.atoms.intern_rc(&s))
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
        if a.is_number() && b.is_number() || a.is_string() && b.is_string() || a.is_bigint() && b.is_bigint() {
            return Ok(self.vm.strict_equals(a, b));
        }
        if a.is_nullish() || b.is_nullish() {
            return Ok(a.is_nullish() && b.is_nullish());
        }
        if a.is_object() && b.is_object() || a.is_symbol() && b.is_symbol() || a.is_bool() && b.is_bool() {
            return Ok(a == b);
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
        let a = self.to_primitive(a, Hint::Default)?;
        self.vm.temp_roots.push(a);
        let b = self.to_primitive(b, Hint::Default);
        self.vm.temp_roots.pop();
        let b = b?;
        if a.is_string() || b.is_string() {
            let x = self.to_string(a)?;
            let y = self.to_string(b)?;
            self.vm.check_string_len(x.len() + y.len())?;
            let mut s = String::with_capacity(x.len() + y.len());
            s.push_str(&x);
            s.push_str(&y);
            return Ok(self.vm.new_string(&s));
        }
        if a.is_bigint() || b.is_bigint() {
            return self.binary_slow(crate::bytecode::Op::Add, a, b);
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
            let (x, y) = (self.vm.heap.str(x), self.vm.heap.str(y));
            // UTF-16 code unit order differs from UTF-8 byte order only for
            // code points above U+FFFF.
            let lt = if x.is_ascii() && y.is_ascii() { x < y } else { x.encode_utf16().lt(y.encode_utf16()) };
            return Ok(Some(lt));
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
        while let ObjectKind::BoundFn { target, .. } = self.vm.heap.obj(c).kind {
            self.vm.tick()?;
            c = target;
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
        self.with_roots(|cx| {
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
