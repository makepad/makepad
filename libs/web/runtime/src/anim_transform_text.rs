//! The functions an animated `transform` shows to script (CSS Transforms 1 §9, CSS Typed OM 1
//! §5.2). The sampled list holds typed primitives, so `translateX()` and `translate()` look
//! alike in it; the keyframes' function names tell which function each sampled one reports as.
//! Names cost one pass over a keyframe's declaration, the text is only built when script asks.
#![forbid(unsafe_code)]

use super::{from_affine, TransformOp};
use crate::anim_extra::fmt_num;
use makepad_web_css::{CalcNode, Declaration, LengthPercentage, Token};
use std::sync::Arc;

/// Every transform function in its canonical spelling.
const FUNCTIONS: [&str; 21] = [
    "translate", "translateX", "translateY", "translateZ", "translate3d", "scale", "scaleX", "scaleY", "scaleZ", "scale3d",
    "rotate", "rotateX", "rotateY", "rotateZ", "rotate3d", "skew", "skewX", "skewY", "matrix", "matrix3d", "perspective",
];

pub(crate) type Functions = Arc<[&'static str]>;

/// The functions of the `transform` that `decls` declare, empty for `none`; `None` when a
/// substitution such as `var()` supplies them.
pub(crate) fn declared_functions(decls: &[Declaration]) -> Option<Functions> {
    let value = &decls.iter().rev().find(|d| matches!(d.name.as_str(), "transform" | "-webkit-transform"))?.value;
    let (mut names, mut depth) = (Vec::new(), 0);
    for token in value {
        if token.is_close() {
            depth -= 1;
            continue;
        }
        if let (0, Token::Function(name)) = (depth, token) {
            names.push(*FUNCTIONS.iter().find(|f| f.eq_ignore_ascii_case(name))?);
        }
        if token.is_open() { depth += 1; }
    }
    Some(names.into())
}

/// The function both `a` and `b` can be written as, `None` when only a matrix fits.
fn common(a: &'static str, b: &'static str) -> Option<&'static str> {
    if a == b { return Some(a); }
    let both = |primitive: &str| a.starts_with(primitive) && b.starts_with(primitive);
    let deep = [a, b].iter().any(|f| f.ends_with('Z') || f.ends_with("3d"));
    Some(match () {
        _ if both("translate") => if deep { "translate3d" } else { "translate" },
        _ if both("scale") => if deep { "scale3d" } else { "scale" },
        _ if both("rotate") => "rotate3d",
        _ if both("skew") => "skew",
        _ => return None,
    })
}

/// The text of `ops`, sampled between two lists of these functions. `None` when the list does
/// not read as them, as after a discrete flip.
pub(crate) fn sampled_text(from: &[&'static str], to: &[&'static str], mut ops: &[TransformOp]) -> Option<String> {
    let mut parts = Vec::new();
    for i in 0..from.len().max(to.len()) {
        let function = match (from.get(i), to.get(i)) {
            (Some(a), Some(b)) => common(a, b),
            (a, b) => a.or(b).copied(),
        };
        let Some((part, used)) = function.and_then(|f| function_text(f, ops)) else { break };
        parts.push(part);
        ops = &ops[used..];
    }
    match ops {
        [] => {}
        // Functions that do not pair up mix as one matrix.
        [TransformOp::Matrix(_)] => parts.push(function_text("matrix", ops)?.0),
        [TransformOp::Matrix3d(_)] => parts.push(function_text("matrix3d", ops)?.0),
        _ => return None,
    }
    Some(if parts.is_empty() { "none".into() } else { parts.join(" ") })
}

/// `function` with the arguments the head of `ops` holds, and how many of them it takes.
pub(super) fn function_text(function: &'static str, ops: &[TransformOp]) -> Option<(String, usize)> {
    use TransformOp::*;
    let deg = |rad: &f32| format!("{}deg", num(rad.to_degrees()));
    let list = |values: &[f32]| values.iter().map(|v| num(*v)).collect::<Vec<_>>().join(", ");
    let args = match (function, ops) {
        ("translate", [Translate(x, LengthPercentage::Px(0.)), ..]) | ("translateX", [Translate(x, _), ..]) => length(x)?,
        ("translate", [Translate(x, y), ..]) => format!("{}, {}", length(x)?, length(y)?),
        ("translateY", [Translate(_, y), ..]) => length(y)?,
        ("translateZ", [TranslateZ(z), ..]) => format!("{}px", num(*z)),
        ("translate3d", [Translate(x, y), TranslateZ(z), ..]) =>
            return Some((format!("translate3d({}, {}, {}px)", length(x)?, length(y)?, num(*z)), 2)),
        ("scale", [Scale(x, y), ..]) => if x == y { num(*x) } else { list(&[*x, *y]) },
        ("scaleX", [Scale(x, _), ..]) => num(*x),
        ("scaleY", [Scale(_, y), ..]) => num(*y),
        ("scaleZ", [Scale3(_, _, z), ..]) => num(*z),
        ("scale3d", [Scale3(x, y, z), ..]) => list(&[*x, *y, *z]),
        ("rotate" | "rotateZ", [Rotate(a), ..]) => deg(a),
        ("rotateX" | "rotateY", [RotateAxis { angle, .. }, ..]) => deg(angle),
        ("rotate3d", [Rotate(a), ..]) => format!("0, 0, 1, {}", deg(a)),
        ("rotate3d", [RotateAxis { axis, angle }, ..]) => format!("{}, {}", list(axis), deg(angle)),
        ("skew", [Skew(x, 0.), ..]) | ("skewX", [Skew(x, _), ..]) => deg(x),
        ("skew", [Skew(x, y), ..]) => format!("{}, {}", deg(x), deg(y)),
        ("skewY", [Skew(_, y), ..]) => deg(y),
        ("matrix", [Matrix(m), ..]) => list(m),
        ("matrix3d", [Matrix3d(m), ..]) => list(m),
        ("matrix3d", [Matrix(m), ..]) => list(&from_affine(*m).map(|v| v as f32)),
        ("perspective", [Matrix3d(m), ..]) if m[11] != 0. => format!("{}px", num(-1. / m[11])),
        ("perspective", [Matrix3d(_) | Matrix(_), ..]) => "none".into(),
        _ => return None,
    };
    Some((format!("{function}({args})"), 1))
}

fn num(v: f32) -> String {
    fmt_num(f64::from(v))
}

fn length(v: &LengthPercentage) -> Option<String> {
    Some(match v {
        LengthPercentage::Px(px) => format!("{}px", num(*px)),
        LengthPercentage::Percent(p) => format!("{}%", num(*p)),
        LengthPercentage::Calc(sum) => {
            let CalcNode::Value { px, percent } = **sum else { return None };
            format!("calc({}% {} {}px)", num(percent), if px < 0. { '-' } else { '+' }, num(px.abs()))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampled_functions_read_as_the_keyframes_wrote_them() {
        let names = |css: &str| declared_functions(&makepad_web_css::parse_inline_style(&format!("transform: {css}")));
        let text = |a: &str, b: &str, ops: &[TransformOp]| sampled_text(&names(a).unwrap(), &names(b).unwrap(), ops);
        let px = LengthPercentage::Px;
        assert_eq!(names("translatex(calc(1px + 2px)) ROTATE(1deg)").as_deref(), Some(&["translateX", "rotate"][..]));
        assert_eq!(names("none").as_deref(), Some(&[][..]));
        assert_eq!(names("var(--t)"), None);
        let shift = TransformOp::Translate(px(5.), px(0.));
        assert_eq!(text("translateX(0)", "translateX(10px)", &[shift.clone()]).as_deref(), Some("translateX(5px)"));
        assert_eq!(text("translateX(0)", "translate(10px)", &[shift.clone()]).as_deref(), Some("translate(5px)"));
        assert_eq!(text("translateX(0)", "translateZ(10px) scaleZ(2)", &[shift.clone(), TransformOp::TranslateZ(5.), TransformOp::Scale3(1., 1., 1.5)]).as_deref(),
            Some("translate3d(5px, 0px, 5px) scaleZ(1.5)"));
        assert_eq!(text("translateX(0) scale(2)", "translateX(10px) rotate(9deg)", &[shift.clone(), TransformOp::Matrix([1.5, 0., 0., 1.5, 0., 0.])]).as_deref(),
            Some("translateX(5px) matrix(1.5, 0, 0, 1.5, 0, 0)"));
        assert_eq!(text("scale(2)", "rotate(9deg)", &[TransformOp::Scale(2., 2.)]), None, "a discrete flip keeps no common function");
        let mut depth = from_affine([1., 0., 0., 1., 0., 0.]).map(|v| v as f32);
        assert_eq!(text("perspective(none)", "perspective(none)", &[TransformOp::Matrix3d(depth)]).as_deref(), Some("perspective(none)"));
        depth[11] = -0.25;
        assert_eq!(text("perspective(10px)", "perspective(2.5px)", &[TransformOp::Matrix3d(depth)]).as_deref(), Some("perspective(4px)"));
    }
}
