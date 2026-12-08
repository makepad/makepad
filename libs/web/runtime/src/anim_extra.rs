//! Extended CSS animation & transition interpolation, `transition-behavior`,
//! `animation-composition` parsing, discrete property transitions/animations,
//! and continuous interpolation for `filter`, `backdrop-filter`, `background-*`,
//! `object-position`, `perspective-origin`, `clip`, `clip-path`, `aspect-ratio`,
//! `grid-template-*`, `tab-size`, `outline-*`, and `transform` edge cases.
#![forbid(unsafe_code)]

#[path = "anim_shapes.rs"]
mod shapes;

use crate::anim_interp::{
    aspect_ratio_interpolable, bg_sizes_interpolable, clip_interpolable, clip_path_interpolable,
    filters_interpolable, grid_tracks_interpolable, lcm_len, lerp,
    mix_aspect_ratio, mix_bg_sizes, mix_clip, mix_color, mix_filter_list,
    commands_interpolable, mix_hyphen_limits, mix_view_box, shape_box, mix_grid_tracks, mix_lp, mix_pos, mix_rotate_f64, mix_shadows_padded, positive,
    shadows_interpolable, transforms_interpolable,
};
use makepad_web_css::layout_props::ObjectPosition;
use makepad_web_css::tokenizer::serialize;
use makepad_web_css::{
    animatable_props, is_animatable, parse_inline_style, prop_differs as core_prop_differs,
    interpolate_property as core_interpolate, BackgroundPosition, BackgroundSize, ComputedStyle,
    Declaration, Display, LengthOrAuto, LengthPercentage, LineHeight, PropId, TabSize,
    VerticalAlign, Visibility,
};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_types::Color;
use std::sync::Arc;
use PropId as P;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompositeOp {
    #[default]
    Replace,
    Add,
    Accumulate,
}

pub(crate) fn parse_composite_str(s: &str) -> Option<CompositeOp> {
    match s.trim().to_ascii_lowercase().as_str() {
        "replace" => Some(CompositeOp::Replace),
        "add" => Some(CompositeOp::Add),
        "accumulate" => Some(CompositeOp::Accumulate),
        _ => None,
    }
}

pub(crate) fn validate_extra_prop(name: &str, value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    if matches!(lower.as_str(), "initial" | "inherit" | "unset" | "revert" | "revert-layer")
        || lower.contains("var(")
    {
        return matches!(name, "transition-behavior" | "animation-composition");
    }
    match name {
        "transition-behavior" => v.split(',').all(|part| {
            matches!(part.trim().to_ascii_lowercase().as_str(), "normal" | "allow-discrete")
        }),
        "animation-composition" => v.split(',').all(|part| parse_composite_str(part).is_some()),
        _ => false,
    }
}

fn inline_extra_value(dom: &Dom, node: NodeId, prop: &str) -> Option<String> {
    let style = dom.get_attr(node, "style")?;
    let decls = parse_inline_style(style);
    decls.iter().rev()
        .find(|d| d.name.eq_ignore_ascii_case(prop))
        .map(|d| serialize(&d.value).trim().to_string())
}

pub(crate) fn computed_extra_prop(dom: &Dom, node: NodeId, key: &str) -> Option<String> {
    match key {
        "transition-behavior" => {
            let list = parse_transition_behaviors(dom, node);
            if list.is_empty() {
                Some("normal".into())
            } else {
                Some(list.into_iter().map(|b| if b { "allow-discrete" } else { "normal" }).collect::<Vec<_>>().join(", "))
            }
        }
        "animation-composition" => {
            let list = parse_animation_compositions(dom, node);
            if list.is_empty() {
                Some("replace".into())
            } else {
                Some(list.into_iter().map(|c| match c {
                    CompositeOp::Replace => "replace",
                    CompositeOp::Add => "add",
                    CompositeOp::Accumulate => "accumulate",
                }).collect::<Vec<_>>().join(", "))
            }
        }
        _ => None,
    }
}

pub(crate) fn parse_transition_behaviors(dom: &Dom, node: NodeId) -> Vec<bool> {
    let Some(val) = inline_extra_value(dom, node, "transition-behavior") else { return Vec::new() };
    let mut out = Vec::new();
    for part in val.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "allow-discrete" => out.push(true),
            "normal" => out.push(false),
            _ => return Vec::new(),
        }
    }
    out
}

pub(crate) fn parse_animation_compositions(dom: &Dom, node: NodeId) -> Vec<CompositeOp> {
    let Some(val) = inline_extra_value(dom, node, "animation-composition") else { return Vec::new() };
    let mut out = Vec::new();
    for part in val.split(',') {
        let Some(op) = parse_composite_str(part) else { return Vec::new() };
        out.push(op);
    }
    out
}

pub(crate) fn keyframe_composite(decls: &[Declaration]) -> Option<CompositeOp> {
    decls.iter().rev()
        .filter(|d| !d.important && d.name.eq_ignore_ascii_case("animation-composition"))
        .find_map(|d| parse_composite_str(&serialize(&d.value)))
}

// ----- Extended & discrete property registry -----

const EXTRA_CONTINUOUS: &[P] = &[
    P::Filter,
    P::BackdropFilter,
    P::BackgroundPosition,
    P::BackgroundSize,
    P::ObjectPosition,
    P::PerspectiveOrigin,
    P::Perspective,
    P::MaskPosition,
    P::MaskSize,
    P::Clip,
    P::ClipPath,
    P::ObjectViewBox, P::ContainIntrinsicWidth, P::ContainIntrinsicHeight,
    P::HyphenateLimitChars, P::HyphenateLimitLines,
    P::AspectRatio,
    P::GridTemplateColumns,
    P::GridTemplateRows,
    P::TabSize,
    P::OutlineWidth,
    P::OutlineColor,
    P::OutlineOffset,
    P::FloodColor,
    P::LightingColor,
    P::TextUnderlineOffset,
    P::TextDecorationThickness,
    P::VerticalAlign,
];

const DISCRETE_PROPS: &[P] = &[
    P::Display,
    P::Position,
    P::Float,
    P::Clear,
    P::BoxSizing,
    P::BorderTopStyle,
    P::BorderRightStyle,
    P::BorderBottomStyle,
    P::BorderLeftStyle,
    P::BorderCollapse,
    P::FlexDirection,
    P::FlexWrap,
    P::JustifyContent,
    P::AlignItems,
    P::AlignSelf,
    P::AlignContent,
    P::BackfaceVisibility,
    P::ClipRule,
    P::ColorInterpolationFilters,
    P::BackgroundAttachment,
    P::BackgroundClip,
    P::BackgroundOrigin,
    P::BackgroundRepeat,
    P::BackgroundImage,
    P::GridAutoColumns,
    P::GridAutoRows,
    P::GridAutoFlow,
    P::GridColumnStart,
    P::GridColumnEnd,
    P::GridRowStart,
    P::GridRowEnd,
    P::GridTemplateAreas,
    P::JustifyItems,
    P::JustifySelf,
    P::ObjectFit,
    P::OverflowX,
    P::OverflowY,
    P::TableLayout,
    P::TextAlign, P::TextAlignLast, P::LineBreak, P::WordSpaceTransform, P::HangingPunctuation,
    P::HyphenateCharacter,
    P::TextTransform,
    P::TextOverflow,
    P::TextJustify,
    P::TextDecorationLine,
    P::TextDecorationStyle,
    P::WhiteSpaceCollapse,
    P::TextWrapMode,
    P::TextWrapStyle,
    P::WordBreak,
    P::OverflowWrap,
    P::Hyphens,
    P::Isolation,
    P::MixBlendMode,
    P::Cursor,
    P::PointerEvents,
    P::ListStyleType,
    P::OutlineStyle,
    P::TransformBox,
    P::MaskImage,
    P::MaskMode,
    P::MaskRepeat,
    P::MaskOrigin,
    P::MaskClip,
    P::MaskComposite,
    P::MaskType,
    P::ImageRendering,
    P::Appearance,
    P::FontStyle,
    P::FontFamily,
    P::Content,
];

pub(crate) fn extra_transition_props() -> &'static [&'static [P]] {
    &[EXTRA_CONTINUOUS, DISCRETE_PROPS]
}

fn is_extra_supported(p: P) -> bool {
    EXTRA_CONTINUOUS.contains(&p) || DISCRETE_PROPS.contains(&p)
}

fn expand_decl_name(name: &str, out: &mut Vec<P>) {
    let lower = name.to_ascii_lowercase();
    let canon = match lower.as_str() {
        "word-wrap" => "overflow-wrap",
        "grid-gap" => "gap",
        "grid-row-gap" => "row-gap",
        "grid-column-gap" => "column-gap",
        "inline-size" => "width",
        "block-size" => "height",
        "min-inline-size" => "min-width",
        "min-block-size" => "min-height",
        "max-inline-size" => "max-width",
        "max-block-size" => "max-height",
        "margin-inline-start" => "margin-left",
        "margin-inline-end" => "margin-right",
        "margin-block-start" => "margin-top",
        "margin-block-end" => "margin-bottom",
        "padding-inline-start" => "padding-left",
        "padding-inline-end" => "padding-right",
        "padding-block-start" => "padding-top",
        "padding-block-end" => "padding-bottom",
        "inset-inline-start" => "left",
        "inset-inline-end" => "right",
        "inset-block-start" => "top",
        "inset-block-end" => "bottom",
        "overflow-inline" => "overflow-x",
        "overflow-block" => "overflow-y",
        "-webkit-filter" => "filter",
        "-webkit-backdrop-filter" => "backdrop-filter",
        "-webkit-clip-path" => "clip-path",
        "-webkit-mask-image" => "mask-image",
        "-webkit-mask-position" => "mask-position",
        "-webkit-mask-size" => "mask-size",
        "-webkit-mask-repeat" => "mask-repeat",
        "-webkit-mask-origin" => "mask-origin",
        "-webkit-mask-clip" => "mask-clip",
        "-webkit-mask-composite" => "mask-composite",
        "-webkit-mask" => "mask",
        "-webkit-backface-visibility" => "backface-visibility",
        s => s,
    };
    if let Some(id) = P::from_name(canon) {
        out.push(id);
        return;
    }
    let list: &[P] = match canon {
        "contain-intrinsic-size" => &[P::ContainIntrinsicWidth, P::ContainIntrinsicHeight],
        "border" => &[P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle],
        "border-top" => &[P::BorderTopStyle],
        "border-right" => &[P::BorderRightStyle],
        "border-bottom" => &[P::BorderBottomStyle],
        "border-left" => &[P::BorderLeftStyle],
        "border-style" => &[P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle],
        "border-inline" | "border-inline-style" => &[P::BorderLeftStyle, P::BorderRightStyle],
        "border-block" | "border-block-style" => &[P::BorderTopStyle, P::BorderBottomStyle],
        "background" => &[
            P::BackgroundImage, P::BackgroundPosition, P::BackgroundSize, P::BackgroundRepeat,
            P::BackgroundAttachment, P::BackgroundOrigin, P::BackgroundClip,
        ],
        "mask" => &[
            P::MaskImage, P::MaskPosition, P::MaskSize, P::MaskRepeat,
            P::MaskOrigin, P::MaskClip, P::MaskComposite, P::MaskMode,
        ],
        "outline" => &[P::OutlineWidth, P::OutlineStyle, P::OutlineColor],
        "flex-flow" => &[P::FlexDirection, P::FlexWrap],
        "overflow" => &[P::OverflowX, P::OverflowY],
        "text-decoration" => &[P::TextDecorationLine, P::TextDecorationStyle, P::TextDecorationThickness],
        "list-style" => &[P::ListStyleType],
        "place-content" => &[P::AlignContent, P::JustifyContent],
        "place-items" => &[P::AlignItems, P::JustifyItems],
        "place-self" => &[P::AlignSelf, P::JustifySelf],
        "grid-column" => &[P::GridColumnStart, P::GridColumnEnd],
        "grid-row" => &[P::GridRowStart, P::GridRowEnd],
        "grid-area" => &[P::GridRowStart, P::GridColumnStart, P::GridRowEnd, P::GridColumnEnd],
        "white-space" => &[P::WhiteSpaceCollapse, P::TextWrapMode],
        "text-wrap" => &[P::TextWrapMode, P::TextWrapStyle],
        "font" => &[P::FontStyle, P::FontFamily],
        "grid-template" | "grid" => &[P::GridTemplateColumns, P::GridTemplateRows, P::GridTemplateAreas],
        _ => &[],
    };
    out.extend_from_slice(list);
}

/// Returns non-core `PropId`s declared in `decls` that are not overridden by `!important`.
pub(crate) fn extra_declared_props(decls: &[Declaration], base: &ComputedStyle) -> Vec<P> {
    let mut expanded = Vec::new();
    for d in decls.iter().filter(|d| !d.important && !d.name.starts_with("--")) {
        expand_decl_name(&d.name, &mut expanded);
    }
    let mut out = Vec::new();
    for id in expanded {
        if is_animatable(id) || !is_extra_supported(id) {
            continue;
        }
        if base.box_style.ext.as_ref().is_some_and(|e| e.is_important(id)) {
            continue;
        }
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

const SIZE_PROPS: [P; 7] = [P::Width, P::Height, P::MinWidth, P::MinHeight, P::MaxWidth, P::MaxHeight, P::FlexBasis];

fn size_pair_needs_basis(id: P, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    ext_prop(a, id).is_some() || ext_prop(b, id).is_some()
        || ![a, b].iter().all(|s| matches!(match id {
            P::Width => &s.box_style.width, P::Height => &s.box_style.height,
            P::MinWidth => &s.box_style.min_width, P::MinHeight => &s.box_style.min_height,
            P::MaxWidth => &s.box_style.max_width, P::MaxHeight => &s.box_style.max_height,
            _ => &s.box_style.flex_basis,
        }, LengthOrAuto::Length(_)))
}

/// True when `a` and `b` can continuously interpolate for `prop` (CSS Transitions §3).
/// Returns `false` for discrete properties or incompatible endpoints (e.g. `auto` <-> `20px`).
pub(crate) fn is_continuously_interpolable(prop: P, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    let (ba, bb) = (&a.box_style, &b.box_style);
    match prop {
        id if SIZE_PROPS.contains(&id) => !size_pair_needs_basis(id, a, b) ||
            a.interpolate_size_css(id, b, ext_prop(b, P::InterpolateSize) == Some("allow-keywords"), 0.5).is_some(),
        P::MarginTop => matches!((&ba.margin.top, &bb.margin.top), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::MarginRight => matches!((&ba.margin.right, &bb.margin.right), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::MarginBottom => matches!((&ba.margin.bottom, &bb.margin.bottom), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::MarginLeft => matches!((&ba.margin.left, &bb.margin.left), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::Top => matches!((&ba.inset.top, &bb.inset.top), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::Right => matches!((&ba.inset.right, &bb.inset.right), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::Bottom => matches!((&ba.inset.bottom, &bb.inset.bottom), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::Left => matches!((&ba.inset.left, &bb.inset.left), (LengthOrAuto::Length(_), LengthOrAuto::Length(_))),
        P::LineHeight => matches!((a.inherited.line_height, b.inherited.line_height), (LineHeight::Px(_), LineHeight::Px(_)) | (LineHeight::Number(_), LineHeight::Number(_))),
        P::Visibility => a.inherited.visibility == Visibility::Visible || b.inherited.visibility == Visibility::Visible,
        P::ZIndex => ba.z_index.is_some() && bb.z_index.is_some(),
        P::BoxShadow => shadows_interpolable(&ba.box_shadow, &bb.box_shadow),
        P::Transform => transforms_interpolable(&ba.transform, &bb.transform),
        P::TextIndent => {
            let fa = a.inherited.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            let fb = b.inherited.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            fa == fb
        }
        p if is_animatable(p) => true,
        P::Filter => filters_interpolable(
            &ba.filter, ba.ext.as_ref().and_then(|e| e.filter_css.as_deref()),
            &bb.filter, bb.ext.as_ref().and_then(|e| e.filter_css.as_deref()),
        ),
        P::BackdropFilter => filters_interpolable(
            &ba.backdrop_filter, ba.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()),
            &bb.backdrop_filter, bb.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()),
        ),
        P::BackgroundPosition | P::ObjectPosition | P::PerspectiveOrigin | P::MaskPosition
            | P::OutlineWidth | P::OutlineColor | P::OutlineOffset | P::FloodColor | P::LightingColor => true,
        P::BackgroundSize => bg_sizes_interpolable(&ba.background_sizes, &bb.background_sizes),
        P::MaskSize => {
            let d = [BackgroundSize::Auto];
            let sa = ba.mask.as_deref().map_or(&d[..], |m| m.sizes.as_slice());
            let sb = bb.mask.as_deref().map_or(&d[..], |m| m.sizes.as_slice());
            bg_sizes_interpolable(sa, sb)
        }
        P::Perspective => ba.perspective().is_some() && bb.perspective().is_some(),
        P::Clip => clip_interpolable(ba.clip, bb.clip),
        P::ClipPath => {
            let ((x, bx), (y, by)) = (shape_box(ext_prop(a, prop)), shape_box(ext_prop(b, prop)));
            bx == by && (clip_path_interpolable(&ba.clip_path, &bb.clip_path)
                || x.zip(y).is_some_and(|(x,y)| commands_interpolable(x, y)))
        }
        P::ContainIntrinsicWidth | P::ContainIntrinsicHeight | P::ObjectViewBox =>
            mix_sizing_extra(prop, a, b, 0.5).is_some(),
        P::HyphenateLimitLines | P::HyphenateLimitChars => ext_prop(a, prop).zip(ext_prop(b, prop))
            .is_some_and(|(x, y)| mix_hyphen_limits(prop == P::HyphenateLimitLines, x, y, 0.5).is_some()),
        P::AspectRatio => aspect_ratio_interpolable(ba.aspect_ratio, bb.aspect_ratio),
        P::GridTemplateColumns => grid_tracks_interpolable(&ba.grid_template_columns, &bb.grid_template_columns),
        P::GridTemplateRows => grid_tracks_interpolable(&ba.grid_template_rows, &bb.grid_template_rows),
        P::TabSize => matches!((a.inherited.tab_size, b.inherited.tab_size), (TabSize::Spaces(_), TabSize::Spaces(_)) | (TabSize::Px(_), TabSize::Px(_))),
        P::TextUnderlineOffset => ba.text_underline_offset.is_some() && bb.text_underline_offset.is_some(),
        P::TextDecorationThickness => ba.text_decoration_thickness.is_some() && bb.text_decoration_thickness.is_some(),
        P::VerticalAlign => matches!((ba.vertical_align, bb.vertical_align), (VerticalAlign::Length(_), VerticalAlign::Length(_))),
        _ => false,
    }
}

fn ext_prop<'a>(s: &'a ComputedStyle, id: P) -> Option<&'a str> {
    if id.is_inherited() {
        s.inherited.ext.as_ref().and_then(|e| e.extra(id))
    } else {
        s.box_style.ext.as_ref().and_then(|e| e.extra(id))
    }
}

fn mix_sizing_extra(id: P, a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Option<String> {
    if id == P::ObjectViewBox {
        return mix_view_box(ext_prop(a, id)?, ext_prop(b, id)?, p);
    }
    use makepad_web_css::ContainIntrinsicAxis::{AutoLength, Length};
    let width = id == P::ContainIntrinsicWidth;
    let (prefix, x, y) = match (a.box_style.contain_intrinsic(width), b.box_style.contain_intrinsic(width)) {
        (Length(x), Length(y)) => ("", x, y),
        (AutoLength(x), AutoLength(y)) => ("auto ", x, y),
        _ => return None,
    };
    Some(format!("{prefix}{}px", positive(x, y, p)))
}

fn copy_ext_prop(src: &ComputedStyle, out: &mut ComputedStyle, id: P) {
    let val = ext_prop(src, id).map(str::to_owned);
    if id.is_inherited() {
        if val.is_some() || out.inherited.ext.is_some() {
            let inh = Arc::make_mut(&mut out.inherited);
            let ext = inh.ext.get_or_insert_with(|| Arc::new(Default::default()));
            Arc::make_mut(ext).set_extra(id, val);
        }
    } else if val.is_some() || out.box_style.ext.is_some() {
        out.box_style.ext.get_or_insert_with(Default::default).set_extra(id, val);
    }
}

pub(crate) fn prop_differs_any(prop: P, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    if is_animatable(prop) {
        if SIZE_PROPS.contains(&prop) && ext_prop(a, prop) != ext_prop(b, prop) { return true; }
        if prop == P::TransformOrigin {
            let za = a.box_style.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let zb = b.box_style.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            if za != zb {
                return true;
            }
        }
        return core_prop_differs(prop, a, b);
    }
    let (ba, bb, ia, ib) = (&a.box_style, &b.box_style, &a.inherited, &b.inherited);
    match prop {
        P::Filter => ba.filter != bb.filter || ba.ext.as_ref().and_then(|e| e.filter_css.as_deref()) != bb.ext.as_ref().and_then(|e| e.filter_css.as_deref()),
        P::BackdropFilter => ba.backdrop_filter != bb.backdrop_filter || ba.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()) != bb.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()),
        P::BackgroundPosition => ba.background_positions != bb.background_positions,
        P::BackgroundSize => ba.background_sizes != bb.background_sizes,
        P::ObjectPosition => ba.object_position != bb.object_position,
        P::Perspective => ba.perspective() != bb.perspective(),
        P::PerspectiveOrigin => ba.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()) != bb.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()),
        P::Clip => ba.clip != bb.clip,
        P::ClipPath => ba.clip_path != bb.clip_path || ext_prop(a, prop) != ext_prop(b, prop),
        P::AspectRatio => ba.aspect_ratio != bb.aspect_ratio,
        P::GridTemplateColumns => ba.grid_template_columns != bb.grid_template_columns,
        P::GridTemplateRows => ba.grid_template_rows != bb.grid_template_rows,
        P::TabSize => ia.tab_size != ib.tab_size,
        P::OutlineWidth => ba.outline_width != bb.outline_width,
        P::OutlineColor => ba.outline_color != bb.outline_color,
        P::OutlineOffset => ba.outline_offset != bb.outline_offset,
        P::TextUnderlineOffset => ba.text_underline_offset != bb.text_underline_offset,
        P::TextDecorationThickness => ba.text_decoration_thickness != bb.text_decoration_thickness,
        P::VerticalAlign => ba.vertical_align != bb.vertical_align,
        P::Display => ba.display != bb.display || ba.ext.as_ref().and_then(|e| e.display_css) != bb.ext.as_ref().and_then(|e| e.display_css),
        P::Position => ba.position != bb.position,
        P::Float => ba.float != bb.float || ba.ext.as_ref().and_then(|e| e.float_logical) != bb.ext.as_ref().and_then(|e| e.float_logical),
        P::Clear => ba.clear != bb.clear || ba.ext.as_ref().and_then(|e| e.clear_logical) != bb.ext.as_ref().and_then(|e| e.clear_logical),
        P::BoxSizing => ba.box_sizing != bb.box_sizing,
        P::BorderTopStyle => ba.border_style[0] != bb.border_style[0],
        P::BorderRightStyle => ba.border_style[1] != bb.border_style[1],
        P::BorderBottomStyle => ba.border_style[2] != bb.border_style[2],
        P::BorderLeftStyle => ba.border_style[3] != bb.border_style[3],
        P::BorderCollapse => ia.border_collapse != ib.border_collapse,
        P::FlexDirection => ba.flex_direction != bb.flex_direction,
        P::FlexWrap => ba.flex_wrap != bb.flex_wrap,
        P::JustifyContent => ba.justify_content != bb.justify_content,
        P::AlignItems => ba.align_items != bb.align_items,
        P::AlignSelf => ba.align_self != bb.align_self,
        P::AlignContent => ba.align_content != bb.align_content,
        P::BackfaceVisibility => ba.backface_hidden != bb.backface_hidden,
        P::BackgroundClip => ba.background_clips != bb.background_clips || ba.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref()) != bb.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref()),
        P::BackgroundOrigin => ba.background_origins != bb.background_origins,
        P::BackgroundRepeat => ba.background_repeats != bb.background_repeats,
        P::BackgroundImage => ba.background_images != bb.background_images,
        P::GridAutoColumns => ba.grid_auto_columns != bb.grid_auto_columns,
        P::GridAutoRows => ba.grid_auto_rows != bb.grid_auto_rows,
        P::GridAutoFlow => ba.grid_auto_flow != bb.grid_auto_flow,
        P::GridColumnStart => ba.grid_column_start != bb.grid_column_start,
        P::GridColumnEnd => ba.grid_column_end != bb.grid_column_end,
        P::GridRowStart => ba.grid_row_start != bb.grid_row_start,
        P::GridRowEnd => ba.grid_row_end != bb.grid_row_end,
        P::GridTemplateAreas => ba.grid_template_areas != bb.grid_template_areas || ba.ext.as_ref().and_then(|e| e.grid_areas_dims) != bb.ext.as_ref().and_then(|e| e.grid_areas_dims),
        P::JustifyItems => ba.justify_items != bb.justify_items,
        P::JustifySelf => ba.justify_self != bb.justify_self,
        P::ObjectFit => ba.object_fit != bb.object_fit || ba.ext.as_ref().and_then(|e| e.object_fit_css) != bb.ext.as_ref().and_then(|e| e.object_fit_css),
        P::OverflowX => ba.overflow_x != bb.overflow_x,
        P::OverflowY => ba.overflow_y != bb.overflow_y,
        P::TableLayout => ba.table_layout != bb.table_layout,
        P::TextAlign => ia.text_align != ib.text_align || ia.ext.as_ref().and_then(|e| e.text_align_css) != ib.ext.as_ref().and_then(|e| e.text_align_css),
        P::TextTransform => ia.text_transform != ib.text_transform || ia.ext.as_ref().and_then(|e| e.text_transform_css.as_deref()) != ib.ext.as_ref().and_then(|e| e.text_transform_css.as_deref()),
        P::TextOverflow => ba.text_overflow != bb.text_overflow || ba.ext.as_ref().and_then(|e| e.text_overflow_str.as_deref()) != bb.ext.as_ref().and_then(|e| e.text_overflow_str.as_deref()),
        P::TextDecorationLine => ba.text_decoration_line != bb.text_decoration_line,
        P::TextDecorationStyle => ba.text_decoration_style != bb.text_decoration_style,
        P::WordBreak => ia.word_break != ib.word_break || ia.ext.as_ref().and_then(|e| e.word_break_css) != ib.ext.as_ref().and_then(|e| e.word_break_css),
        P::OverflowWrap => ia.overflow_wrap != ib.overflow_wrap,
        P::Hyphens => ia.hyphens != ib.hyphens,
        P::Isolation => ba.isolation != bb.isolation,
        P::MixBlendMode => ba.mix_blend_mode != bb.mix_blend_mode,
        P::Cursor => ia.cursor != ib.cursor,
        P::PointerEvents => ia.pointer_events != ib.pointer_events,
        P::ListStyleType => ia.list_style_type != ib.list_style_type,
        P::OutlineStyle => ba.outline_style != bb.outline_style || ba.outline_auto != bb.outline_auto,
        P::Appearance => ba.appearance_none != bb.appearance_none,
        P::FontStyle => ia.font_italic != ib.font_italic,
        P::FontFamily => ia.font_family != ib.font_family,
        P::Content => ba.content != bb.content,
        P::MaskImage | P::MaskMode | P::MaskPosition | P::MaskSize | P::MaskRepeat | P::MaskOrigin | P::MaskClip | P::MaskComposite => {
            ba.mask != bb.mask || ba.ext.as_ref().and_then(|e| e.mask_composites_css.as_ref()) != bb.ext.as_ref().and_then(|e| e.mask_composites_css.as_ref())
        }
        _ => ext_prop(a, prop) != ext_prop(b, prop),
    }
}

fn update_color_ext(prop: P, a: &ComputedStyle, b: &ComputedStyle, p: f32, out: &mut ComputedStyle) {
    if !matches!(prop, P::Color | P::BackgroundColor | P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor
        | P::BorderLeftColor | P::OutlineColor | P::TextDecorationColor) || out.mix_modern_color(prop, a, b, p) { return; }
    if prop == P::Color {
        if let Some(ext) = Arc::make_mut(&mut out.inherited).ext.as_mut() {
            Arc::make_mut(ext).color_css = None;
        }
    } else if matches!(prop, P::BackgroundColor | P::BorderTopColor | P::BorderRightColor | P::BorderBottomColor | P::BorderLeftColor | P::TextDecorationColor | P::OutlineColor) {
        if let Some(ext) = out.box_style.ext.as_mut() {
            ext.set_computed_color(prop, None);
            ext.set_deferred_color(prop, None);
        }
    }
}

fn mix_size_opt(a: &LengthOrAuto, b: &LengthOrAuto, p: f32, nonnegative: bool) -> LengthOrAuto {
    match (a, b) {
        (LengthOrAuto::Length(x), LengthOrAuto::Length(y)) => LengthOrAuto::Length(mix_lp(x, y, p, nonnegative)),
        _ => if p < 0.5 { a.clone() } else { b.clone() },
    }
}

pub(crate) fn sample_size_basis(prop: P, a: &ComputedStyle, b: &ComputedStyle, p: f32,
    transition: bool, out: &mut ComputedStyle) -> bool {
    if SIZE_PROPS.contains(&prop) && size_pair_needs_basis(prop, a, b) {
        let allow = transition && ext_prop(b, P::InterpolateSize) == Some("allow-keywords");
        if let Some(css) = a.interpolate_size_css(prop, b, allow, p) {
            if out.box_style.set_calc_size(prop, &makepad_web_css::tokenize(&css), &Default::default()) { return true; }
        }
        let value = ext_prop(if p < 0.5 { a } else { b }, prop).map(str::to_owned);
        if value.is_some() || out.box_style.ext.is_some() {
            out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, value);
        }
    }
    false
}

/// Interpolates any core, extended, or discrete CSS property into `out`.
pub(crate) fn interpolate_any(prop: P, a: &ComputedStyle, b: &ComputedStyle, p: f32, out: &mut ComputedStyle) {
    if crate::anim_interp::sample_special_length(prop, a, b, p, false, out) { return; }
    // Handle core properties where we need identity padding, unit-axis normalization,
    // `calc()` simplification, `Max(sum, 0px)` ordering, or `StyleExt`/`InheritedExt` fields.
    match prop {
        P::Width => { out.box_style.width = mix_size_opt(&a.box_style.width, &b.box_style.width, p, true); return; }
        P::Height => { out.box_style.height = mix_size_opt(&a.box_style.height, &b.box_style.height, p, true); return; }
        P::MinWidth => { out.box_style.min_width = mix_size_opt(&a.box_style.min_width, &b.box_style.min_width, p, true); return; }
        P::MinHeight => { out.box_style.min_height = mix_size_opt(&a.box_style.min_height, &b.box_style.min_height, p, true); return; }
        P::MaxWidth => { out.box_style.max_width = mix_size_opt(&a.box_style.max_width, &b.box_style.max_width, p, true); return; }
        P::MaxHeight => { out.box_style.max_height = mix_size_opt(&a.box_style.max_height, &b.box_style.max_height, p, true); return; }
        P::FlexBasis => { out.box_style.flex_basis = mix_size_opt(&a.box_style.flex_basis, &b.box_style.flex_basis, p, true); return; }
        P::PaddingTop => { out.box_style.padding.top = mix_lp(&a.box_style.padding.top, &b.box_style.padding.top, p, true); return; }
        P::PaddingRight => { out.box_style.padding.right = mix_lp(&a.box_style.padding.right, &b.box_style.padding.right, p, true); return; }
        P::PaddingBottom => { out.box_style.padding.bottom = mix_lp(&a.box_style.padding.bottom, &b.box_style.padding.bottom, p, true); return; }
        P::PaddingLeft => { out.box_style.padding.left = mix_lp(&a.box_style.padding.left, &b.box_style.padding.left, p, true); return; }
        P::RowGap => { out.box_style.row_gap = mix_lp(&a.box_style.row_gap, &b.box_style.row_gap, p, true); return; }
        P::ColumnGap => { out.box_style.column_gap = mix_lp(&a.box_style.column_gap, &b.box_style.column_gap, p, true); return; }
        P::BorderTopLeftRadius => { out.box_style.border_radius[0] = mix_lp(&a.box_style.border_radius[0], &b.box_style.border_radius[0], p, true); return; }
        P::BorderTopRightRadius => { out.box_style.border_radius[1] = mix_lp(&a.box_style.border_radius[1], &b.box_style.border_radius[1], p, true); return; }
        P::BorderBottomRightRadius => { out.box_style.border_radius[2] = mix_lp(&a.box_style.border_radius[2], &b.box_style.border_radius[2], p, true); return; }
        P::BorderBottomLeftRadius => { out.box_style.border_radius[3] = mix_lp(&a.box_style.border_radius[3], &b.box_style.border_radius[3], p, true); return; }
        P::TextIndent => {
            let fa = a.inherited.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            let fb = b.inherited.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            let inh = Arc::make_mut(&mut out.inherited);
            if fa == fb {
                inh.text_indent = mix_lp(&a.inherited.text_indent, &b.inherited.text_indent, p, false);
                if fa != 0 || inh.ext.is_some() {
                    Arc::make_mut(inh.ext.get_or_insert_with(|| Arc::new(Default::default()))).text_indent_flags = fa;
                }
            } else {
                let src = if p < 0.5 { a } else { b };
                let f = if p < 0.5 { fa } else { fb };
                inh.text_indent = src.inherited.text_indent.clone();
                if f != 0 || inh.ext.is_some() {
                    Arc::make_mut(inh.ext.get_or_insert_with(|| Arc::new(Default::default()))).text_indent_flags = f;
                }
            }
            return;
        }
        P::Transform => {
            out.box_style.transform = crate::anim_transform3d::mix_transform_list(&a.box_style, &b.box_style, p);
            return;
        }
        P::Translate => {
            if a.box_style.translate.is_none() && b.box_style.translate.is_none() {
                out.box_style.translate = None;
            } else {
                let zero = (LengthPercentage::ZERO, LengthPercentage::ZERO, 0.0);
                let (ax, ay, az) = a.box_style.translate.as_ref().unwrap_or(&zero);
                let (bx, by, bz) = b.box_style.translate.as_ref().unwrap_or(&zero);
                out.box_style.translate = Some((mix_lp(ax, bx, p, false), mix_lp(ay, by, p, false), lerp(*az, *bz, p)));
            }
            return;
        }
        P::Scale if (p == 0.0 || p == 1.0) && (a.box_style.scale.is_some() != b.box_style.scale.is_some()) => {
            let side = if p == 0.0 { a.box_style.scale } else { b.box_style.scale };
            out.box_style.scale = Some(side.unwrap_or([1.0, 1.0, 1.0]));
            return;
        }
        P::Rotate => {
            out.box_style.rotate = mix_rotate_f64(a.box_style.rotate, b.box_style.rotate, p);
            return;
        }
        P::BoxShadow => {
            out.box_style.box_shadow = mix_shadows_padded(&a.box_style.box_shadow, &b.box_style.box_shadow, p);
            if shadows_interpolable(&a.box_style.box_shadow, &b.box_style.box_shadow) {
                out.mix_modern_color(prop, a, b, p);
            }
            return;
        }
        P::TransformOrigin => {
            core_interpolate(prop, a, b, p, out);
            let za = a.box_style.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let zb = b.box_style.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let z = lerp(za, zb, p);
            if z != 0.0 || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).transform_origin_z = z;
            }
            return;
        }
        _ if is_animatable(prop) => {
            core_interpolate(prop, a, b, p, out);
            update_color_ext(prop, a, b, p, out);
            return;
        }
        _ => {}
    }
    let pick = if p < 0.5 { a } else { b };
    match prop {
        P::Filter => {
            let (f, css) = mix_filter_list(
                &a.box_style.filter, a.box_style.ext.as_ref().and_then(|e| e.filter_css.as_deref()),
                &b.box_style.filter, b.box_style.ext.as_ref().and_then(|e| e.filter_css.as_deref()),
                p,
            );
            out.box_style.filter = f;
            if css.is_some() || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).filter_css = css;
            }
        }
        P::BackdropFilter => {
            let (f, css) = mix_filter_list(
                &a.box_style.backdrop_filter, a.box_style.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()),
                &b.box_style.backdrop_filter, b.box_style.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()),
                p,
            );
            out.box_style.backdrop_filter = f;
            if css.is_some() || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).backdrop_filter_css = css;
            }
        }
        P::BackgroundPosition => {
            let (la, lb) = (&a.box_style.background_positions, &b.box_style.background_positions);
            let n = lcm_len(la.len(), lb.len());
            let def = BackgroundPosition::default();
            out.box_style.background_positions = (0..n)
                .map(|i| mix_pos(la.get(i % la.len().max(1)).unwrap_or(&def), lb.get(i % lb.len().max(1)).unwrap_or(&def), p))
                .collect();
        }
        P::BackgroundSize => {
            out.box_style.background_sizes = mix_bg_sizes(&a.box_style.background_sizes, &b.box_style.background_sizes, p);
        }
        P::ObjectPosition => {
            out.box_style.object_position = ObjectPosition {
                x: mix_lp(&a.box_style.object_position.x, &b.box_style.object_position.x, p, false),
                y: mix_lp(&a.box_style.object_position.y, &b.box_style.object_position.y, p, false),
            };
        }
        P::Perspective => {
            if let (Some(x), Some(y)) = (a.box_style.perspective(), b.box_style.perspective()) {
                let value = format!("{}px", positive(x, y, p));
                out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value));
            } else { copy_ext_prop(pick, out, prop); }
        }
        P::PerspectiveOrigin => {
            let center = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };
            let pa = a.box_style.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&center);
            let pb = b.box_style.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&center);
            out.box_style.ext.get_or_insert_with(Default::default).perspective_origin = Some(mix_pos(pa, pb, p));
        }
        P::Clip => out.box_style.clip = mix_clip(a.box_style.clip, b.box_style.clip, p),
        P::ClipPath => shapes::interpolate(a, b, p, out),
        P::ObjectViewBox | P::ContainIntrinsicWidth | P::ContainIntrinsicHeight => {
            let css = mix_sizing_extra(prop, a, b, p).or_else(|| ext_prop(pick, prop).map(str::to_owned));
            if css.is_some() || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, css);
            }
        }
        P::HyphenateLimitLines | P::HyphenateLimitChars => {
            let value = ext_prop(a, prop).zip(ext_prop(b, prop))
                .and_then(|(x, y)| mix_hyphen_limits(prop == P::HyphenateLimitLines, x, y, p))
                .or_else(|| ext_prop(pick, prop).map(str::to_owned));
            if value.is_some() || out.inherited.ext.is_some() {
                let ext = Arc::make_mut(&mut out.inherited).ext.get_or_insert_with(Default::default);
                Arc::make_mut(ext).set_extra(prop, value);
            }
        }
        P::AspectRatio => out.box_style.aspect_ratio = mix_aspect_ratio(a.box_style.aspect_ratio, b.box_style.aspect_ratio, p),
        P::GridTemplateColumns => out.box_style.grid_template_columns = mix_grid_tracks(&a.box_style.grid_template_columns, &b.box_style.grid_template_columns, p),
        P::GridTemplateRows => out.box_style.grid_template_rows = mix_grid_tracks(&a.box_style.grid_template_rows, &b.box_style.grid_template_rows, p),
        P::TabSize => {
            let v = match (a.inherited.tab_size, b.inherited.tab_size) {
                (TabSize::Spaces(x), TabSize::Spaces(y)) => TabSize::Spaces(positive(x, y, p)),
                (TabSize::Px(x), TabSize::Px(y)) => TabSize::Px(positive(x, y, p)),
                _ => pick.inherited.tab_size,
            };
            Arc::make_mut(&mut out.inherited).tab_size = v;
        }
        P::OutlineWidth => out.box_style.outline_width = positive(a.box_style.outline_width, b.box_style.outline_width, p),
        P::OutlineColor => {
            out.box_style.outline_color = mix_color(a.box_style.outline_color, b.box_style.outline_color, p);
            update_color_ext(P::OutlineColor, a, b, p, out);
        }
        P::OutlineOffset => out.box_style.outline_offset = lerp(a.box_style.outline_offset, b.box_style.outline_offset, p),
        P::FloodColor | P::LightingColor => {
            let parse = |s: &ComputedStyle| ext_prop(s, prop).and_then(makepad_web_css::values::parse_color_str).unwrap_or(if prop == P::FloodColor { Color::BLACK } else { Color::WHITE });
            let c = mix_color(parse(a), parse(b), p);
            let s = if c.a == 255 { format!("rgb({}, {}, {})", c.r, c.g, c.b) } else { format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, (f64::from(c.a) / 255.0 * 1000.0).round() / 1000.0) };
            out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(s));
        }
        P::TextUnderlineOffset => {
            out.box_style.text_underline_offset = match (a.box_style.text_underline_offset, b.box_style.text_underline_offset) {
                (Some(x), Some(y)) => Some(lerp(x, y, p)),
                _ => pick.box_style.text_underline_offset,
            };
        }
        P::TextDecorationThickness => {
            out.box_style.text_decoration_thickness = match (&a.box_style.text_decoration_thickness, &b.box_style.text_decoration_thickness) {
                (Some(x), Some(y)) => Some(mix_lp(x, y, p, false)),
                _ => pick.box_style.text_decoration_thickness.clone(),
            };
        }
        P::VerticalAlign => {
            out.box_style.vertical_align = match (a.box_style.vertical_align, b.box_style.vertical_align) {
                (VerticalAlign::Length(x), VerticalAlign::Length(y)) => VerticalAlign::Length(lerp(x, y, p)),
                _ => pick.box_style.vertical_align,
            };
        }
        // CSS Display 4 §2.8: animating to/from `display: none` keeps the non-`none` value while `0 < p < 1`.
        P::Display => {
            let chosen = if a.box_style.display == Display::None && b.box_style.display != Display::None {
                if p <= 0.0 { a } else { b }
            } else if a.box_style.display != Display::None && b.box_style.display == Display::None {
                if p >= 1.0 { b } else { a }
            } else {
                pick
            };
            out.box_style.display = chosen.box_style.display;
            let css = chosen.box_style.ext.as_ref().and_then(|e| e.display_css);
            if css.is_some() || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).display_css = css;
            }
        }
        P::Position => out.box_style.position = pick.box_style.position,
        P::Float => {
            out.box_style.float = pick.box_style.float;
            let fl = pick.box_style.ext.as_ref().and_then(|e| e.float_logical);
            if fl.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).float_logical = fl; }
        }
        P::Clear => {
            out.box_style.clear = pick.box_style.clear;
            let cl = pick.box_style.ext.as_ref().and_then(|e| e.clear_logical);
            if cl.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).clear_logical = cl; }
        }
        P::BoxSizing => out.box_style.box_sizing = pick.box_style.box_sizing,
        P::BorderTopStyle => out.box_style.border_style[0] = pick.box_style.border_style[0],
        P::BorderRightStyle => out.box_style.border_style[1] = pick.box_style.border_style[1],
        P::BorderBottomStyle => out.box_style.border_style[2] = pick.box_style.border_style[2],
        P::BorderLeftStyle => out.box_style.border_style[3] = pick.box_style.border_style[3],
        P::BorderCollapse => Arc::make_mut(&mut out.inherited).border_collapse = pick.inherited.border_collapse,
        P::FlexDirection => out.box_style.flex_direction = pick.box_style.flex_direction,
        P::FlexWrap => out.box_style.flex_wrap = pick.box_style.flex_wrap,
        P::JustifyContent => out.box_style.justify_content = pick.box_style.justify_content,
        P::AlignItems => out.box_style.align_items = pick.box_style.align_items,
        P::AlignSelf => out.box_style.align_self = pick.box_style.align_self,
        P::AlignContent => out.box_style.align_content = pick.box_style.align_content,
        P::BackfaceVisibility => out.box_style.backface_hidden = pick.box_style.backface_hidden,
        P::BackgroundClip => {
            out.box_style.background_clips = pick.box_style.background_clips.clone();
            let c = pick.box_style.ext.as_ref().and_then(|e| e.bg_clips_css.clone());
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).bg_clips_css = c; }
        }
        P::BackgroundOrigin => out.box_style.background_origins = pick.box_style.background_origins.clone(),
        P::BackgroundRepeat => out.box_style.background_repeats = pick.box_style.background_repeats.clone(),
        P::BackgroundImage => out.box_style.background_images = pick.box_style.background_images.clone(),
        P::GridAutoColumns => out.box_style.grid_auto_columns = pick.box_style.grid_auto_columns.clone(),
        P::GridAutoRows => out.box_style.grid_auto_rows = pick.box_style.grid_auto_rows.clone(),
        P::GridAutoFlow => out.box_style.grid_auto_flow = pick.box_style.grid_auto_flow,
        P::GridColumnStart => out.box_style.grid_column_start = pick.box_style.grid_column_start.clone(),
        P::GridColumnEnd => out.box_style.grid_column_end = pick.box_style.grid_column_end.clone(),
        P::GridRowStart => out.box_style.grid_row_start = pick.box_style.grid_row_start.clone(),
        P::GridRowEnd => out.box_style.grid_row_end = pick.box_style.grid_row_end.clone(),
        P::GridTemplateAreas => {
            out.box_style.grid_template_areas = pick.box_style.grid_template_areas.clone();
            let dims = pick.box_style.ext.as_ref().and_then(|e| e.grid_areas_dims);
            if dims.is_some() || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).grid_areas_dims = dims;
            }
        }
        P::JustifyItems => out.box_style.justify_items = pick.box_style.justify_items,
        P::JustifySelf => out.box_style.justify_self = pick.box_style.justify_self,
        P::ObjectFit => {
            out.box_style.object_fit = pick.box_style.object_fit;
            let c = pick.box_style.ext.as_ref().and_then(|e| e.object_fit_css);
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).object_fit_css = c; }
        }
        P::OverflowX => out.box_style.overflow_x = pick.box_style.overflow_x,
        P::OverflowY => out.box_style.overflow_y = pick.box_style.overflow_y,
        P::TableLayout => out.box_style.table_layout = pick.box_style.table_layout,
        P::TextAlign => {
            let inh = Arc::make_mut(&mut out.inherited);
            inh.text_align = pick.inherited.text_align;
            let c = pick.inherited.ext.as_ref().and_then(|e| e.text_align_css);
            if c.is_some() || inh.ext.is_some() { Arc::make_mut(inh.ext.get_or_insert_with(|| Arc::new(Default::default()))).text_align_css = c; }
        }
        P::TextTransform => {
            let inh = Arc::make_mut(&mut out.inherited);
            inh.text_transform = pick.inherited.text_transform;
            let c = pick.inherited.ext.as_ref().and_then(|e| e.text_transform_css.clone());
            if c.is_some() || inh.ext.is_some() { Arc::make_mut(inh.ext.get_or_insert_with(|| Arc::new(Default::default()))).text_transform_css = c; }
        }
        P::TextOverflow => {
            out.box_style.text_overflow = pick.box_style.text_overflow;
            let c = pick.box_style.ext.as_ref().and_then(|e| e.text_overflow_str.clone());
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = c; }
        }
        P::TextDecorationLine => out.box_style.text_decoration_line = pick.box_style.text_decoration_line,
        P::TextDecorationStyle => out.box_style.text_decoration_style = pick.box_style.text_decoration_style,
        P::WordBreak => {
            let inh = Arc::make_mut(&mut out.inherited);
            inh.word_break = pick.inherited.word_break;
            let c = pick.inherited.ext.as_ref().and_then(|e| e.word_break_css);
            if c.is_some() || inh.ext.is_some() { Arc::make_mut(inh.ext.get_or_insert_with(|| Arc::new(Default::default()))).word_break_css = c; }
        }
        P::OverflowWrap => Arc::make_mut(&mut out.inherited).overflow_wrap = pick.inherited.overflow_wrap,
        P::Hyphens => Arc::make_mut(&mut out.inherited).hyphens = pick.inherited.hyphens,
        P::Isolation => out.box_style.isolation = pick.box_style.isolation,
        P::MixBlendMode => out.box_style.mix_blend_mode = pick.box_style.mix_blend_mode,
        P::Cursor => Arc::make_mut(&mut out.inherited).cursor = pick.inherited.cursor,
        P::PointerEvents => Arc::make_mut(&mut out.inherited).pointer_events = pick.inherited.pointer_events,
        P::ListStyleType => Arc::make_mut(&mut out.inherited).list_style_type = pick.inherited.list_style_type,
        P::OutlineStyle => {
            out.box_style.outline_style = pick.box_style.outline_style;
            out.box_style.outline_auto = pick.box_style.outline_auto;
        }
        P::Appearance => out.box_style.appearance_none = pick.box_style.appearance_none,
        P::FontStyle => Arc::make_mut(&mut out.inherited).font_italic = pick.inherited.font_italic,
        P::FontFamily => Arc::make_mut(&mut out.inherited).font_family = pick.inherited.font_family.clone(),
        P::Content => out.box_style.content = pick.box_style.content.clone(),
        P::MaskPosition => {
            let mut m = out.box_style.mask.as_deref().cloned().unwrap_or_default();
            let d = [BackgroundPosition::default()];
            let la = a.box_style.mask.as_deref().map_or(&d[..], |x| x.positions.as_slice());
            let lb = b.box_style.mask.as_deref().map_or(&d[..], |x| x.positions.as_slice());
            let n = lcm_len(la.len(), lb.len());
            m.positions = (0..n).map(|i| mix_pos(&la[i % la.len().max(1)], &lb[i % lb.len().max(1)], p)).collect();
            out.box_style.mask = Some(Arc::new(m));
        }
        P::MaskSize => {
            let mut m = out.box_style.mask.as_deref().cloned().unwrap_or_default();
            let d = [BackgroundSize::Auto];
            let la = a.box_style.mask.as_deref().map_or(&d[..], |x| x.sizes.as_slice());
            let lb = b.box_style.mask.as_deref().map_or(&d[..], |x| x.sizes.as_slice());
            m.sizes = mix_bg_sizes(la, lb, p);
            out.box_style.mask = Some(Arc::new(m));
        }
        P::MaskImage | P::MaskMode | P::MaskRepeat | P::MaskOrigin | P::MaskClip | P::MaskComposite => {
            let mut m = out.box_style.mask.as_deref().cloned().unwrap_or_default();
            let pm = pick.box_style.mask.as_deref().cloned().unwrap_or_default();
            match prop {
                P::MaskImage => m.images = pm.images,
                P::MaskMode => m.modes = pm.modes,
                P::MaskRepeat => m.repeats = pm.repeats,
                P::MaskOrigin => m.origins = pm.origins,
                P::MaskClip => m.clips = pm.clips,
                P::MaskComposite => {
                    m.composites = pm.composites;
                    let c = pick.box_style.ext.as_ref().and_then(|e| e.mask_composites_css.clone());
                    if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).mask_composites_css = c; }
                }
                _ => {}
            }
            out.box_style.mask = Some(Arc::new(m));
        }
        _ => copy_ext_prop(pick, out, prop),
    }
}

/// Lists every property that transitions may inspect (core + extended + discrete).
pub(crate) fn each_transition_prop(mut f: impl FnMut(P)) {
    for &p in animatable_props() {
        f(p);
    }
    for &slice in extra_transition_props() {
        for &p in slice {
            f(p);
        }
    }
}
