//! The value contracts' grammar (`#[relax::requires(..)]`, `#[relax::ensures(..)]`), shared with
//! stock Rust's attribute macros: one parser for what rustc asserts in a debug build and what
//! Relax proves.
include!("../../attr/src/contracts.rs");

use std::fmt;

impl fmt::Display for CPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.root)?;
        for name in &self.fields { write!(f, ".{name}")?; }
        if self.len { f.write_str(".len()")?; }
        Ok(())
    }
}

impl fmt::Display for CExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Place(p) => p.fmt(f),
            Self::Int(k) => k.fmt(f),
            Self::Add(a, b) => write!(f, "({a} + {b})"),
            Self::Sub(a, b) => write!(f, "({a} - {b})"),
            Self::Mul(a, b) => write!(f, "({a} * {b})"),
            Self::MulConst(a, k) => write!(f, "({a} * {k})"),
            Self::DivConst(a, k) => write!(f, "({a} / {k})"),
            Self::RemConst(a, k) => write!(f, "({a} % {k})"),
            Self::AndConst(a, k) => write!(f, "({a} & {k})"),
            Self::ShrConst(a, k) => write!(f, "({a} >> {k})"),
        }
    }
}

impl fmt::Display for CAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cmp(l, op, r) => write!(f, "{l} {} {r}", op.text()),
            Self::Bool(p, true) => p.fmt(f),
            Self::Bool(p, false) => write!(f, "!{p}"),
        }
    }
}

impl fmt::Display for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}(", self.kind.name())?;
        match &self.binder {
            CBinder::Bare => {}
            CBinder::Value(n) => write!(f, "|{n}| ")?,
            CBinder::Ok(n) => write!(f, "Ok({n}) => ")?,
            CBinder::Some(n) => write!(f, "Some({n}) => ")?,
        }
        for (i, c) in self.clauses.iter().enumerate() {
            if i != 0 { f.write_str(" && ")?; }
            if let Some(g) = &c.guard { write!(f, "{g} => ")?; }
            write!(f, "{}", c.atom)?;
        }
        f.write_str(")")
    }
}
