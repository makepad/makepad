#![forbid(unsafe_code)]
//! Computed-value interpolation helpers and the core animatable-property table
//! (CSS Values 4 §3 combination of values), split from `anim.rs`.
use crate::anim::anim_transform::{self as xf, transform};
use crate::{BoxShadow, CalcNode, ComputedStyle, LengthOrAuto, LengthPercentage, PropId, TransformOrigin, Visibility};
use makepad_web_types::Color;
use std::sync::Arc;
use PropId as P;

pub(crate) fn lerp(a: f32, b: f32, p: f32) -> f32 {
    (f64::from(a) + (f64::from(b) - f64::from(a)) * f64::from(p)) as f32
}
pub(crate) fn positive(a: f32, b: f32, p: f32) -> f32 {
    lerp(a, b, p).max(0.)
}
pub(crate) fn opacity(a: f32, b: f32, p: f32) -> f32 {
    lerp(a, b, p).clamp(0., 1.)
}
pub(crate) fn discrete<T: Clone>(a: &T, b: &T, p: f32) -> T {
    if p < 0.5 {
        a.clone()
    } else {
        b.clone()
    }
}
pub(crate) fn color(a: Color, b: Color, p: f32) -> Color {
    let alpha = lerp(a.a as f32, b.a as f32, p).clamp(0., 255.);
    if alpha <= 0. {
        return Color::TRANSPARENT;
    }
    let ch = |x: u8, y: u8| {
        (lerp(f32::from(x) * f32::from(a.a), f32::from(y) * f32::from(b.a), p) / alpha).clamp(0., 255.).round() as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), alpha.round() as u8)
}
pub(crate) fn calc(v: &LengthPercentage) -> CalcNode {
    match v {
        LengthPercentage::Px(px) => CalcNode::Value { px: *px, percent: 0. },
        LengthPercentage::Percent(percent) => CalcNode::Value { px: 0., percent: *percent },
        LengthPercentage::Calc(c) => (**c).clone(),
    }
}
pub(crate) fn length(a: &LengthPercentage, b: &LengthPercentage, p: f32, nonnegative: bool) -> LengthPercentage {
    use LengthPercentage::*;
    let clamp = |v: f32| if nonnegative { v.max(0.) } else { v };
    match (a, b) {
        (Px(a), Px(b)) => Px(clamp(lerp(*a, *b, p))),
        (Percent(a), Percent(b)) => Percent(clamp(lerp(*a, *b, p))),
        _ => {
            let sum = match (calc(a), calc(b)) {
                (CalcNode::Value {px: x, percent: u}, CalcNode::Value {px: y, percent: v}) => {
                    let (px, percent) = (lerp(x, y, p), lerp(u, v, p));
                    let value = CalcNode::Value { px, percent };
                    // A nonnegative percentage base cannot make this sum negative.
                    if !nonnegative || (px >= 0. && percent >= 0.) {
                        return Calc(Arc::new(value));
                    }
                    value
                }
                (a, b) => CalcNode::Sum(vec![CalcNode::Scale(Box::new(a), 1. - p), CalcNode::Scale(Box::new(b), p)]),
            };
            Calc(Arc::new(if nonnegative {
                CalcNode::Max(vec![CalcNode::Value { px: 0., percent: 0. }, sum])
            } else {
                sum
            }))
        }
    }
}
pub(crate) fn size(a: &LengthOrAuto, b: &LengthOrAuto, p: f32, nonnegative: bool) -> LengthOrAuto {
    match (a, b) {
        (LengthOrAuto::Length(x), LengthOrAuto::Length(y)) => LengthOrAuto::Length(length(x, y, p, nonnegative)),
        _ => discrete(a, b, p),
    }
}
fn shadows(a: &[BoxShadow], b: &[BoxShadow], p: f32) -> Vec<BoxShadow> {
    let empty =
        |inset| BoxShadow { offset_x: 0., offset_y: 0., blur: 0., spread: 0., color: Color::TRANSPARENT, inset };
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or_else(|| empty(b[i].inset));
        let y = b.get(i).copied().unwrap_or_else(|| empty(a[i].inset));
        if x.inset != y.inset {
            return if p < 0.5 { a.to_vec() } else { b.to_vec() };
        }
        out.push(BoxShadow {
            offset_x: lerp(x.offset_x, y.offset_x, p),
            offset_y: lerp(x.offset_y, y.offset_y, p),
            blur: positive(x.blur, y.blur, p),
            spread: lerp(x.spread, y.spread, p),
            color: color(x.color, y.color, p),
            inset: x.inset,
        });
    }
    out
}
fn visibility(a: Visibility, b: Visibility, p: f32) -> Visibility {
    if p <= 0. {
        a
    } else if p >= 1. {
        b
    } else if a == Visibility::Visible || b == Visibility::Visible {
        Visibility::Visible
    } else {
        discrete(&a, &b, p)
    }
}
fn line_height(a: crate::LineHeight, b: crate::LineHeight, p: f32) -> crate::LineHeight {
    use crate::LineHeight::*;
    match (a, b) {
        (Px(a), Px(b)) => Px(positive(a, b, p)),
        (Number(a), Number(b)) => Number(positive(a, b, p)),
        _ => discrete(&a, &b, p),
    }
}

// The dispatch table is shared by change detection and sampling, so both operate on exactly one longhand.

macro_rules! put {
    ($out:ident, $id:ident, box_style, [border_width_computed.$side:ident], $v:expr) => {{
        let bx = &mut $out.box_style;
        let i = $id as usize - P::BorderTopWidth as usize;
        bx.border_width_computed.$side = $v;
        bx.border_width.$side = match bx.border_style[i] {
            makepad_web_types::BorderStyle::None | makepad_web_types::BorderStyle::Hidden => 0.0,
            _ => $v,
        };
    }};
    ($out:ident, $id:ident, box_style, [border_color[$i:literal]], $v:expr) => {{
        $out.box_style.border_color[$i] = $v;
        $out.box_style.border_color_current &= !(1 << $i);
        if let Some(ext) = $out.box_style.ext.as_mut() {
            ext.set_computed_color($id, None);
            ext.set_deferred_color($id, None);
        }
    }};
    ($out:ident, $id:ident, inherited, [$($f:tt)*], $v:expr) => {Arc::make_mut(&mut $out.inherited).$($f)* = $v};
    ($out:ident, $id:ident, box_style, [$($f:tt)*], $v:expr) => {$out.box_style.$($f)* = $v};
}
fn mix<T>(a: &T, b: &T, p: f32, f: fn(&T, &T, f32) -> T) -> T {
    f(a, b, p)
}
macro_rules! animatable {
    ($($id:ident: $group:ident [$($f:tt)*] => $mix:expr;)*) => {
        pub fn animatable_props()->&'static [P] { &[$(P::$id,)* P::TextDecorationColor, P::FontWeight] }
        pub fn is_animatable(p:P)->bool {matches!(p,$(P::$id|)* P::TextDecorationColor|P::FontWeight)}
        pub fn prop_differs(p:P,a:&ComputedStyle,b:&ComputedStyle)->bool {
            match p {$(P::$id=>a.$group.$($f)* != b.$group.$($f)*,)*
                P::FontWeight=>a.inherited.computed_font_weight()!=b.inherited.computed_font_weight(),
                P::TextDecorationColor=>decoration(a)!=decoration(b),_=>false}
        }
        pub fn interpolate_property(id:P,a:&ComputedStyle,b:&ComputedStyle,p:f32,out:&mut ComputedStyle) {
            match id {$(P::$id=>{
                let (x,y)=(&a.$group.$($f)*,&b.$group.$($f)*);
                let value=if p==0.{x.clone()}else if p==1.{y.clone()}else{mix(x,y,p,$mix)};
                put!(out,id,$group,[$($f)*],value);
            },)* P::FontWeight=>{
                let w = lerp(a.inherited.computed_font_weight(), b.inherited.computed_font_weight(), p);
                Arc::make_mut(&mut out.inherited).set_computed_font_weight(w.clamp(1., 1000.));
            }, P::TextDecorationColor=>out.box_style.text_decoration_color=Some(color(decoration(a),decoration(b),p)),_=>{}}
        }
    };
}
fn decoration(s: &ComputedStyle) -> Color {
    s.box_style.text_decoration_color.unwrap_or(s.inherited.color)
}
fn integer(a: &i32, b: &i32, p: f32) -> i32 {
    (lerp(*a as f32, *b as f32, p) + 0.5).floor() as i32
}
animatable! {
    Color: inherited [color] => |a,b,p|color(*a,*b,p);
    FontSize: inherited [font_size] => |a,b,p|positive(*a,*b,p);
    LineHeight: inherited [line_height] => |a,b,p|line_height(*a,*b,p);
    LetterSpacing: inherited [letter_spacing] => |a,b,p|lerp(*a,*b,p);
    WordSpacing: inherited [word_spacing] => |a,b,p|lerp(*a,*b,p);
    Visibility: inherited [visibility] => |a,b,p|visibility(*a,*b,p);
    TextIndent: inherited [text_indent] => |a,b,p|length(a,b,p,false);
    BorderSpacingH: inherited [border_spacing_h] => |a,b,p|positive(*a,*b,p);
    BorderSpacingV: inherited [border_spacing_v] => |a,b,p|positive(*a,*b,p);
    Width: box_style [width] => |a,b,p|size(a,b,p,true);
    Height: box_style [height] => |a,b,p|size(a,b,p,true);
    MinWidth: box_style [min_width] => |a,b,p|size(a,b,p,true);
    MinHeight: box_style [min_height] => |a,b,p|size(a,b,p,true);
    MaxWidth: box_style [max_width] => |a,b,p|size(a,b,p,true);
    MaxHeight: box_style [max_height] => |a,b,p|size(a,b,p,true);
    FlexBasis: box_style [flex_basis] => |a,b,p|size(a,b,p,true);
    MarginTop: box_style [margin.top] => |a,b,p|size(a,b,p,false);
    Top: box_style [inset.top] => |a,b,p|size(a,b,p,false);
    PaddingTop: box_style [padding.top] => |a,b,p|length(a,b,p,true);
    BorderTopWidth: box_style [border_width_computed.top] => |a,b,p|positive(*a,*b,p);
    BorderTopColor: box_style [border_color[0]] => |a,b,p|color(*a,*b,p);
    MarginRight: box_style [margin.right] => |a,b,p|size(a,b,p,false);
    Right: box_style [inset.right] => |a,b,p|size(a,b,p,false);
    PaddingRight: box_style [padding.right] => |a,b,p|length(a,b,p,true);
    BorderRightWidth: box_style [border_width_computed.right] => |a,b,p|positive(*a,*b,p);
    BorderRightColor: box_style [border_color[1]] => |a,b,p|color(*a,*b,p);
    MarginBottom: box_style [margin.bottom] => |a,b,p|size(a,b,p,false);
    Bottom: box_style [inset.bottom] => |a,b,p|size(a,b,p,false);
    PaddingBottom: box_style [padding.bottom] => |a,b,p|length(a,b,p,true);
    BorderBottomWidth: box_style [border_width_computed.bottom] => |a,b,p|positive(*a,*b,p);
    BorderBottomColor: box_style [border_color[2]] => |a,b,p|color(*a,*b,p);
    MarginLeft: box_style [margin.left] => |a,b,p|size(a,b,p,false);
    Left: box_style [inset.left] => |a,b,p|size(a,b,p,false);
    PaddingLeft: box_style [padding.left] => |a,b,p|length(a,b,p,true);
    BorderLeftWidth: box_style [border_width_computed.left] => |a,b,p|positive(*a,*b,p);
    BorderLeftColor: box_style [border_color[3]] => |a,b,p|color(*a,*b,p);
    BorderTopLeftRadius: box_style [border_radius[0]] => |a,b,p|length(a,b,p,true);
    BorderTopRightRadius: box_style [border_radius[1]] => |a,b,p|length(a,b,p,true);
    BorderBottomRightRadius: box_style [border_radius[2]] => |a,b,p|length(a,b,p,true);
    BorderBottomLeftRadius: box_style [border_radius[3]] => |a,b,p|length(a,b,p,true);
    BackgroundColor: box_style [background_color] => |a,b,p|color(*a,*b,p);
    Opacity: box_style [opacity] => |a,b,p|opacity(*a,*b,p);
    FlexGrow: box_style [flex_grow] => |a,b,p|positive(*a,*b,p);
    FlexShrink: box_style [flex_shrink] => |a,b,p|positive(*a,*b,p);
    ColumnGap: box_style [column_gap] => |a,b,p|length(a,b,p,true);
    RowGap: box_style [row_gap] => |a,b,p|length(a,b,p,true);
    Order: box_style [order] => integer;
    ZIndex: box_style [z_index] => |a:&Option<i32>,b:&Option<i32>,p|match (a,b){(Some(x),Some(y))=>Some(integer(x,y,p)),_=>discrete(a,b,p)};
    Transform: box_style [transform] => |a:&Vec<_>,b:&Vec<_>,p|transform(a,b,p);
    BoxShadow: box_style [box_shadow] => |a:&Vec<_>,b:&Vec<_>,p|shadows(a,b,p);
    TransformOrigin: box_style [transform_origin] => |a:&TransformOrigin,b:&TransformOrigin,p|TransformOrigin{x:length(&a.x,&b.x,p,false),y:length(&a.y,&b.y,p,false)};
    Translate: box_style [translate] => xf::translate;
    Rotate: box_style [rotate] => xf::rotate;
    Scale: box_style [scale] => xf::scale;
}
#[cfg(test)]
mod tests {
    use crate::anim::anim_transform::matrix_pair;
    use crate::anim::*;
    use super::*;
    use crate::TransformOp;
    #[test]
    fn lists_shorthands_and_keyframe_values() {
        let engine = StyleEngine::new();
        let base = ComputedStyle::default();
        let decls=crate::parse_inline_style("-webkit-transition:opacity .2s linear, width 100ms steps(2) -1s;transition-duration:.5s;animation:2 foo, 1s ease-in both paused bar");
        let (s, _) = engine.compute_keyframe_style(&base, None, &decls, Default::default());
        let a = s.box_style.anim.unwrap();
        let ctx = crate::LengthCtx::default();
        for (css, expected) in [("1000000s", 1_000_000.), ("-500000s", -500_000.), ("calc(NaN * 1s)", 0.)] {
            assert_eq!(time_ctx(&crate::tokenize(css), &ctx), Some(expected), "{css}");
        }
        assert!(milliseconds(time_ctx(&crate::tokenize("calc(infinity * 1s)"), &ctx).unwrap()).is_finite());
        assert_eq!(duration_ctx(&crate::tokenize("-1s"), &ctx), None);
        let t = a.resolved_transitions();
        assert_eq!((t.len(), t[0].duration_ms, t[1].duration_ms, t[1].delay_ms), (2, 500., 500., -1000.));
        assert_eq!(t[1].property, TransitionProp::Property(P::Width));
        let list = a.resolved_animations();
        assert_eq!(list[0].name, "foo");
        assert_eq!(list[0].duration_ms, 0.);
        assert_eq!(list[0].iteration_count, AnimationIterationCount::Finite(2.));
        assert_eq!((list[1].fill_mode, list[1].play_state), (AnimationFillMode::Both, AnimationPlayState::Paused));
        assert!(easing(&crate::tokenize("steps(1,jump-none)")).is_none());
        assert!(easing(&crate::tokenize("cubic-bezier(2,0,-1,1)")).is_none());
        let names = "color, background-color, border-color, text-decoration-color, fill, stroke, opacity, transform, filter";
        let decls = crate::parse_inline_style(&format!("transition-property:{names}"));
        let (s, _) = engine.compute_keyframe_style(&base, None, &decls, Default::default());
        let anim = s.box_style.anim.unwrap();
        assert_eq!(anim.css_value(P::TransitionProperty).as_deref(), Some(names));
        assert_eq!(anim.resolved_transitions().len(), 9);
        for &p in &[P::BorderTopColor, P::BorderRightColor, P::BorderBottomColor, P::BorderLeftColor] {
            assert!(anim.transition_property[2].matches(p));
        }
        assert!(!anim.transition_property[2].matches(P::Color));
        assert!(!anim.transition_property[8].matches(P::Opacity));
        assert!(anim.transition_property[6].matches(P::Opacity));
        assert!(anim.shorthand_value("transition").contains("filter 0s ease 0s"));
        let decls = crate::parse_inline_style("animation-timing-function:ease; -webkit-animation-timing-function:var(--t, linear); animation-timing-function:invalid; animation-timing-function:step-end!important");
        assert_eq!(keyframe_timing_function(&decls, &base), Some(TimingFunction::Linear));
    }
    use crate::StyleEngine;
    #[test]
    fn easing_boundaries_and_interpolated_values() {
        for (pos, want, before) in [
            (StepPosition::JumpStart, 0.75, 0.5),
            (StepPosition::JumpEnd, 0.5, 0.25),
            (StepPosition::JumpBoth, 0.6, 0.4),
            (StepPosition::JumpNone, 2. / 3., 1. / 3.),
        ] {
            let f = TimingFunction::Steps(4, pos);
            assert_eq!(eval_timing(f, 0.5, false), want);
            assert_eq!(eval_timing(f, 0.5, true), before);
        }
        let linear = TimingFunction::CubicBezier(0., 0., 1., 1.);
        for t in [0., 0.0001, 0.1, 0.5, 0.99, 1.] {
            assert!((eval_timing(linear, t, false) - t).abs() < 0.000001);
        }
        assert!(eval_timing(TimingFunction::CubicBezier(0.1, 2., 0.9, 2.), 0.5, false) > 1.);
        assert_eq!(color(Color::rgba(255, 0, 0, 0), Color::rgb(0, 0, 255), 0.5), Color::rgba(0, 0, 255, 128));
        assert_eq!(color(Color::rgba(255, 0, 0, 128), Color::rgb(0, 100, 255), 2.), Color::rgb(0, 200, 255));
        let mixed = length(&LengthPercentage::Px(100.), &LengthPercentage::Percent(50.), 0.5, true);
        assert!(matches!(mixed, LengthPercentage::Calc(_)));
        assert_eq!(mixed.resolve(600.), 200.);
        let mut retargeted = mixed;
        for _ in 0..32 {
            retargeted = length(&retargeted, &LengthPercentage::Px(42.), 0.5, true);
            assert!(matches!(&retargeted, LengthPercentage::Calc(node) if matches!(**node, CalcNode::Value { .. })));
        }
        let m = [-2., 1., 0.5, 3., 7., -4.];
        let Some(TransformOp::Matrix(actual)) = matrix_pair(m, m, 0.5) else { panic!("decomposition failed") };
        for (x, y) in actual.into_iter().zip(m) {
            assert!((x - y).abs() < 0.00001);
        }
    }
}
