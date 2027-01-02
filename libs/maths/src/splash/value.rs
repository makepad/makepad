//! Terms as values of the VM and back.
//!
//! A term is an object whose prototype has the methods of terms, with the [`Expr`] in a handle: the VM asks the host for the
//! arithmetic of objects, and an object of a function's kind can be called. Numbers, texts, lists and objects cross as what
//! they are in each world.

use super::Shared;
use crate::expr::collections::pack;
use crate::expr::{Expr, SymId};
use crate::num::{BigInt, BigRat};
use crate::syntax::names;
use makepad_script::*;
use std::rc::Rc;

/// What the handle in a term's object holds.
pub(super) struct ExprCell {
    pub expr: Expr,
    pub shared: Rc<Shared>,
}

impl ScriptHandleGc for ExprCell {
    fn gc(&mut self) {}

    fn debug_fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.expr)
    }
}

/// The whole numbers a double counts exactly.
const WHOLE: f64 = 9_007_199_254_740_992.0;

/// Lists longer than this are data: their decimals stay doubles.
const DATA: usize = 64;

/// The number a double was written as: a whole number, a short decimal, a fraction such as `1/3`. None for one that a
/// computation or a measurement made.
pub fn exact(x: f64) -> Option<Expr> {
    if x.fract() == 0.0 && x.abs() <= WHOLE {
        return Some(Expr::int(x as i64));
    }
    if !(1e-12..1e15).contains(&x.abs()) {
        return None;
    }
    // Thirteen digits before a point leave a decimal no fraction. Most measurements end here, without their digits written out.
    let whole = x.abs() * 10f64.powi(12 - x.abs().log10().floor() as i32);
    let is_decimal = (whole - whole.round()).abs() < 0.02;
    let text = if is_decimal { format!("{x}") } else { String::new() };
    if is_decimal && text.bytes().filter(u8::is_ascii_digit).count() <= 13 {
        return BigRat::parse_decimal(&text).ok().map(Expr::rat);
    }
    // The first convergents of its continued fraction.
    let (mut h, mut k, mut rest) = ((1i64, x.floor() as i64), (0i64, 1i64), x);
    if x.abs() > 1e6 {
        return None;
    }
    for _ in 0..12 {
        if h.1 as f64 / k.1 as f64 == x {
            return Some(Expr::ratio(h.1, k.1));
        }
        rest = 1.0 / (rest - rest.floor());
        if !rest.is_finite() {
            return None;
        }
        let a = rest.floor() as i64;
        let (n, d) = (a.checked_mul(h.1)?.checked_add(h.0)?, a.checked_mul(k.1)?.checked_add(k.0)?);
        if d > 1000 {
            return None;
        }
        (h, k) = ((h.1, n), (k.1, d));
    }
    None
}

/// A term a value holds, if it is one.
pub(super) fn cell(heap: &ScriptHeap, v: ScriptValue) -> Option<&ExprCell> {
    cell_of(heap, v.as_object()?)
}

pub(super) fn cell_of(heap: &ScriptHeap, o: ScriptObject) -> Option<&ExprCell> {
    // Its own: a function closes over the library's.
    let handle = heap.object_own_value(o, &id!(maths_term).into())?.as_handle()?;
    heap.handle_ref::<ExprCell>(handle)
}

/// A range as the VM makes it: from, to, step, and whether the end belongs to it.
pub(super) fn plain_range(heap: &ScriptHeap, shared: &Shared, v: ScriptValue) -> Option<(f64, f64, Option<f64>, bool)> {
    let o = v.as_object()?;
    if heap.proto(o).as_object() != shared.range_proto.get() {
        return None;
    }
    let field = |key: LiveId| heap.value(o, key.into(), NoTrap);
    Some((field(id!(start)).as_number()?, field(id!(end)).as_number()?, field(id!(step)).as_number(), field(id!(inclusive)).as_bool().unwrap_or(false)))
}

/// Whether a value is a function a program wrote or the library has, not a term that can be called.
pub(super) fn is_function(heap: &ScriptHeap, v: ScriptValue) -> bool {
    v.as_object().is_some_and(|o| heap.is_fn(o) && cell_of(heap, o).is_none())
}

pub(super) fn array_values(heap: &ScriptHeap, a: ScriptArray) -> Vec<ScriptValue> {
    (0..heap.array_len(a)).map(|i| heap.array_index(a, i, NoTrap)).collect()
}

/// The doubles of a list that has nothing else.
fn doubles(heap: &ScriptHeap, a: ScriptArray) -> Option<Vec<f64>> {
    (0..heap.array_len(a)).map(|i| heap.array_index(a, i, NoTrap).as_number()).collect()
}

/// The name of an object's field.
pub(super) fn key_text(heap: &ScriptHeap, key: ScriptValue) -> Option<String> {
    match key.as_id() {
        Some(id) => id.as_string(|s| s.map(str::to_string)),
        None => heap.string_with(key, |_, s| s.to_string()),
    }
}

/// The fields of an object in the order they were written.
pub(super) fn fields(heap: &ScriptHeap, o: ScriptObject) -> Vec<(String, ScriptValue)> {
    heap.map_entries_ordered(o).iter().filter_map(|e| Some((key_text(heap, e.key)?, e.value))).collect()
}

/// The term a value is. A function has none here: [`super::Vm::argument`] traces it.
pub(super) fn to_expr(heap: &ScriptHeap, shared: &Shared, v: ScriptValue) -> Result<Expr, String> {
    if let Some(x) = v.as_number() {
        if !x.is_finite() && !shared.sampling.get() {
            return Err("this has no finite value: a division by 0, or a number too large".into());
        }
        // What is shown is the number the program has: 0.25, not 1/4.
        let keeps = shared.sampling.get() || shared.showing.get() && x.fract() != 0.0;
        return Ok(if keeps { Expr::Real(x) } else { exact(x).unwrap_or(Expr::Real(x)) });
    }
    if let Some(c) = cell(heap, v) {
        return Ok(c.expr.clone());
    }
    if let Some(b) = v.as_bool() {
        return Ok(Expr::Bool(b));
    }
    if v.is_nil() {
        return Ok(Expr::sym("Null"));
    }
    if let Some(text) = heap.string_with(v, |_, s| Expr::string(s)) {
        return Ok(text);
    }
    if let Some(c) = v.as_color() {
        let part = |shift: u32| Expr::Real(f64::from(c >> shift & 255) / 255.0);
        return Ok(Expr::call("RGBColor", if c & 255 == 255 { vec![part(24), part(16), part(8)] } else { vec![part(24), part(16), part(8), part(0)] }));
    }
    if let Some(a) = v.as_array() {
        if let Some(all) = doubles(heap, a).filter(|_| heap.array_len(a) > 0) {
            if shared.showing.get() && all.len() <= DATA {
                return Ok(Expr::list(all.iter().map(|x| exact(*x).filter(|e| matches!(e, Expr::Int(_))).unwrap_or(Expr::Real(*x))).collect::<Vec<_>>()));
            }
            if shared.sampling.get() {
                return Ok(Expr::vector(all));
            }
            if all.len() > DATA {
                // Tables of whole numbers stay whole, in one allocation.
                let is_whole = all.iter().all(|x| x.fract() == 0.0 && x.abs() <= WHOLE);
                return Ok(if is_whole { Expr::PackedI64([all.len()].into(), all.iter().map(|x| *x as i64).collect()) } else { Expr::vector(all) });
            }
            return Ok(all.iter().map(|x| exact(*x)).collect::<Option<Vec<_>>>().map_or_else(|| Expr::vector(all), Expr::list));
        }
        return Ok(pack(array_values(heap, a).into_iter().map(|v| to_expr(heap, shared, v)).collect::<Result<_, _>>()?));
    }
    if let Some((a, b, step, inclusive)) = plain_range(heap, shared, v) {
        return Ok(range_term(exact(a).unwrap_or(Expr::Real(a)), exact(b).unwrap_or(Expr::Real(b)), step.and_then(exact), inclusive));
    }
    if is_function(heap, v) {
        return Err("a function is no value here".into());
    }
    if let Some(o) = v.as_object() {
        let pairs = fields(heap, o).into_iter().map(|(k, v)| Ok((Expr::string(&k), to_expr(heap, shared, v)?))).collect::<Result<Vec<_>, String>>()?;
        return Ok(Expr::Assoc(pairs.into()));
    }
    if let Some(name) = v.as_id() {
        return Ok(name.as_string(|s| Expr::sym(&names::symbol(s.unwrap_or("?")))));
    }
    Err("this value has no meaning in a formula".into())
}

/// `a..b` with ends that are no plain numbers.
pub(super) fn range_term(a: Expr, b: Expr, step: Option<Expr>, inclusive: bool) -> Expr {
    let mut args = vec![a, b];
    args.extend(step);
    Expr::call(if inclusive { "SpanTo" } else { "Span" }, args)
}

/// Puts a term into an object, whatever it is: what arithmetic on terms gives, so that exact stays exact.
pub(super) fn term(heap: &mut ScriptHeap, shared: &Rc<Shared>, e: Expr) -> ScriptValue {
    let Some((ty, proto, call)) = shared.kind.get() else { return NIL };
    let handle = heap.new_handle(ty, Box::new(ExprCell { expr: e, shared: shared.clone() }));
    let o = heap.new_with_proto(proto.into());
    heap.set_value_def(o, id!(maths_term).into(), ScriptValue::from_handle(handle));
    heap.set_fn(o, call);
    o.into()
}

/// A term as the value a program works with: numbers, texts and lists as the VM's own, all else as a term.
pub(super) fn from_expr(heap: &mut ScriptHeap, shared: &Rc<Shared>, e: Expr) -> ScriptValue {
    match &e {
        Expr::Int(n) => match n.to_i64().filter(|n| n.unsigned_abs() <= WHOLE as u64) {
            Some(n) => ScriptValue::from_f64(n as f64),
            None => term(heap, shared, e),
        },
        // The VM's own infinity is what a division by 0 leaves.
        Expr::Real(x) if !x.is_finite() && !shared.sampling.get() => {
            let name = if x.is_nan() { "Indeterminate" } else { "Infinity" };
            let e = Expr::sym(name);
            term(heap, shared, if *x == f64::NEG_INFINITY { Expr::call("Times", [Expr::int(-1), e]) } else { e })
        }
        Expr::Real(x) => ScriptValue::from_f64(*x),
        Expr::Bool(b) => ScriptValue::from_bool(*b),
        Expr::Str(s) => heap.new_string_from_str(s),
        Expr::Sym(s) if s.name() == "Null" => NIL,
        Expr::Assoc(pairs) => {
            let o = heap.new_object();
            for (k, v) in pairs.iter() {
                let v = from_expr(heap, shared, v.clone());
                let k = match k {
                    Expr::Str(s) => s.to_string(),
                    other => other.to_string(),
                };
                heap.set_value_def(o, LiveId::from_str_with_lut(&k).unwrap_or(LiveId::from_str(&k)).into(), v);
            }
            o.into()
        }
        Expr::PackedI64(shape, all) if all.iter().all(|n| n.unsigned_abs() <= WHOLE as u64) => table(heap, shape, all, |n| n as f64),
        Expr::PackedF64(shape, all) if shared.sampling.get() || all.iter().all(|x| x.is_finite()) => table(heap, shape, all, |x| x),
        _ => match (e.items(), e.args_of("Rule")) {
            (Some(items), _) => array(heap, shared, items.iter().cloned()),
            // A pair: an edge and its ends, a label and its weight.
            (None, Some([a, b])) => array(heap, shared, [a.clone(), b.clone()]),
            _ => term(heap, shared, e),
        },
    }
}

/// The nested lists of a packed one.
fn table<T: Copy>(heap: &mut ScriptHeap, shape: &[usize], all: &[T], number: impl Fn(T) -> f64 + Copy) -> ScriptValue {
    let a = heap.new_array();
    let (len, inner) = shape.split_first().map_or((0, shape), |(n, inner)| (*n, inner));
    let size: usize = inner.iter().product();
    for i in 0..len {
        let v = if inner.is_empty() { ScriptValue::from_f64(number(all[i])) } else { table(heap, inner, &all[i * size..][..size], number) };
        heap.array_push(a, v, NoTrap);
    }
    a.into()
}

pub(super) fn array(heap: &mut ScriptHeap, shared: &Rc<Shared>, items: impl IntoIterator<Item = Expr>) -> ScriptValue {
    let a = heap.new_array();
    for item in items {
        let v = from_expr(heap, shared, item);
        heap.array_push(a, v, NoTrap);
    }
    a.into()
}

/// The digits of a whole number as a term.
pub(super) fn whole(text: &str) -> Option<Expr> {
    BigInt::from_str_radix(text, 10).ok().map(Expr::Int)
}

/// A symbol for a name of the reader's.
pub(super) fn symbol(name: &str) -> SymId {
    SymId::new(&names::symbol(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_double_is_the_number_it_was_written_as() {
        for (x, text) in [(3.0, "3"), (0.1, "1/10"), (1.0 / 3.0, "1/3"), (-22.0 / 7.0, "-22/7"), (2.5e-3, "1/400"), (0.000001234567, "1234567/1000000000000"), (999999999.9999, "9999999999999/10000"), (100000.01, "10000001/100")] {
            assert_eq!(exact(x).unwrap().to_string(), text);
        }
        for x in [0.1 + 0.2, std::f64::consts::PI, 1234.567890123456, 2f64.sqrt(), f64::NAN, f64::INFINITY] {
            assert_eq!(exact(x), None);
        }
    }
}
