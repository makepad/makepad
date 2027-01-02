//! Source text: what was written, node by node ([`Syntax`]), and the printers.
//!
//! The text is Splash and Splash's own parser reads it ([`makepad_script::syntax`]). The tree here is that one with the
//! operators grouped and every node numbered: it keeps what the reader typed (`x + x` stays `x + x`) and where, so a view
//! can edit one number in place.

pub mod names;
pub mod printer;
pub mod typeset;

use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, times};
use crate::expr::Expr;
use crate::num::BigRat;
use makepad_script::syntax::{Grouped, Kind, Node};
use std::ops::Range;
use std::sync::Arc;

/// One occurrence in a source text: ids count nodes in reading order from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OccId(pub u32);

impl OccId {
    /// The name of the occurrence's part in a typeset formula.
    pub fn part_name(self) -> String {
        format!("occ{}", self.0)
    }

    /// The occurrence a part name stands for.
    pub fn from_part_name(name: &str) -> Option<OccId> {
        name.strip_prefix("occ")?.parse().ok().map(OccId)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxKind {
    /// A literal's exact value; its text is the source at the span.
    Number(BigRat),
    /// A name or a dotted path.
    Name(Arc<str>),
    Text(Arc<str>),
    /// `[a, b]`
    List,
    /// `{name: value}`: the names of the fields; one without a name is empty.
    Object(Vec<Arc<str>>),
    /// The function, then the arguments.
    Call,
    /// `e[i]`: the value, then the index.
    Index,
    /// `e.name`
    Member(Arc<str>),
    /// `( )` around one expression.
    Group,
    /// Terms, each with whether it is subtracted.
    Sum(Vec<bool>),
    /// Factors, each with whether it divides.
    Product(Vec<bool>),
    /// `a**b`
    Power,
    /// `a < b <= c`: the operators between the operands.
    Compare(Vec<Arc<str>>),
    /// Any other operator between two operands.
    Infix(Arc<str>),
    Prefix(Arc<str>),
    /// `let name = value` or `name = value`.
    Define(Arc<str>),
    /// `|x, y| body`, or `fn name(x, y) { body }`: name and parameters; the child is the body.
    Function { name: Option<Arc<str>>, params: Vec<Arc<str>> },
    /// Statements one after the other.
    Block,
    /// Anything else (a loop, a condition): code, shown as it is written.
    Code,
}

/// A node of the source tree.
#[derive(Clone, Debug, PartialEq)]
pub struct SyntaxNode {
    pub kind: SyntaxKind,
    /// Its bytes in the source.
    pub span: Range<usize>,
    pub occ: OccId,
    pub children: Vec<SyntaxNode>,
}

impl SyntaxNode {
    /// The node of an occurrence, in this subtree.
    pub fn find(&self, occ: OccId) -> Option<&SyntaxNode> {
        if self.occ == occ {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(occ))
    }

    /// Calls `f` with every node, parents first.
    pub fn walk(&self, f: &mut dyn FnMut(&SyntaxNode)) {
        f(self);
        self.children.iter().for_each(|c| c.walk(f));
    }
}

/// A parsed source text: one expression or definition, or a block of several.
#[derive(Clone, Debug, PartialEq)]
pub struct Syntax {
    pub source: Arc<str>,
    pub root: SyntaxNode,
}

/// Splash's own tree of a text, or its first error.
pub(crate) fn splash(source: &str) -> Result<makepad_script::syntax::Syntax> {
    let tree = makepad_script::syntax::parse(source).map_err(|e| MathsError::parse(e.at..next_boundary(source, e.at), e.message))?;
    match tree.diagnostics().first() {
        Some(e) => Err(MathsError::parse(e.at..next_boundary(source, e.at), e.message.clone())),
        None => Ok(tree),
    }
}

/// The end of the character at a byte, or the end of the text.
fn next_boundary(source: &str, at: usize) -> usize {
    (at + 1..source.len()).find(|&i| source.is_char_boundary(i)).unwrap_or(source.len()).max(at)
}

/// Parses a source text.
pub fn parse(source: &str) -> Result<Syntax> {
    let tree = splash(source)?;
    let mut reader = Reader { source, next: 0 };
    let root = match tree.statements() {
        [one] => reader.node(one),
        [] => return Err(MathsError::parse(0..source.len(), "there is nothing to read")),
        many => reader.inner(0..source.len(), |r| (SyntaxKind::Block, many.iter().map(|s| r.node(s)).collect())),
    };
    Ok(Syntax { source: source.into(), root })
}

/// Turns Splash's nodes into numbered ones.
struct Reader<'s> {
    source: &'s str,
    next: u32,
}

impl Reader<'_> {
    /// A node whose number comes before those of its children.
    fn inner(&mut self, span: Range<usize>, read: impl FnOnce(&mut Self) -> (SyntaxKind, Vec<SyntaxNode>)) -> SyntaxNode {
        let occ = OccId(self.next);
        self.next += 1;
        let (kind, children) = read(self);
        SyntaxNode { kind, span, occ, children }
    }

    fn all(&mut self, nodes: &[Node]) -> Vec<SyntaxNode> {
        nodes.iter().map(|n| self.node(n)).collect()
    }

    fn node(&mut self, n: &Node) -> SyntaxNode {
        if let Kind::Chain { .. } = n.kind {
            return self.grouped(&n.grouped());
        }
        self.inner(n.span.clone(), |r| match &n.kind {
            Kind::Number(x) => (SyntaxKind::Number(literal(n.text(r.source), *x)), Vec::new()),
            Kind::Ident(name) => (SyntaxKind::Name(name.as_str().into()), Vec::new()),
            Kind::Str(text) => (SyntaxKind::Text(text.as_str().into()), Vec::new()),
            Kind::Array { items, .. } => (SyntaxKind::List, r.all(items)),
            Kind::Paren { items, .. } if items.len() == 1 => (SyntaxKind::Group, r.all(items)),
            Kind::Object { fields, .. } => {
                let names = fields.iter().map(|f| f.name.as_deref().unwrap_or("").into()).collect();
                (SyntaxKind::Object(names), fields.iter().map(|f| r.node(&f.value)).collect())
            }
            Kind::Call { callee, args, .. } => {
                let mut children = vec![r.node(callee)];
                children.extend(r.all(args));
                (SyntaxKind::Call, children)
            }
            Kind::Index { base, index, .. } => (SyntaxKind::Index, vec![r.node(base), r.node(index)]),
            Kind::Member { base, name, .. } => (SyntaxKind::Member(name.as_str().into()), vec![r.node(base)]),
            Kind::Unary { op, operand } => (SyntaxKind::Prefix(op.as_str().into()), vec![r.node(operand)]),
            Kind::Let { names, value: Some(value), .. } if names.len() == 1 => (SyntaxKind::Define(names[0].as_str().into()), vec![r.node(value)]),
            Kind::Assign { target, op, value, .. } if op == "=" && target.ident().is_some() => {
                (SyntaxKind::Define(target.ident().unwrap_or_default().into()), vec![r.node(value)])
            }
            Kind::Fn { name, params, body, .. } => {
                // `[value]` reads as the value.
                let body = match body.block().map(|b| &b.stmts[..]) {
                    Some([only]) => only,
                    _ => body,
                };
                (SyntaxKind::Function { name: name.as_deref().map(Arc::from), params: params.iter().map(|p| p.name.as_str().into()).collect() }, vec![r.node(body)])
            }
            Kind::Block(block) => (SyntaxKind::Block, r.all(&block.stmts)),
            _ => {
                let mut children = Vec::new();
                n.for_each_child(&mut |c| children.push(r.node(c)));
                (SyntaxKind::Code, children)
            }
        })
    }

    /// Operators of one kind side by side make one node: a sum with its terms, a product with its factors.
    fn grouped(&mut self, g: &Grouped) -> SyntaxNode {
        let Grouped::Binary { op, lhs, rhs, .. } = g else {
            let Grouped::Operand(n) = g else { unreachable!() };
            return self.node(n);
        };
        fn family(op: &str) -> u8 {
            match op {
                "+" | "-" => 1,
                "*" | "/" => 2,
                "==" | "!=" | "<" | "<=" | ">" | ">=" => 3,
                _ => 0,
            }
        }
        let own = family(op);
        if own == 0 {
            return self.inner(g.span(), |r| {
                let kind = if *op == "**" { SyntaxKind::Power } else { SyntaxKind::Infix((*op).into()) };
                (kind, vec![r.grouped(lhs), r.grouped(rhs)])
            });
        }
        let (mut first, mut rest) = (&**lhs, vec![(*op, &**rhs)]);
        while let Grouped::Binary { op, lhs, rhs, .. } = first {
            if family(op) != own {
                break;
            }
            rest.push((op, rhs));
            first = lhs;
        }
        rest.reverse();
        self.inner(g.span(), |r| {
            let mut children = vec![r.grouped(first)];
            children.extend(rest.iter().map(|(_, e)| r.grouped(e)));
            let marks = |mark: &str| std::iter::once(false).chain(rest.iter().map(|(op, _)| *op == mark)).collect();
            let kind = match own {
                1 => SyntaxKind::Sum(marks("-")),
                2 => SyntaxKind::Product(marks("/")),
                _ => SyntaxKind::Compare(rest.iter().map(|(op, _)| (*op).into()).collect()),
            };
            (kind, children)
        })
    }
}

/// The exact value of a literal: its digits, not the double nearest to them.
pub(crate) fn literal(text: &str, value: f64) -> BigRat {
    let digits: String = text.chars().filter(|c| *c != '_').collect();
    BigRat::parse_decimal(&digits).ok().or_else(|| BigRat::from_f64(value)).unwrap_or_default()
}

impl Syntax {
    /// The text of a node, exactly as written.
    pub fn text(&self, node: &SyntaxNode) -> &str {
        &self.source[node.span.clone()]
    }

    /// The number literals in reading order: what a reader can drag.
    pub fn numbers(&self) -> Vec<&SyntaxNode> {
        fn walk<'a>(n: &'a SyntaxNode, out: &mut Vec<&'a SyntaxNode>) {
            if let SyntaxKind::Number(_) = n.kind {
                out.push(n);
            }
            n.children.iter().for_each(|c| walk(c, out));
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out
    }

    /// The source with the text of `occ` replaced; everything else stays byte for byte.
    pub fn splice(&self, occ: OccId, text: &str) -> Option<String> {
        let span = self.root.find(occ)?.span.clone();
        Some(format!("{}{text}{}", &self.source[..span.start], &self.source[span.end..]))
    }
}

/// The term a formula stands for, as it is written: names, numbers, arithmetic, comparisons, lists and calls. Nothing is
/// evaluated but the arithmetic of numbers, so this reads the closed forms this crate has as text.
pub fn formula(source: &str) -> Result<Expr> {
    let syntax = parse(source)?;
    term(&syntax, &syntax.root)
}

/// [`formula`] of a part of a text.
pub(crate) fn term(s: &Syntax, n: &SyntaxNode) -> Result<Expr> {
    let child = |i: usize| term(s, &n.children[i]);
    let all = |from: usize| n.children[from..].iter().map(|c| term(s, c)).collect::<Result<Vec<_>>>();
    Ok(match &n.kind {
        SyntaxKind::Number(x) => Expr::rat(x.clone()),
        SyntaxKind::Text(t) => Expr::Str(t.clone()),
        SyntaxKind::Name(name) => match &**name {
            "true" => Expr::Bool(true),
            "false" => Expr::Bool(false),
            _ => Expr::sym(names::constant(name).map_or(&*names::symbol(name), |c| c)),
        },
        SyntaxKind::List => Expr::list(all(0)?),
        SyntaxKind::Group => child(0)?,
        SyntaxKind::Sum(negative) => all(0)?.into_iter().zip(negative).try_fold(Expr::zero(), |sum, (t, negative)| if *negative { minus(sum, t) } else { plus([sum, t]) })?,
        SyntaxKind::Product(divides) => all(0)?.into_iter().zip(divides).try_fold(Expr::one(), |p, (f, divides)| if *divides { divide(p, f) } else { times([p, f]) })?,
        SyntaxKind::Power => power(child(0)?, child(1)?)?,
        SyntaxKind::Prefix(op) if &**op == "-" => negate(child(0)?),
        SyntaxKind::Compare(ops) => {
            let sides = all(0)?;
            let mut tests: Vec<Expr> = ops.iter().zip(sides.windows(2)).map(|(op, p)| Expr::call(comparison(op), p.to_vec())).collect();
            if tests.len() == 1 { tests.remove(0) } else { Expr::call("And", tests) }
        }
        SyntaxKind::Call => {
            let SyntaxKind::Name(f) = &n.children[0].kind else { return Err(MathsError::parse(n.span.clone(), "a formula calls functions by their names")) };
            let args = all(1)?;
            match (&**f, &args[..]) {
                ("sqrt", [x]) => crate::expr::arith::sqrt(x.clone())?,
                ("exp", [x]) => power(Expr::sym("E"), x.clone())?,
                _ => Expr::call(head(f), args),
            }
        }
        _ => return Err(MathsError::parse(n.span.clone(), format!("`{}` is no formula", s.text(n)))),
    })
}

/// The head of a comparison's term.
pub(crate) fn comparison(op: &str) -> &'static str {
    match op {
        "==" => "Equal",
        "!=" => "Unequal",
        "<" => "Less",
        "<=" => "LessEqual",
        ">" => "Greater",
        _ => "GreaterEqual",
    }
}

/// The head a Splash function name stands for: a builtin's, else the name itself.
pub fn head(name: &str) -> &'static str {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static HEADS: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    let heads = HEADS.get_or_init(|| crate::expr::Registry::standard().all().iter().map(|b| (names::of_head(b.name).into_owned(), b.name)).collect());
    let name = if name == "log" { "ln" } else { name };
    heads.get(name).copied().unwrap_or_else(|| crate::expr::SymId::new(name).name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_keeps_the_text_and_numbers_its_nodes() {
        let s = parse("0.2*sin(x)**2 - x/3 - 1").unwrap();
        assert_eq!(s.numbers().iter().map(|n| s.text(n)).collect::<Vec<_>>(), ["0.2", "2", "3", "1"]);
        let first = s.numbers()[0].occ;
        assert_eq!(s.splice(first, "0.25").unwrap(), "0.25*sin(x)**2 - x/3 - 1");
        assert!(matches!(&s.root.kind, SyntaxKind::Sum(signs) if signs[..] == [false, true, true]));
        assert_eq!(OccId::from_part_name(&first.part_name()), Some(first));
        assert!(matches!(parse("1 + ").unwrap_err(), MathsError::Parse { .. }));
    }

    #[test]
    fn a_formula_is_the_term_it_shows() {
        assert_eq!(formula("a*exp(-(x/b)**2) + 1/3").unwrap().to_string(), "e**(-x**2/b**2)*a + 1/3");
        assert_eq!(formula("piecewise([[a, 0 <= x], [b, x < 1 ]], inf)").unwrap().to_string(), "piecewise([[a, 0 <= x], [b, x < 1]], inf)");
        assert_eq!(formula("gamma(a)").unwrap().as_call().unwrap().0, "Gamma");
    }
}
