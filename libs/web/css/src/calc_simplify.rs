#![forbid(unsafe_code)]

//! CSS Values 4/5 §10.10 simplification of a specified calculation tree:
//! the math-expression parser that builds [`SpecNode`]s and the per-function
//! simplifiers (sums, products, `min()`/`max()`, `clamp()`, `random()` and the
//! trig/exp/step/sign/progress families).

use crate::calc::{extremum_f64, hypot_f64, modulo_f64, progress_f64, sign_f64, MathFn, RoundStrategy};
use crate::calc_serialize::{canonical_dim, fmt_num, SpecNode, UnitKey, MAX_DEPTH};
use crate::tokenizer::Token;

pub(crate) fn simplify_sum(raw: Vec<SpecNode>) -> SpecNode {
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

pub(crate) fn simplify_product(raw: Vec<SpecNode>) -> SpecNode {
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

pub(crate) fn simplify_minmax(is_min: bool, args: Vec<SpecNode>) -> SpecNode {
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

pub(crate) struct Parser<'a> {
    pub(crate) t: &'a [Token],
    pub(crate) pos: usize,
    pub(crate) depth: usize,
    pub(crate) allow_idents: bool,
}

impl<'a> Parser<'a> {
    pub(crate) fn skip_ws(&mut self) {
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

    /// `[<calc-sum> <percentage>?]#` up to the closing parenthesis.
    fn parse_calc_mix_items(&mut self) -> Option<Vec<(SpecNode, Option<SpecNode>)>> {
        let mut items = Vec::new();
        loop {
            let value = self.parse_sum()?;
            self.skip_ws();
            let weight = match self.t.get(self.pos) {
                Some(Token::Comma | Token::RightParen) | None => None,
                _ => Some(self.parse_value()?),
            };
            items.push((value, weight));
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Comma) => self.pos += 1,
                Some(Token::RightParen) => {
                    self.pos += 1;
                    return Some(items);
                }
                None => return Some(items),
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

    pub(crate) fn parse_value(&mut self) -> Option<SpecNode> {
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
                if name == "random" {
                    let fn_at = self.pos - 1;
                    self.skip_ws();
                    let sharing = crate::random_fn::take_sharing(self.t, fn_at, &mut self.pos)?;
                    let args = self.parse_args()?;
                    self.depth -= 1;
                    return simplify_random(&sharing, args);
                }
                self.skip_ws();
                if name == "calc-mix" {
                    let items = self.parse_calc_mix_items()?;
                    self.depth -= 1;
                    return Some(simplify_calc_mix(items));
                }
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

/// A zero of the value's own type (`0`, `0%` or `0<unit>`), for an all-0% `calc-mix()`.
fn zero_like(node: &SpecNode) -> SpecNode {
    match node {
        SpecNode::Pct(_) => SpecNode::Pct(0.0),
        SpecNode::Dim(_, u) => SpecNode::Dim(0.0, u.clone()),
        SpecNode::Sum(parts) | SpecNode::Product(parts) | SpecNode::Min(parts) | SpecNode::Max(parts) => {
            parts.iter().map(zero_like).find(|z| !matches!(z, SpecNode::Num(_))).unwrap_or(SpecNode::Num(0.0))
        }
        SpecNode::Neg(inner) | SpecNode::Abs(inner) => zero_like(inner),
        _ => SpecNode::Num(0.0),
    }
}

/// CSS Values 5 `calc-mix()` weights: omitted weights share what the given ones leave of
/// 100%, a total over 100% scales down to it, and 0% items drop out. Items of one unit fold
/// into their weighted sum. A weight not yet resolvable to `[0%, 100%]` keeps the function
/// as written.
pub(crate) fn simplify_calc_mix(items: Vec<(SpecNode, Option<SpecNode>)>) -> SpecNode {
    let known: Option<Vec<Option<f64>>> = items
        .iter()
        .map(|(_, w)| match w {
            None => Some(None),
            Some(SpecNode::Pct(p)) if (0.0..=100.0).contains(p) => Some(Some(*p)),
            Some(_) => None,
        })
        .collect();
    let Some(known) = known else { return SpecNode::CalcMix(items) };
    let given: f64 = known.iter().flatten().sum();
    let omitted = known.iter().filter(|w| w.is_none()).count();
    let fill = if omitted > 0 { (100.0 - given).max(0.0) / omitted as f64 } else { 0.0 };
    let mut weights: Vec<f64> = known.iter().map(|w| w.unwrap_or(fill)).collect();
    let total: f64 = weights.iter().sum();
    if total > 100.0 {
        weights.iter_mut().for_each(|w| *w *= 100.0 / total);
    }
    let first_zero = items.first().map_or(SpecNode::Num(0.0), |(v, _)| zero_like(v));
    let kept: Vec<(SpecNode, f64)> =
        items.into_iter().zip(weights).filter(|(_, w)| *w != 0.0).map(|((v, _), w)| (v, w)).collect();
    if kept.is_empty() {
        return first_zero;
    }
    let scalars: Option<Vec<(f64, UnitKey)>> = kept.iter().map(|(v, _)| v.as_scalar()).collect();
    if let Some(scalars) = scalars {
        let unit = scalars[0].1.clone();
        if scalars.iter().all(|(_, u)| *u == unit) {
            let sum = scalars.iter().zip(&kept).map(|((v, _), (_, w))| v * w / 100.0).sum();
            return SpecNode::from_scalar(sum, unit);
        }
    }
    SpecNode::CalcMix(kept.into_iter().map(|(v, w)| (v, Some(SpecNode::Pct(w)))).collect())
}

/// A `random()` whose base value is `fixed` and whose bounds share one absolute unit
/// is a plain value already (CSS Values 5 §10.6); otherwise the function is kept.
pub(crate) fn simplify_random(sharing: &crate::random_fn::RandomSharing, args: Vec<SpecNode>) -> Option<SpecNode> {
    if !(2..=3).contains(&args.len()) {
        return None;
    }
    if let Some((u, _)) = sharing.fixed {
        let scalars: Option<Vec<(f64, UnitKey)>> = args.iter().map(SpecNode::as_scalar).collect();
        if let Some(sc) = scalars.filter(|sc| sc.iter().all(|(_, k)| *k == sc[0].1 && *k != UnitKey::Pct)) {
            let v = crate::random_fn::random_value(sc[0].0, sc[1].0, sc.get(2).map(|s| s.0), u.clamp(0.0, 1.0));
            return Some(SpecNode::from_scalar(v, sc[0].1.clone()));
        }
    }
    Some(SpecNode::Random(crate::random_fn::sharing_css(sharing, fmt_num), args))
}

pub(crate) fn simplify_clamp(lo: Option<SpecNode>, mid: SpecNode, hi: Option<SpecNode>) -> SpecNode {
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

pub(crate) fn simplify_fn(name: &str, mut args: Vec<SpecNode>, strategy: RoundStrategy, progress_clamp: bool) -> Option<SpecNode> {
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

#[cfg(test)]
mod tests {
    use crate::get_inline_property;

    #[test]
    fn calc_mix_normalizes_weights_and_folds_one_unit() {
        for (prop, value, specified) in [
            ("scale", "calc-mix(1 25%, 3 25%, 7 0%, 5 50%)", "calc(3.5)"),
            ("scale", "calc-mix(1, 3, 5 50%)", "calc(3.5)"),
            ("scale", "calc-mix(1 75%, 3 75%, 5, 7)", "calc(2)"),
            ("scale", "calc-mix(1 25%, 3 25%)", "calc(1)"),
            ("scale", "calc-mix(1 0%, 3 0%, 5 * sibling-index() 0%)", "calc(0)"),
            ("scale", "calc-mix(1 * sibling-index() 50%, 3 50%, 5, 7)", "calc-mix(1 * sibling-index() 50%, 3 50%)"),
            ("scale", "calc-mix(1 * sibling-index() 0%, 3 100%)", "calc(3)"),
            ("scale", "calc-mix(1 calc(50% * sibling-index()), 3 50%, 5, 7)", "calc-mix(1 calc(50% * sibling-index()), 3 50%, 5, 7)"),
            ("scale", "calc-mix(1 calc(150%), 3 100%)", "calc-mix(1 calc(150%), 3 100%)"),
            ("scale", "calc(sign(calc-mix(1 50%, 3 50%)) + 10)", "calc(11)"),
            ("text-indent", "calc-mix(10px 75%, 3em 75%, 5em, 7em)", "calc-mix(10px 50%, 3em 50%)"),
            ("text-indent", "calc-mix(10px 25%, 3em 25%, 5em, 7em)", "calc-mix(10px 25%, 3em 25%, 5em 25%, 7em 25%)"),
            ("text-indent", "calc-mix(1% * sibling-index() 0%, 3px 0%)", "calc(0%)"),
            ("text-indent", "calc(10% + calc-mix(1px 0%, 3% 0%))", "calc(10% + 0px)"),
            ("text-indent", "calc(10px + calc-mix(10% 50%, 30% 50%))", "calc(20% + 10px)"),
            ("text-indent", "calc(10px + calc-mix(10% * sibling-index() 50%, 30% 50%))", "calc(10px + calc-mix(10% * sibling-index() 50%, 30% 50%))"),
        ] {
            assert_eq!(get_inline_property(&format!("{prop}: {value}"), prop), specified, "{value}");
        }
    }
}
