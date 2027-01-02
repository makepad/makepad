use crate::graphics::Graphic;
use crate::num::{BigInt, BigRat, Cx, Interval, Quantity, ScalarVal};
use crate::syntax::printer;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// An interned name: equal names are one address, so comparing symbols never reads their text.
#[derive(Clone, Copy)]
pub struct SymId(&'static str);

impl SymId {
    /// The symbol called `name`. Its text lives as long as the program.
    pub fn new(name: &str) -> SymId {
        static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
        thread_local! {
            static SEEN: std::cell::RefCell<HashSet<&'static str>> = std::cell::RefCell::new(HashSet::new());
        }
        // Each thread asks the shared table once per name.
        if let Some(known) = SEEN.with(|s| s.borrow().get(name).copied()) {
            return SymId(known);
        }
        let mut names = NAMES.get_or_init(Default::default).lock().unwrap_or_else(PoisonError::into_inner);
        let known = names.get(name).copied().unwrap_or_else(|| {
            let kept: &'static str = Box::leak(name.into());
            names.insert(kept);
            kept
        });
        drop(names);
        SEEN.with(|s| s.borrow_mut().insert(known));
        SymId(known)
    }

    #[inline]
    pub fn name(self) -> &'static str {
        self.0
    }
}

impl PartialEq for SymId {
    fn eq(&self, o: &Self) -> bool {
        std::ptr::eq(self.0, o.0)
    }
}
impl Eq for SymId {}
impl Hash for SymId {
    fn hash<H: Hasher>(&self, h: &mut H) {
        (self.0.as_ptr() as usize).hash(h);
    }
}
impl PartialOrd for SymId {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for SymId {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.cmp(o.0)
    }
}
impl fmt::Debug for SymId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Rows of values under named columns (`Dataset`).
#[derive(Clone, Debug, PartialEq)]
pub struct TableData {
    pub columns: Vec<Arc<str>>,
    pub rows: Vec<Vec<Expr>>,
}

/// A term: an atom, or a head applied to arguments. Lists, rules, pictures and definitions are all
/// `head[args...]`, so one set of tools (patterns, rules, `Map`) works on everything.
///
/// The packed arrays are lists of numbers in one allocation: they equal, print and match as the `List` they stand for.
#[derive(Clone)]
pub enum Expr {
    Int(BigInt),
    /// Never an integer: [`Expr::rat`] makes those `Int`.
    Rat(Box<BigRat>),
    Real(f64),
    Complex(f64, f64),
    Interval(Interval),
    Quantity(Box<Quantity>),
    Bool(bool),
    Str(Arc<str>),
    Sym(SymId),
    Call(Box<Expr>, Arc<[Expr]>),
    /// Shape, then the values in row-major order.
    PackedF64(Arc<[usize]>, Arc<[f64]>),
    PackedC64(Arc<[usize]>, Arc<[(f64, f64)]>),
    PackedI64(Arc<[usize]>, Arc<[i64]>),
    Assoc(Arc<[(Expr, Expr)]>),
    Table(Arc<TableData>),
    Graphic(Arc<Graphic>),
}

const _: () = assert!(std::mem::size_of::<Expr>() <= 40);

impl Expr {
    pub fn int(n: i64) -> Expr {
        Expr::Int(BigInt::from_i64(n))
    }

    pub fn rat(r: BigRat) -> Expr {
        if r.is_integer() { Expr::Int(r.num().clone()) } else { Expr::Rat(Box::new(r)) }
    }

    /// `n / d` for a non-zero `d`.
    pub fn ratio(n: i64, d: i64) -> Expr {
        BigRat::from_ratio(n, d).map_or_else(|| Expr::sym("Indeterminate"), Expr::rat)
    }

    pub fn sym(name: &str) -> Expr {
        Expr::Sym(SymId::new(name))
    }

    pub fn string(text: &str) -> Expr {
        Expr::Str(text.into())
    }

    pub fn call(head: &str, args: impl Into<Arc<[Expr]>>) -> Expr {
        Expr::Call(Box::new(Expr::sym(head)), args.into())
    }

    pub fn list(items: impl Into<Arc<[Expr]>>) -> Expr {
        Expr::call("List", items)
    }

    pub fn rule(lhs: Expr, rhs: Expr) -> Expr {
        Expr::call("Rule", [lhs, rhs])
    }

    /// A complex number, a real one when its imaginary part is zero.
    pub fn complex(z: Cx) -> Expr {
        if z.im == 0.0 { Expr::Real(z.re) } else { Expr::Complex(z.re, z.im) }
    }

    pub fn quantity(q: Quantity) -> Expr {
        if !q.dim.is_none() || q.unit_hint.is_some() {
            return Expr::Quantity(Box::new(q));
        }
        match q.value {
            ScalarVal::Exact(r) => Expr::rat(r),
            ScalarVal::Real(x) => Expr::Real(x),
            ScalarVal::Interval(i) => Expr::Interval(i),
        }
    }

    pub fn vector(values: Vec<f64>) -> Expr {
        Expr::PackedF64([values.len()].into(), values.into())
    }

    /// A packed matrix of `columns` per row; the values fill whole rows.
    pub fn matrix(columns: usize, values: Vec<f64>) -> Expr {
        debug_assert!(columns > 0 && values.len() % columns == 0);
        Expr::PackedF64([values.len() / columns.max(1), columns].into(), values.into())
    }

    pub fn zero() -> Expr {
        Expr::int(0)
    }

    pub fn one() -> Expr {
        Expr::int(1)
    }

    /// The arguments when this is `name[...]`. Packed arrays are not calls here: see [`Expr::items`].
    pub fn args_of(&self, name: &str) -> Option<&[Expr]> {
        match self {
            Expr::Call(head, args) if head.is_sym(name) => Some(args),
            _ => None,
        }
    }

    /// Head name and arguments of a call whose head is a symbol.
    pub fn as_call(&self) -> Option<(&'static str, &[Expr])> {
        match self {
            Expr::Call(head, args) => match &**head {
                Expr::Sym(s) => Some((s.name(), args)),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_sym(&self) -> Option<SymId> {
        match self {
            Expr::Sym(s) => Some(*s),
            _ => None,
        }
    }

    pub fn is_sym(&self, name: &str) -> bool {
        matches!(self, Expr::Sym(s) if s.name() == name)
    }

    /// The elements of a list, packed or not.
    pub fn items(&self) -> Option<Cow<'_, [Expr]>> {
        fn rows<T: Clone>(shape: &[usize], data: &[T], leaf: fn(T) -> Expr, pack: fn(Arc<[usize]>, Arc<[T]>) -> Expr) -> Vec<Expr> {
            if shape.len() <= 1 {
                return data.iter().cloned().map(leaf).collect();
            }
            let row: usize = shape[1..].iter().product();
            if row == 0 {
                return (0..shape[0]).map(|_| Expr::list([])).collect();
            }
            data.chunks(row).map(|c| pack(shape[1..].into(), c.into())).collect()
        }
        Some(match self {
            Expr::PackedF64(s, d) => Cow::Owned(rows(s, d, Expr::Real, Expr::PackedF64)),
            Expr::PackedI64(s, d) => Cow::Owned(rows(s, d, Expr::int, Expr::PackedI64)),
            Expr::PackedC64(s, d) => Cow::Owned(rows(s, d, |z| Expr::Complex(z.0, z.1), Expr::PackedC64)),
            _ => Cow::Borrowed(self.args_of("List")?),
        })
    }

    pub fn is_list(&self) -> bool {
        self.is_packed() || self.args_of("List").is_some()
    }

    pub fn is_packed(&self) -> bool {
        matches!(self, Expr::PackedF64(..) | Expr::PackedI64(..) | Expr::PackedC64(..))
    }

    /// The numbers of a flat list, each evaluated to a double; `None` when one is not a real number.
    pub fn to_f64s(&self) -> Option<Vec<f64>> {
        match self {
            Expr::PackedF64(s, d) if s.len() == 1 => Some(d.to_vec()),
            Expr::PackedI64(s, d) if s.len() == 1 => Some(d.iter().map(|&n| n as f64).collect()),
            _ => self.items()?.iter().map(Expr::to_f64).collect(),
        }
    }

    /// What [`Expr::head`] of this value is.
    pub fn head(&self) -> Expr {
        Expr::sym(match self {
            Expr::Int(_) => "Integer",
            Expr::Rat(_) => "Rational",
            Expr::Real(_) => "Real",
            Expr::Complex(..) => "Complex",
            Expr::Interval(_) => "Interval",
            Expr::Quantity(_) => "Quantity",
            Expr::Bool(_) | Expr::Sym(_) => "Symbol",
            Expr::Str(_) => "String",
            Expr::Call(head, _) => return (**head).clone(),
            Expr::PackedF64(..) | Expr::PackedC64(..) | Expr::PackedI64(..) => "List",
            Expr::Assoc(_) => "Association",
            Expr::Table(_) => "Dataset",
            Expr::Graphic(_) => "Graphics",
        })
    }

    /// A number of any kind but a quantity.
    pub fn is_number(&self) -> bool {
        matches!(self, Expr::Int(_) | Expr::Rat(_) | Expr::Real(_) | Expr::Complex(..) | Expr::Interval(_))
    }

    pub fn is_atom(&self) -> bool {
        !matches!(self, Expr::Call(..) | Expr::Assoc(_)) && !self.is_packed()
    }

    pub fn is_zero(&self) -> bool {
        match self {
            Expr::Int(n) => n.is_zero(),
            Expr::Real(x) => *x == 0.0,
            _ => false,
        }
    }

    pub fn is_one(&self) -> bool {
        matches!(self, Expr::Int(n) if n.to_i64() == Some(1))
    }

    /// The exact fraction of an integer or a rational.
    pub fn as_rat(&self) -> Option<BigRat> {
        match self {
            Expr::Int(n) => Some(BigRat::from_int(n.clone())),
            Expr::Rat(r) => Some((**r).clone()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Expr::Int(n) => n.to_i64(),
            Expr::Real(x) if x.fract() == 0.0 && x.abs() < 9e15 => Some(*x as i64),
            _ => None,
        }
    }

    /// The double nearest a real number literal. A symbolic constant (`Pi`) is no literal: see `expr::numeric::to_real`.
    pub fn to_f64(&self) -> Option<f64> {
        match self {
            Expr::Int(n) => Some(n.to_f64()),
            Expr::Rat(r) => Some(r.to_f64()),
            Expr::Real(x) => Some(*x),
            Expr::Interval(i) => Some(i.midpoint()),
            _ => None,
        }
    }

    /// A number known to be below zero.
    pub fn is_negative(&self) -> bool {
        match self {
            Expr::Int(n) => n.is_negative(),
            Expr::Rat(r) => r.is_negative(),
            Expr::Real(x) => *x < 0.0,
            Expr::Interval(i) => i.hi() < 0.0,
            Expr::Quantity(q) => q.value.to_interval().hi() < 0.0,
            _ => false,
        }
    }

    /// Whether `part` occurs in it (itself included). The first level of a head counts too.
    pub fn contains(&self, part: &Expr) -> bool {
        self == part || self.any_child(&mut |e| e.contains(part))
    }

    pub fn is_free_of(&self, x: SymId) -> bool {
        match self {
            Expr::Sym(s) => *s != x,
            _ => !self.any_child(&mut |e| !e.is_free_of(x)),
        }
    }

    /// Whether `test` holds for a direct child. Numbers in a packed array are not visited.
    pub fn any_child(&self, test: &mut dyn FnMut(&Expr) -> bool) -> bool {
        match self {
            Expr::Call(head, args) => test(head) || args.iter().any(test),
            Expr::Assoc(pairs) => pairs.iter().any(|(k, v)| test(k) || test(v)),
            _ => false,
        }
    }

    /// The same shape with each argument replaced (and the head, when it is itself a call).
    pub fn map_children(&self, f: &mut dyn FnMut(&Expr) -> Expr) -> Expr {
        match self {
            Expr::Call(head, args) => {
                let head = if head.is_atom() { head.clone() } else { Box::new(f(head)) };
                Expr::Call(head, args.iter().map(f).collect())
            }
            Expr::Assoc(pairs) => Expr::Assoc(pairs.iter().map(|(k, v)| (k.clone(), f(v))).collect()),
            _ => self.clone(),
        }
    }

    /// Every occurrence of the symbol replaced. No evaluation: see `Env::substitute`.
    pub fn replace_sym(&self, x: SymId, by: &Expr) -> Expr {
        match self {
            Expr::Sym(s) if *s == x => by.clone(),
            Expr::Call(head, args) => Expr::Call(Box::new(head.replace_sym(x, by)), args.iter().map(|a| a.replace_sym(x, by)).collect()),
            Expr::Assoc(_) => self.map_children(&mut |e| e.replace_sym(x, by)),
            _ => self.clone(),
        }
    }

    /// The free symbols that stand for values: no heads of calls and no constants, in order of first occurrence.
    pub fn variables(&self) -> Vec<SymId> {
        fn walk(e: &Expr, out: &mut Vec<SymId>) {
            match e {
                Expr::Sym(s) if !is_constant(s.name()) && !out.contains(s) => out.push(*s),
                Expr::Call(head, args) => {
                    if !head.is_atom() {
                        walk(head, out);
                    }
                    args.iter().for_each(|a| walk(a, out));
                }
                Expr::Assoc(pairs) => pairs.iter().for_each(|(_, v)| walk(v, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out);
        out
    }

    /// Atoms in the expression.
    pub fn leaf_count(&self) -> usize {
        match self {
            Expr::Call(head, args) => head.leaf_count() + args.iter().map(Expr::leaf_count).sum::<usize>(),
            Expr::Rat(_) | Expr::Complex(..) => 3,
            Expr::PackedF64(_, d) => 1 + d.len(),
            Expr::PackedI64(_, d) => 1 + d.len(),
            Expr::PackedC64(_, d) => 1 + d.len(),
            Expr::Assoc(pairs) => 1 + pairs.iter().map(|(k, v)| k.leaf_count() + v.leaf_count()).sum::<usize>(),
            _ => 1,
        }
    }

    pub fn depth(&self) -> usize {
        match self {
            Expr::Call(_, args) => 1 + args.iter().map(Expr::depth).max().unwrap_or(0),
            Expr::PackedF64(s, _) | Expr::PackedI64(s, _) | Expr::PackedC64(s, _) => 1 + s.len(),
            Expr::Assoc(pairs) => 1 + pairs.iter().map(|p| p.1.depth()).max().unwrap_or(0),
            _ => 1,
        }
    }
}

/// Symbols with a fixed value: never variables.
pub fn is_constant(name: &str) -> bool {
    matches!(name, "Pi" | "E" | "I" | "Infinity" | "GoldenRatio" | "EulerGamma" | "Indeterminate" | "Null")
}

/// A term without its numeric factor, and that factor.
pub fn split_coefficient(e: &Expr) -> (Option<&Expr>, &[Expr]) {
    match e.args_of("Times") {
        Some([first, rest @ ..]) if first.is_number() => (Some(first), rest),
        Some(args) => (None, args),
        None => (None, std::slice::from_ref(e)),
    }
}

/// Base and exponent, for any expression.
pub fn split_power(e: &Expr) -> (&Expr, Option<&Expr>) {
    match e.args_of("Power") {
        Some([base, exponent]) => (base, Some(exponent)),
        _ => (e, None),
    }
}

impl PartialEq for Expr {
    fn eq(&self, o: &Expr) -> bool {
        match (self, o) {
            (Expr::Int(a), Expr::Int(b)) => a == b,
            (Expr::Rat(a), Expr::Rat(b)) => a == b,
            (Expr::Real(a), Expr::Real(b)) => a.to_bits() == b.to_bits() || a == b,
            (Expr::Complex(a, b), Expr::Complex(c, d)) => a == c && b == d,
            (Expr::Interval(a), Expr::Interval(b)) => a == b,
            (Expr::Quantity(a), Expr::Quantity(b)) => a == b,
            (Expr::Bool(a), Expr::Bool(b)) => a == b,
            (Expr::Str(a), Expr::Str(b)) => a == b,
            (Expr::Sym(a), Expr::Sym(b)) => a == b,
            (Expr::Call(h, a), Expr::Call(g, b)) => (Arc::ptr_eq(a, b) || a == b) && h == g,
            (Expr::Assoc(a), Expr::Assoc(b)) => a == b,
            (Expr::Table(a), Expr::Table(b)) => a == b,
            (Expr::Graphic(a), Expr::Graphic(b)) => a == b,
            (Expr::PackedF64(s, a), Expr::PackedF64(t, b)) => s == t && a == b,
            (Expr::PackedI64(s, a), Expr::PackedI64(t, b)) => s == t && a == b,
            (Expr::PackedC64(s, a), Expr::PackedC64(t, b)) => s == t && a == b,
            _ if self.is_packed() || o.is_packed() => match (self.items(), o.items()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
            _ => false,
        }
    }
}
impl Eq for Expr {}

impl Hash for Expr {
    fn hash<H: Hasher>(&self, h: &mut H) {
        let real = |x: f64, h: &mut H| if x == 0.0 { 0u64.hash(h) } else { x.to_bits().hash(h) };
        match self {
            Expr::Int(n) => n.hash(h),
            Expr::Rat(r) => r.hash(h),
            Expr::Real(x) => real(*x, h),
            Expr::Complex(a, b) => {
                real(*a, h);
                real(*b, h);
            }
            Expr::Interval(i) => {
                real(i.lo(), h);
                real(i.hi(), h);
            }
            Expr::Quantity(q) => q.dim.hash(h),
            Expr::Bool(b) => b.hash(h),
            Expr::Str(s) => s.hash(h),
            Expr::Sym(s) => s.hash(h),
            // A packed array hashes as the list it equals: by its elements.
            Expr::Call(..) | Expr::PackedF64(..) | Expr::PackedI64(..) | Expr::PackedC64(..) => {
                if let Expr::Call(head, _) = self {
                    if !head.is_sym("List") {
                        head.hash(h);
                    }
                }
                if let Expr::Call(_, args) = self {
                    args.hash(h);
                } else if let Some(items) = self.items() {
                    items.hash(h);
                }
            }
            Expr::Assoc(pairs) => pairs.hash(h),
            Expr::Table(t) => t.rows.len().hash(h),
            Expr::Graphic(_) => {}
        }
    }
}

impl PartialOrd for Expr {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// The canonical order, which sorts the arguments of `Plus` and `Times`: numbers by value, strings, symbols and products by
/// their bases then exponents, so the powers of one base are neighbours.
impl Ord for Expr {
    fn cmp(&self, o: &Expr) -> Ordering {
        fn rank(e: &Expr) -> u8 {
            match e {
                Expr::Int(_) | Expr::Rat(_) | Expr::Real(_) | Expr::Interval(_) => 0,
                Expr::Complex(..) => 1,
                Expr::Quantity(_) => 2,
                Expr::Bool(_) => 3,
                Expr::Str(_) => 4,
                Expr::Sym(_) | Expr::Call(..) => 5,
                Expr::PackedF64(..) | Expr::PackedI64(..) | Expr::PackedC64(..) => 5,
                Expr::Assoc(_) => 6,
                Expr::Table(_) => 7,
                Expr::Graphic(_) => 8,
            }
        }
        let by_rank = rank(self).cmp(&rank(o));
        if by_rank != Ordering::Equal {
            return by_rank;
        }
        match (self, o) {
            (Expr::Complex(a, b), Expr::Complex(c, d)) => a.total_cmp(c).then(b.total_cmp(d)),
            (Expr::Quantity(a), Expr::Quantity(b)) => match a.compare(b) {
                Ok(Some(order)) => order,
                _ => a.to_string().cmp(&b.to_string()),
            },
            (Expr::Bool(a), Expr::Bool(b)) => a.cmp(b),
            (Expr::Str(a), Expr::Str(b)) => a.cmp(b),
            (Expr::Assoc(a), Expr::Assoc(b)) => a.cmp(b),
            (Expr::Table(a), Expr::Table(b)) => a.rows.cmp(&b.rows),
            _ => match (self.as_rat(), o.as_rat()) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ if rank(self) == 0 => {
                    let key = |e: &Expr| e.to_f64().unwrap_or(0.0);
                    key(self).total_cmp(&key(o)).then_with(|| matches!(self, Expr::Real(_)).cmp(&matches!(o, Expr::Real(_))))
                }
                _ => cmp_terms(self, o),
            },
        }
    }
}

fn cmp_terms(a: &Expr, b: &Expr) -> Ordering {
    let ((ca, fa), (cb, fb)) = (split_coefficient(a), split_coefficient(b));
    // Products compare from their last (highest) factor down.
    let factors = |x: &[Expr], y: &[Expr]| {
        for (p, q) in x.iter().rev().zip(y.iter().rev()) {
            let order = cmp_factors(p, q);
            if order != Ordering::Equal {
                return order;
            }
        }
        x.len().cmp(&y.len())
    };
    factors(fa, fb).then_with(|| match (ca, cb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => x.cmp(y),
    })
}

fn cmp_factors(a: &Expr, b: &Expr) -> Ordering {
    let ((pa, ea), (pb, eb)) = (split_power(a), split_power(b));
    if ea.is_some() || eb.is_some() {
        return pa.cmp(pb).then_with(|| match (ea, eb) {
            (Some(x), Some(y)) => x.cmp(y),
            (None, Some(y)) => Expr::one().cmp(y).then(Ordering::Less),
            (Some(x), None) => x.cmp(&Expr::one()).then(Ordering::Greater),
            _ => Ordering::Equal,
        });
    }
    match (a, b) {
        (Expr::Sym(x), Expr::Sym(y)) => x.cmp(y),
        (Expr::Sym(_), _) => Ordering::Less,
        (_, Expr::Sym(_)) => Ordering::Greater,
        (Expr::Call(h, x), Expr::Call(g, y)) => h.cmp(g).then_with(|| x.cmp(y)),
        _ => match (a.items(), b.items()) {
            (Some(x), Some(y)) => x.cmp(&y),
            _ => a.head().cmp(&b.head()),
        },
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&printer::to_text(self))
    }
}

impl fmt::Debug for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&printer::to_full_form(self))
    }
}

impl From<i64> for Expr {
    fn from(n: i64) -> Expr {
        Expr::int(n)
    }
}

/// How a statement is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// By exact algebra, under the listed conditions.
    Proved,
    /// By interval enclosures.
    Enclosed,
    /// It held at every point tried.
    Sampled,
    /// A counterexample is known.
    Refuted,
    Unknown,
}

/// What a result needs to hold.
#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    Neq(Expr, Expr),
    Gt(Expr, Expr),
    Ge(Expr, Expr),
    /// The expression lies in the named set (`Integers`, `Reals`).
    InDomain(Expr, Arc<str>),
    Note(Arc<str>),
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Condition::Neq(a, b) => write!(f, "{a} ≠ {b}"),
            Condition::Gt(a, b) => write!(f, "{a} > {b}"),
            Condition::Ge(a, b) => write!(f, "{a} ≥ {b}"),
            Condition::InDomain(a, set) => write!(f, "{a} ∈ {set}"),
            Condition::Note(text) => f.write_str(text),
        }
    }
}

/// Conditions that all hold together, each once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conditions(pub Vec<Condition>);

impl Conditions {
    pub fn add(&mut self, condition: Condition) {
        let known = |c: &Condition| match (c, &condition) {
            (Condition::Neq(a, b), Condition::Neq(x, y)) => a == x && b == y || a == y && b == x,
            _ => *c == condition,
        };
        if !self.0.iter().any(known) {
            self.0.push(condition);
        }
    }

    pub fn extend(&mut self, o: Conditions) {
        o.0.into_iter().for_each(|c| self.add(c));
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// An evaluation's answer with what it rests on.
#[derive(Clone, Debug, PartialEq)]
pub struct EvalResult {
    pub expr: Expr,
    pub conditions: Conditions,
    pub evidence: Evidence,
    /// What went wrong or stayed undone, as text for the reader.
    pub diagnostics: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_arrays_are_the_lists_they_stand_for() {
        let packed = Expr::matrix(2, vec![1.0, 2.0, 3.0, 4.0]);
        let row = |a, b| Expr::list([Expr::Real(a), Expr::Real(b)]);
        let plain = Expr::list([row(1.0, 2.0), row(3.0, 4.0)]);
        assert_eq!(packed, plain);
        let hash = |e: &Expr| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            e.hash(&mut h);
            h.finish()
        };
        assert_eq!(hash(&packed), hash(&plain));
        assert_eq!(packed.cmp(&plain), Ordering::Equal);
        assert_eq!(packed.items().unwrap().len(), 2);
    }

    #[test]
    fn symbols_are_interned_across_threads() {
        let here = SymId::new("interned_name");
        let there = std::thread::spawn(|| SymId::new("interned_name")).join().unwrap();
        assert!(here == there && here.name() == "interned_name");
    }
}
