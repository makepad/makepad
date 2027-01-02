//! What a text of mathematics needs before the VM reads it.
//!
//! The VM computes with a host's objects (`x + 1` for a symbol `x`), but it compares, branches and counts with plain values
//! only. So the operators it would answer wrongly for a term are written as calls here, from the syntax tree: `a == b` is
//! `maths_eq(a, b)`, `a..b` is `maths_range(a, b)`, a condition is `maths_truth(c)`, `z.re` is `maths_part(z, "re")`.
//! Everything else stays byte for byte, and every line stays the line it was.
//!
//! The same walk finds the names a text uses and does not define: a document orders its definitions by them, and those that
//! nothing defines are symbols.

use crate::error::Result;
use crate::syntax::splash;
use makepad_script::syntax::{Grouped, Kind, Node};
use std::collections::HashSet;
use std::ops::Range;

/// A name a text reads from around it.
#[derive(Clone, Debug, PartialEq)]
pub struct Free {
    pub name: String,
    /// Whether it is called somewhere: a function, never a symbol.
    pub called: bool,
    pub span: Range<usize>,
}

/// A text for the VM.
#[derive(Clone, Debug, Default)]
pub struct Lowered {
    pub code: String,
    pub free: Vec<Free>,
    /// The names it defines at its top, in order.
    pub defines: Vec<String>,
}

/// The parts of a value that read as fields.
const PARTS: [&str; 5] = ["re", "im", "abs", "conj", "arg"];

/// Prepares a text. `units` is whether `u.km` is a unit: not where the reader has a `u` of their own.
pub fn lower(source: &str, units: bool) -> Result<Lowered> {
    let tree = splash(source)?;
    let mut w = Writer { source, out: Lowered::default(), scopes: vec![HashSet::new()], units };
    let stmts = tree.statements();
    let mut at = 0;
    for s in stmts {
        w.gap(at, s.span.start);
        w.top(s);
        at = s.span.end;
    }
    w.gap(at, source.len());
    // A definition has the value it defines.
    if let Some(name) = stmts.last().and_then(defined) {
        w.out.code.push('\n');
        w.out.code.push_str(name);
    }
    Ok(w.out)
}

/// The name a statement defines.
fn defined(n: &Node) -> Option<&str> {
    match &n.kind {
        Kind::Let { names, .. } if names.len() == 1 => Some(&names[0]),
        Kind::Fn { name, .. } => name.as_deref(),
        Kind::Assign { target, op, .. } if op == "=" => target.ident().filter(|t| !t.contains('.')),
        _ => None,
    }
}

struct Writer<'s> {
    source: &'s str,
    out: Lowered,
    /// The names in sight, innermost last.
    scopes: Vec<HashSet<String>>,
    units: bool,
}

impl Writer<'_> {
    fn gap(&mut self, from: usize, to: usize) {
        if from < to {
            self.out.code.push_str(&self.source[from..to]);
        }
    }

    fn put(&mut self, text: &str) {
        self.out.code.push_str(text);
    }

    fn bind(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string());
        }
    }

    fn is_bound(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.contains(name))
    }

    /// Notes a use of a name: of a path, its first word.
    fn uses(&mut self, path: &str, at: usize, called: bool) {
        let name = path.split('.').next().unwrap_or(path);
        if name.is_empty() || matches!(name, "true" | "false" | "nil" | "me" | "self" | "scope" | "mod" | "_") || self.is_bound(name) {
            return;
        }
        let called = called && name.len() == path.len();
        match self.out.free.iter_mut().find(|f| f.name == name) {
            Some(f) => f.called |= called,
            None => self.out.free.push(Free { name: name.to_string(), called, span: at..at + name.len() }),
        }
    }

    /// A statement at the top of the text.
    fn top(&mut self, n: &Node) {
        if let (Kind::Assign { target, value, .. }, Some(name)) = (&n.kind, defined(n)) {
            if !self.is_bound(name) {
                self.put("let ");
                if matches!(value.kind, Kind::Fn { .. }) {
                    // It may call itself.
                    self.bind(name);
                }
                self.gap(target.span.start, target.span.end);
                self.rest_of_assign(n);
                self.bind(name);
                self.define(name);
                return;
            }
        }
        self.node(n);
        match &n.kind {
            Kind::Let { names, .. } => names.iter().for_each(|n| self.define(n)),
            Kind::Fn { name: Some(name), .. } => self.define(name),
            _ => {}
        }
    }

    fn define(&mut self, name: &str) {
        if !self.out.defines.iter().any(|d| d == name) {
            self.out.defines.push(name.to_string());
        }
    }

    fn rest_of_assign(&mut self, n: &Node) {
        if let Kind::Assign { target, value, op, .. } = &n.kind {
            // The VM adds to a place with its own arithmetic alone: `s += x` is `s = s + x`.
            if let (Some(op), Some(_)) = (op.strip_suffix('=').filter(|op| matches!(*op, "+" | "-" | "*" | "/" | "%")), target.ident()) {
                self.put(" = ");
                self.gap(target.span.start, target.span.end);
                self.put(&format!(" {op} ("));
                self.breaks(target.span.end, value.span.start);
                self.node(value);
                self.put(")");
                return self.gap(value.span.end, n.span.end);
            }
            self.gap(target.span.end, value.span.start);
            self.node(value);
            self.gap(value.span.end, n.span.end);
        }
    }

    /// Children in order with the text between them.
    fn through(&mut self, n: &Node) {
        let mut at = n.span.start;
        let mut children = Vec::new();
        n.for_each_child(&mut |c| children.push(c));
        for c in children {
            self.gap(at, c.span.start);
            self.node(c);
            at = c.span.end;
        }
        self.gap(at, n.span.end);
    }

    fn scoped(&mut self, names: impl IntoIterator<Item = String>, write: impl FnOnce(&mut Self)) {
        self.scopes.push(names.into_iter().collect());
        write(self);
        self.scopes.pop();
    }

    /// `name(node)`
    fn wrapped(&mut self, name: &str, n: &Node) {
        self.put(name);
        self.put("(");
        self.node(n);
        self.put(")");
    }

    /// A condition: true or false, never a statement about a symbol.
    fn condition(&mut self, n: &Node) {
        match &n.kind {
            Kind::Paren { items, .. } if items.len() == 1 => self.condition(&items[0]),
            _ => self.wrapped("maths_truth", n),
        }
    }

    fn node(&mut self, n: &Node) {
        match &n.kind {
            Kind::Chain { .. } => self.grouped(&n.grouped()),
            Kind::Number(value) => self.number(n, *value),
            Kind::Ident(path) => self.path(n, path),
            Kind::Call { callee, args, .. } => {
                match callee.ident() {
                    // `mod` is the root of the VM's modules, and a word to a mathematician.
                    Some("mod") => self.put("modulo"),
                    Some(path) => match path.rsplit_once('.') {
                        Some((of, method)) => {
                            self.path(callee, of);
                            self.put(".");
                            self.put(method);
                        }
                        None => {
                            self.uses(path, callee.span.start, true);
                            self.gap(callee.span.start, callee.span.end);
                        }
                    },
                    None => match &callee.kind {
                        // The method itself, not the part it is named after.
                        Kind::Member { base, .. } => {
                            self.node(base);
                            self.gap(base.span.end, callee.span.end);
                        }
                        _ => self.node(callee),
                    },
                }
                let mut at = callee.span.end;
                for a in args {
                    self.gap(at, a.span.start);
                    self.node(a);
                    at = a.span.end;
                }
                self.gap(at, n.span.end);
            }
            Kind::Member { base, name, .. } if PARTS.contains(&name.as_str()) => {
                self.put("maths_part(");
                self.node(base);
                self.put(", \"");
                self.put(name);
                self.put("\")");
            }
            Kind::Index { base, index, .. } => {
                self.put("maths_index(");
                self.node(base);
                self.put(", ");
                self.node(index);
                self.put(")");
            }
            Kind::Unary { op, operand } if op == "!" => self.wrapped("maths_not", operand),
            Kind::Let { names, .. } => {
                self.through(n);
                names.iter().for_each(|n| self.bind(n));
            }
            Kind::Assign { target, .. } => {
                match target.ident() {
                    Some(path) => {
                        self.uses(path, target.span.start, false);
                        self.gap(target.span.start, target.span.end);
                    }
                    // The place itself, not what it holds.
                    None => match &target.kind {
                        Kind::Index { base, index, .. } => {
                            self.node(base);
                            self.gap(base.span.end, index.span.start);
                            self.node(index);
                            self.gap(index.span.end, target.span.end);
                        }
                        _ => self.through(target),
                    },
                }
                self.rest_of_assign(n);
            }
            Kind::Fn { name, params, body, .. } => {
                if let Some(name) = name {
                    self.bind(name);
                }
                self.gap(n.span.start, body.span.start);
                self.scoped(params.iter().map(|p| p.name.clone()), |w| w.node(body));
                self.gap(body.span.end, n.span.end);
            }
            Kind::Block(_) => self.scoped([], |w| w.through(n)),
            Kind::For { binding, iter, body } => {
                self.gap(n.span.start, iter.span.start);
                self.wrapped("maths_each", iter);
                self.gap(iter.span.end, body.span.start);
                let names = self.source[binding.clone()].split(',').map(|s| s.trim().to_string()).collect::<Vec<_>>();
                self.scoped(names, |w| w.node(body));
                self.gap(body.span.end, n.span.end);
            }
            Kind::If { cond, then, otherwise } => {
                self.gap(n.span.start, cond.span.start);
                self.condition(cond);
                self.gap(cond.span.end, then.span.start);
                self.node(then);
                let mut at = then.span.end;
                if let Some(o) = otherwise {
                    self.gap(at, o.span.start);
                    self.node(o);
                    at = o.span.end;
                }
                self.gap(at, n.span.end);
            }
            Kind::While { cond, body } => {
                self.gap(n.span.start, cond.span.start);
                self.condition(cond);
                self.gap(cond.span.end, body.span.start);
                self.node(body);
                self.gap(body.span.end, n.span.end);
            }
            Kind::Match { subject, .. } => {
                let mut at = n.span.start;
                let mut children = Vec::new();
                n.for_each_child(&mut |c| children.push(c));
                for (i, c) in children.into_iter().enumerate() {
                    self.gap(at, c.span.start);
                    if i == 0 { self.wrapped("maths_plain", subject) } else { self.node(c) }
                    at = c.span.end;
                }
                self.gap(at, n.span.end);
            }
            _ => self.through(n),
        }
    }

    /// A whole number that a double cannot hold keeps its digits.
    fn number(&mut self, n: &Node, value: f64) {
        let text = n.text(self.source);
        if value.abs() > 9_007_199_254_740_992.0 && text.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
            self.put("maths_int(\"");
            let digits: String = text.chars().filter(|c| *c != '_').collect();
            self.put(&digits);
            self.put("\")");
        } else {
            self.gap(n.span.start, n.span.end);
        }
    }

    fn path(&mut self, n: &Node, path: &str) {
        let words: Vec<&str> = path.split('.').collect();
        if let (["u", unit], true, false) = (&words[..], self.units, self.is_bound("u")) {
            return self.put(&format!("maths_unit(\"{unit}\")"));
        }
        self.uses(path, n.span.start, false);
        // A path in front of a method is shorter than its node.
        let parts = words.iter().skip(1).rev().take_while(|w| PARTS.contains(w)).count();
        if parts == 0 {
            return self.put(path);
        }
        (0..parts).for_each(|_| self.put("maths_part("));
        self.put(&words[..words.len() - parts].join("."));
        for p in &words[words.len() - parts..] {
            self.put(&format!(", \"{p}\")"));
        }
    }

    fn grouped(&mut self, g: &Grouped) {
        let Grouped::Binary { op, op_span, lhs, rhs } = g else {
            let Grouped::Operand(n) = g else { return };
            return self.node(n);
        };
        let is_comparison = |op: &str| matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=");
        match *op {
            op if is_comparison(op) => {
                // `a < b < c` says two things.
                if let Grouped::Binary { op: before, rhs: middle, .. } = &**lhs {
                    if is_comparison(before) {
                        self.put("maths_and(");
                        self.grouped(lhs);
                        self.put(", fn() { ");
                        self.call(call_of(op), middle, op_span, rhs);
                        return self.put(" })");
                    }
                }
                self.call(call_of(op), lhs, op_span, rhs);
            }
            "&&" | "||" | "and" | "or" => {
                self.put(if matches!(*op, "&&" | "and") { "maths_and(" } else { "maths_or(" });
                self.grouped(lhs);
                self.breaks(lhs.span().end, rhs.span().start);
                // The right side runs only when the left one leaves it open.
                self.put(", fn() { ");
                self.grouped(rhs);
                self.put(" })");
            }
            "**" => self.call(if is_literal(lhs) && is_literal(rhs) { "maths_power" } else { "maths_raise" }, lhs, op_span, rhs),
            ".." | "..=" if !(is_literal(lhs) && is_literal(rhs)) => {
                self.put(if *op == ".." { "maths_range(" } else { "maths_range_to(" });
                self.grouped(lhs);
                self.put(", ");
                self.grouped(rhs);
                self.put(")");
            }
            _ => {
                self.grouped(lhs);
                self.gap(lhs.span().end, rhs.span().start);
                self.grouped(rhs);
            }
        }
    }

    fn call(&mut self, name: &str, lhs: &Grouped, _op: &Range<usize>, rhs: &Grouped) {
        self.put(name);
        self.put("(");
        self.grouped(lhs);
        self.put(", ");
        self.breaks(lhs.span().end, rhs.span().start);
        self.grouped(rhs);
        self.put(")");
    }

    /// The line breaks between two places, so that later lines keep their numbers.
    fn breaks(&mut self, from: usize, to: usize) {
        let n = self.source[from..to].matches('\n').count();
        (0..n).for_each(|_| self.put("\n"));
    }
}

/// The function that a comparison is a call of.
pub(super) fn call_of(op: &str) -> &'static str {
    match op {
        "==" => "maths_eq",
        "!=" => "maths_ne",
        "<" => "maths_lt",
        "<=" => "maths_le",
        ">" => "maths_gt",
        _ => "maths_ge",
    }
}

fn is_literal(g: &Grouped) -> bool {
    fn number(n: &Node) -> bool {
        match &n.kind {
            Kind::Number(_) => true,
            Kind::Unary { op, operand } => op == "-" && number(operand),
            _ => false,
        }
    }
    matches!(g, Grouped::Operand(n) if number(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(source: &str) -> String {
        lower(source, true).unwrap().code
    }

    fn free(source: &str) -> Vec<String> {
        lower(source, true).unwrap().free.into_iter().map(|f| f.name).collect()
    }

    #[test]
    fn operators_the_vm_cannot_read_become_calls() {
        assert_eq!(code("sin(x)**2 + 1"), "maths_raise(sin(x), 2) + 1");
        assert_eq!(code("a + b == c*2"), "maths_eq(a + b, c*2)");
        assert_eq!(code("0 < x < 1"), "maths_and(maths_lt(0, x), fn() { maths_lt(x, 1) })");
        assert_eq!(code("sum(|k| 1/k, 1..=n)"), "sum(|k| 1/k, maths_range_to(1, n))");
        assert_eq!(code("plot(f, -3..12)"), "plot(f, -3..12)");
        assert_eq!(code("(z**2).re + w.im"), "maths_part((maths_raise(z, 2)), \"re\") + maths_part(w, \"im\")");
        assert_eq!(code("xs[i + 1] + (3*u.km).to(\"m\")"), "maths_index(xs, i + 1) + (3*maths_unit(\"km\")).to(\"m\")");
        assert_eq!(code("2**100"), "maths_power(2, 100)");
        assert_eq!(code("a = 3"), "let a = 3\na");
        assert_eq!(code("mod(7, 3) + 12345678901234567890"), "modulo(7, 3) + maths_int(\"12345678901234567890\")");
        assert_eq!(code("|x| if x > 0 { x } else { -x }"), "|x| if maths_truth(maths_gt(x, 0)) { x } else { -x }");
    }

    #[test]
    fn free_names_are_those_nothing_in_the_text_defines() {
        assert_eq!(free("|x| a*x + b.re"), ["a", "b"]);
        assert_eq!(free("fn f(x) { let y = x + c\n y*f(x - 1) }"), ["c"]);
        assert_eq!(free("x = x + 1"), ["x"]);
        assert_eq!(free("let s = 0\nfor i in 0..n { s = s + i }\ns"), ["n"]);
        assert_eq!(free("plot(f, 0..1, {color: c})"), ["plot", "f", "c"]);
        assert!(lower("g(2)", true).unwrap().free[0].called);
    }
}
