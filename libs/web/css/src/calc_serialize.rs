//! CSS Values 4/5 specified-value calculation tree simplification and canonical
//! serialization (`calc()`, `min()`, `max()`, `clamp()`, trig/exp/step/sign/progress).

use crate::calc::{
    angle_degrees_f64, extremum_f64, hypot_f64, is_math_function, modulo_f64, progress_f64,
    resolution_dppx_f64, sign_f64, time_seconds_f64, MathFn, RoundStrategy,
};
use crate::tokenizer::Token;

#[path = "calc_size_ser.rs"]
mod calc_size_ser;
pub(crate) use calc_size_ser::{
    calc_size_css, canonicalize_math_in_tokens, canonicalize_math_in_tokens_with_idents, serialize_math_fn,
};

const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq)]
enum UnitKey {
    Num,
    Pct,
    Dim(String),
}

impl UnitKey {
    fn is_absolute(&self) -> bool {
        matches!(self, Self::Num)
            || matches!(self, Self::Dim(u) if matches!(u.as_str(), "px" | "deg" | "s" | "dppx"))
    }
}

#[derive(Clone, Debug)]
enum SpecNode {
    Num(f64),
    Pct(f64),
    Dim(f64, String),
    Sum(Vec<SpecNode>),
    Product(Vec<SpecNode>),
    Neg(Box<SpecNode>),
    Invert(Box<SpecNode>),
    Min(Vec<SpecNode>),
    Max(Vec<SpecNode>),
    Clamp(Option<Box<SpecNode>>, Box<SpecNode>, Option<Box<SpecNode>>),
    Round(RoundStrategy, Box<SpecNode>, Option<Box<SpecNode>>),
    Mod(Box<SpecNode>, Box<SpecNode>),
    Rem(Box<SpecNode>, Box<SpecNode>),
    Hypot(Vec<SpecNode>),
    Abs(Box<SpecNode>),
    Sign(Box<SpecNode>),
    Progress(bool, Box<SpecNode>, Box<SpecNode>, Box<SpecNode>),
    Math1(&'static str, Box<SpecNode>),
    Math2(&'static str, Box<SpecNode>, Box<SpecNode>),
    SiblingIndex,
    SiblingCount,
    Ident(String),
}

impl SpecNode {
    fn as_scalar(&self) -> Option<(f64, UnitKey)> {
        match self {
            Self::Num(v) => Some((*v, UnitKey::Num)),
            Self::Pct(v) => Some((*v, UnitKey::Pct)),
            Self::Dim(v, u) => Some((*v, UnitKey::Dim(u.clone()))),
            _ => None,
        }
    }

    fn from_scalar(v: f64, u: UnitKey) -> Self {
        match u {
            UnitKey::Num => Self::Num(v),
            UnitKey::Pct => Self::Pct(v),
            UnitKey::Dim(s) => Self::Dim(v, s),
        }
    }

    fn is_math_fn_root(&self) -> bool {
        matches!(
            self,
            Self::Min(_)
                | Self::Max(_)
                | Self::Clamp(..)
                | Self::Round(..)
                | Self::Mod(..)
                | Self::Rem(..)
                | Self::Hypot(_)
                | Self::Abs(_)
                | Self::Sign(_)
                | Self::Progress(..)
                | Self::Math1(..)
                | Self::Math2(..)
                | Self::SiblingIndex
                | Self::SiblingCount
        )
    }

    fn sort_key(&self) -> (u8, &str) {
        match self {
            Self::Num(_) => (0, ""),
            Self::Pct(_) => (1, ""),
            Self::Dim(_, u) => (2, u.as_str()),
            _ => (3, ""), // Non-numeric terms retain their relative order.
        }
    }

    fn scale_finite(self, k: f64) -> Self {
        match self {
            Self::Num(v) => Self::Num(v * k),
            Self::Pct(v) => Self::Pct(v * k),
            Self::Dim(v, u) => Self::Dim(v * k, u),
            Self::Sum(terms) => simplify_sum(terms.into_iter().map(|t| t.scale_finite(k)).collect()),
            Self::Neg(inner) => inner.scale_finite(-k),
            other => {
                if k == -1.0 {
                    Self::Neg(Box::new(other))
                } else {
                    Self::Product(vec![Self::Num(k), other])
                }
            }
        }
    }
}

fn canonical_dim(value: f64, unit: &str) -> Option<(f64, String)> {
    let u = unit.to_ascii_lowercase();
    if let Some(px) = match u.as_str() {
        "px" => Some(value),
        "in" => Some(value * 96.0),
        "cm" => Some(value * 96.0 / 2.54),
        "mm" => Some(value * 96.0 / 25.4),
        "q" => Some(value * 96.0 / 101.6),
        "pt" => Some(value * 96.0 / 72.0),
        "pc" => Some(value * 16.0),
        _ => None,
    } {
        return Some((px, "px".to_owned()));
    }
    if let Some(deg) = angle_degrees_f64(value, &u) {
        return Some((deg, "deg".to_owned()));
    }
    if let Some(sec) = time_seconds_f64(value, &u) {
        return Some((sec, "s".to_owned()));
    }
    if let Some(dppx) = resolution_dppx_f64(value, &u) {
        return Some((dppx, "dppx".to_owned()));
    }
    if u == "fr" {
        return Some((value, "fr".to_owned()));
    }
    const REL: &[&str] = &[
        "em", "ex", "cap", "ch", "ic", "rem", "rex", "rcap", "rch", "ric", "lh", "rlh",
        "vw", "vh", "vi", "vb", "vmin", "vmax",
        "svw", "svh", "svi", "svb", "svmin", "svmax",
        "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax",
        "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax",
        "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
    ];
    REL.contains(&u.as_str()).then_some((value, u))
}

fn simplify_sum(raw: Vec<SpecNode>) -> SpecNode {
    let mut flat = Vec::with_capacity(raw.len());
    for node in raw {
        match node {
            SpecNode::Sum(inner) => flat.extend(inner),
            other => flat.push(other),
        }
    }
    let mut num: Option<f64> = None;
    let mut pct: Option<f64> = None;
    let mut dims: Vec<(String, f64)> = Vec::new();
    let mut others: Vec<SpecNode> = Vec::new();
    for node in flat {
        match node {
            SpecNode::Num(v) => num = Some(num.map_or(v, |a| a + v)),
            SpecNode::Pct(v) => pct = Some(pct.map_or(v, |a| a + v)),
            SpecNode::Dim(v, u) => {
                if let Some((_, acc)) = dims.iter_mut().find(|(k, _)| *k == u) {
                    *acc += v;
                } else {
                    dims.push((u, v));
                }
            }
            other => others.push(other),
        }
    }
    dims.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    if let Some(v) = num {
        out.push(SpecNode::Num(v));
    }
    if let Some(v) = pct {
        out.push(SpecNode::Pct(v));
    }
    for (u, v) in dims {
        out.push(SpecNode::Dim(v, u));
    }
    out.extend(others);
    if out.len() == 1 {
        out.pop().unwrap()
    } else {
        SpecNode::Sum(out)
    }
}

fn simplify_product(raw: Vec<SpecNode>) -> SpecNode {
    let mut flat = Vec::with_capacity(raw.len());
    for node in raw {
        match node {
            SpecNode::Product(inner) => flat.extend(inner),
            SpecNode::Invert(inner) => match *inner {
                SpecNode::Num(v) => flat.push(SpecNode::Num(1.0 / v)),
                other => flat.push(SpecNode::Invert(Box::new(other))),
            },
            other => flat.push(other),
        }
    }
    let mut coeff = 1.0f64;
    let mut had_num = false;
    let mut rest: Vec<SpecNode> = Vec::new();
    for node in flat {
        match node {
            SpecNode::Num(v) => {
                coeff *= v;
                had_num = true;
            }
            other => rest.push(other),
        }
    }
    // Cancel matching dimension pairs `Dim(a, u) * Invert(Dim(b, u))` or `Pct(a) * Invert(Pct(b))`.
    let mut i = 0;
    while i < rest.len() {
        let matched = if let Some((a, ua)) = rest[i].as_scalar() {
            (0..rest.len()).find(|&j| {
                j != i && matches!(&rest[j], SpecNode::Invert(inner) if inner.as_scalar().is_some_and(|(_, ub)| ub == ua))
            }).map(|j| (j, a))
        } else {
            None
        };
        if let Some((j, a)) = matched {
            let b = match &rest[j] {
                SpecNode::Invert(inner) => inner.as_scalar().unwrap().0,
                _ => unreachable!(),
            };
            coeff *= a / b;
            had_num = true;
            let (hi, lo) = if i > j { (i, j) } else { (j, i) };
            rest.remove(hi);
            rest.remove(lo);
            i = 0;
        } else {
            i += 1;
        }
    }
    if rest.is_empty() {
        return SpecNode::Num(coeff);
    }
    if rest.len() == 1 && had_num {
        match rest.pop().unwrap() {
            SpecNode::Dim(v, u) => return SpecNode::Dim(v * coeff, u),
            SpecNode::Pct(v) => return SpecNode::Pct(v * coeff),
            SpecNode::Sum(terms) if coeff.is_finite() && terms.iter().all(|t| t.as_scalar().is_some()) => {
                return simplify_sum(terms.into_iter().map(|t| t.scale_finite(coeff)).collect());
            }
            other => {
                // Keep `1 * min(...)` etc. per CSS Values 4 / WPT calc-infinity-nan-serialize.
                return SpecNode::Product(vec![SpecNode::Num(coeff), other]);
            }
        }
    }
    // Distribute a finite scalar into a single Dim/Pct if only one exists alongside Invert/etc.
    if had_num && coeff != 1.0 {
        if let Some(idx) = rest.iter().position(|n| matches!(n, SpecNode::Dim(..) | SpecNode::Pct(_))) {
            match &mut rest[idx] {
                SpecNode::Dim(v, _) | SpecNode::Pct(v) => *v *= coeff,
                _ => {}
            }
            had_num = false;
            coeff = 1.0;
        }
    }
    rest.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    let mut out = Vec::with_capacity(rest.len() + 1);
    if had_num && (coeff != 1.0 || rest.iter().all(|n| !matches!(n, SpecNode::Dim(..) | SpecNode::Pct(_)))) {
        out.push(SpecNode::Num(coeff));
    }
    out.extend(rest);
    if out.len() == 1 {
        out.pop().unwrap()
    } else {
        SpecNode::Product(out)
    }
}

fn simplify_minmax(is_min: bool, args: Vec<SpecNode>) -> SpecNode {
    // Combine scalar arguments sharing the exact same canonical unit while preserving order.
    // CSS Values 4 §10.8: percentages are NOT folded across multiple args because the
    // percentage basis may be negative.
    let mut out: Vec<SpecNode> = Vec::with_capacity(args.len());
    for arg in args {
        if let Some((v, u)) = arg.as_scalar() {
            if u != UnitKey::Pct {
                if let Some(existing) = out.iter_mut().find(|n| n.as_scalar().is_some_and(|(_, eu)| eu == u)) {
                    let prev = existing.as_scalar().unwrap().0;
                    *existing = SpecNode::from_scalar(extremum_f64(prev, v, is_min), u);
                    continue;
                }
            }
        }
        out.push(arg);
    }
    if out.len() == 1 {
        out.pop().unwrap()
    } else if is_min {
        SpecNode::Min(out)
    } else {
        SpecNode::Max(out)
    }
}

struct Parser<'a> {
    t: &'a [Token],
    pos: usize,
    depth: usize,
    allow_idents: bool,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while let Some(Token::Whitespace) = self.t.get(self.pos) {
            self.pos += 1;
        }
    }

    fn parse_sum(&mut self) -> Option<SpecNode> {
        let mut terms = vec![self.parse_product()?];
        loop {
            self.skip_ws();
            let neg = match self.t.get(self.pos) {
                Some(Token::Delim('+')) => false,
                Some(Token::Delim('-')) => true,
                _ => break,
            };
            let ws = |i: usize| self.t.get(i) == Some(&Token::Whitespace);
            if self.pos == 0 || !ws(self.pos - 1) || !ws(self.pos + 1) {
                return None;
            }
            self.pos += 1;
            let rhs = self.parse_product()?;
            terms.push(if neg { rhs.scale_finite(-1.0) } else { rhs });
        }
        Some(if terms.len() == 1 { terms.pop().unwrap() } else { simplify_sum(terms) })
    }

    fn parse_product(&mut self) -> Option<SpecNode> {
        let mut factors = vec![self.parse_value()?];
        loop {
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Delim('*')) => {
                    self.pos += 1;
                    factors.push(self.parse_value()?);
                }
                Some(Token::Delim('/')) => {
                    self.pos += 1;
                    factors.push(SpecNode::Invert(Box::new(self.parse_value()?)));
                }
                _ => break,
            }
        }
        Some(if factors.len() == 1 { factors.pop().unwrap() } else { simplify_product(factors) })
    }

    fn parse_args(&mut self) -> Option<Vec<SpecNode>> {
        let mut args = Vec::new();
        loop {
            args.push(self.parse_sum()?);
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Comma) => self.pos += 1,
                None => return Some(args),
                Some(Token::RightParen) => {
                    self.pos += 1;
                    return Some(args);
                }
                _ => return None,
            }
        }
    }

    fn parse_clamp_args(&mut self) -> Option<Vec<Option<SpecNode>>> {
        let mut args = Vec::new();
        loop {
            self.skip_ws();
            if matches!(self.t.get(self.pos), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("none")) {
                let save = self.pos;
                self.pos += 1;
                self.skip_ws();
                if matches!(self.t.get(self.pos), Some(Token::Comma | Token::RightParen) | None) {
                    args.push(None);
                } else {
                    self.pos = save;
                    args.push(Some(self.parse_sum()?));
                }
            } else {
                args.push(Some(self.parse_sum()?));
            }
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Comma) => self.pos += 1,
                None => return Some(args),
                Some(Token::RightParen) => {
                    self.pos += 1;
                    return Some(args);
                }
                _ => return None,
            }
        }
    }

    fn clean_f64(v: f32) -> f64 {
        if v.is_finite() {
            format!("{v}").parse::<f64>().unwrap_or(f64::from(v))
        } else {
            f64::from(v)
        }
    }

    fn parse_value(&mut self) -> Option<SpecNode> {
        self.skip_ws();
        let tok = self.t.get(self.pos)?;
        self.pos += 1;
        match tok {
            Token::Number { value, .. } => Some(SpecNode::Num(Self::clean_f64(*value))),
            Token::Percentage(v) => Some(SpecNode::Pct(Self::clean_f64(*v))),
            Token::Dimension { value, unit, .. } => {
                let (v, u) = canonical_dim(Self::clean_f64(*value), unit)?;
                Some(SpecNode::Dim(v, u))
            }
            Token::Ident(name) => match name.to_ascii_lowercase().as_str() {
                "pi" => Some(SpecNode::Num(std::f64::consts::PI)),
                "e" => Some(SpecNode::Num(std::f64::consts::E)),
                "infinity" => Some(SpecNode::Num(f64::INFINITY)),
                "-infinity" => Some(SpecNode::Num(f64::NEG_INFINITY)),
                "nan" => Some(SpecNode::Num(f64::NAN)),
                other if self.allow_idents => Some(SpecNode::Ident(other.to_owned())),
                _ => None,
            },
            Token::LeftParen | Token::Function(_) if self.depth < MAX_DEPTH => {
                let name = match tok {
                    Token::Function(s) => s.to_ascii_lowercase(),
                    _ => "calc".to_owned(),
                };
                self.depth += 1;
                self.skip_ws();
                if matches!(name.as_str(), "sibling-index" | "sibling-count") {
                    if matches!(self.t.get(self.pos), Some(Token::RightParen)) {
                        self.pos += 1;
                    } else if self.t.get(self.pos).is_some() {
                        return None;
                    }
                    self.depth -= 1;
                    return Some(if name == "sibling-index" { SpecNode::SiblingIndex } else { SpecNode::SiblingCount });
                }
                if name == "clamp" {
                    let args = self.parse_clamp_args()?;
                    self.depth -= 1;
                    if args.len() != 3 { return None; }
                    let mut it = args.into_iter();
                    let lo = it.next()?;
                    let mid = it.next()??;
                    let hi = it.next()?;
                    return Some(simplify_clamp(lo, mid, hi));
                }
                let mut strategy = RoundStrategy::Nearest;
                let mut progress_clamp = true;
                if name == "round" {
                    if let Some(Token::Ident(s)) = self.t.get(self.pos) {
                        let kw = match s.to_ascii_lowercase().as_str() {
                            "nearest" => Some(RoundStrategy::Nearest),
                            "up" => Some(RoundStrategy::Up),
                            "down" => Some(RoundStrategy::Down),
                            "to-zero" => Some(RoundStrategy::ToZero),
                            _ => None,
                        };
                        if let Some(s) = kw {
                            strategy = s;
                            self.pos += 1;
                            self.skip_ws();
                            if self.t.get(self.pos) != Some(&Token::Comma) { return None; }
                            self.pos += 1;
                        }
                    }
                } else if name == "progress" {
                    if let Some(Token::Ident(s)) = self.t.get(self.pos) {
                        if s.eq_ignore_ascii_case("no-clamp") {
                            progress_clamp = false;
                            self.pos += 1;
                            self.skip_ws();
                        }
                    }
                }
                let args = self.parse_args()?;
                self.depth -= 1;
                simplify_fn(&name, args, strategy, progress_clamp)
            }
            _ => None,
        }
    }
}

fn simplify_clamp(lo: Option<SpecNode>, mid: SpecNode, hi: Option<SpecNode>) -> SpecNode {
    match (lo, hi) {
        (None, None) => mid,
        (None, Some(h)) => simplify_minmax(true, vec![mid, h]),
        (Some(l), None) => simplify_minmax(false, vec![l, mid]),
        (Some(l), Some(h)) => {
            if let (Some((lv, lu)), Some((mv, mu)), Some((hv, hu))) = (l.as_scalar(), mid.as_scalar(), h.as_scalar()) {
                if lu == mu && mu == hu {
                    let v = extremum_f64(lv, extremum_f64(mv, hv, true), false);
                    return SpecNode::from_scalar(v, lu);
                }
            }
            SpecNode::Clamp(Some(Box::new(l)), Box::new(mid), Some(Box::new(h)))
        }
    }
}

fn simplify_fn(name: &str, mut args: Vec<SpecNode>, strategy: RoundStrategy, progress_clamp: bool) -> Option<SpecNode> {
    let n = args.len();
    Some(match (name, n) {
        ("calc" | "-webkit-calc" | "-moz-calc", 1) => args.pop()?,
        ("min", _) if n >= 1 => simplify_minmax(true, args),
        ("max", _) if n >= 1 => simplify_minmax(false, args),
        ("hypot", _) if n >= 1 => {
            let first_u = args[0].as_scalar().map(|(_, u)| u);
            if let Some(u) = first_u {
                if args.iter().all(|a| a.as_scalar().is_some_and(|(_, au)| au == u)) {
                    let v = args.iter().map(|a| a.as_scalar().unwrap().0).fold(0.0, hypot_f64);
                    return Some(SpecNode::from_scalar(v, u));
                }
            }
            SpecNode::Hypot(args)
        }
        ("abs", 1) => {
            let a = args.pop()?;
            if let Some((v, u)) = a.as_scalar() {
                if u.is_absolute() {
                    return Some(SpecNode::from_scalar(v.abs(), u));
                }
            }
            SpecNode::Abs(Box::new(a))
        }
        ("sign", 1) => {
            let a = args.pop()?;
            if let Some((v, u)) = a.as_scalar() {
                if u.is_absolute() {
                    return Some(SpecNode::Num(sign_f64(v)));
                }
            }
            SpecNode::Sign(Box::new(a))
        }
        ("round", 1 | 2) => {
            let b = if n == 2 { Some(args.pop()?) } else { None };
            let a = args.pop()?;
            let b_val = b.as_ref().map_or(Some((1.0, UnitKey::Num)), SpecNode::as_scalar);
            if let (Some((av, au)), Some((bv, bu))) = (a.as_scalar(), b_val) {
                if au == bu {
                    return Some(SpecNode::from_scalar(strategy.apply_f64(av, bv), au));
                }
            }
            SpecNode::Round(strategy, Box::new(a), b.map(Box::new))
        }
        ("mod" | "rem", 2) => {
            let b = args.pop()?;
            let a = args.pop()?;
            if let (Some((av, au)), Some((bv, bu))) = (a.as_scalar(), b.as_scalar()) {
                if au == bu {
                    let v = if name == "mod" { modulo_f64(av, bv) } else { av % bv };
                    return Some(SpecNode::from_scalar(v, au));
                }
            }
            if name == "mod" { SpecNode::Mod(Box::new(a), Box::new(b)) } else { SpecNode::Rem(Box::new(a), Box::new(b)) }
        }
        ("progress", 3) => {
            let to = args.pop()?;
            let from = args.pop()?;
            let val = args.pop()?;
            if let (Some((vv, vu)), Some((fv, fu)), Some((tv, tu))) = (val.as_scalar(), from.as_scalar(), to.as_scalar()) {
                if vu == fu && fu == tu {
                    return Some(SpecNode::Num(progress_f64(vv, fv, tv, progress_clamp)));
                }
            }
            SpecNode::Progress(progress_clamp, Box::new(val), Box::new(from), Box::new(to))
        }
        ("sqrt", 1) => match args.pop()? {
            SpecNode::Num(v) => SpecNode::Num(MathFn::Sqrt.eval_f64(v, 0.0)),
            a => SpecNode::Math1("sqrt", Box::new(a)),
        },
        ("exp", 1) => match args.pop()? {
            SpecNode::Num(v) => SpecNode::Num(MathFn::Exp.eval_f64(v, 0.0)),
            a => SpecNode::Math1("exp", Box::new(a)),
        },
        ("log", 1) => match args.pop()? {
            SpecNode::Num(v) => SpecNode::Num(MathFn::Log.eval_f64(v, std::f64::consts::E)),
            a => SpecNode::Math1("log", Box::new(a)),
        },
        ("log", 2) => {
            let b = args.pop()?;
            let a = args.pop()?;
            match (&a, &b) {
                (SpecNode::Num(x), SpecNode::Num(y)) => SpecNode::Num(MathFn::Log.eval_f64(*x, *y)),
                _ => SpecNode::Math2("log", Box::new(a), Box::new(b)),
            }
        }
        ("pow", 2) => {
            let b = args.pop()?;
            let a = args.pop()?;
            match (&a, &b) {
                (SpecNode::Num(x), SpecNode::Num(y)) => SpecNode::Num(MathFn::Pow.eval_f64(*x, *y)),
                _ => SpecNode::Math2("pow", Box::new(a), Box::new(b)),
            }
        }
        ("sin" | "cos" | "tan", 1) => {
            let a = args.pop()?;
            let mf = match name { "sin" => MathFn::Sin, "cos" => MathFn::Cos, _ => MathFn::Tan };
            let static_name = match name { "sin" => "sin", "cos" => "cos", _ => "tan" };
            match &a {
                SpecNode::Num(v) => SpecNode::Num(mf.eval_f64(*v, 0.0)),
                SpecNode::Dim(v, u) if u == "deg" => SpecNode::Num(mf.eval_f64(v.to_radians(), 0.0)),
                _ => SpecNode::Math1(static_name, Box::new(a)),
            }
        }
        ("asin" | "acos" | "atan", 1) => {
            let a = args.pop()?;
            let mf = match name { "asin" => MathFn::Asin, "acos" => MathFn::Acos, _ => MathFn::Atan };
            let static_name = match name { "asin" => "asin", "acos" => "acos", _ => "atan" };
            match &a {
                SpecNode::Num(v) => SpecNode::Dim(mf.eval_f64(*v, 0.0), "deg".to_owned()),
                _ => SpecNode::Math1(static_name, Box::new(a)),
            }
        }
        ("atan2", 2) => {
            let b = args.pop()?;
            let a = args.pop()?;
            if let (Some((av, au)), Some((bv, bu))) = (a.as_scalar(), b.as_scalar()) {
                if au == bu && au.is_absolute() {
                    return Some(SpecNode::Dim(MathFn::Atan2.eval_f64(av, bv), "deg".to_owned()));
                }
            }
            SpecNode::Math2("atan2", Box::new(a), Box::new(b))
        }
        _ => return None,
    })
}

fn fmt_num(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v == f64::INFINITY {
        return "infinity".to_owned();
    }
    if v == f64::NEG_INFINITY {
        return "-infinity".to_owned();
    }
    if v == 0.0 {
        return "0".to_owned();
    }
    let abs = v.abs();
    if abs >= 1e-6 && abs < 1e6 {
        let exp = abs.log10().floor() as i32;
        let factor = 10f64.powi(5 - exp);
        let rounded = (v * factor).round() / factor;
        let r = rounded as f32;
        return if r == 0.0 { "0".to_owned() } else { format!("{r}") };
    }
    let vf = v as f32;
    if vf.is_finite() && (abs >= 1e-6 && abs <= 1e15) {
        if vf == 0.0 { "0".to_owned() } else { format!("{vf}") }
    } else {
        format!("{v}")
    }
}

fn fmt_node(node: &SpecNode, out: &mut String, in_sum: bool, in_product: bool) {
    match node {
        SpecNode::Num(v) => out.push_str(&fmt_num(*v)),
        SpecNode::Pct(v) => {
            if !v.is_finite() {
                out.push_str(&fmt_num(*v));
                out.push_str(" * 1%");
            } else {
                out.push_str(&fmt_num(*v));
                out.push('%');
            }
        }
        SpecNode::Dim(v, u) => {
            if !v.is_finite() {
                out.push_str(&fmt_num(*v));
                out.push_str(" * 1");
                out.push_str(u);
            } else {
                out.push_str(&fmt_num(*v));
                out.push_str(u);
            }
        }
        SpecNode::Sum(terms) => {
            if in_product { out.push('('); }
            for (i, t) in terms.iter().enumerate() {
                if i == 0 {
                    fmt_node(t, out, true, false);
                    continue;
                }
                match t {
                    SpecNode::Neg(inner) => {
                        out.push_str(" - ");
                        fmt_node(inner, out, true, false);
                    }
                    SpecNode::Num(v) if v.is_finite() && *v < 0.0 => {
                        out.push_str(" - ");
                        out.push_str(&fmt_num(-*v));
                    }
                    SpecNode::Pct(v) if v.is_finite() && *v < 0.0 => {
                        out.push_str(" - ");
                        out.push_str(&fmt_num(-*v));
                        out.push('%');
                    }
                    SpecNode::Dim(v, u) if v.is_finite() && *v < 0.0 => {
                        out.push_str(" - ");
                        out.push_str(&fmt_num(-*v));
                        out.push_str(u);
                    }
                    other => {
                        out.push_str(" + ");
                        fmt_node(other, out, true, false);
                    }
                }
            }
            if in_product { out.push(')'); }
        }
        SpecNode::Product(factors) => {
            if in_sum { out.push('('); }
            for (i, f) in factors.iter().enumerate() {
                if i == 0 {
                    fmt_node(f, out, false, true);
                } else if let SpecNode::Invert(inner) = f {
                    out.push_str(" / ");
                    fmt_node(inner, out, false, true);
                } else {
                    out.push_str(" * ");
                    fmt_node(f, out, false, true);
                }
            }
            if in_sum { out.push(')'); }
        }
        SpecNode::Neg(inner) => {
            out.push_str("(-1 * ");
            fmt_node(inner, out, false, true);
            out.push(')');
        }
        SpecNode::Invert(inner) => {
            out.push_str("(1 / ");
            fmt_node(inner, out, false, true);
            out.push(')');
        }
        SpecNode::Min(args) | SpecNode::Max(args) | SpecNode::Hypot(args) => {
            out.push_str(match node { SpecNode::Min(_) => "min(", SpecNode::Max(_) => "max(", _ => "hypot(" });
            for (i, a) in args.iter().enumerate() {
                if i > 0 { out.push_str(", "); }
                fmt_node(a, out, false, false);
            }
            out.push(')');
        }
        SpecNode::Clamp(lo, mid, hi) => {
            out.push_str("clamp(");
            match lo { Some(n) => fmt_node(n, out, false, false), None => out.push_str("none") }
            out.push_str(", ");
            fmt_node(mid, out, false, false);
            out.push_str(", ");
            match hi { Some(n) => fmt_node(n, out, false, false), None => out.push_str("none") }
            out.push(')');
        }
        SpecNode::Round(strategy, a, b) => {
            out.push_str("round(");
            match strategy {
                RoundStrategy::Nearest => {}
                RoundStrategy::Up => out.push_str("up, "),
                RoundStrategy::Down => out.push_str("down, "),
                RoundStrategy::ToZero => out.push_str("to-zero, "),
            }
            fmt_node(a, out, false, false);
            if let Some(step) = b {
                out.push_str(", ");
                fmt_node(step, out, false, false);
            }
            out.push(')');
        }
        SpecNode::Mod(a, b) | SpecNode::Rem(a, b) => {
            out.push_str(if matches!(node, SpecNode::Mod(..)) { "mod(" } else { "rem(" });
            fmt_node(a, out, false, false);
            out.push_str(", ");
            fmt_node(b, out, false, false);
            out.push(')');
        }
        SpecNode::Abs(a) | SpecNode::Sign(a) => {
            out.push_str(if matches!(node, SpecNode::Abs(_)) { "abs(" } else { "sign(" });
            fmt_node(a, out, false, false);
            out.push(')');
        }
        SpecNode::Progress(clamp, v, f, t) => {
            out.push_str(if *clamp { "progress(" } else { "progress(no-clamp " });
            fmt_node(v, out, false, false);
            out.push_str(", ");
            fmt_node(f, out, false, false);
            out.push_str(", ");
            fmt_node(t, out, false, false);
            out.push(')');
        }
        SpecNode::Math1(name, a) => {
            out.push_str(name);
            out.push('(');
            fmt_node(a, out, false, false);
            out.push(')');
        }
        SpecNode::Math2(name, a, b) => {
            out.push_str(name);
            out.push('(');
            fmt_node(a, out, false, false);
            out.push_str(", ");
            fmt_node(b, out, false, false);
            out.push(')');
        }
        SpecNode::SiblingIndex => out.push_str("sibling-index()"),
        SpecNode::SiblingCount => out.push_str("sibling-count()"),
        SpecNode::Ident(s) => out.push_str(s),
    }
}
