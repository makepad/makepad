//! Lists and associations as values: ranges, reordering, grouping, sets. A list of doubles stays packed. Whatever takes a
//! function of the user's (`map`, `fold`, `table`) runs in Splash instead ([`crate::splash`]).

use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, plus, times};
use crate::expr::functions::{bad, compare};
use crate::expr::reduce::{Attributes, Env, Registry};
use crate::expr::numeric::to_real;
use crate::expr::value::Expr;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

type Args<'a> = &'a [Expr];
type Outcome = Result<Option<Expr>>;

/// A list of the values, in one allocation when all are doubles, or equal rows of doubles or of whole numbers.
pub fn pack(values: Vec<Expr>) -> Expr {
    /// The rows as one table, if each is one of the same shape.
    fn table<'a, T: Copy + 'a>(rows: &'a [Expr], part: impl Fn(&'a Expr) -> Option<(&'a Arc<[usize]>, &'a Arc<[T]>)>) -> Option<(Arc<[usize]>, Arc<[T]>)> {
        let (shape, first) = part(rows.first()?)?;
        let mut all = Vec::with_capacity(rows.len() * first.len());
        for row in rows {
            let (_, d) = part(row).filter(|(s, _)| *s == shape)?;
            all.extend_from_slice(d);
        }
        Some((std::iter::once(rows.len()).chain(shape.iter().copied()).collect(), all.into()))
    }
    if !values.is_empty() && values.iter().all(|v| matches!(v, Expr::Real(_))) {
        return Expr::vector(values.iter().filter_map(Expr::to_f64).collect());
    }
    if let Some((shape, all)) = table(&values, |v| if let Expr::PackedF64(s, d) = v { Some((s, d)) } else { None }) {
        return Expr::PackedF64(shape, all);
    }
    if let Some((shape, all)) = table(&values, |v| if let Expr::PackedI64(s, d) = v { Some((s, d)) } else { None }) {
        return Expr::PackedI64(shape, all);
    }
    Expr::list(values)
}

/// The head and elements of a list or a call.
fn parts(e: &Expr) -> Option<(Expr, Vec<Expr>)> {
    match e {
        Expr::Call(head, args) => Some(((**head).clone(), args.to_vec())),
        Expr::Assoc(pairs) => Some((Expr::sym("List"), pairs.iter().map(|p| p.1.clone()).collect())),
        _ => Some((Expr::sym("List"), e.items()?.into_owned())),
    }
}

fn elements(e: &Expr) -> Result<Vec<Expr>> {
    parts(e).map_or_else(|| bad(format!("{e} has no elements")), |p| Ok(p.1))
}

/// `head[items...]`, evaluated unless it is a list.
fn rebuild(env: &mut Env, head: &Expr, items: Vec<Expr>) -> Result<Expr> {
    env.charge(items.len() as u64)?;
    if head.is_sym("List") { Ok(pack(items)) } else { env.apply(head, items) }
}

/// A 1-based position, from the end when negative, as an index.
fn index(i: i64, len: usize) -> Result<usize> {
    let at = if i < 0 { len as i64 + i } else { i - 1 };
    if i == 0 || at < 0 || at >= len as i64 {
        return bad(format!("there is no part {i} of {len}"));
    }
    Ok(at as usize)
}

/// How many steps of `step` lead from `a` to at most `b`.
fn step_count(a: &Expr, b: &Expr, step: &Expr) -> Result<u64> {
    let span = divide(minus(b.clone(), a.clone())?, step.clone())?;
    if let Some(r) = span.as_rat() {
        return if r.is_negative() { Ok(0) } else { r.floor().to_u64().and_then(|n| n.checked_add(1)).ok_or(MathsError::OutOfFuel) };
    }
    let x = match &span {
        Expr::Quantity(q) if q.dim.is_none() => Some(q.value.to_f64()),
        _ => to_real(&span),
    };
    match x {
        // A last step that misses the end by rounding still counts.
        Some(x) if x.is_finite() => Ok(if x < -1e-9 { 0 } else { (x + 1e-9 * x.abs().max(1.0)).floor() as u64 + 1 }),
        _ => bad(format!("a range from {a} to {b} has no number of steps")),
    }
}

fn count(e: &Expr) -> Result<usize> {
    match e.as_i64().and_then(|n| usize::try_from(n).ok()) {
        Some(n) => Ok(n),
        None => bad(format!("{e} is not a count")),
    }
}

/// Numbers by value, everything else in canonical order.
fn natural_order(a: &Expr, b: &Expr) -> Ordering {
    compare(a, b).ok().flatten().unwrap_or_else(|| a.cmp(b))
}

fn take_range(spec: &Expr, len: usize) -> Result<std::ops::Range<usize>> {
    if let Some([a, b]) = spec.items().as_deref() {
        let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) else { return bad("Take takes {from, to}") };
        let (a, b) = (index(a, len)?, index(b, len)?);
        return Ok(a..(b + 1).max(a));
    }
    let Some(n) = spec.as_i64() else { return bad(format!("{spec} is not a count")) };
    if n.unsigned_abs() > len as u64 {
        return bad(format!("there are only {len} elements"));
    }
    Ok(if n >= 0 { 0..n as usize } else { len - n.unsigned_abs() as usize..len })
}

/// Equal elements together, in order of first occurrence.
fn group<K: std::hash::Hash + Eq>(items: Vec<Expr>, mut key: impl FnMut(&Expr) -> Result<K>) -> Result<Vec<Vec<Expr>>> {
    let mut index: HashMap<K, usize> = HashMap::new();
    let mut groups: Vec<Vec<Expr>> = Vec::new();
    for x in items {
        let k = key(&x)?;
        let at = *index.entry(k).or_insert(groups.len());
        match groups.get_mut(at) {
            Some(g) => g.push(x),
            None => groups.push(vec![x]),
        }
    }
    Ok(groups)
}

fn sorted_set(mut items: Vec<Expr>) -> Vec<Expr> {
    items.sort_by(natural_order);
    items.dedup();
    items
}

fn flatten_into(e: &Expr, levels: usize, out: &mut Vec<Expr>) {
    match e.items().filter(|_| levels > 0) {
        Some(items) => items.iter().for_each(|x| flatten_into(x, levels - 1, out)),
        None => out.push(e.clone()),
    }
}

/// Rows of a matrix, all of one length.
pub fn rows(m: &Expr) -> Result<Vec<Vec<Expr>>> {
    let rows = elements(m)?.iter().map(elements).collect::<Result<Vec<_>>>()?;
    if rows.windows(2).any(|p| p[0].len() != p[1].len()) {
        return bad("the rows have different lengths");
    }
    Ok(rows)
}

fn neighbours(args: Args, f: fn(Expr, Expr) -> Result<Expr>) -> Outcome {
    let Some(list) = args.first() else { return Ok(None) };
    let items = elements(list)?;
    Ok(Some(pack(items.windows(2).map(|p| f(p[1].clone(), p[0].clone())).collect::<Result<_>>()?)))
}

pub fn register(r: &mut Registry) {
    building(r);
    restructuring(r);
    associations(r);
}

fn building(r: &mut Registry) {
    r.function("Range", "range(n), range(a, b), range(a, b, step)", |env, args| {
        let (a, b, d) = match args {
            [n] => (Expr::one(), n.clone(), Expr::one()),
            [a, b] => (a.clone(), b.clone(), Expr::one()),
            [a, b, d] => (a.clone(), b.clone(), d.clone()),
            _ => return Ok(None),
        };
        if d.is_zero() {
            return bad("a range needs a step that is not 0");
        }
        let n = step_count(&a, &b, &d)?;
        env.charge(n)?;
        // Each from the start, so rounding does not add up along the range.
        let value = |i| plus([a.clone(), times([Expr::int(i), d.clone()])?]);
        Ok(Some(pack((0..n as i64).map(value).collect::<Result<_>>()?)))
    });
    r.function("Subdivide", "subdivide(a, b, n): n equal steps", |env, args| {
        let (a, b, n) = match args {
            [n] => (Expr::zero(), Expr::one(), n),
            [b, n] => (Expr::zero(), b.clone(), n),
            [a, b, n] => (a.clone(), b.clone(), n),
            _ => return Ok(None),
        };
        let n = count(n)?.max(1) as i64;
        env.charge(n as u64)?;
        let span = minus(b, a.clone())?;
        Ok(Some(pack((0..=n).map(|i| plus([a.clone(), times([Expr::ratio(i, n), span.clone()])?])).collect::<Result<_>>()?)))
    });
    r.function("ConstantArray", "constant_array(c, n), constant_array(c, [m, n])", |env, args| {
        let [c, dims] = args else { return Ok(None) };
        let dims = dims.items().map_or_else(|| vec![dims.clone()], |d| d.into_owned());
        let mut out = c.clone();
        let mut total = 1u64;
        for n in dims.iter().rev() {
            let n = count(n)?;
            total = total.saturating_mul(n as u64);
            env.charge(total)?;
            out = pack(vec![out; n]);
        }
        Ok(Some(out))
    });
}

fn restructuring(r: &mut Registry) {
    r.function("Length", "length(e): how many elements", |_, args| {
        let [e] = args else { return Ok(None) };
        let n = match e {
            Expr::PackedF64(s, _) | Expr::PackedI64(s, _) | Expr::PackedC64(s, _) => s[0],
            Expr::Call(_, args) => args.len(),
            Expr::Assoc(pairs) => pairs.len(),
            Expr::Table(t) => t.rows.len(),
            _ => 0,
        };
        Ok(Some(Expr::int(n as i64)))
    });
    macro_rules! slice {
        ($name:literal, $help:literal, |$items:ident, $spec:ident| $body:expr) => {
            r.function($name, $help, |env, args| {
                let Some((e, _rest)) = args.split_first() else { return Ok(None) };
                let Some((head, $items)) = parts(e) else { return Ok(None) };
                let $spec = args.get(1);
                let out: Vec<Expr> = $body;
                rebuild(env, &head, out).map(Some)
            });
        };
    }
    fn given(spec: Option<&Expr>) -> Result<&Expr> {
        spec.ok_or_else(|| MathsError::Argument("an argument is missing".into()))
    }
    slice!("Rest", "rest(list): all but the first", |items, _s| items.into_iter().skip(1).collect());
    slice!("Most", "most(list): all but the last", |items, _s| {
        let n = items.len().saturating_sub(1);
        items.into_iter().take(n).collect()
    });
    slice!("Take", "take(list, n), take(list, -n), take(list, [a, b])", |items, s| items[take_range(given(s)?, items.len())?].to_vec());
    slice!("Drop", "drop(list, n), drop(list, -n), drop(list, [a, b])", |items, s| {
        let gone = take_range(given(s)?, items.len())?;
        items.into_iter().enumerate().filter(|(i, _)| !gone.contains(i)).map(|p| p.1).collect()
    });
    slice!("Reverse", "reverse(list)", |items, _s| items.into_iter().rev().collect());
    slice!("RotateLeft", "rotate_left(list, n)", |items, s| {
        let mut items = items;
        let n = items.len().max(1) as i64;
        items.rotate_left(s.map_or(Some(1), Expr::as_i64).unwrap_or(0).rem_euclid(n) as usize % n.max(1) as usize);
        items
    });
    slice!("RotateRight", "rotate_right(list, n)", |items, s| {
        let mut items = items;
        let n = items.len().max(1) as i64;
        items.rotate_right(s.map_or(Some(1), Expr::as_i64).unwrap_or(0).rem_euclid(n) as usize % n.max(1) as usize);
        items
    });
    slice!("Append", "append(list, x)", |items, s| [items, vec![given(s)?.clone()]].concat());
    slice!("Prepend", "prepend(list, x)", |items, s| [vec![given(s)?.clone()], items].concat());
    slice!("DeleteDuplicates", "delete_duplicates(list)", |items, _s| {
        let mut seen = std::collections::HashSet::new();
        items.into_iter().filter(|x| seen.insert(x.clone())).collect()
    });
    r.function("Sort", "sort(list): in order", |env, args| {
        let Some((head, mut items)) = args.first().and_then(parts) else { return Ok(None) };
        env.charge(items.len() as u64 * 8)?;
        items.sort_by(natural_order);
        rebuild(env, &head, items).map(Some)
    });
    r.function("Tally", "tally(list): each different element with its count", |_, args| {
        let [e] = args else { return Ok(None) };
        let groups = group(elements(e)?, |x| Ok(x.clone()))?;
        Ok(Some(Expr::list(groups.into_iter().map(|g| Expr::list([g[0].clone(), Expr::int(g.len() as i64)])).collect::<Vec<_>>())))
    });
    r.function("Flatten", "flatten(list), flatten(list, levels)", |env, args| {
        let Some(e) = args.first() else { return Ok(None) };
        if let (Expr::PackedF64(_, d), None) = (e, args.get(1)) {
            return Ok(Some(Expr::PackedF64([d.len()].into(), d.clone())));
        }
        env.charge(e.leaf_count() as u64)?;
        let levels = args.get(1).map(count).transpose()?.unwrap_or(usize::MAX - 1);
        let mut out = Vec::new();
        elements(e)?.iter().for_each(|x| flatten_into(x, levels, &mut out));
        Ok(Some(pack(out)))
    });
    r.function("Partition", "partition(list, n), partition(list, n, offset): runs of n", |env, args| {
        let (e, n, step) = match args {
            [e, n] => (e, count(n)?, count(n)?),
            [e, n, d] => (e, count(n)?, count(d)?),
            _ => return Ok(None),
        };
        if n == 0 || step == 0 {
            return bad("Partition needs a size and an offset above 0");
        }
        let items = elements(e)?;
        env.charge((items.len() / step) as u64 * n as u64)?;
        Ok(Some(pack((0..).map(|i| i * step).take_while(|a| a + n <= items.len()).map(|a| pack(items[a..a + n].to_vec())).collect())))
    });
    r.function("Transpose", "transpose(m): columns as rows", |env, args| {
        let [m] = args else { return Ok(None) };
        let rows = rows(m)?;
        let columns = rows.first().map_or(0, Vec::len);
        env.charge((rows.len() * columns) as u64)?;
        Ok(Some(pack((0..columns).map(|j| pack(rows.iter().map(|r| r[j].clone()).collect())).collect())))
    });
    r.with("Join", Attributes::FLAT, "join(a, b, ...): one after the other", |env, args| {
        if args.iter().all(|a| matches!(a, Expr::Assoc(_))) && !args.is_empty() {
            let mut out: Vec<(Expr, Expr)> = Vec::new();
            for a in args {
                if let Expr::Assoc(pairs) = a {
                    pairs.iter().for_each(|p| insert_pair(&mut out, p.0.clone(), p.1.clone()));
                }
            }
            return Ok(Some(Expr::Assoc(out.into())));
        }
        let Some((head, _)) = args.first().and_then(parts) else { return Ok(None) };
        let all = args.iter().map(elements).collect::<Result<Vec<_>>>()?.concat();
        rebuild(env, &head, all).map(Some)
    });
    r.function("Union", "union(a, b, ...): every element once, in order", |_, args| {
        Ok(Some(pack(sorted_set(args.iter().map(elements).collect::<Result<Vec<_>>>()?.concat()))))
    });
    r.function("Intersection", "intersection(a, b, ...): what all have", |_, args| {
        let Some((first, rest)) = args.split_first() else { return Ok(None) };
        let sets = rest.iter().map(|a| Ok(elements(a)?.into_iter().collect::<std::collections::HashSet<_>>())).collect::<Result<Vec<_>>>()?;
        Ok(Some(pack(sorted_set(elements(first)?.into_iter().filter(|x| sets.iter().all(|s| s.contains(x))).collect()))))
    });
    r.function("Complement", "complement(a, b, ...): what only a has", |_, args| {
        let Some((first, rest)) = args.split_first() else { return Ok(None) };
        let gone: std::collections::HashSet<Expr> = rest.iter().map(elements).collect::<Result<Vec<_>>>()?.concat().into_iter().collect();
        Ok(Some(pack(sorted_set(elements(first)?.into_iter().filter(|x| !gone.contains(x)).collect()))))
    });
    r.function("Total", "total(list): the sum", |env, args| {
        let [e] = args else { return Ok(None) };
        if let Expr::PackedF64(s, d) = e {
            env.charge(d.len() as u64)?;
            if s.len() == 1 {
                return Ok(Some(Expr::Real(d.iter().sum())));
            }
        }
        let items = elements(e)?;
        env.charge(items.len() as u64)?;
        plus(items).map(Some)
    });
    r.function("Accumulate", "accumulate(list): the running sums", |env, args| {
        let [e] = args else { return Ok(None) };
        let mut out: Vec<Expr> = Vec::new();
        for x in elements(e)? {
            env.charge(1)?;
            out.push(match out.last() {
                Some(sum) => plus([sum.clone(), x])?,
                None => x,
            });
        }
        Ok(Some(pack(out)))
    });
    r.function("Differences", "differences(list): each less the one before", |_, args| neighbours(args, minus));
    r.function("Ratios", "ratios(list): each over the one before", |_, args| neighbours(args, divide));
}

fn insert_pair(pairs: &mut Vec<(Expr, Expr)>, key: Expr, value: Expr) {
    match pairs.iter_mut().find(|p| p.0 == key) {
        Some(p) => p.1 = value,
        None => pairs.push((key, value)),
    }
}

fn associations(r: &mut Registry) {
    r.function("Association", "association([rule(a, 1), ...]), {a: 1}", |env, args| {
        env.charge(args.len() as u64)?;
        let mut pairs = Vec::new();
        let mut index: HashMap<Expr, usize> = HashMap::new();
        for a in args {
            for (k, v) in crate::expr::functions::rules_of(a)? {
                match index.get(&k) {
                    Some(&i) => pairs[i] = (k, v),
                    None => {
                        index.insert(k.clone(), pairs.len());
                        pairs.push((k, v));
                    }
                }
            }
        }
        Ok(Some(Expr::Assoc(pairs.into())))
    });
    r.function("Lookup", "lookup(association, key, default)", |_, args| {
        let [Expr::Assoc(pairs), key, ..] = args else { return Ok(None) };
        let missing = || args.get(2).cloned().unwrap_or_else(|| Expr::sym("Null"));
        Ok(Some(pairs.iter().find(|p| p.0 == *key).map_or_else(missing, |p| p.1.clone())))
    });
    r.function("Keys", "keys(association)", |_, args| keys_or_values(args, |p| p.0.clone()));
    r.function("Values", "values(association)", |_, args| keys_or_values(args, |p| p.1.clone()));
    r.function("KeyExistsQ", "is_key_exists(association, key)", |_, args| match args {
        [Expr::Assoc(pairs), key] => Ok(Some(Expr::Bool(pairs.iter().any(|p| p.0 == *key)))),
        _ => Ok(None),
    });
    r.function("Normal", "normal(e): a list of rules, a sum, a graphics expression in place of a special object", |_, args| {
        Ok(args.first().map(|e| match e {
            Expr::Assoc(pairs) => Expr::list(pairs.iter().map(|(k, v)| Expr::rule(k.clone(), v.clone())).collect::<Vec<_>>()),
            Expr::Graphic(g) => g.to_expr(),
            _ if e.is_packed() => Expr::list(e.items().unwrap_or_default().into_owned()),
            _ => crate::cas::calculus::series_normal(e).unwrap_or_else(|| e.clone()),
        }))
    });
}

fn keys_or_values(args: Args, f: fn(&(Expr, Expr)) -> Expr) -> Outcome {
    let [e] = args else { return Ok(None) };
    let pairs = crate::expr::functions::rules_of(e)?;
    Ok(Some(pack(pairs.iter().map(f).collect())))
}
