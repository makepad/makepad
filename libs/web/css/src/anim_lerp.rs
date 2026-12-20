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
        LengthPercentage::Calc(c) => match **c {
            CalcNode::WithZeroPercent(px) => CalcNode::Value { px, percent: 0. },
            _ => (**c).clone(),
        },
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
                    if px == 0. {
                        return Percent(clamp(percent));
                    }
                    let value = if percent == 0. { CalcNode::WithZeroPercent(px) } else { CalcNode::Value { px, percent } };
                    // A nonnegative percentage base cannot make this sum negative.
                    if !nonnegative || (px >= 0. && percent >= 0.) {
                        return Calc(Arc::new(value));
                    }
                    value
                }
                (a, b) => CalcNode::Sum(vec![CalcNode::Scale(Box::new(a), 1. - p), CalcNode::Scale(Box::new(b), p)]),
            };
            Calc(Arc::new(if nonnegative {
                // Keep the used-value clamp in the same form as cascade::non_negative.
                CalcNode::Max(vec![sum, CalcNode::Value { px: 0., percent: 0. }])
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
/// A border width between two computed widths. The sampler has no device scale: widths that
/// are both whole CSS pixels stay whole, rounded as computed values are (CSS Values 4 §7.3).
pub(crate) fn line_width(a: f32, b: f32, p: f32) -> f32 {
    let v = positive(a, b, p);
    if a.fract() != 0.0 || b.fract() != 0.0 {
        v
    } else if v > 0.0 && v < 1.0 {
        1.0
    } else {
        (v + 1e-3).floor()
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
    ($out:ident, $id:ident, box_style, [paint.border_width_computed.$side:ident], $v:expr) => {{
        let bx = &mut $out.box_style;
        let i = $id as usize - P::BorderTopWidth as usize;
        let v = $v;
        bx.paint_mut().border_width_computed.$side = v;
        bx.border_width.$side = match bx.paint.border_style[i] {
            makepad_web_types::BorderStyle::None | makepad_web_types::BorderStyle::Hidden => 0.0,
            _ => v,
        };
    }};
    ($out:ident, $id:ident, box_style, [paint.border_color[$i:literal]], $v:expr) => {{
        let paint = $out.box_style.paint_mut();
        paint.border_color[$i] = $v;
        paint.border_color_current &= !(1 << $i);
        $out.box_style.set_color_metadata($id, None, None);
    }};
    ($out:ident, $id:ident, inherited, [$($f:tt)*], $v:expr) => {Arc::make_mut(&mut $out.inherited).$($f)* = $v};
    ($out:ident, $id:ident, box_style, [limits.$($f:tt)*], $v:expr) => {$out.box_style.limits_mut().$($f)* = $v};
    ($out:ident, $id:ident, box_style, [pos.$($f:tt)*], $v:expr) => {$out.box_style.pos_mut().$($f)* = $v};
    ($out:ident, $id:ident, box_style, [paint.$($f:tt)*], $v:expr) => {$out.box_style.paint_mut().$($f)* = $v};
    ($out:ident, $id:ident, box_style, [fx.$($f:tt)*], $v:expr) => {$out.box_style.fx_mut().$($f)* = $v};
    ($out:ident, $id:ident, box_style, [$($f:tt)*], $v:expr) => {$out.box_style.$($f)* = $v};
}
fn mix<T>(a: &T, b: &T, p: f32, f: fn(&T, &T, f32) -> T) -> T {
    f(a, b, p)
}
macro_rules! animatable {
    (radii [$($radius:ident => $corner:literal),+]; alignment [$($align:ident => $($field:ident).+),+]; $($id:ident: $group:ident [$($f:tt)*] => $mix:expr;)*) => {
        pub fn animatable_props()->&'static [P] {
            const CORE: &[P] = &[$(P::$id,)* $(P::$radius,)+ $(P::$align,)+ P::TextDecorationColor, P::TextDecorationThickness, P::TextUnderlineOffset, P::TextDecorationInset, P::FontWeight, P::Cursor, P::OutlineOffset, P::ColumnRuleWidth, P::RowRuleWidth, P::ColumnRuleColor, P::RowRuleColor, P::OffsetPosition, P::OffsetPath, P::OffsetDistance, P::OffsetRotate, P::OffsetAnchor];
            const ALL: [P; CORE.len() + crate::anim_text::PROPS.len()] = {
                let mut out = [P::Color; CORE.len() + crate::anim_text::PROPS.len()];
                let mut i = 0;
                while i < out.len() {
                    out[i] = if i < CORE.len() { CORE[i] } else { crate::anim_text::PROPS[i - CORE.len()] };
                    i += 1;
                }
                out
            };
            &ALL
        }
        pub fn is_animatable(p:P)->bool {matches!(p,$(P::$id|)* $(P::$radius|)+ $(P::$align|)+ P::TextDecorationColor|P::TextDecorationThickness|P::TextUnderlineOffset|P::FontWeight|P::Cursor|P::OutlineOffset)||text_valued(p)}
        pub fn prop_differs(p:P,a:&ComputedStyle,b:&ComputedStyle)->bool {
            match p {$(P::$id=>a.$group.$($f)* != b.$group.$($f)*,)*
                $(P::$radius => a.box_style.corner_radius($corner) != b.box_style.corner_radius($corner),)+
                $(P::$align => a.box_style.$($field).+ != b.box_style.$($field).+
                    || (p == P::JustifyContent && a.box_style.justify_content_stretch != b.box_style.justify_content_stretch)
                    || a.box_style.ext.as_ref().and_then(|e| e.extra(p)) != b.box_style.ext.as_ref().and_then(|e| e.extra(p)),)+
                P::TextDecorationThickness=>a.box_style.paint.text_decoration_thickness!=b.box_style.paint.text_decoration_thickness || text(a,p)!=text(b,p),
                P::Cursor=>a.inherited.cursor!=b.inherited.cursor || cursor_text(a)!=cursor_text(b),
                P::OutlineOffset=>a.box_style.paint.outline_offset!=b.box_style.paint.outline_offset || inset(a)!=inset(b),
                P::TextUnderlineOffset=>a.inherited.underline_offset()!=b.inherited.underline_offset(),
                P::FontWeight=>a.inherited.computed_font_weight()!=b.inherited.computed_font_weight(),
                P::ColorScheme=>a.inherited.color_scheme!=b.inherited.color_scheme || text(a,p)!=text(b,p),
                P::TextDecorationColor=>decoration(a)!=decoration(b),p if text_valued(p)||crate::anim_text::discrete_font(p)=>text(a,p)!=text(b,p),_=>false}
        }
        pub fn interpolate_property(id:P,a:&ComputedStyle,b:&ComputedStyle,p:f32,out:&mut ComputedStyle) {
            match id {$(P::$id=>{
                let (x,y)=(&a.$group.$($f)*,&b.$group.$($f)*);
                let value=if p==0.{x.clone()}else if p==1.{y.clone()}else{mix(x,y,p,$mix)};
                put!(out,id,$group,[$($f)*],value);
            },)* $(P::$radius => {
                let (from, to) = (a.box_style.corner_radius($corner), b.box_style.corner_radius($corner));
                let pair = if p == 0. { from.map(Clone::clone) } else if p == 1. { to.map(Clone::clone) }
                    else { std::array::from_fn(|i| length(from[i], to[i], p, true)) };
                out.box_style.set_corner_radius($corner, pair);
            },)+ $(P::$align => out.box_style.copy_alignment(id, if p < 0.5 { &a.box_style } else { &b.box_style }),)+
            P::Cursor=>{
                let pick = if p < 0.5 { a } else { b };
                let inh = Arc::make_mut(&mut out.inherited);
                inh.cursor = pick.inherited.cursor;
                let css = cursor_text(pick);
                if css.is_some() || inh.ext.is_some() {
                    Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).set_extra(id, css.map(str::to_owned));
                }
            },
            P::OutlineOffset=>mix_outline_offset(a, b, p, &mut out.box_style),
            P::FontWeight=>{
                let w = lerp(a.inherited.computed_font_weight(), b.inherited.computed_font_weight(), p);
                Arc::make_mut(&mut out.inherited).set_computed_font_weight(w.clamp(1., 1000.));
            }, P::TextDecorationThickness=>{
                let (thickness, keyword) = match (&a.box_style.paint.text_decoration_thickness, &b.box_style.paint.text_decoration_thickness) {
                    (Some(x), Some(y)) => (Some(length(x, y, p, false)), None),
                    (x, y) => {
                        let pick = if p < 0.5 { a } else { b };
                        (discrete(x, y, p), pick.box_style.ext.as_ref().and_then(|e| e.extra(id)).map(str::to_owned))
                    }
                };
                out.box_style.paint_mut().text_decoration_thickness = thickness;
                out.box_style.set_extra(id, keyword);
            }, P::TextUnderlineOffset=>{
                let offset = match (a.inherited.underline_offset(), b.inherited.underline_offset()) {
                    (Some(x), Some(y)) => Some(length(x, y, p, false)),
                    (x, y) => discrete(&x, &y, p).cloned(),
                };
                out.box_style.paint_mut().text_underline_offset = offset.as_ref().map(|lp| lp.resolve(out.inherited.font_size));
                crate::InheritedStyle::set_underline_offset(&mut out.inherited, offset);
            }, P::TextDecorationColor=>out.box_style.paint_mut().text_decoration_color=Some(color(decoration(a),decoration(b),p)),
                id if text_valued(id)||crate::anim_text::discrete_font(id)=>mix_text(id,a,b,p,out),_=>{}}
        }
    };
}
fn cursor_text(s: &ComputedStyle) -> Option<&str> {
    s.inherited.ext.as_ref()?.extra(P::Cursor)
}

fn inset(s: &ComputedStyle) -> bool {
    s.box_style.ext.as_ref().and_then(|e| e.extra(P::OutlineOffset)) == Some("inset")
}

fn mix_outline_offset(a: &ComputedStyle, b: &ComputedStyle, p: f32, out: &mut crate::BoxStyle) {
    let pick = if p < 0.5 { a } else { b };
    let (from_inset, to_inset) = (inset(a), inset(b));
    let is_inset = if p < 0.5 { from_inset } else { to_inset };
    let scale = |s: &ComputedStyle| s.box_style.ext.as_ref().and_then(|e| e.outline_offset_dpi);
    let dpi = scale(b).or_else(|| scale(a));
    let offset = if is_inset {
        -out.paint.outline_width
    } else if from_inset || to_inset {
        pick.box_style.paint.outline_offset
    } else {
        let px = lerp(a.box_style.paint.outline_offset, b.box_style.paint.outline_offset, p);
        crate::shorthand::snap_line_width(px, dpi.unwrap_or(1.0))
    };
    out.paint_mut().outline_offset = offset;
    if is_inset || dpi.is_some() || out.ext.is_some() {
        let ext = out.ext.get_or_insert_with(Default::default);
        ext.set_extra(P::OutlineOffset, is_inset.then(|| "inset".into()));
        ext.outline_offset_dpi = dpi;
    }
}

/// The properties animated through their computed text: the gap-rule width and color lists
/// (CSS Gaps 1), the `offset-*` longhands (Motion Path 1) and the cold longhands of `anim_text`.
fn text_valued(p: P) -> bool {
    matches!(p, P::TextDecorationInset | P::ColumnRuleWidth | P::RowRuleWidth | P::ColumnRuleColor | P::RowRuleColor) || crate::motion_props::OFFSET.contains(&p)
        || crate::anim_text::animates(p)
}
fn text(s: &ComputedStyle, id: P) -> &str {
    crate::props_ext::computed_str(&s.box_style, &s.inherited, id)
}
/// The mix of a text-valued property, `None` when the pair does not interpolate.
fn mixed_text(id: P, a: &ComputedStyle, b: &ComputedStyle, p: f32, font_size: f32) -> Option<String> {
    let (x, y) = (text(a, id), text(b, id));
    match id {
        P::TextDecorationInset => crate::decor_props::mix_inset(x, y, p, font_size),
        P::ColumnRuleWidth | P::RowRuleWidth => crate::gaps_props::mix_widths(x, y, p),
        P::ColumnRuleColor | P::RowRuleColor => crate::gaps_props::mix_colors((x, a.inherited.color), (y, b.inherited.color), p),
        id if crate::anim_text::animates(id) => crate::anim_text::mix(id, a, b, x, y, p),
        _ => crate::motion_props::mix(id, x, y, p),
    }
}
/// True when `p` animates between `a` and `b` by interpolation rather than a discrete flip
/// (a transition runs only then, unless `transition-behavior: allow-discrete`).
pub fn is_interpolable_pair(p: P, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    match p {
        P::OutlineOffset => !inset(a) && !inset(b),
        P::Cursor | P::ColorScheme | P::Quotes | P::AlignContent | P::AlignItems | P::AlignSelf
        | P::JustifyContent | P::JustifyItems | P::JustifySelf => false,
        P::TextDecorationThickness => a.box_style.paint.text_decoration_thickness.is_some() && b.box_style.paint.text_decoration_thickness.is_some(),
        P::TextUnderlineOffset => a.inherited.underline_offset().is_some() && b.inherited.underline_offset().is_some(),
        p if text_valued(p) => text(a, p) == text(b, p) || mixed_text(p, a, b, 0.5, b.inherited.font_size).is_some(),
        p => is_animatable(p),
    }
}
/// Mixes a text-valued property; pairs that do not interpolate flip at the midpoint.
fn mix_text(id: P, a: &ComputedStyle, b: &ComputedStyle, p: f32, out: &mut ComputedStyle) {
    let (x, y) = (text(a, id), text(b, id));
    let value = mixed_text(id, a, b, p, out.inherited.font_size).unwrap_or_else(|| if p < 0.5 { x } else { y }.to_owned());
    // The scheme's optional text supplements its compact set of used flags.
    let initial = if id == P::ColorScheme {
        Arc::make_mut(&mut out.inherited).color_scheme = if p < 0.5 { a } else { b }.inherited.color_scheme;
        Some("")
    } else {
        crate::props_ext::def(id).map(|d| d.initial)
    };
    let value = (initial != Some(value.as_str())).then_some(value);
    crate::svg_props::override_vertical(&mut out.box_style, id);
    if id.is_inherited() {
        if value.is_some() || out.inherited.ext.is_some() {
            crate::InheritedStyle::ext_mut(&mut out.inherited).set_extra(id, value);
        }
    } else {
        out.box_style.set_extra(id, value);
    }
}
fn decoration(s: &ComputedStyle) -> Color {
    s.box_style.paint.text_decoration_color.unwrap_or(s.inherited.color)
}
fn integer(a: &i32, b: &i32, p: f32) -> i32 {
    (lerp(*a as f32, *b as f32, p) + 0.5).floor() as i32
}
animatable! {
    radii [BorderTopLeftRadius => 0, BorderTopRightRadius => 1, BorderBottomRightRadius => 2, BorderBottomLeftRadius => 3];
    alignment [AlignContent => align_content, AlignItems => align_items, AlignSelf => align_self,
        JustifyContent => justify_content, JustifyItems => grid.justify_items, JustifySelf => grid.justify_self];
    Color: inherited [color] => |a,b,p|color(*a,*b,p);
    FontSize: inherited [font_size] => |a,b,p|positive(*a,*b,p);
    LineHeight: inherited [line_height] => |a,b,p|line_height(*a,*b,p);
    LetterSpacing: inherited [letter_spacing] => |a,b,p|lerp(*a,*b,p);
    WordSpacing: inherited [word_spacing] => |a,b,p|lerp(*a,*b,p);
    Visibility: inherited [visibility] => |a,b,p|visibility(*a,*b,p);
    Quotes: inherited [quotes] => discrete;
    TextIndent: inherited [text_indent] => |a,b,p|length(a,b,p,false);
    BorderSpacingH: inherited [border_spacing_h] => |a,b,p|positive(*a,*b,p);
    BorderSpacingV: inherited [border_spacing_v] => |a,b,p|positive(*a,*b,p);
    Width: box_style [width] => |a,b,p|size(a,b,p,true);
    Height: box_style [height] => |a,b,p|size(a,b,p,true);
    MinWidth: box_style [limits.min_width] => |a,b,p|size(a,b,p,true);
    MinHeight: box_style [limits.min_height] => |a,b,p|size(a,b,p,true);
    MaxWidth: box_style [limits.max_width] => |a,b,p|size(a,b,p,true);
    MaxHeight: box_style [limits.max_height] => |a,b,p|size(a,b,p,true);
    FlexBasis: box_style [limits.flex_basis] => |a,b,p|size(a,b,p,true);
    MarginTop: box_style [margin.top] => |a,b,p|size(a,b,p,false);
    Top: box_style [pos.inset.top] => |a,b,p|size(a,b,p,false);
    PaddingTop: box_style [padding.top] => |a,b,p|length(a,b,p,true);
    BorderTopWidth: box_style [paint.border_width_computed.top] => |a,b,p|line_width(*a,*b,p);
    BorderTopColor: box_style [paint.border_color[0]] => |a,b,p|color(*a,*b,p);
    MarginRight: box_style [margin.right] => |a,b,p|size(a,b,p,false);
    Right: box_style [pos.inset.right] => |a,b,p|size(a,b,p,false);
    PaddingRight: box_style [padding.right] => |a,b,p|length(a,b,p,true);
    BorderRightWidth: box_style [paint.border_width_computed.right] => |a,b,p|line_width(*a,*b,p);
    BorderRightColor: box_style [paint.border_color[1]] => |a,b,p|color(*a,*b,p);
    MarginBottom: box_style [margin.bottom] => |a,b,p|size(a,b,p,false);
    Bottom: box_style [pos.inset.bottom] => |a,b,p|size(a,b,p,false);
    PaddingBottom: box_style [padding.bottom] => |a,b,p|length(a,b,p,true);
    BorderBottomWidth: box_style [paint.border_width_computed.bottom] => |a,b,p|line_width(*a,*b,p);
    BorderBottomColor: box_style [paint.border_color[2]] => |a,b,p|color(*a,*b,p);
    MarginLeft: box_style [margin.left] => |a,b,p|size(a,b,p,false);
    Left: box_style [pos.inset.left] => |a,b,p|size(a,b,p,false);
    PaddingLeft: box_style [padding.left] => |a,b,p|length(a,b,p,true);
    BorderLeftWidth: box_style [paint.border_width_computed.left] => |a,b,p|line_width(*a,*b,p);
    BorderLeftColor: box_style [paint.border_color[3]] => |a,b,p|color(*a,*b,p);
    BackgroundColor: box_style [paint.background_color] => |a,b,p|color(*a,*b,p);
    Opacity: box_style [fx.opacity] => |a,b,p|opacity(*a,*b,p);
    FlexGrow: box_style [limits.flex_grow] => |a,b,p|positive(*a,*b,p);
    FlexShrink: box_style [limits.flex_shrink] => |a,b,p|positive(*a,*b,p);
    ColumnGap: box_style [limits.column_gap] => |a,b,p|length(a,b,p,true);
    RowGap: box_style [limits.row_gap] => |a,b,p|length(a,b,p,true);
    Order: box_style [pos.order] => integer;
    ZIndex: box_style [pos.z_index] => |a:&Option<i32>,b:&Option<i32>,p|match (a,b){(Some(x),Some(y))=>Some(integer(x,y,p)),_=>discrete(a,b,p)};
    Transform: box_style [fx.transform] => |a:&Vec<_>,b:&Vec<_>,p|transform(a,b,p);
    BoxShadow: box_style [paint.box_shadow] => |a:&Vec<_>,b:&Vec<_>,p|shadows(a,b,p);
    TransformOrigin: box_style [fx.transform_origin] => |a:&TransformOrigin,b:&TransformOrigin,p|TransformOrigin{x:length(&a.x,&b.x,p,false),y:length(&a.y,&b.y,p,false)};
    Translate: box_style [fx.translate] => xf::translate;
    Rotate: box_style [fx.rotate] => xf::rotate;
    Scale: box_style [fx.scale] => xf::scale;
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
        assert_eq!(a.shorthand_value("transition"), "opacity 0.5s linear, width 0.5s steps(2) -1s");
        assert_eq!(a.shorthand_value("animation"), "2 foo, 1s ease-in both paused bar");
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
        assert!(anim.shorthand_value("transition").contains("filter"));
        let decls = crate::parse_inline_style("animation-timing-function:ease; -webkit-animation-timing-function:var(--t, linear); animation-timing-function:invalid; animation-timing-function:step-end!important");
        assert_eq!(keyframe_timing_function(&decls, &base), Some(TimingFunction::Linear));
    }
    use crate::StyleEngine;

    #[test]
    fn delayed_opacity_animation_preserves_timing_and_intermediate_values() {
        use crate::ua::tests::El;
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "@keyframes fade { to {opacity:.9} }
             canvas { position:absolute;opacity:.1;background:red;animation:fade 2s linear 60s forwards }"));
        let base = engine.compute_style(El("canvas"), None, &[], Default::default());
        let list = base.box_style.anim.as_ref().unwrap().resolved_animations();
        let [animation] = list.as_slice() else { panic!() };
        assert_eq!((animation.duration_ms, animation.delay_ms), (2000., 60000.));
        assert_eq!(animation.timing, TimingFunction::Linear);
        assert_eq!(animation.fill_mode, AnimationFillMode::Forwards);
        let frame = &engine.keyframes(&animation.name).unwrap().keyframes[0];
        assert_eq!(frame.offsets, [1.]);
        let (end, _) = engine.compute_keyframe_style(&base, None, &frame.declarations, Default::default());
        let mut sample = base.clone();
        for i in 1..=12 {
            interpolate_property(P::Opacity, &base, &end, i as f32 * 0.025, &mut sample);
            assert!((sample.box_style.fx.opacity - (0.1 + 0.02 * i as f32)).abs() < 1e-6);
        }
    }

    #[test]
    fn keyframes_compute_font_size_against_parent_and_lengths_against_own_font() {
        use crate::ua::tests::{read, El};
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "@property --length { syntax: '<length>'; inherits: false; initial-value: 0px }"));
        let style = |tag, parent, css: &str| engine.compute_style(El(tag), parent, &crate::parse_inline_style(css), Default::default());
        let root = style("html", None, "font-size:30px");
        let parent = style("div", Some(&root), "font-size:20px; --length:3em");
        let base = style("div", Some(&parent), "font-size:20%; --length:7px");
        let frame = |css: &str| engine.compute_keyframe_style(&base, Some(&parent), &crate::parse_inline_style(css), Default::default()).0;
        assert_eq!(read(&base, "font-size"), "4px");
        assert_eq!(read(&frame("--length:inherit; width:var(--length)"), "width"), "60px");
        assert_eq!(read(&frame("--length:unset"), "--length"), "0px");
        assert_eq!(read(&frame("--length:initial"), "--length"), "0px");
        assert_eq!(read(&frame("--length:revert"), "--length"), "7px");
        assert_eq!(read(&frame("font-size:10rem"), "font-size"), "300px");
        let end = frame("--length:2em; width:var(--length); height:2em; font-size:5em");
        assert_eq!(read(&end, "font-size"), "100px");
        for name in ["--length", "width", "height"] {
            assert_eq!(read(&end, name), "200px", "{name}");
        }
        let start = frame("--length:10em; font-size:10px; width:10em");
        assert_eq!(read(&start, "--length"), "100px");
        assert_eq!(read(&start, "width"), read(&start, "--length"));
    }

    #[test]
    fn marker_keyframes_reset_font_shorthands_and_mix_emphasis_color() {
        use crate::ua::tests::{read, El};
        let engine = StyleEngine::new();
        let item = engine.compute_style(El("li"), None, &[], Default::default());
        let marker = engine.compute_list_marker_style(El("li"), &item, Default::default()).unwrap();
        let frame = |css: &str| engine.compute_keyframe_style(&marker, Some(&item), &crate::parse_inline_style(css), Default::default());
        let (a, _) = frame("font-variant:unicase; font-synthesis:weight; text-emphasis:dot rgb(0,200,0); quotes:'[' ']'");
        let (b, props) = frame("font-variant:small-caps; font-synthesis:none; text-emphasis:triangle rgb(100,0,200); quotes:'(' ')'");
        assert_eq!(read(&marker, "font-variant-numeric"), "tabular-nums");
        assert!(props.contains(&P::FontVariantNumeric));
        assert!(!is_interpolable_pair(P::Quotes, &a, &b));
        let mut sample = marker;
        for id in props {
            interpolate_property(id, &a, &b, 0.5, &mut sample);
        }
        assert_eq!(read(&sample, "font-variant"), "small-caps");
        assert_eq!(read(&sample, "font-synthesis"), "none");
        assert_eq!(read(&sample, "text-emphasis"), "triangle rgb(50, 100, 100)");
        assert_eq!(read(&sample, "quotes"), r#""(" ")""#);
    }

    #[test]
    fn mixed_lengths_keep_percentage_dependence_and_clamp_at_used_value_time() {
        use crate::cssom_serialize::lp_computed;
        let mixed = length(&LengthPercentage::Px(50.), &LengthPercentage::Percent(20.), 2., true);
        assert_eq!(lp_computed(&mixed), "calc(40% - 50px)");
        assert_eq!(mixed.resolve(50.), 0.);
        assert_eq!(mixed.resolve(200.), 30.);
        let endpoint = length(&LengthPercentage::Percent(20.), &LengthPercentage::Px(10.), 1., false);
        assert_eq!(lp_computed(&endpoint), "calc(0% + 10px)");
        assert_eq!(endpoint.resolve_opt(None), None);
        assert_eq!(lp_computed(&length(&LengthPercentage::Percent(100.), &LengthPercentage::ZERO, 1., false)), "0%");
        assert_eq!(lp_computed(&length(&LengthPercentage::Px(16.), &LengthPercentage::Percent(0.), 1., false)), "0%");
        assert_eq!(lp_computed(&length(&endpoint, &LengthPercentage::Percent(50.), 0.5, false)), "calc(25% + 5px)");
    }

    #[test]
    fn cursor_samples_keep_the_fallback_keyword_and_images() {
        use crate::ua::tests::{read, El};
        let engine = StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let a = style("cursor:default");
        let b = style("cursor:none");
        let mut out = style("cursor:url(icon) 1 2, grab");
        assert!(prop_differs(P::Cursor, &a, &b));
        assert!(!is_interpolable_pair(P::Cursor, &a, &b));
        let image = out.clone();
        for (from, to, p, expected) in [(&a, &b, 0.5, "none"), (&a, &b, 0.4, "default"),
            (&image, &a, 0.0, r#"url("icon") 1 2, grab"#)] {
            interpolate_property(P::Cursor, from, to, p, &mut out);
            assert_eq!(read(&out, "cursor"), expected);
        }
    }

    #[test]
    fn outline_offsets_snap_after_blending_and_inset_is_discrete() {
        use crate::ua::tests::{read, El};
        let engine = StyleEngine::new();
        let style = |css: &str, dpi| engine.compute_style(El("div"), None, &crate::parse_inline_style(css),
            crate::ViewportCtx { dpi, ..Default::default() });
        let mut out = style("outline:solid 3px", 1.);
        for (dpi, expected) in [(1., -2.), (2., -2.5)] {
            let b = style("outline-offset:-10px", dpi);
            interpolate_property(P::OutlineOffset, &ComputedStyle::default(), &b, 0.25, &mut out);
            assert_eq!(out.box_style.paint.outline_offset, expected);
        }
        let a = style("outline-offset:inset", 1.);
        let b = style("outline-offset:1px", 1.);
        assert!(!is_interpolable_pair(P::OutlineOffset, &a, &b));
        interpolate_property(P::OutlineOffset, &a, &b, 0.4, &mut out);
        assert_eq!(read(&out, "outline-offset"), "inset");
        assert_eq!(out.box_style.paint.outline_offset, -3.);
        interpolate_property(P::OutlineOffset, &a, &b, 0.5, &mut out);
        assert_eq!(read(&out, "outline-offset"), "1px");
    }

    #[test]
    fn radius_samples_both_axes_and_preserves_other_corners() {
        use crate::ua::tests::{read, El};
        let engine = StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let a = style("border-radius:8px");
        let b = style("border-radius:8px / 24px");
        let mut out = style("border-radius:12px");
        for id in [P::BorderTopLeftRadius, P::BorderTopRightRadius, P::BorderBottomRightRadius, P::BorderBottomLeftRadius] {
            assert!(prop_differs(id, &a, &b));
            interpolate_property(id, &a, &b, 0.5, &mut out);
            assert_eq!(read(&out, id.name()), "8px 16px");
        }
        interpolate_property(P::BorderTopLeftRadius, &a, &b, -1.0, &mut out);
        assert_eq!(read(&out, "border-radius"), "8px / 0px 16px 16px");
        interpolate_property(P::BorderTopLeftRadius, &a, &b, 0.0, &mut out);
        assert_eq!(read(&out, "border-top-left-radius"), "8px");
        let inherited = engine.compute_style(El("div"), Some(&out), &crate::parse_inline_style("border-radius: inherit"), Default::default());
        assert_eq!(read(&inherited, "border-radius"), "8px / 8px 16px 16px");
    }
    #[test]
    fn line_widths_between_whole_pixels_stay_whole() {
        assert_eq!([0.1, 0.55].map(|p| super::line_width(0.0, 5.0, p)), [1.0, 2.0]);
        assert_eq!(super::line_width(0.5, 5.0, 0.5), 2.75);
    }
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
