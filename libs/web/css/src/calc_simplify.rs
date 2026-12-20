#![forbid(unsafe_code)]

//! CSS Values 4/5 §10.10 simplification of a specified calculation tree:
//! the math-expression parser that builds [`SpecNode`]s and the per-function
//! simplifiers (sums, products, `min()`/`max()`, `clamp()`, `random()` and the
//! trig/exp/step/sign/progress families).

use crate::calc::{
    clean_f64, extremum_f64, hypot_f64, math_constant, mix_weights, modulo_f64, progress_f64,
    sign_f64, MathFn, MathParser, RoundStrategy,
};
use crate::calc_serialize::{canonical_dim, fmt_num, Call, SpecNode, UnitKey};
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
        let matched = rest[i].as_scalar().and_then(|(a, unit)| {
            rest.iter().enumerate().find_map(|(j, node)| match node {
                SpecNode::Invert(inner) => Some((j, a, inner.scalar_in(unit)?)),
                _ => None,
            })
        });
        if let Some((j, a, b)) = matched {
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
    } else {
        SpecNode::Call(if is_min { Call::Min } else { Call::Max }, out)
    }
}

pub(crate) struct Specified {
    allow_idents: bool,
}

pub(crate) type Parser<'a> = MathParser<'a, Specified>;

impl<'a> MathParser<'a, Specified> {
    pub(crate) fn specified(t: &'a [Token], allow_idents: bool) -> Self {
        Self::new(t, Specified { allow_idents })
    }

    fn parse_sum(&mut self) -> Option<SpecNode> {
        let first = self.parse_product()?;
        let Some(mut op) = self.sum_op() else { return Some(first) };
        let mut terms = vec![first];
        loop {
            let rhs = self.parse_product()?;
            terms.push(if op == '-' { rhs.scale_finite(-1.0) } else { rhs });
            let Some(next) = self.sum_op() else { break };
            op = next;
        }
        Some(simplify_sum(terms))
    }

    fn parse_product(&mut self) -> Option<SpecNode> {
        let first = self.parse_value()?;
        let Some(mut op) = self.product_op() else { return Some(first) };
        let mut factors = vec![first];
        loop {
            let rhs = self.parse_value()?;
            factors.push(if op == '/' { SpecNode::Invert(Box::new(rhs)) } else { rhs });
            let Some(next) = self.product_op() else { break };
            op = next;
        }
        Some(simplify_product(factors))
    }

    pub(crate) fn parse_value(&mut self) -> Option<SpecNode> {
        let tok = self.next_token()?;
        match tok {
            Token::Integer { value, overflow, .. } => Some(SpecNode::Num(Token::integer_number(*value, overflow.as_deref()))),
            Token::Number { value, .. } => Some(SpecNode::Num(clean_f64(*value))),
            Token::Percentage(v) => Some(SpecNode::Pct(clean_f64(*v))),
            Token::Dimension { value, unit, .. } => {
                let (v, u) = canonical_dim(clean_f64(*value), unit)?;
                Some(SpecNode::Dim(v, u))
            }
            Token::Ident(name) => {
                let lower = name.to_ascii_lowercase();
                math_constant(&lower).map(SpecNode::Num)
                    .or_else(|| self.mode.allow_idents.then_some(SpecNode::Ident(lower)))
            }
            _ => self.call(tok, Self::parse_function),
        }
    }

    fn parse_function(&mut self, name: &str, open: usize) -> Option<SpecNode> {
        match name {
            "anchor" | "anchor-size" => {
                let end = crate::tokenizer::block_end(self.t, open);
                let text = crate::anchor_fn::canonical_call(self.t.get(open..=end)?)?;
                self.pos = end + 1;
                Some(SpecNode::Anchor(text))
            }
            "random" => {
                let sharing = crate::random_fn::take_sharing(self.t, open, &mut self.pos)?;
                simplify_random(&sharing, self.args(Self::parse_sum)?)
            }
            "calc-mix" => {
                let items = self.args(|p| {
                    let value = p.parse_sum()?;
                    p.skip_ws();
                    let weight = match p.t.get(p.pos) {
                        Some(Token::Comma | Token::RightParen) | None => None,
                        _ => Some(p.parse_value()?),
                    };
                    Some((value, weight))
                })?;
                Some(simplify_calc_mix(items))
            }
            "sibling-index" | "sibling-count" | "range-index" => {
                self.close()?;
                Some(match name {
                    "sibling-index" => SpecNode::SiblingIndex,
                    "range-index" => SpecNode::RangeIndex,
                    _ => SpecNode::SiblingCount,
                })
            }
            "clamp" => {
                let (lo, mid, hi) = self.clamp(Self::parse_sum)?;
                Some(simplify_clamp(lo, mid, hi))
            }
            _ => {
                let (strategy, progress_clamp) = self.options(name)?;
                simplify_fn(name, self.args(Self::parse_sum)?, strategy, progress_clamp)
            }
        }
    }
}

/// A zero of the value's own type (`0`, `0%` or `0<unit>`), for an all-0% `calc-mix()`.
fn zero_like(node: &SpecNode) -> SpecNode {
    match node {
        SpecNode::Pct(_) => SpecNode::Pct(0.0),
        SpecNode::Dim(_, u) => SpecNode::Dim(0.0, u.clone()),
        SpecNode::Sum(parts) | SpecNode::Product(parts)
        | SpecNode::Call(Call::Min | Call::Max | Call::Abs, parts) => {
            parts.iter().map(zero_like).find(|z| !matches!(z, SpecNode::Num(_))).unwrap_or(SpecNode::Num(0.0))
        }
        SpecNode::Neg(inner) => zero_like(inner),
        _ => SpecNode::Num(0.0),
    }
}

/// CSS Values 5 `calc-mix()` weights: omitted weights share what the given ones leave of
/// 100%, a total over 100% scales down to it, and 0% items drop out. Items of one unit fold
/// into their weighted sum. A weight not yet resolvable to `[0%, 100%]` keeps the function
/// as written.
pub(crate) fn simplify_calc_mix(items: Vec<(SpecNode, Option<SpecNode>)>) -> SpecNode {
    let weights = mix_weights(&items, |w| match w {
        SpecNode::Pct(p) if (0.0..=100.0).contains(p) => Some(*p),
        _ => None,
    });
    let Some((mut weights, total)) = weights else { return SpecNode::CalcMix(items) };
    if total == 0.0 {
        return items.first().map_or(SpecNode::Num(0.0), |(v, _)| zero_like(v));
    }
    if total > 100.0 {
        weights.iter_mut().for_each(|w| *w *= 100.0 / total);
    }
    let kept: Vec<(SpecNode, f64)> = items.into_iter().zip(weights)
        .filter(|(_, w)| *w != 0.0)
        .map(|((v, _), w)| (v, w))
        .collect();
    if let Some((_, unit)) = kept.first().and_then(|(v, _)| v.as_scalar()) {
        let sum: Option<f64> = kept.iter().map(|(v, w)| Some(v.scalar_in(unit)? * w / 100.0)).sum();
        if let Some(sum) = sum {
            return SpecNode::from_scalar(sum, unit);
        }
    }
    SpecNode::CalcMix(kept.into_iter().map(|(v, w)| (v, Some(SpecNode::Pct(w)))).collect())
}

/// Extract fixed-arity arguments only when they use the same canonical unit.
fn scalars<const N: usize>(nodes: &[SpecNode]) -> Option<([f64; N], UnitKey<'_>)> {
    let nodes: &[SpecNode; N] = nodes.try_into().ok()?;
    let (_, unit) = nodes.first()?.as_scalar()?;
    let mut values = [0.0; N];
    for (value, node) in values.iter_mut().zip(nodes) {
        *value = node.scalar_in(unit)?;
    }
    Some((values, unit))
}

/// A `random()` whose base value is `fixed` and whose bounds share one absolute unit
/// is a plain value already (CSS Values 5 §10.6); otherwise the function is kept.
pub(crate) fn simplify_random(sharing: &crate::random_fn::RandomSharing, args: Vec<SpecNode>) -> Option<SpecNode> {
    if !(2..=3).contains(&args.len()) {
        return None;
    }
    if let Some((u, _)) = sharing.fixed {
        let fixed = match args.len() {
            2 => scalars::<2>(&args).map(|([lo, hi], unit)| (lo, hi, None, unit)),
            _ => scalars::<3>(&args).map(|([lo, hi, step], unit)| (lo, hi, Some(step), unit)),
        };
        if let Some((lo, hi, step, unit)) = fixed.filter(|(_, _, _, unit)| *unit != UnitKey::Pct) {
            let v = crate::random_fn::random_value(lo, hi, step, u.clamp(0.0, 1.0));
            return Some(SpecNode::from_scalar(v, unit));
        }
    }
    let key = crate::random_fn::sharing_css(sharing, fmt_num);
    Some(SpecNode::Call(Call::Random(key), args))
}

pub(crate) fn simplify_clamp(lo: Option<SpecNode>, mid: SpecNode, hi: Option<SpecNode>) -> SpecNode {
    match (lo, hi) {
        (None, None) => mid,
        (None, Some(h)) => simplify_minmax(true, vec![mid, h]),
        (Some(l), None) => simplify_minmax(false, vec![l, mid]),
        (Some(l), Some(h)) => {
            let args = [l, mid, h];
            if let Some(([lv, mv, hv], unit)) = scalars::<3>(&args) {
                let v = extremum_f64(lv, extremum_f64(mv, hv, true), false);
                return SpecNode::from_scalar(v, unit);
            }
            SpecNode::Call(Call::Clamp, Vec::from(args))
        }
    }
}

pub(crate) fn simplify_fn(name: &str, mut args: Vec<SpecNode>, strategy: RoundStrategy, progress_clamp: bool) -> Option<SpecNode> {
    let n = args.len();
    let call = match (name, n) {
        ("calc" | "-webkit-calc" | "-moz-calc", 1) => return args.pop(),
        ("min" | "max", _) if n >= 1 => return Some(simplify_minmax(name == "min", args)),
        ("hypot", _) if n >= 1 => {
            if let Some((first, unit)) = args[0].as_scalar() {
                let norm = args[1..].iter().try_fold(hypot_f64(0.0, first), |acc, arg| {
                    Some(hypot_f64(acc, arg.scalar_in(unit)?))
                });
                if let Some(v) = norm {
                    return Some(SpecNode::from_scalar(v, unit));
                }
            }
            Call::Hypot
        }
        ("abs" | "sign", 1) => {
            if let Some((v, unit)) = args[0].as_scalar().filter(|(_, u)| u.is_absolute()) {
                return Some(if name == "sign" {
                    SpecNode::Num(sign_f64(v))
                } else {
                    SpecNode::from_scalar(v.abs(), unit)
                });
            }
            if name == "sign" { Call::Sign } else { Call::Abs }
        }
        ("round", 1 | 2) => {
            let pair = match args.as_slice() {
                [SpecNode::Num(x)] => Some(([*x, 1.0], UnitKey::Num)),
                _ => scalars::<2>(&args),
            };
            if let Some(([x, y], unit)) = pair {
                return Some(SpecNode::from_scalar(strategy.apply_f64(x, y), unit));
            }
            Call::Round(strategy)
        }
        ("mod" | "rem", 2) => {
            if let Some(([x, y], unit)) = scalars::<2>(&args) {
                let v = if name == "mod" { modulo_f64(x, y) } else { x % y };
                return Some(SpecNode::from_scalar(v, unit));
            }
            if name == "mod" { Call::Mod } else { Call::Rem }
        }
        ("progress", 3) => {
            if let Some(([v, f, t], _)) = scalars::<3>(&args) {
                return Some(SpecNode::Num(progress_f64(v, f, t, progress_clamp)));
            }
            Call::Progress(progress_clamp)
        }
        _ => {
            let f = MathFn::parse(name, n)?;
            match (args.as_slice(), f) {
                ([SpecNode::Num(v)], MathFn::Asin | MathFn::Acos | MathFn::Atan) => {
                    return Some(SpecNode::Dim(f.eval_f64(*v, 0.0), "deg".to_owned()));
                }
                ([SpecNode::Num(v)], _) => return Some(SpecNode::Num(f.eval_f64(*v, f.default_rhs()))),
                ([SpecNode::Dim(v, u)], MathFn::Sin | MathFn::Cos | MathFn::Tan) if u == "deg" => {
                    return Some(SpecNode::Num(f.eval_f64(v.to_radians(), 0.0)));
                }
                (_, MathFn::Atan2) => {
                    if let Some(([x, y], _)) = scalars::<2>(&args).filter(|(_, u)| u.is_absolute()) {
                        return Some(SpecNode::Dim(f.eval_f64(x, y), "deg".to_owned()));
                    }
                }
                ([SpecNode::Num(x), SpecNode::Num(y)], _) => return Some(SpecNode::Num(f.eval_f64(*x, *y))),
                _ => {}
            }
            Call::Scalar(f)
        }
    };
    Some(SpecNode::Call(call, args))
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
