//! Terms as text: Splash a reader can type back, the full form, and TeX.

use crate::expr::value::{is_constant, split_power};
use crate::expr::Expr;
use crate::num::{BigInt, BigRat, Interval, ScalarVal};
use crate::syntax::{names, typeset};
use std::cmp::Reverse;
use std::fmt::Write;

/// How tightly an operator's text holds together.
pub(crate) mod level {
    pub const FUNCTION: u8 = 4;
    pub const RULE: u8 = 5;
    pub const RANGE: u8 = 7;
    pub const OR: u8 = 8;
    pub const AND: u8 = 9;
    pub const COMPARE: u8 = 11;
    pub const SUM: u8 = 12;
    pub const INTERVAL: u8 = 13;
    pub const PRODUCT: u8 = 14;
    pub const PREFIX: u8 = 15;
    pub const POWER: u8 = 16;
    pub const ATOM: u8 = 20;
}

/// The operator and level of a head written between its arguments.
pub(crate) fn infix(head: &str) -> Option<(&'static str, u8)> {
    Some(match head {
        "Or" => (" || ", level::OR),
        "And" => (" && ", level::AND),
        "Equal" => (" == ", level::COMPARE),
        "Unequal" => (" != ", level::COMPARE),
        "Less" => (" < ", level::COMPARE),
        "LessEqual" => (" <= ", level::COMPARE),
        "Greater" => (" > ", level::COMPARE),
        "GreaterEqual" => (" >= ", level::COMPARE),
        _ => return None,
    })
}

/// A variable of a sum, an integral or a plot, with its ends: `[x, a, b]`, and `[k, n]` from 1.
pub(crate) struct Over<'a> {
    pub variable: &'a Expr,
    /// 1 where there is none.
    pub from: Option<&'a Expr>,
    pub to: &'a Expr,
    pub step: Option<&'a Expr>,
}

/// The variables with ranges that follow the body of a function over them, and how many arguments they are.
pub(crate) fn ranges<'a>(head: &str, args: &'a [Expr]) -> Vec<Over<'a>> {
    let holds = matches!(head, "Sum" | "Product" | "NSum" | "NProduct" | "Integrate" | "NIntegrate" | "Table" | "Manipulate" | "AudioGenerate") || head.contains("Plot");
    if !holds {
        return Vec::new();
    }
    let over = |spec: &'a Expr| {
        let (variable, rest) = spec.args_of("List")?.split_first()?;
        variable.as_sym().filter(|s| !is_constant(s.name()))?;
        match rest {
            [to] if !to.is_list() => Some(Over { variable, from: None, to, step: None }),
            [from, to] => Some(Over { variable, from: Some(from), to, step: None }),
            [from, to, step] => Some(Over { variable, from: Some(from), to, step: Some(step) }),
            _ => None,
        }
    };
    args.iter().skip(1).map_while(over).collect()
}

/// A double as short text that reads back as the same double.
pub fn real_text(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let size = x.abs();
    if size != 0.0 && !(1e-5..1e15).contains(&size) { format!("{x:e}") } else { format!("{x:?}") }
}

/// The total degree of a term in its symbols; what orders a printed sum.
fn degree(term: &Expr) -> BigRat {
    let one = |f: &Expr| {
        let (base, exponent) = split_power(f);
        if base.is_number() {
            return BigRat::zero();
        }
        exponent.map_or_else(|| Some(BigRat::one()), Expr::as_rat).unwrap_or_else(BigRat::one)
    };
    match term.args_of("Times") {
        Some(factors) => factors.iter().map(one).fold(BigRat::zero(), |a, b| a + b),
        None if term.is_number() => BigRat::zero(),
        None => one(term),
    }
}

pub(crate) fn is_negative_term(term: &Expr) -> bool {
    term.is_negative() || term.args_of("Times").and_then(<[Expr]>::first).is_some_and(Expr::is_negative)
}

/// The terms of a sum in reading order: the highest degree first, and among equals those that add before those that subtract.
pub(crate) fn display_terms(terms: &[Expr]) -> Vec<&Expr> {
    let mut out: Vec<_> = terms.iter().collect();
    out.sort_by_cached_key(|t| (Reverse(degree(t)), is_negative_term(t)));
    out
}

/// A term's absolute value for text after a minus sign.
pub(crate) fn without_sign(term: &Expr) -> Expr {
    match term {
        Expr::Call(_, args) => {
            let first = without_sign(&args[0]);
            let rest = &args[1..];
            match rest {
                [only] if first.is_one() => only.clone(),
                _ if first.is_one() => Expr::call("Times", rest.to_vec()),
                _ => Expr::call("Times", std::iter::once(first).chain(rest.iter().cloned()).collect::<Vec<_>>()),
            }
        }
        Expr::Quantity(q) => Expr::Quantity(Box::new(q.neg())),
        Expr::Real(x) => Expr::Real(-x),
        _ => term.as_rat().map_or_else(|| term.clone(), |r| Expr::rat(-r)),
    }
}

/// A product as numerator and denominator factors, by the signs of the exponents.
pub(crate) fn fraction(e: &Expr) -> (Vec<Expr>, Vec<Expr>) {
    let (mut over, mut under) = (Vec::new(), Vec::new());
    let factors = e.args_of("Times").unwrap_or(std::slice::from_ref(e));
    for f in factors {
        if let Expr::Rat(r) = f {
            if *r.num() != BigInt::one() {
                over.push(Expr::Int(r.num().clone()));
            }
            under.push(Expr::Int(r.den().clone()));
            continue;
        }
        let (base, exponent) = split_power(f);
        match exponent.filter(|n| is_negative_term(n)) {
            Some(n) if !base.is_sym("E") => {
                let n = without_sign(n);
                under.push(if n.is_one() { base.clone() } else { Expr::call("Power", [base.clone(), n]) });
            }
            _ => over.push(f.clone()),
        }
    }
    (over, under)
}

/// The text of an expression, which parses back to it.
pub fn to_text(e: &Expr) -> String {
    let mut out = String::new();
    text(e, 0, &mut out);
    out
}

fn wrapped(own: u8, least: u8, out: &mut String, body: impl FnOnce(&mut String)) {
    if own < least {
        out.push('(');
        body(out);
        out.push(')');
    } else {
        body(out);
    }
}

fn joined(items: &[Expr], out: &mut String) {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        text(item, 0, out);
    }
}

fn quoted(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
}

fn is_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_alphabetic() || c == '_') && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn interval(i: &Interval, out: &mut String) {
    let _ = write!(out, "interval({}, {})", real_text(i.lo()), real_text(i.hi()));
}

/// `|x, y| body`
fn function(params: &[&Expr], body: &Expr, out: &mut String) {
    out.push('|');
    for (i, p) in params.iter().enumerate() {
        out.push_str(if i > 0 { ", " } else { "" });
        text(p, 0, out);
    }
    out.push_str("| ");
    text(body, 0, out);
}

fn number(n: &str, negative: bool, own: u8, least: u8, out: &mut String) {
    wrapped(if negative { level::SUM } else { own }, least, out, |out| out.push_str(n));
}

fn text(e: &Expr, least: u8, out: &mut String) {
    match e {
        Expr::Int(n) => number(&n.to_string(), n.is_negative(), level::ATOM, least, out),
        Expr::Rat(r) => number(&r.to_string(), r.is_negative(), level::PRODUCT, least, out),
        Expr::Real(x) => number(&real_text(*x), *x < 0.0, level::ATOM, least, out),
        Expr::Complex(re, im) => wrapped(level::SUM, least, out, |out| {
            if *re != 0.0 {
                out.push_str(&real_text(*re));
                out.push_str(if *im < 0.0 { " - " } else { " + " });
                out.push_str(&real_text(im.abs()));
            } else {
                out.push_str(&real_text(*im));
            }
            out.push_str("*i");
        }),
        Expr::Interval(i) => interval(i, out),
        Expr::Quantity(q) => {
            let (value, unit) = q.shown();
            out.push_str("qty(");
            match &value {
                ScalarVal::Interval(i) => interval(i, out),
                value => out.push_str(&value.to_string()),
            }
            out.push_str(", ");
            quoted(&unit, out);
            out.push(')');
        }
        Expr::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Expr::Str(s) => quoted(s, out),
        Expr::Sym(s) => out.push_str(&names::of_symbol(s.name())),
        Expr::Assoc(pairs) => {
            out.push('{');
            for (i, (k, v)) in pairs.iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                match k {
                    Expr::Str(s) if is_name(s) => out.push_str(s),
                    Expr::Str(s) => quoted(s, out),
                    k => quoted(&to_text(k), out),
                }
                out.push_str(": ");
                text(v, 0, out);
            }
            out.push('}');
        }
        Expr::Table(t) => {
            let _ = write!(out, "dataset({} rows of {})", t.rows.len(), t.columns.join(", "));
        }
        Expr::Graphic(g) => text(&g.to_expr(), least, out),
        Expr::PackedF64(..) | Expr::PackedI64(..) | Expr::PackedC64(..) => {
            out.push('[');
            joined(&e.items().unwrap_or_default(), out);
            out.push(']');
        }
        Expr::Call(head, args) => call(e, head, args, least, out),
    }
}

fn call(e: &Expr, head: &Expr, args: &[Expr], least: u8, out: &mut String) {
    let name = head.as_sym().map_or("", |s| s.name());
    match (name, args) {
        ("List", _) => {
            out.push('[');
            joined(args, out);
            out.push(']');
        }
        ("Plus", [_, _, ..]) => wrapped(level::SUM, least, out, |out| {
            for (i, term) in display_terms(args).into_iter().enumerate() {
                let negative = is_negative_term(term);
                match (i, negative) {
                    (0, false) => {}
                    (0, true) => out.push('-'),
                    (_, true) => out.push_str(" - "),
                    (_, false) => out.push_str(" + "),
                }
                if negative { text(&without_sign(term), level::PRODUCT, out) } else { text(term, level::SUM + 1, out) }
            }
        }),
        ("Times", [_, _, ..]) => {
            if is_negative_term(e) {
                return wrapped(level::SUM, least, out, |out| {
                    out.push('-');
                    text(&without_sign(e), level::PRODUCT, out);
                });
            }
            let (over, under) = fraction(e);
            wrapped(level::PRODUCT, least, out, |out| {
                product(&over, level::PRODUCT, out);
                if !under.is_empty() {
                    out.push('/');
                    if let [only] = &under[..] {
                        text(only, level::PRODUCT + 1, out);
                    } else {
                        out.push('(');
                        product(&under, level::PRODUCT, out);
                        out.push(')');
                    }
                }
            });
        }
        ("Power", [base, n]) => {
            if n.as_rat().is_some_and(|r| r == BigRat::from_ratio(1, 2).unwrap_or_default()) {
                out.push_str("sqrt(");
                text(base, 0, out);
                out.push(')');
            } else if n.is_negative() && !base.is_sym("E") {
                wrapped(level::PRODUCT, least, out, |out| {
                    out.push_str("1/");
                    let (_, under) = fraction(e);
                    text(&under[0], level::PRODUCT + 1, out);
                });
            } else {
                wrapped(level::POWER, least, out, |out| {
                    text(base, level::POWER + 1, out);
                    out.push_str("**");
                    text(n, level::POWER, out);
                });
            }
        }
        ("Not", [p]) => wrapped(level::PREFIX, least, out, |out| {
            out.push('!');
            text(p, level::PREFIX, out);
        }),
        ("Function", [params, body]) => wrapped(level::FUNCTION, least, out, |out| match params.items() {
            Some(params) => function(&params.iter().collect::<Vec<_>>(), body, out),
            None => function(&[params], body, out),
        }),
        ("Span" | "SpanTo", [from, to, step @ ..]) => {
            let op = if name == "Span" { ".." } else { "..=" };
            range(from, op, to, step.first(), least, out);
        }
        // Its table is data, not something to read.
        ("InterpolatingFunction", [Expr::PackedF64(_, t), _, _]) if !t.is_empty() => {
            let _ = write!(out, "interpolating_function({}..{}, {} points)", real_text(t[0]), real_text(t[t.len() - 1]), t.len());
        }
        ("D", [f, x]) if x.args_of("List").is_some_and(|x| x.len() == 2) => {
            out.push_str("diff(");
            joined(&[std::slice::from_ref(f), x.args_of("List").unwrap_or_default()].concat(), out);
            out.push(')');
        }
        ("Limit", [f, target, rest @ ..]) if target.args_of("Rule").is_some_and(|r| r.len() == 2) => {
            let [x, to] = target.args_of("Rule").unwrap_or_default() else { return };
            out.push_str("limit(");
            function(&[x], f, out);
            for a in std::iter::once(to).chain(rest) {
                out.push_str(", ");
                text(a, 0, out);
            }
            out.push(')');
        }
        _ => {
            if let (Some((op, own)), [first, rest @ ..]) = (infix(name), args) {
                if !rest.is_empty() {
                    return wrapped(own, least, out, |out| {
                        text(first, own + 1, out);
                        for next in rest {
                            out.push_str(op);
                            text(next, own + 1, out);
                        }
                    });
                }
            }
            match head.as_sym() {
                Some(s) => out.push_str(&names::of_head(s.name())),
                None => match head.args_of("Derivative") {
                    // The function and which derivative: `derivative(f, 1)(x)`.
                    Some(_) => text(head, level::ATOM, out),
                    None => match head {
                        Expr::Call(d, f) if d.args_of("Derivative").is_some() => {
                            out.push_str("derivative(");
                            joined(&[&f[..], d.args_of("Derivative").unwrap_or_default()].concat(), out);
                            out.push(')');
                        }
                        _ => text(head, level::ATOM, out),
                    },
                },
            }
            out.push('(');
            let over = ranges(name, args);
            if over.is_empty() {
                joined(args, out);
            } else {
                function(&over.iter().map(|o| o.variable).collect::<Vec<_>>(), &args[0], out);
                let op = if matches!(name, "Sum" | "Product" | "NSum" | "NProduct" | "Table") { "..=" } else { ".." };
                for o in &over {
                    out.push_str(", ");
                    range(o.from.unwrap_or(&Expr::one()), op, o.to, o.step, 0, out);
                }
                for a in &args[1 + over.len()..] {
                    out.push_str(", ");
                    text(a, 0, out);
                }
            }
            out.push(')');
        }
    }
}

fn range(from: &Expr, op: &str, to: &Expr, step: Option<&Expr>, least: u8, out: &mut String) {
    let own = if step.is_some() { level::ATOM } else { level::RANGE };
    wrapped(own, least, out, |out| {
        out.push_str(if step.is_some() { "(" } else { "" });
        text(from, level::RANGE + 1, out);
        out.push_str(op);
        text(to, level::RANGE + 1, out);
        if let Some(step) = step {
            out.push_str(").step(");
            text(step, 0, out);
            out.push(')');
        }
    });
}

/// The function and the order of `f''`.
pub(crate) fn derivative_of(head: &Expr) -> Option<(&Expr, usize)> {
    let Expr::Call(d, f) = head else { return None };
    let [Expr::Int(n)] = d.args_of("Derivative")? else { return None };
    Some((f.first()?, n.to_u64().filter(|n| (1..=3).contains(n))? as usize))
}

fn product(factors: &[Expr], least: u8, out: &mut String) {
    if factors.is_empty() {
        out.push('1');
    }
    for (i, f) in factors.iter().enumerate() {
        if i > 0 {
            out.push('*');
        }
        text(f, if factors.len() > 1 { level::PRODUCT + 1 } else { least }, out);
    }
}

/// The expression as nested calls, nothing abbreviated.
pub fn to_full_form(e: &Expr) -> String {
    let mut out = String::new();
    full(e, &mut out);
    out
}

fn full(e: &Expr, out: &mut String) {
    let mut call = |head: &str, args: &[Expr]| {
        out.push_str(head);
        out.push('(');
        for (i, a) in args.iter().enumerate() {
            out.push_str(if i > 0 { ", " } else { "" });
            full(a, out);
        }
        out.push(')');
    };
    match e {
        Expr::Rat(r) => call("rat", &[Expr::Int(r.num().clone()), Expr::Int(r.den().clone())]),
        Expr::Complex(re, im) => call("complex", &[Expr::Real(*re), Expr::Real(*im)]),
        Expr::Interval(i) => call("interval", &[Expr::Real(i.lo()), Expr::Real(i.hi())]),
        Expr::Quantity(q) => {
            let unit = q.unit_hint.as_ref().map_or_else(|| q.dim.units(), |u| u.to_string());
            let value = match &q.value {
                ScalarVal::Exact(r) => Expr::rat(r.clone()),
                ScalarVal::Real(x) => Expr::Real(*x),
                ScalarVal::Interval(i) => Expr::Interval(*i),
            };
            call("qty", &[value, Expr::string(&unit)]);
        }
        Expr::Call(head, args) => match &**head {
            Expr::Sym(s) => call(&names::of_head(s.name()), args),
            other => {
                let head = to_full_form(other);
                call(&head, args);
            }
        },
        Expr::Assoc(pairs) => call("association", &pairs.iter().map(|(k, v)| Expr::rule(k.clone(), v.clone())).collect::<Vec<_>>()),
        Expr::PackedF64(..) | Expr::PackedI64(..) | Expr::PackedC64(..) => call("list", &e.items().unwrap_or_default()),
        Expr::Graphic(g) => full(&g.to_expr(), out),
        _ => text(e, 0, out),
    }
}

/// TeX for an expression, set as [`typeset::expr`] sets it.
pub fn to_latex(e: &Expr) -> String {
    typeset::latex(&typeset::expr(e))
}
