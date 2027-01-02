//! Formulas as `makepad-latex-math` trees, built without a detour through TeX text.
//!
//! A tree from source text names the part of every node `occN` after its [`OccId`](crate::syntax::OccId), so a hit in the
//! laid-out formula leads back to the bytes it came from. A number literal is one part of one piece of text.

use crate::expr::value::split_power;
use crate::expr::Expr;
use crate::num::{BigInt, BigRat, ScalarVal, UnitExpr};
use crate::syntax::printer::{self, level};
use crate::syntax::{head, names, Syntax, SyntaxKind, SyntaxNode};
use makepad_latex_math::{symbol_from_name, Delimiter, MathNode, MatrixKind, SpaceWidth, Symbol};

type Nodes = Vec<MathNode>;

/// The formula of a source text as it was written.
pub fn syntax(s: &Syntax) -> Vec<MathNode> {
    source(s, &s.root)
}

/// The formula of one node of a source text, for a view of a part.
pub fn source(s: &Syntax, node: &SyntaxNode) -> Vec<MathNode> {
    View::Source(s, node).nodes()
}

/// The formula of an expression.
pub fn expr(e: &Expr) -> Vec<MathNode> {
    let mut out = Vec::new();
    set(e, 0, &mut out);
    out
}

/// Something that can be set as an argument of a known function, whichever tree it comes from.
#[derive(Clone, Copy)]
enum View<'a> {
    Source(&'a Syntax, &'a SyntaxNode),
    Expr(&'a Expr),
}

impl<'a> View<'a> {
    fn nodes(self) -> Nodes {
        match self {
            View::Source(s, n) => vec![MathNode::id(n.occ.part_name(), node(s, n))],
            View::Expr(e) => expr(e),
        }
    }

    /// Without the parentheses the source has around it: a fraction or a root groups by itself.
    fn bare(self) -> Nodes {
        match self {
            View::Source(s, n) if n.kind == SyntaxKind::Group => View::Source(s, &n.children[0]).nodes(),
            _ => self.nodes(),
        }
    }

    /// The elements of a list.
    fn items(self) -> Option<Vec<View<'a>>> {
        match self {
            View::Source(s, n) if n.kind == SyntaxKind::List => Some(n.children.iter().map(|c| View::Source(s, c)).collect()),
            View::Source(..) => None,
            View::Expr(e) => e.args_of("List").map(|a| a.iter().map(View::Expr).collect()),
        }
    }

    /// Whether it needs parentheses as the operand of a prefix operator (`lim`, `∑`, `d/dx`).
    fn is_sum(self) -> bool {
        match self {
            View::Source(_, n) => matches!(n.kind, SyntaxKind::Sum(_)),
            View::Expr(e) => e.args_of("Plus").is_some(),
        }
    }

    fn operand(self) -> Nodes {
        if self.is_sum() { parens(self.nodes()) } else { self.nodes() }
    }

    fn is_atom(self) -> bool {
        match self {
            View::Source(_, n) => matches!(n.kind, SyntaxKind::Number(_) | SyntaxKind::Name(_) | SyntaxKind::Call | SyntaxKind::Group),
            View::Expr(e) => e.is_atom() && !e.is_negative(),
        }
    }
}

/// A function over ranges, `|x| f, a..b`, or the variable something is done in.
struct Held<'a> {
    body: View<'a>,
    over: Vec<Over>,
    /// The arguments after those.
    rest: Vec<View<'a>>,
}

struct Over {
    variable: Nodes,
    ends: Option<(Nodes, Nodes)>,
}

impl<'a> Held<'a> {
    /// Reads `|x| f, a..b`; a sum takes whole numbers, so its `a..b` ends before `b`.
    fn read(function: &str, args: &[View<'a>]) -> Option<Held<'a>> {
        let (first, rest) = args.split_first()?;
        match first {
            View::Source(s, f) => {
                let SyntaxKind::Function { params, .. } = &f.kind else { return None };
                let counts = matches!(function, "Sum" | "Product" | "NSum" | "NProduct");
                let ends = |v: &View| {
                    let View::Source(s, n) = v else { return None };
                    let SyntaxKind::Infix(op) = &n.kind else { return None };
                    if !matches!(&**op, ".." | "..=") {
                        return None;
                    }
                    let mut to = View::Source(s, &n.children[1]).nodes();
                    let is_open = counts && &**op == ".." && !matches!(&n.children[1].kind, SyntaxKind::Name(x) if &**x == "inf");
                    if is_open {
                        to.extend([MathNode::Char('-'), number("1")]);
                    }
                    Some((View::Source(s, &n.children[0]).nodes(), to))
                };
                let ranges: Vec<_> = rest.iter().map_while(ends).collect();
                let rest = rest[ranges.len()..].to_vec();
                if !ranges.is_empty() && ranges.len() != params.len() {
                    return None;
                }
                let mut ranges = ranges.into_iter();
                let over = params.iter().map(|p| Over { variable: name(p), ends: ranges.next() }).collect();
                Some(Held { body: View::Source(s, &f.children[0]), over, rest })
            }
            View::Expr(body) => {
                let exprs: Vec<Expr> = args.iter().map(|a| if let View::Expr(e) = a { (*e).clone() } else { Expr::zero() }).collect();
                let over: Vec<Over> = printer::ranges(function, &exprs)
                    .iter()
                    .map(|o| Over { variable: expr(o.variable), ends: Some((o.from.map_or_else(|| vec![number("1")], expr), expr(o.to))) })
                    .collect();
                if over.is_empty() {
                    return None;
                }
                let rest = rest[over.len()..].to_vec();
                Some(Held { body: View::Expr(body), over, rest })
            }
        }
    }
}

fn parens(inside: Nodes) -> Nodes {
    vec![MathNode::LeftRight(Delimiter::Paren, inside, Delimiter::Paren)]
}

fn symbol(name: &str) -> MathNode {
    symbol_from_name(name).map_or_else(|| MathNode::Text(name.into()), MathNode::Symbol)
}

fn chars(text: &str) -> Nodes {
    text.chars().map(MathNode::Char).collect()
}

fn number(text: &str) -> MathNode {
    MathNode::Text(text.into())
}

/// The Greek letters, each with the name TeX has for it.
const GREEK: &[(char, &str)] = &[
    ('α', "alpha"), ('β', "beta"), ('γ', "gamma"), ('δ', "delta"), ('ε', "varepsilon"), ('ζ', "zeta"), ('η', "eta"), ('θ', "theta"), ('ι', "iota"),
    ('κ', "kappa"), ('λ', "lambda"), ('μ', "mu"), ('ν', "nu"), ('ξ', "xi"), ('π', "pi"), ('ρ', "rho"), ('σ', "sigma"), ('τ', "tau"), ('υ', "upsilon"),
    ('φ', "varphi"), ('χ', "chi"), ('ψ', "psi"), ('ω', "omega"), ('Γ', "Gamma"), ('Δ', "Delta"), ('Θ', "Theta"), ('Λ', "Lambda"), ('Ξ', "Xi"),
    ('Π', "Pi"), ('Σ', "Sigma"), ('Φ', "Phi"), ('Ψ', "Psi"), ('Ω', "Omega"),
];

/// A name as mathematics sets it: Greek by its name, `x1` and `v_max` with an index, words upright.
fn name(text: &str) -> Nodes {
    match text {
        "inf" => return vec![symbol("infty")],
        "golden_ratio" => return vec![symbol("phi")],
        "euler_gamma" => return vec![symbol("gamma")],
        _ => {}
    }
    if let Some((base, index)) = text.split_once('_').filter(|p| !p.0.is_empty() && !p.1.is_empty()) {
        return vec![MathNode::sub(name(base), name(index))];
    }
    let mut letters = text.chars();
    if let (Some(first), None) = (letters.next(), letters.next()) {
        return vec![GREEK.iter().find(|g| g.0 == first).map_or(MathNode::Char(first), |g| symbol(g.1))];
    }
    if GREEK.iter().any(|g| g.1 == text) || matches!(text, "phi" | "epsilon") {
        return vec![symbol(text)];
    }
    let word = text.trim_end_matches(|c: char| c.is_ascii_digit());
    if word.len() < text.len() && word.chars().count() == 1 {
        return vec![MathNode::sub(name(word), vec![number(&text[word.len()..])])];
    }
    vec![MathNode::Text(text.into())]
}

/// Functions set as upright operator names, with that name.
fn operator_name(head: &str) -> Option<&'static str> {
    Some(match head {
        "Sin" => "sin",
        "Cos" => "cos",
        "Tan" => "tan",
        "Cot" => "cot",
        "Sec" => "sec",
        "Csc" => "csc",
        "ArcSin" => "arcsin",
        "ArcCos" => "arccos",
        "ArcTan" => "arctan",
        "Sinh" => "sinh",
        "Cosh" => "cosh",
        "Tanh" => "tanh",
        "Log" => "ln",
        "Min" => "min",
        "Max" => "max",
        "GCD" => "gcd",
        "Det" => "det",
        "Arg" => "arg",
        _ => return None,
    })
}

/// Functions set as a letter of their own.
fn letter(head: &str) -> Option<&'static str> {
    Some(match head {
        "Zeta" => "zeta",
        "Gamma" => "Gamma",
        "PolyGamma" => "psi",
        "DirichletEta" => "eta",
        "RiemannXi" => "xi",
        "EulerPhi" => "varphi",
        "MoebiusMu" => "mu",
        "PrimePi" => "pi",
        _ => return None,
    })
}

/// The name of a function where it is called.
fn function_name(text: &str) -> Nodes {
    let head = head(text);
    match (operator_name(head), letter(head)) {
        (Some(n), _) => vec![MathNode::OperatorName(n.into())],
        (_, Some(n)) => vec![symbol(n)],
        // A builtin's `_` parts words, no index.
        _ if head != text => vec![MathNode::Text(text.into())],
        _ => name(text),
    }
}

fn relation(op: &str) -> Nodes {
    match op {
        "==" | "Equal" => chars("="),
        "!=" | "Unequal" => vec![symbol("neq")],
        "<=" | "LessEqual" => vec![symbol("leq")],
        ">=" | "GreaterEqual" => vec![symbol("geq")],
        "<" | "Less" => chars("<"),
        ">" | "Greater" => chars(">"),
        "&&" | "And" => vec![symbol("land")],
        "||" | "Or" => vec![symbol("lor")],
        _ => vec![MathNode::Space(SpaceWidth::Thin), MathNode::Text(op.trim().into()), MathNode::Space(SpaceWidth::Thin)],
    }
}

fn separated(items: impl IntoIterator<Item = Nodes>) -> Nodes {
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(MathNode::Char(','));
            out.push(MathNode::Space(SpaceWidth::Thin));
        }
        out.extend(item);
    }
    out
}

/// A list: a matrix when its elements are rows of one length, else in brackets.
fn list(items: &[View]) -> Nodes {
    let rows: Option<Vec<_>> = items.iter().map(|r| r.items()).collect();
    if let Some(rows) = rows.filter(|r| r.len() > 1 && !r[0].is_empty() && r.iter().all(|row| row.len() == r[0].len())) {
        let cells = rows.into_iter().map(|row| row.into_iter().map(View::nodes).collect()).collect();
        return vec![MathNode::Matrix(MatrixKind::Paren, cells)];
    }
    vec![MathNode::LeftRight(Delimiter::Bracket, separated(items.iter().map(|i| i.nodes())), Delimiter::Bracket)]
}

/// A big operator with the ranges of its variables: `∑_{i=a}^{b} f`.
fn ranged(big: &str, function: &str, args: &[View]) -> Option<Nodes> {
    let held = Held::read(function, args).filter(|h| h.rest.is_empty())?;
    let mut out = Vec::new();
    for over in held.over.into_iter().rev() {
        let (from, to) = over.ends?;
        out.push(MathNode::sub_sup(vec![symbol(big)], [over.variable, chars("="), from].concat(), to));
    }
    out.extend(held.body.operand());
    Some(out)
}

/// The body and the variables of `|x, y| f`, or of `f, x, y`.
fn of_variables<'a>(function: &str, args: &[View<'a>]) -> Option<Held<'a>> {
    Held::read(function, args).or_else(|| {
        let (body, rest) = args.split_first()?;
        let names = rest.iter().take_while(|v| match v {
            View::Source(_, n) => matches!(n.kind, SyntaxKind::Name(_)),
            View::Expr(e) => e.as_sym().is_some(),
        });
        let over: Vec<Over> = names.map(|v| Over { variable: v.nodes(), ends: None }).collect();
        (!over.is_empty()).then(|| Held { body: *body, rest: rest[over.len()..].to_vec(), over })
    })
}

fn integral(args: &[View]) -> Option<Nodes> {
    let held = of_variables("Integrate", args).filter(|h| h.rest.is_empty())?;
    let (mut signs, mut ends) = (Vec::new(), Vec::new());
    for over in held.over {
        signs.push(match over.ends {
            None => symbol("int"),
            Some((from, to)) => MathNode::sub_sup(vec![symbol("int")], from, to),
        });
        ends.splice(0..0, [vec![MathNode::Space(SpaceWidth::Thin), MathNode::Char('d')], over.variable].concat());
    }
    signs.extend(held.body.operand());
    signs.extend(ends);
    Some(signs)
}

fn derivative(args: &[View]) -> Option<Nodes> {
    let d = || vec![MathNode::Char('d')];
    let once = |x: Nodes| MathNode::Frac(d(), [d(), x].concat());
    let times = |x: Nodes, n: View| MathNode::Frac(vec![MathNode::sup(d(), n.nodes())], [d(), vec![MathNode::sup(x, n.nodes())]].concat());
    let (body, mut out) = match args {
        [body @ View::Expr(_), specs @ ..] => {
            let signs = specs.iter().map(|spec| match spec.items().as_deref() {
                None => Some(once(spec.nodes())),
                Some([x, n]) => Some(times(x.nodes(), *n)),
                Some(_) => None,
            });
            (*body, signs.collect::<Option<Vec<_>>>()?)
        }
        _ => {
            let held = of_variables("D", args)?;
            let mut over = held.over.into_iter().map(|o| o.variable);
            match held.rest[..] {
                [] => (held.body, over.map(once).collect()),
                [n] if over.len() == 1 => (held.body, vec![times(over.next()?, n)]),
                _ => return None,
            }
        }
    };
    out.extend(body.operand());
    Some(out)
}

fn limit(args: &[View]) -> Option<Nodes> {
    let (body, x, to) = match args {
        [f @ View::Expr(_), View::Expr(target)] => match target.args_of("Rule")? {
            [x, to] => (*f, expr(x), expr(to)),
            _ => return None,
        },
        _ => {
            let held = of_variables("Limit", args)?;
            let [to] = held.rest[..] else { return None };
            (held.body, held.over.into_iter().next()?.variable, to.nodes())
        }
    };
    let under = [x, vec![symbol("rightarrow")], to].concat();
    Some([vec![MathNode::Limits(true, vec![MathNode::OperatorName("lim".into())]), MathNode::Subscript(under), MathNode::Space(SpaceWidth::Thin)], body.operand()].concat())
}

fn cases(args: &[View]) -> Option<Nodes> {
    let mut rows = Vec::new();
    for branch in args[0].items()? {
        let [value, test] = branch.items()?[..] else { return None };
        rows.push(vec![value.nodes(), test.nodes()]);
    }
    if let Some(default) = args.get(1) {
        rows.push(vec![default.nodes(), vec![MathNode::Text("otherwise".into())]]);
    }
    Some(vec![MathNode::Matrix(MatrixKind::Cases, rows)])
}

/// A call of a builtin by its head. `callee` sets any other function's name.
fn call(function: &str, callee: impl FnOnce() -> Nodes, args: &[View]) -> Nodes {
    let fenced = |d: Delimiter| vec![MathNode::LeftRight(d, args[0].bare(), d)];
    let special = match (function, args) {
        ("Sqrt", [x]) => Some(vec![MathNode::Sqrt(None, x.bare())]),
        ("CubeRoot", [x]) => Some(vec![MathNode::Sqrt(Some(vec![number("3")]), x.bare())]),
        ("Abs", [_]) => Some(fenced(Delimiter::Vert)),
        ("Norm", [_]) => Some(fenced(Delimiter::DoubleVert)),
        ("Floor", [_]) => Some(fenced(Delimiter::Floor)),
        ("Ceiling", [_]) => Some(fenced(Delimiter::Ceil)),
        ("Exp", [x]) => Some(vec![MathNode::sup(chars("e"), x.bare())]),
        ("Sum", [_, _, ..]) => ranged("sum", function, args),
        ("Product", [_, _, ..]) => ranged("prod", function, args),
        ("Integrate", [_, ..]) => integral(args),
        ("D", [_, ..]) => derivative(args),
        ("Piecewise", [_] | [_, _]) => cases(args),
        ("Limit", [_, _]) => limit(args),
        ("Factorial", [n]) => Some([if n.is_atom() { n.nodes() } else { parens(n.nodes()) }, chars("!")].concat()),
        ("Log", [base, x]) => Some([vec![MathNode::sub(vec![MathNode::OperatorName("log".into())], base.nodes())], parens(x.nodes())].concat()),
        _ => None,
    };
    if let Some(nodes) = special {
        return nodes;
    }
    let mut out = callee();
    out.extend(parens(separated(args.iter().map(|a| a.nodes()))));
    out
}

/// `x → body`, or `f(x, y) = body` for a function with a name.
fn function(called: Option<&str>, params: &[Nodes], body: Nodes) -> Nodes {
    let list = || separated(params.iter().cloned());
    match called {
        Some(f) => [name(f), parens(list()), chars("="), body].concat(),
        None => [if params.len() == 1 { list() } else { parens(list()) }, vec![symbol("rightarrow")], body].concat(),
    }
}

/// Whether nodes start or end with a name of several letters, which needs room to stay one.
fn is_word(n: Option<&MathNode>) -> bool {
    match n {
        Some(MathNode::Id(_, inside)) => is_word(inside.first()),
        n => matches!(n, Some(MathNode::Text(_) | MathNode::OperatorName(_))),
    }
}

/// `u.km`
fn unit(n: &SyntaxNode) -> Option<&str> {
    match &n.kind {
        SyntaxKind::Member(unit) if matches!(&n.children[0].kind, SyntaxKind::Name(u) if &**u == "u") => Some(unit),
        SyntaxKind::Power => unit(&n.children[0]),
        _ => None,
    }
}

fn starts_with_digit(n: &SyntaxNode) -> bool {
    match n.kind {
        SyntaxKind::Number(_) => true,
        SyntaxKind::Power | SyntaxKind::Index => starts_with_digit(&n.children[0]),
        _ => false,
    }
}

/// The content of a source node, whose name its caller puts around it.
fn node(s: &Syntax, n: &SyntaxNode) -> Nodes {
    let view = |i: usize| View::Source(s, &n.children[i]);
    let all = || -> Vec<View> { n.children.iter().map(|c| View::Source(s, c)).collect() };
    let raw = || vec![MathNode::Text(s.text(n).into())];
    match &n.kind {
        SyntaxKind::Number(_) | SyntaxKind::Object(_) | SyntaxKind::Code => raw(),
        SyntaxKind::Name(text) => name(text),
        SyntaxKind::Text(text) => vec![MathNode::Text(text.to_string())],
        SyntaxKind::List => list(&all()),
        SyntaxKind::Call => {
            let args = &all()[1..];
            let callee = &n.children[0];
            let named = |nodes: Nodes| vec![MathNode::id(callee.occ.part_name(), nodes)];
            match &callee.kind {
                SyntaxKind::Name(f) => match (&**f, args, &n.children[1..]) {
                    ("rat", [p, q], _) => vec![MathNode::Frac(p.bare(), q.bare())],
                    ("qty", [value, _], [_, unit]) if matches!(unit.kind, SyntaxKind::Text(_)) => [value.nodes(), vec![MathNode::Space(SpaceWidth::Thin)], args[1].nodes()].concat(),
                    ("convert", [value, to], _) => [value.nodes(), vec![symbol("rightarrow")], to.nodes()].concat(),
                    _ => call(head(f), || named(function_name(f)), args),
                },
                SyntaxKind::Member(method) => {
                    let of = View::Source(s, &callee.children[0]);
                    match (&**method, args) {
                        ("to", [to]) => [of.nodes(), vec![symbol("rightarrow")], to.nodes()].concat(),
                        _ => [of.nodes(), vec![MathNode::Text(format!(".{method}"))], parens(separated(args.iter().map(|a| a.nodes())))].concat(),
                    }
                }
                _ => call("", || view(0).nodes(), args),
            }
        }
        SyntaxKind::Index => vec![MathNode::sub(view(0).nodes(), view(1).nodes())],
        SyntaxKind::Member(part) => match (unit(n), &**part) {
            (Some(unit), _) => vec![MathNode::Text(unit.into())],
            (_, "abs") => call("Abs", Vec::new, &all()),
            (_, "re" | "im" | "arg") => [vec![MathNode::OperatorName(names::camel(part).replace("Arg", "arg"))], parens(view(0).bare())].concat(),
            _ => [view(0).nodes(), vec![MathNode::Text(format!(".{part}"))]].concat(),
        },
        SyntaxKind::Group => parens(view(0).nodes()),
        SyntaxKind::Sum(negative) => {
            let mut out = view(0).nodes();
            for (term, negative) in all()[1..].iter().zip(&negative[1..]) {
                out.push(MathNode::Char(if *negative { '-' } else { '+' }));
                out.extend(term.nodes());
            }
            out
        }
        SyntaxKind::Product(divides) => {
            let is_quotient = divides.contains(&true);
            let mut out = if divides.get(1) == Some(&true) { view(0).bare() } else { view(0).nodes() };
            for (i, divides) in divides.iter().enumerate().skip(1) {
                let next = &n.children[i];
                if *divides {
                    out = vec![MathNode::Frac(out, view(i).bare())];
                    continue;
                }
                let nodes = view(i).nodes();
                if starts_with_digit(next) {
                    out.push(symbol("cdot"));
                } else if is_quotient || unit(next).is_some() || is_word(out.last()) || is_word(nodes.first()) {
                    out.push(MathNode::Space(SpaceWidth::Thin));
                }
                out.extend(nodes);
            }
            out
        }
        SyntaxKind::Compare(ops) => {
            let mut out = view(0).nodes();
            for (i, op) in ops.iter().enumerate() {
                out.extend(relation(op));
                out.extend(view(i + 1).nodes());
            }
            out
        }
        SyntaxKind::Power => vec![MathNode::sup(view(0).nodes(), view(1).bare())],
        SyntaxKind::Prefix(op) => [if &**op == "!" { vec![symbol("neg")] } else { chars(op) }, view(0).nodes()].concat(),
        SyntaxKind::Infix(op) => match &**op {
            "&&" | "||" => [view(0).nodes(), relation(op), view(1).nodes()].concat(),
            "%" => [view(0).nodes(), relation("mod"), view(1).nodes()].concat(),
            _ => [view(0).nodes(), vec![MathNode::Text(op.to_string())], view(1).nodes()].concat(),
        },
        SyntaxKind::Define(x) => match &n.children[0].kind {
            // `f = |x| body` as `f(x) = body`.
            SyntaxKind::Function { name: None, params } => {
                let f = &n.children[0];
                let body = View::Source(s, &f.children[0]).nodes();
                vec![MathNode::id(f.occ.part_name(), function(Some(x), &params.iter().map(|p| name(p)).collect::<Vec<_>>(), body))]
            }
            _ => [name(x), chars("="), view(0).nodes()].concat(),
        },
        SyntaxKind::Function { name: called, params } => function(called.as_deref(), &params.iter().map(|p| name(p)).collect::<Vec<_>>(), view(0).nodes()),
        SyntaxKind::Block => {
            let mut out = Vec::new();
            for (i, statement) in all().into_iter().enumerate() {
                if i > 0 {
                    out.extend([MathNode::Char(';'), MathNode::Space(SpaceWidth::Thick)]);
                }
                out.extend(statement.nodes());
            }
            out
        }
    }
}

fn fenced(own: u8, least: u8, out: &mut Nodes, body: impl FnOnce(&mut Nodes)) {
    if own < least {
        let mut inside = Vec::new();
        body(&mut inside);
        out.extend(parens(inside));
    } else {
        body(out);
    }
}

/// A real as a formula shows it: a power of ten rather than an `e`.
fn real(text: &str, out: &mut Nodes) {
    match text.split_once('e') {
        Some((mantissa, exponent)) => {
            out.push(number(mantissa));
            out.push(symbol("cdot"));
            out.push(MathNode::sup(vec![number("10")], vec![number(exponent)]));
        }
        None => out.push(number(text)),
    }
}

fn unit_nodes(unit: &UnitExpr) -> Nodes {
    vec![MathNode::Space(SpaceWidth::Thin), MathNode::Text(unit.to_string())]
}

fn set(e: &Expr, least: u8, out: &mut Nodes) {
    match e {
        Expr::Int(n) => fenced(if n.is_negative() { level::SUM } else { level::ATOM }, least, out, |out| out.push(number(&n.to_string()))),
        Expr::Rat(r) => fenced(if r.is_negative() { level::SUM } else { level::PRODUCT }, least, out, |out| {
            if r.is_negative() {
                out.push(MathNode::Char('-'));
            }
            out.push(MathNode::Frac(vec![number(&r.num().abs().to_string())], vec![number(&r.den().to_string())]));
        }),
        Expr::Real(x) => {
            let text = printer::real_text(*x);
            let own = if *x < 0.0 { level::SUM } else if text.contains('e') { level::PRODUCT } else { level::ATOM };
            fenced(own, least, out, |out| if x.is_infinite() { out.extend([if *x < 0.0 { chars("-") } else { vec![] }, vec![symbol("infty")]].concat()) } else { real(&text, out) });
        }
        Expr::Complex(re, im) => fenced(level::SUM, least, out, |out| {
            if *re != 0.0 {
                real(&printer::real_text(*re), out);
                out.push(MathNode::Char(if *im < 0.0 { '-' } else { '+' }));
                real(&printer::real_text(im.abs()), out);
            } else {
                real(&printer::real_text(*im), out);
            }
            out.push(MathNode::Char('i'));
        }),
        Expr::Interval(i) => fenced(level::INTERVAL, least, out, |out| out.extend(interval(&i.to_string()))),
        Expr::Quantity(q) => fenced(level::PRODUCT, least, out, |out| {
            // The printed text settles which unit shows; its number is set as mathematics.
            let text = q.to_string();
            match &q.value {
                ScalarVal::Interval(_) => out.extend(interval(&text)),
                _ => match (text.split_once(' '), &q.unit_hint) {
                    (Some((value, shown)), _) => {
                        match BigRat::parse_decimal(value) {
                            Ok(_) => real(value, out),
                            Err(_) => out.push(number(value)),
                        }
                        out.extend([MathNode::Space(SpaceWidth::Thin), MathNode::Text(shown.into())]);
                    }
                    (None, Some(unit)) => out.extend([vec![number(&text)], unit_nodes(unit)].concat()),
                    (None, None) => out.push(number(&text)),
                },
            }
        }),
        Expr::Bool(_) | Expr::Table(_) | Expr::Graphic(_) | Expr::Assoc(_) => out.push(MathNode::Text(printer::to_text(e))),
        Expr::Str(s) => out.push(MathNode::Text(s.to_string())),
        Expr::Sym(s) => out.extend(name(&names::of_symbol(s.name()))),
        Expr::PackedF64(..) | Expr::PackedI64(..) | Expr::PackedC64(..) => {
            fn open(e: &Expr) -> Expr {
                e.items().map_or_else(|| e.clone(), |items| Expr::list(items.iter().map(open).collect::<Vec<_>>()))
            }
            set(&open(e), least, out);
        }
        Expr::Call(head, args) => set_call(e, head, args, least, out),
    }
}

/// `mid ± rad unit` from its text.
fn interval(text: &str) -> Nodes {
    let mut out = Vec::new();
    for (i, part) in text.split(" ± ").enumerate() {
        if i > 0 {
            out.push(symbol("pm"));
        }
        out.push(number(part));
    }
    out
}

fn set_product(factors: &[Expr], alone: u8, out: &mut Nodes) {
    if factors.is_empty() {
        out.push(number("1"));
    }
    for (i, f) in factors.iter().enumerate() {
        // Two numbers side by side would read as one.
        let is_numeric = |f: &Expr| split_power(f).0.is_number();
        if i > 0 && is_numeric(f) {
            out.push(symbol("cdot"));
        } else if i > 0 && f.args_of("Plus").is_none() && matches!(f, Expr::Call(..)) && split_power(f).1.is_none() {
            out.push(MathNode::Space(SpaceWidth::Thin));
        }
        set(f, if factors.len() > 1 { level::PRODUCT + 1 } else { alone }, out);
    }
}

fn set_call(e: &Expr, head: &Expr, args: &[Expr], least: u8, out: &mut Nodes) {
    let called = head.as_sym().map_or("", |s| s.name());
    let views = || args.iter().map(View::Expr).collect::<Vec<_>>();
    match (called, args) {
        ("List", _) => out.extend(list(&views())),
        ("Plus", [_, _, ..]) => fenced(level::SUM, least, out, |out| {
            for (i, term) in printer::display_terms(args).into_iter().enumerate() {
                let negative = printer::is_negative_term(term);
                if negative || i > 0 {
                    out.push(MathNode::Char(if negative { '-' } else { '+' }));
                }
                if negative { set(&printer::without_sign(term), level::PRODUCT, out) } else { set(term, level::SUM + 1, out) }
            }
        }),
        ("Times", [_, _, ..]) if printer::is_negative_term(e) => fenced(level::SUM, least, out, |out| {
            out.push(MathNode::Char('-'));
            set(&printer::without_sign(e), level::PRODUCT, out);
        }),
        ("Times", [_, _, ..]) => {
            let (over, under) = printer::fraction(e);
            fenced(level::PRODUCT, least, out, |out| {
                if under.is_empty() {
                    return set_product(&over, level::PRODUCT, out);
                }
                let (mut a, mut b) = (Vec::new(), Vec::new());
                set_product(&over, 0, &mut a);
                set_product(&under, 0, &mut b);
                out.push(MathNode::Frac(a, b));
            });
        }
        ("Power", [base, n]) => {
            let exact = n.as_rat();
            if let Some(q) = exact.as_ref().filter(|r| *r.num() == BigInt::one() && !r.is_integer()) {
                let degree = q.den().to_i64();
                out.push(MathNode::Sqrt((degree != Some(2)).then(|| vec![number(&q.den().to_string())]), expr(base)));
            } else if exact.is_some_and(|r| r.is_negative()) && !base.is_sym("E") {
                let (_, under) = printer::fraction(e);
                fenced(level::PRODUCT, least, out, |out| {
                    let mut below = Vec::new();
                    set_product(&under, 0, &mut below);
                    out.push(MathNode::Frac(vec![number("1")], below));
                });
            } else if let Some((f, inner)) = base.as_call().filter(|c| operator_name(c.0).is_some() && c.1.len() == 1 && matches!(n, Expr::Int(_))) {
                // sin²(x)
                out.push(MathNode::sup(vec![MathNode::OperatorName(operator_name(f).unwrap_or(f).into())], expr(n)));
                out.extend(parens(expr(&inner[0])));
            } else {
                fenced(level::POWER, least, out, |out| {
                    let mut below = Vec::new();
                    set(base, level::POWER + 1, &mut below);
                    out.push(MathNode::sup(below, expr(n)));
                });
            }
        }
        ("Factorial", [n]) => {
            set(n, level::ATOM, out);
            out.push(MathNode::Char('!'));
        }
        ("Not", [p]) => {
            out.push(symbol("neg"));
            set(p, level::PREFIX, out);
        }
        ("Part", [whole, rest @ ..]) if !rest.is_empty() => {
            let mut base = Vec::new();
            set(whole, level::ATOM, &mut base);
            out.push(MathNode::sub(base, separated(rest.iter().map(expr))));
        }
        ("Function", [params, body]) => fenced(level::FUNCTION, least, out, |out| {
            let params = params.items().map_or_else(|| vec![expr(params)], |p| p.iter().map(expr).collect());
            out.extend(function(None, &params, expr(body)));
        }),
        ("Rule", [a, b]) => fenced(level::RULE, least, out, |out| {
            set(a, level::RULE + 1, out);
            out.push(symbol("rightarrow"));
            set(b, level::RULE, out);
        }),
        ("Span" | "SpanTo", [_, _, ..]) => out.push(MathNode::Text(printer::to_text(e))),
        _ => {
            if let (Some((_, own)), [first, rest @ ..]) = (printer::infix(called), args) {
                if !rest.is_empty() {
                    return fenced(own, least, out, |out| {
                        set(first, own + 1, out);
                        for next in rest {
                            out.extend(relation(called));
                            set(next, own + 1, out);
                        }
                    });
                }
            }
            let name = || match printer::derivative_of(head) {
                Some((f, order)) => vec![MathNode::sup(expr(f), chars(&"′".repeat(order)))],
                None if head.is_atom() => function_name(&names::of_head(called)),
                None => parens(expr(head)),
            };
            out.extend(call(called, name, &views()));
        }
    }
}

/// TeX names of the symbols the typesetter writes.
const SYMBOLS: &[&str] = &["phi", "epsilon", "infty", "neq", "leq", "geq", "land", "lor", "pm", "rightarrow", "cdot", "neg", "sum", "prod", "int"];

fn symbol_name(s: Symbol) -> &'static str {
    let greek = GREEK.iter().map(|g| g.1);
    greek.chain(SYMBOLS.iter().copied()).find(|n| symbol_from_name(n) == Some(s)).unwrap_or("")
}

/// The TeX source of a formula from [`expr`] or [`syntax`].
pub fn latex(nodes: &[MathNode]) -> String {
    let mut out = String::new();
    tex(nodes, &mut out);
    out
}

fn tex(nodes: &[MathNode], out: &mut String) {
    let braced = |n: &[MathNode], out: &mut String| {
        out.push('{');
        tex(n, out);
        out.push('}');
    };
    let command = |c: &str, out: &mut String| {
        out.push('\\');
        out.push_str(c);
    };
    let delimiter = |d: Delimiter, out: &mut String| {
        out.push_str(match d {
            Delimiter::Brace => "\\{",
            Delimiter::Vert => "|",
            Delimiter::DoubleVert => "\\|",
            Delimiter::Floor => "\\lfloor",
            Delimiter::Ceil => "\\lceil",
            Delimiter::Bracket => "[",
            Delimiter::Angle => "\\langle",
            Delimiter::None => ".",
            Delimiter::Paren => "(",
        });
    };
    for n in nodes {
        match n {
            MathNode::Char(c) => match c {
                '′' => out.push_str("\\prime"),
                '{' | '}' | '&' | '%' | '#' | '$' | '_' => {
                    out.push('\\');
                    out.push(*c);
                }
                _ => out.push(*c),
            },
            MathNode::Symbol(s) => {
                command(symbol_name(*s), out);
                out.push(' ');
            }
            MathNode::Frac(a, b) => {
                command("frac", out);
                braced(a, out);
                braced(b, out);
            }
            MathNode::Sqrt(index, x) => {
                command("sqrt", out);
                if let Some(index) = index {
                    out.push('[');
                    tex(index, out);
                    out.push(']');
                }
                braced(x, out);
            }
            MathNode::Superscript(x) => {
                out.push('^');
                braced(x, out);
            }
            MathNode::Subscript(x) => {
                out.push('_');
                braced(x, out);
            }
            MathNode::SubSuperscript(a, b) => {
                out.push('_');
                braced(a, out);
                out.push('^');
                braced(b, out);
            }
            // A base with its scripts reads the same without braces, and `\sum` keeps its limits.
            MathNode::Group(x) if matches!(x.last(), Some(MathNode::Superscript(_) | MathNode::Subscript(_) | MathNode::SubSuperscript(..))) => tex(x, out),
            MathNode::Group(x) => braced(x, out),
            MathNode::LeftRight(a, x, b) => {
                command("left", out);
                delimiter(*a, out);
                if !matches!(a, Delimiter::Paren | Delimiter::Vert | Delimiter::Bracket) {
                    out.push(' ');
                }
                tex(x, out);
                command("right", out);
                out.push_str(match b {
                    Delimiter::Paren => ")",
                    Delimiter::Bracket => "]",
                    Delimiter::Brace => "\\}",
                    Delimiter::Floor => "\\rfloor ",
                    Delimiter::Ceil => "\\rceil ",
                    Delimiter::Angle => "\\rangle ",
                    Delimiter::Vert => "|",
                    Delimiter::DoubleVert => "\\|",
                    Delimiter::None => ".",
                });
            }
            MathNode::Matrix(kind, rows) => {
                let kind = if *kind == MatrixKind::Cases { "cases" } else { "pmatrix" };
                out.push_str(&format!("\\begin{{{kind}}}"));
                for (i, row) in rows.iter().enumerate() {
                    out.push_str(if i > 0 { " \\\\ " } else { "" });
                    for (j, cell) in row.iter().enumerate() {
                        out.push_str(if j > 0 { " & " } else { "" });
                        tex(cell, out);
                    }
                }
                out.push_str(&format!("\\end{{{kind}}}"));
            }
            MathNode::Space(w) => out.push_str(match w {
                SpaceWidth::Thin => "\\,",
                SpaceWidth::Medium => "\\:",
                SpaceWidth::Thick => "\\;",
                SpaceWidth::Quad => "\\quad ",
                SpaceWidth::QQuad => "\\qquad ",
                SpaceWidth::NegThin => "\\!",
            }),
            MathNode::Text(t) if BigRat::parse_decimal(t.trim_start_matches('-')).is_ok() => out.push_str(t),
            MathNode::Text(t) => {
                command("text", out);
                out.push('{');
                for c in t.chars() {
                    if matches!(c, '{' | '}' | '&' | '%' | '#' | '$' | '_' | '\\') {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('}');
            }
            MathNode::OperatorName(name) if name == "lim" || operator_is_tex(name) => {
                command(name, out);
                out.push(' ');
            }
            MathNode::OperatorName(name) => out.push_str(&format!("\\operatorname{{{name}}}")),
            MathNode::Id(_, x) | MathNode::Limits(_, x) => tex(x, out),
            _ => {}
        }
    }
}

fn operator_is_tex(name: &str) -> bool {
    matches!(name, "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan" | "sinh" | "cosh" | "tanh" | "ln" | "log" | "min" | "max" | "gcd" | "det" | "arg")
}
