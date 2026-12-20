// The value contracts' grammar, shared by the stock attribute macros (relax-attr) and Relax
// (relax-base `contracts`, which includes this file). The input is one string per token with
// Rust's compound operators whole (`<=`, `&&`, `=>`, `>>`): the macros join a joint punct run,
// Relax's lexer reads them so. The fragment is decidable on purpose: conjunctions of linear
// comparisons over integers, slice lengths and fields, with constant scales, constant
// division, remainder, masks and shifts, and one product of two terms. Anything else is an
// error, never a predicate read some other way.

/// `requires` or `ensures`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContractKind { Requires, Ensures }

impl ContractKind {
    pub fn name(self) -> &'static str { match self { Self::Requires => "requires", Self::Ensures => "ensures" } }
}

pub fn is_contract_attr(name: &str) -> bool { matches!(name, "requires" | "ensures") }

/// A parameter (`self`, a name, the return binder), its fields, and at most one trailing method:
/// `.len()` (a length) or `.is_empty()` (read as `len == 0`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CPlace {
    pub root: String,
    pub fields: Vec<String>,
    pub len: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CExpr {
    Int(i128),
    Place(CPlace),
    Add(Box<CExpr>, Box<CExpr>),
    Sub(Box<CExpr>, Box<CExpr>),
    /// `e * k`
    MulConst(Box<CExpr>, i128),
    /// `a * b`, neither side a constant nor itself a product
    Mul(Box<CExpr>, Box<CExpr>),
    /// `e / k`, `k > 0`
    DivConst(Box<CExpr>, i128),
    /// `e % k`, `k > 0`
    RemConst(Box<CExpr>, i128),
    /// `e & k`, `k >= 0`
    AndConst(Box<CExpr>, i128),
    /// `e >> k`
    ShrConst(Box<CExpr>, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CRel { Lt, Le, Eq, Ne, Ge, Gt }

impl CRel {
    pub fn text(self) -> &'static str {
        match self { Self::Lt => "<", Self::Le => "<=", Self::Eq => "==", Self::Ne => "!=", Self::Ge => ">=", Self::Gt => ">" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CAtom {
    Cmp(CExpr, CRel, CExpr),
    /// a boolean parameter or field, `!` when `false`
    Bool(CPlace, bool),
}

/// `guard => atom`, or `atom` alone.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CClause {
    pub guard: Option<CAtom>,
    pub atom: CAtom,
}

/// What an `ensures` names the returned value by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CBinder {
    /// a bare predicate: `ret`, when it names the value
    Bare,
    /// `|r| pred`
    Value(String),
    /// `Ok(r) => pred`: only when the result is `Ok`
    Ok(String),
    /// `Some(r) => pred`: only when the result is `Some`
    Some(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Contract {
    pub kind: ContractKind,
    pub binder: CBinder,
    /// the conjunction
    pub clauses: Vec<CClause>,
}

impl Contract {
    /// The name the returned value has in the predicate, if it can have one.
    pub fn ret_name(&self) -> Option<&str> {
        match &self.binder {
            CBinder::Bare => (self.kind == ContractKind::Ensures).then_some("ret"),
            CBinder::Value(n) | CBinder::Ok(n) | CBinder::Some(n) => Some(n),
        }
    }

    /// Every place the predicate reads.
    pub fn places(&self) -> Vec<&CPlace> {
        fn expr<'a>(e: &'a CExpr, out: &mut Vec<&'a CPlace>) {
            match e {
                CExpr::Int(_) => {}
                CExpr::Place(p) => out.push(p),
                CExpr::Add(a, b) | CExpr::Sub(a, b) | CExpr::Mul(a, b) => { expr(a, out); expr(b, out); }
                CExpr::MulConst(a, _) | CExpr::DivConst(a, _) | CExpr::RemConst(a, _) | CExpr::AndConst(a, _) | CExpr::ShrConst(a, _) => expr(a, out),
            }
        }
        fn atom<'a>(a: &'a CAtom, out: &mut Vec<&'a CPlace>) {
            match a {
                CAtom::Cmp(l, _, r) => { expr(l, out); expr(r, out); }
                CAtom::Bool(p, _) => out.push(p),
            }
        }
        let mut out = Vec::new();
        for c in &self.clauses {
            if let Some(g) = &c.guard { atom(g, &mut out); }
            atom(&c.atom, &mut out);
        }
        out
    }
}

/// Parse the tokens inside `requires(..)` / `ensures(..)`.
pub fn parse_contract(name: &str, toks: &[&str]) -> Result<Contract, String> {
    let kind = match name {
        "requires" => ContractKind::Requires,
        "ensures" => ContractKind::Ensures,
        _ => return Err(format!("unknown contract `{name}`")),
    };
    let toks = toks.strip_suffix(&[","]).unwrap_or(toks);
    if toks.is_empty() { return Err(format!("`{name}` takes a predicate")); }
    let mut p = CParser { toks, at: 0 };
    let binder = if kind == ContractKind::Ensures { p.binder()? } else { CBinder::Bare };
    let clauses = p.pred()?;
    if p.at != toks.len() {
        return Err(format!("unexpected `{}` in the predicate", toks[p.at]));
    }
    Ok(Contract { kind, binder, clauses })
}

/// An integer literal: decimal, hex, octal or binary, `_` separators, an integer suffix.
fn int_lit(s: &str) -> Option<i128> {
    let s: String = s.chars().filter(|&c| c != '_').collect();
    let (digits, radix) = match s.get(..2) {
        Some("0x") => (&s[2..], 16),
        Some("0o") => (&s[2..], 8),
        Some("0b") => (&s[2..], 2),
        _ => (&s[..], 10),
    };
    let end = digits.find(|c: char| !c.is_digit(radix)).unwrap_or(digits.len());
    let (num, suffix) = digits.split_at(end);
    if num.is_empty() || !matches!(suffix, "" | "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" | "u128" | "i128") {
        return None;
    }
    let v = u128::from_str_radix(num, radix).ok()?;
    i128::try_from(v).ok()
}

fn ident(s: &str) -> bool {
    let s = s.strip_prefix("r#").unwrap_or(s);
    s.chars().next().is_some_and(|c| c == '_' || c.is_alphabetic()) && s.chars().all(|c| c == '_' || c.is_alphanumeric())
        && !matches!(s, "true" | "false" | "as" | "fn" | "let" | "if" | "else" | "match" | "return" | "forall" | "exists")
}

struct CParser<'a, 'b> {
    toks: &'a [&'b str],
    at: usize,
}

impl<'b> CParser<'_, 'b> {
    fn peek(&self) -> Option<&'b str> { self.toks.get(self.at).copied() }
    fn peek_at(&self, k: usize) -> Option<&'b str> { self.toks.get(self.at + k).copied() }
    fn eat(&mut self, t: &str) -> bool {
        if self.peek() == Some(t) { self.at += 1; true } else { false }
    }
    fn expect(&mut self, t: &str) -> Result<(), String> {
        if self.eat(t) { Ok(()) } else { Err(format!("expected `{t}`, found {}", self.found())) }
    }
    fn found(&self) -> String { self.peek().map_or("the end".to_string(), |t| format!("`{t}`")) }

    fn binder(&mut self) -> Result<CBinder, String> {
        match (self.peek(), self.peek_at(1), self.peek_at(2), self.peek_at(3), self.peek_at(4)) {
            (Some("|"), Some(n), Some("|"), _, _) if ident(n) => { self.at += 3; Ok(CBinder::Value(n.to_string())) }
            (Some(w @ ("Ok" | "Some")), Some("("), Some(n), Some(")"), Some("=>")) if ident(n) => {
                let n = n.to_string();
                self.at += 5;
                Ok(if w == "Ok" { CBinder::Ok(n) } else { CBinder::Some(n) })
            }
            _ => Ok(CBinder::Bare),
        }
    }

    /// Clause ("&&" Clause)*, a parenthesized conjunction flattening into it.
    fn pred(&mut self) -> Result<Vec<CClause>, String> {
        let mut out = Vec::new();
        loop {
            self.clause(&mut out)?;
            if !self.eat("&&") { return Ok(out); }
        }
    }

    fn clause(&mut self, out: &mut Vec<CClause>) -> Result<(), String> {
        if self.peek() == Some("||") { return Err("`||` is outside the decidable fragment: use `guard => fact`".into()); }
        // "(" Pred ")" when the parenthesis closes before any comparison
        if self.peek() == Some("(") {
            let save = self.at;
            self.at += 1;
            if let Ok(inner) = self.pred() {
                if self.eat(")") && matches!(self.peek(), None | Some("&&") | Some(")")) {
                    out.extend(inner);
                    return Ok(());
                }
            }
            self.at = save;
        }
        let first = self.atom()?;
        if self.eat("=>") {
            let atom = self.atom()?;
            out.push(CClause { guard: Some(first), atom });
        } else {
            out.push(CClause { guard: None, atom: first });
        }
        if self.peek() == Some("||") { return Err("`||` is outside the decidable fragment: use `guard => fact`".into()); }
        Ok(())
    }

    fn atom(&mut self) -> Result<CAtom, String> {
        let zero = || CExpr::Int(0);
        if self.eat("!") {
            let (p, empty) = self.place()?;
            if empty { return Ok(CAtom::Cmp(CExpr::Place(p), CRel::Ne, zero())); }
            if p.len { return Err("`!` applies to a boolean, not a length".into()); }
            return Ok(CAtom::Bool(p, false));
        }
        // `x.is_empty()` alone: `x.len() == 0`
        let save = self.at;
        if let Ok((p, true)) = self.place() {
            if matches!(self.peek(), None | Some("&&" | "=>" | ")")) { return Ok(CAtom::Cmp(CExpr::Place(p), CRel::Eq, zero())); }
        }
        self.at = save;
        let lhs = self.bits()?;
        let rel = match self.peek() {
            Some("<") => CRel::Lt, Some("<=") => CRel::Le, Some("==") => CRel::Eq,
            Some("!=") => CRel::Ne, Some(">=") => CRel::Ge, Some(">") => CRel::Gt,
            _ => {
                return match lhs {
                    CExpr::Place(p) if !p.len => Ok(CAtom::Bool(p, true)),
                    _ => Err(format!("expected a comparison, found {}", self.found())),
                };
            }
        };
        self.at += 1;
        let rhs = self.bits()?;
        if matches!(self.peek(), Some("<" | "<=" | "==" | "!=" | ">=" | ">")) {
            return Err("comparisons do not chain: join them with `&&`".into());
        }
        Ok(CAtom::Cmp(lhs, rel, rhs))
    }

    /// Rust's precedence: `&` below `>>`, `>>` below `+ -`, `+ -` below `* / %`.
    fn bits(&mut self) -> Result<CExpr, String> {
        let mut e = self.shift()?;
        while self.eat("&") {
            let k = self.shift()?;
            let CExpr::Int(k) = k else { return Err("a mask (`&`) takes an integer constant".into()) };
            if k < 0 { return Err("a mask (`&`) takes a nonnegative constant".into()); }
            e = CExpr::AndConst(Box::new(e), k);
        }
        Ok(e)
    }

    fn shift(&mut self) -> Result<CExpr, String> {
        let mut e = self.sum()?;
        while self.eat(">>") {
            let CExpr::Int(k) = self.sum()? else { return Err("a shift takes an integer constant".into()) };
            if !(0..128).contains(&k) { return Err("a shift takes a constant below 128".into()); }
            e = CExpr::ShrConst(Box::new(e), k as u32);
        }
        if matches!(self.peek(), Some("<<" | "|" | "^")) {
            return Err(format!("`{}` is outside the decidable fragment", self.peek().unwrap_or_default()));
        }
        Ok(e)
    }

    fn sum(&mut self) -> Result<CExpr, String> {
        let mut e = self.term()?;
        loop {
            if self.eat("+") { e = CExpr::Add(Box::new(e), Box::new(self.term()?)); }
            else if self.eat("-") { e = CExpr::Sub(Box::new(e), Box::new(self.term()?)); }
            else { return Ok(e); }
        }
    }

    fn term(&mut self) -> Result<CExpr, String> {
        let mut e = self.factor()?;
        loop {
            let op = match self.peek() { Some(o @ ("*" | "/" | "%")) => o.to_string(), _ => return Ok(e) };
            self.at += 1;
            let rhs = self.factor()?;
            e = match (op.as_str(), e, rhs) {
                ("*", CExpr::Int(a), CExpr::Int(b)) => CExpr::Int(a.checked_mul(b).ok_or("constant overflow")?),
                ("*", CExpr::Int(k), x) | ("*", x, CExpr::Int(k)) => CExpr::MulConst(Box::new(x), k),
                ("*", a, b) => {
                    let product = |x: &CExpr| matches!(x, CExpr::Mul(..) | CExpr::MulConst(..));
                    if product(&a) || product(&b) { return Err("nested products are outside the decidable fragment".into()); }
                    CExpr::Mul(Box::new(a), Box::new(b))
                }
                ("/", x, CExpr::Int(k)) if k > 0 => CExpr::DivConst(Box::new(x), k),
                ("%", x, CExpr::Int(k)) if k > 0 => CExpr::RemConst(Box::new(x), k),
                (o, _, _) => return Err(format!("`{o}` takes a positive integer constant on its right")),
            };
        }
    }

    fn factor(&mut self) -> Result<CExpr, String> {
        match self.peek() {
            Some("(") => {
                self.at += 1;
                let e = self.bits()?;
                self.expect(")")?;
                Ok(e)
            }
            Some("-") => {
                self.at += 1;
                match self.factor()? {
                    CExpr::Int(v) => Ok(CExpr::Int(-v)),
                    e => Ok(CExpr::Sub(Box::new(CExpr::Int(0)), Box::new(e))),
                }
            }
            Some(t) if t.starts_with(|c: char| c.is_ascii_digit()) => {
                let v = int_lit(t).ok_or_else(|| format!("`{t}` is no integer literal of the fragment"))?;
                self.at += 1;
                Ok(CExpr::Int(v))
            }
            _ => {
                let (p, empty) = self.place()?;
                if empty { return Err("`.is_empty()` is a boolean: compare `.len()` instead".into()); }
                Ok(CExpr::Place(p))
            }
        }
    }

    /// A place, and whether it ends in `.is_empty()` (then its `len` is set).
    fn place(&mut self) -> Result<(CPlace, bool), String> {
        let root = match self.peek() {
            Some(t) if t == "self" || ident(t) => t.trim_start_matches("r#").to_string(),
            _ => return Err(format!("expected a parameter, field or constant, found {}", self.found())),
        };
        self.at += 1;
        let mut place = CPlace { root, fields: Vec::new(), len: false };
        let mut empty = false;
        while self.eat(".") {
            let Some(name) = self.peek().filter(|t| ident(t) || t.bytes().all(|b| b.is_ascii_digit())) else {
                return Err(format!("expected a field after `.`, found {}", self.found()));
            };
            let name = name.to_string();
            self.at += 1;
            if self.peek() == Some("(") {
                if !(self.peek_at(1) == Some(")") && matches!(name.as_str(), "len" | "is_empty")) {
                    return Err(format!("`.{name}(..)`: the only calls are `.len()` and `.is_empty()`"));
                }
                self.at += 2;
                place.len = true;
                empty = name == "is_empty";
                break;
            }
            place.fields.push(name);
        }
        if matches!(self.peek(), Some("(" | "[" | "::" | ".")) {
            return Err(format!("{} after `{}` is outside the decidable fragment", self.found(), place.root));
        }
        Ok((place, empty))
    }
}

/// The predicate in Rust, every integer read as `i128` so the arithmetic is the contract's own
/// (no overflow or underflow of the operand types): what a debug build asserts. `ret` names the
/// returned value's reference, if the contract has one.
pub fn rust_condition(c: &Contract, ret: Option<&str>) -> String {
    let place = |p: &CPlace| -> String {
        let mut s = if Some(p.root.as_str()) == ret && p.fields.is_empty() && !p.len { format!("(*{})", p.root) } else { p.root.clone() };
        for f in &p.fields { s.push('.'); s.push_str(f); }
        if p.len { s.push_str(".len()"); }
        s
    };
    fn expr(e: &CExpr, place: &dyn Fn(&CPlace) -> String) -> String {
        match e {
            CExpr::Int(v) => format!("({v}i128)"),
            CExpr::Place(p) => format!("(({}) as i128)", place(p)),
            CExpr::Add(a, b) => format!("({} + {})", expr(a, place), expr(b, place)),
            CExpr::Sub(a, b) => format!("({} - {})", expr(a, place), expr(b, place)),
            CExpr::MulConst(a, k) => format!("({} * ({k}i128))", expr(a, place)),
            CExpr::Mul(a, b) => format!("({} * {})", expr(a, place), expr(b, place)),
            CExpr::DivConst(a, k) => format!("({}.div_euclid({k}i128))", expr(a, place)),
            CExpr::RemConst(a, k) => format!("({}.rem_euclid({k}i128))", expr(a, place)),
            CExpr::AndConst(a, k) => format!("({} & ({k}i128))", expr(a, place)),
            CExpr::ShrConst(a, k) => format!("({} >> {k}u32)", expr(a, place)),
        }
    }
    let atom = |a: &CAtom| match a {
        CAtom::Cmp(l, r, x) => format!("({} {} {})", expr(l, &place), r.text(), expr(x, &place)),
        CAtom::Bool(p, true) => format!("({})", place(p)),
        CAtom::Bool(p, false) => format!("(!{})", place(p)),
    };
    let parts: Vec<String> = c.clauses.iter().map(|cl| match &cl.guard {
        Some(g) => format!("(!{} || {})", atom(g), atom(&cl.atom)),
        None => atom(&cl.atom),
    }).collect();
    parts.join(" && ")
}

#[cfg(test)]
mod contract_grammar_tests {
    use super::*;

    fn toks(s: &str) -> Vec<String> {
        // the tests write tokens separated by spaces
        s.split_whitespace().map(str::to_string).collect()
    }

    fn parse(name: &str, s: &str) -> Result<Contract, String> {
        let t = toks(s);
        let r: Vec<&str> = t.iter().map(String::as_str).collect();
        parse_contract(name, &r)
    }

    #[test]
    fn contracts_parse_the_decidable_fragment() {
        let c = parse("requires", "planar . len ( ) >= frames * channels && interleaved . len ( ) >= frames * channels").unwrap();
        assert_eq!(c.clauses.len(), 2);
        assert!(matches!(&c.clauses[0].atom, CAtom::Cmp(CExpr::Place(p), CRel::Ge, CExpr::Mul(..)) if p.root == "planar" && p.len));
        let c = parse("requires", "offset + out . len ( ) <= ring . len ( )").unwrap();
        assert!(matches!(&c.clauses[0].atom, CAtom::Cmp(CExpr::Add(..), CRel::Le, CExpr::Place(_))));
        let c = parse("requires", "n > 0 => pos < n").unwrap();
        assert!(c.clauses[0].guard.is_some());
        let c = parse("requires", "( a < b && b <= c ) && self . len % 4 == 0").unwrap();
        assert_eq!(c.clauses.len(), 3);
        assert!(matches!(&c.clauses[2].atom, CAtom::Cmp(CExpr::RemConst(_, 4), CRel::Eq, CExpr::Int(0))));
        let c = parse("requires", "idx & 32767 < 32_768usize && x >> 4 < 0x40").unwrap();
        assert!(matches!(&c.clauses[0].atom, CAtom::Cmp(CExpr::AndConst(_, 32767), CRel::Lt, CExpr::Int(32768))));
        assert!(matches!(&c.clauses[1].atom, CAtom::Cmp(CExpr::ShrConst(_, 4), CRel::Lt, CExpr::Int(64))));
        let c = parse("requires", "first_frame <= samples . len ( ) / 2 && ready && ! self . closed").unwrap();
        assert!(matches!(&c.clauses[1].atom, CAtom::Bool(p, true) if p.root == "ready"));
        assert!(matches!(&c.clauses[2].atom, CAtom::Bool(p, false) if p.fields == ["closed"]));
        assert_eq!(parse("requires", "2 * n + 1 < m").unwrap().places().len(), 2);
        let c = parse("requires", "! xs . is_empty ( ) && ys . is_empty ( )").unwrap();
        assert!(matches!(&c.clauses[0].atom, CAtom::Cmp(CExpr::Place(p), CRel::Ne, CExpr::Int(0)) if p.len && p.root == "xs"));
        assert!(matches!(&c.clauses[1].atom, CAtom::Cmp(CExpr::Place(p), CRel::Eq, CExpr::Int(0)) if p.len && p.root == "ys"));
    }

    #[test]
    fn contracts_parse_ensures_binders() {
        let c = parse("ensures", "| n | n <= buf . len ( )").unwrap();
        assert_eq!(c.binder, CBinder::Value("n".into()));
        let c = parse("ensures", "Ok ( s ) => s . len ( ) == n").unwrap();
        assert_eq!((c.binder.clone(), c.ret_name()), (CBinder::Ok("s".into()), Some("s")));
        let c = parse("ensures", "Some ( i ) => i < len").unwrap();
        assert_eq!(c.binder, CBinder::Some("i".into()));
        let c = parse("ensures", "ret <= 10").unwrap();
        assert_eq!((c.binder.clone(), c.ret_name()), (CBinder::Bare, Some("ret")));
        let c = parse("ensures", "Ok ( r ) => r . start <= r . end && r . end <= max && r . end - r . start == len").unwrap();
        assert_eq!(c.clauses.len(), 3);
        assert_eq!(parse("requires", "ret <= 10").unwrap().ret_name(), None);
    }

    #[test]
    fn contracts_reject_outside_the_fragment() {
        for (name, bad) in [
            ("requires", ""),
            ("requires", "a < b || c < d"),
            ("requires", "a < b < c"),
            ("requires", "v [ i ] < 10"),
            ("requires", "f ( x ) < 3"),
            ("requires", "x . max ( ) < 3"),
            ("requires", "a * b * c <= n"),
            ("requires", "a % b == 0"),
            ("requires", "a / 0 == 0"),
            ("requires", "a & b == 0"),
            ("requires", "1.5 < x"),
            ("requires", "x . is_empty ( ) < 3"),
            ("requires", "a << 2 < n"),
            ("requires", "forall < n"),
            ("requires", "a < b ,  c"),
            ("ensures", "| r | r . len ( ) ( )"),
            ("bounds", "a < b"),
        ] {
            assert!(parse(name, bad).is_err(), "{name}({bad}) must be rejected");
        }
        assert!(parse("requires", "a < b ,").is_ok(), "a trailing comma is allowed");
    }

    #[test]
    fn contracts_print_rust_in_contract_arithmetic() {
        let c = parse("requires", "n - k <= 10 && n > 0 => pos < n").unwrap();
        assert_eq!(rust_condition(&c, None), "((((n) as i128) - ((k) as i128)) <= (10i128)) && (!(((n) as i128) > (0i128)) || (((pos) as i128) < ((n) as i128)))");
        let c = parse("ensures", "| r | r <= buf . len ( )").unwrap();
        assert_eq!(rust_condition(&c, Some("r")), "((((*r)) as i128) <= ((buf.len()) as i128))");
    }
}
