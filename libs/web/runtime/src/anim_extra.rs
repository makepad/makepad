#![forbid(unsafe_code)]
//! Extended CSS animation & transition interpolation, `transition-behavior`,
//! `animation-composition` parsing, discrete property transitions/animations,
//! and continuous interpolation for `filter`, `backdrop-filter`, `background-*`,
//! `object-position`, `perspective-origin`, `clip`, `clip-path`, `aspect-ratio`,
//! `grid-template-*`, `tab-size`, `outline-*`, and `transform` edge cases.

#[path = "anim_shapes.rs"]
mod shapes;
pub(crate) use shapes::sample_clip_path;
#[path = "anim_size_interp.rs"]
mod size_interp;
pub(crate) use size_interp::*;
#[path = "anim_ext_values.rs"]
mod ext_values;
pub(crate) use ext_values::{add_ext_value, adds_ext_value, combine_values, fmt_num, is_ext_value_prop, mix_transforms, store_ext_value};
use ext_values::{mix_ext_value, mix_shape};

use crate::anim_interp::{
    aspect_ratio_interpolable, bg_sizes_differ, bg_sizes_interpolable, clip_interpolable, clip_path_interpolable,
    FilterList, grid_tracks_interpolable, layer_pairs, lerp,
    mix_aspect_ratio, mix_clip, mix_color,
    combine_corner, commands_interpolable, mix_hyphen_limits, shape_box, Blend, mix_lp, mix_shadows_padded, positive,
    shadows_interpolable,
};
use crate::anim_transform3d::{mix_rotate_f64, transforms_interpolable};
use makepad_web_css::layout_props::ObjectPosition;
use makepad_web_css::{
    animatable_props, is_animatable, prop_differs as core_prop_differs,
    interpolate_property as core_interpolate, mask_border_mix, set_mask_border, BackgroundPosition, ComputedStyle,
    Declaration, Display, LengthPercentage, LineHeight, PropId, TabSize, TextShadow,
    TransitionProp, TransitionSpec, VerticalAlign, Visibility,
};
use makepad_web_types::{BorderStyle, Color};
use std::sync::Arc;
use PropId as P;

// ----- Extended & discrete property registry -----

const EXTRA_PROPS: &[P] = &[
    P::Filter,
    P::BackdropFilter,
    P::BackgroundPositionX,
    P::BackgroundPositionY,
    P::BackgroundSize,
    P::ObjectPosition,
    P::PerspectiveOrigin,
    P::Perspective,
    P::MaskPosition,
    P::MaskSize,
    P::Clip,
    P::ClipPath,
    P::ObjectViewBox, P::ContainIntrinsicWidth, P::ContainIntrinsicHeight,
    P::HyphenateLimitChars, P::HyphenateLimitLines, P::FitTolerance, P::TextSizeAdjust,
    P::MaskBorderSlice, P::MaskBorderWidth, P::MaskBorderOutset,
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
    P::Widows, P::Orphans, P::ColumnCount, P::ColumnWidth, P::ShapeMargin, P::ShapeImageThreshold,
    P::FontSizeAdjust, P::FontWidth, P::FontVariationSettings,
    P::BorderImageOutset, P::BorderImageWidth, P::BorderImageSlice, P::ShapeOutside,
    P::CaretColor, P::AccentColor, P::TextShadow, P::FontStyle,
    P::CornerTopLeftShape, P::CornerTopRightShape, P::CornerBottomRightShape, P::CornerBottomLeftShape,
    P::ColumnRuleInsetCapStart, P::ColumnRuleInsetCapEnd, P::ColumnRuleInsetJunctionStart, P::ColumnRuleInsetJunctionEnd,
    P::RowRuleInsetCapStart, P::RowRuleInsetCapEnd, P::RowRuleInsetJunctionStart, P::RowRuleInsetJunctionEnd,
    // Discrete transitions.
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
    P::MaskBorderSource, P::MaskBorderRepeat, P::MaskBorderMode,
    P::ImageRendering, P::ImageOrientation,
    P::EmptyCells, P::ScrollAxisLock, P::OverflowClipMargin,
    P::Appearance,
    P::FontFamily,
    P::Content,
    P::CounterReset, P::CounterIncrement, P::CounterSet,
    P::ContentVisibility,
    P::FontVariantLigatures, P::FontVariantCaps, P::FontVariantAlternates, P::FontVariantNumeric,
    P::FontVariantEastAsian, P::FontVariantPosition, P::FontVariantEmoji, P::FontKerning, P::FontOpticalSizing,
    P::FontFeatureSettings, P::FontLanguageOverride, P::FontPalette,
    P::FontSynthesisWeight, P::FontSynthesisStyle, P::FontSynthesisSmallCaps, P::FontSynthesisPosition,
    P::AnchorName, P::AnchorScope, P::PositionAnchor, P::PositionArea, P::PositionTryOrder, P::PositionTryFallbacks,
    P::PositionVisibility,
    P::ListStylePosition, P::ListStyleImage, P::CaptionSide, P::Interactivity, P::BackgroundBlendMode,
    P::BorderImageSource, P::BorderImageRepeat,
    P::ColumnFill, P::ColumnSpan, P::BreakBefore, P::BreakAfter, P::BreakInside,
    P::ColumnRuleStyle, P::RowRuleStyle, P::ColumnRuleBreak, P::RowRuleBreak, P::RuleOverlap,
    P::ColumnRuleVisibilityItems, P::RowRuleVisibilityItems,
];

fn expand_decl_name(name: &str, mut emit: impl FnMut(P)) {
    let lower;
    let name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = name.to_ascii_lowercase();
        &lower
    } else { name };
    let canon = match name {
        "word-wrap" => "overflow-wrap",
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
        emit(id);
        return;
    }
    let list: &[P] = match canon {
        "contain-intrinsic-size" => &[P::ContainIntrinsicWidth, P::ContainIntrinsicHeight],
        "border" | "border-style" => &[P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle],
        "border-top" => &[P::BorderTopStyle],
        "border-right" => &[P::BorderRightStyle],
        "border-bottom" => &[P::BorderBottomStyle],
        "border-left" => &[P::BorderLeftStyle],
        "border-inline" | "border-inline-style" => &[P::BorderLeftStyle, P::BorderRightStyle],
        "border-block" | "border-block-style" => &[P::BorderTopStyle, P::BorderBottomStyle],
        "background" => &[
            P::BackgroundImage, P::BackgroundPositionX, P::BackgroundPositionY, P::BackgroundSize, P::BackgroundRepeat,
            P::BackgroundAttachment, P::BackgroundOrigin, P::BackgroundClip,
        ],
        "mask" => &[
            P::MaskImage, P::MaskPosition, P::MaskSize, P::MaskRepeat,
            P::MaskOrigin, P::MaskClip, P::MaskComposite, P::MaskMode,
            P::MaskBorderSource, P::MaskBorderSlice, P::MaskBorderWidth,
            P::MaskBorderOutset, P::MaskBorderRepeat, P::MaskBorderMode,
        ],
        "mask-border" => &[
            P::MaskBorderSource, P::MaskBorderSlice, P::MaskBorderWidth,
            P::MaskBorderOutset, P::MaskBorderRepeat, P::MaskBorderMode,
        ],
        "outline" => &[P::OutlineWidth, P::OutlineStyle, P::OutlineColor],
        "flex-flow" => &[P::FlexDirection, P::FlexWrap],
        "overflow" => &[P::OverflowX, P::OverflowY],
        "background-position" => &[P::BackgroundPositionX, P::BackgroundPositionY],
        "text-decoration" => &[P::TextDecorationLine, P::TextDecorationStyle],
        "list-style" => &[P::ListStyleType],
        "grid-column" => &[P::GridColumnStart, P::GridColumnEnd],
        "grid-row" => &[P::GridRowStart, P::GridRowEnd],
        "grid-area" => &[P::GridRowStart, P::GridColumnStart, P::GridRowEnd, P::GridColumnEnd],
        "white-space" => &[P::WhiteSpaceCollapse, P::TextWrapMode],
        "text-wrap" => &[P::TextWrapMode, P::TextWrapStyle],
        "font" => &[P::FontStyle, P::FontFamily],
        "grid-template" | "grid" => &[P::GridTemplateColumns, P::GridTemplateRows, P::GridTemplateAreas],
        _ => &[],
    };
    for &id in list { emit(id); }
}

/// Append the non-core properties of a keyframe to its computed longhands.
/// Each property contributes once, in declaration order, unless overridden.
pub(crate) fn extend_keyframe_props(props: &mut Vec<P>, decls: &[Declaration], base: &ComputedStyle) {
    const SUPPORTED: [bool; P::COUNT] = {
        let mut table = [false; P::COUNT];
        let mut i = 0;
        while i < EXTRA_PROPS.len() {
            table[EXTRA_PROPS[i] as usize] = true;
            i += 1;
        }
        table
    };
    let mut remaining = SUPPORTED;
    for &id in props.iter() { remaining[id as usize] = false; }
    for d in decls.iter().filter(|d| !d.important && !d.name.starts_with("--")) {
        expand_decl_name(&d.name, |id| {
            if std::mem::take(&mut remaining[id as usize]) && !is_animatable(id)
                && !base.box_style.ext.as_ref().is_some_and(|e| e.is_important(id)) {
                props.push(id);
            }
        });
    }
}

/// True when `a` and `b` can continuously interpolate for `prop` (CSS Transitions §3).
/// Returns `false` for discrete properties or incompatible endpoints (e.g. `auto` <-> `20px`).
pub(crate) fn is_continuously_interpolable(prop: P, a: &ComputedStyle, b: &ComputedStyle) -> bool {
    let (ba, bb) = (&a.box_style, &b.box_style);
    if let Some(ok) = length_interpolable(prop, a, b) { return ok; }
    match prop {
        P::LineHeight => matches!((a.inherited.line_height, b.inherited.line_height), (LineHeight::Px(_), LineHeight::Px(_)) | (LineHeight::Number(_), LineHeight::Number(_))),
        P::Visibility => a.inherited.visibility == Visibility::Visible || b.inherited.visibility == Visibility::Visible,
        P::ZIndex => ba.pos.z_index.is_some() && bb.pos.z_index.is_some(),
        P::RowGap => !ba.limits.row_gap_normal && !bb.limits.row_gap_normal,
        P::ColumnGap => !ba.limits.column_gap_normal && !bb.limits.column_gap_normal,
        P::BoxShadow => shadows_interpolable(&ba.paint.box_shadow, &bb.paint.box_shadow),
        P::Transform => transforms_interpolable(&ba.fx.transform, &bb.fx.transform),
        P::TextIndent => {
            let fa = a.inherited.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            let fb = b.inherited.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            fa == fb
        }
        P::CaretColor => a.inherited.caret_color.is_some() && b.inherited.caret_color.is_some(),
        P::AccentColor => a.inherited.accent_color.is_some() && b.inherited.accent_color.is_some(),
        // Images interpolate by cross-fade (CSS Images 4 §2.6); the computed value flips at the midpoint.
        P::TextShadow | P::ListStyleImage => true,
        P::FontStyle => oblique_angle(a).is_some() && oblique_angle(b).is_some(),
        // Like `display: none`, `hidden` animates against any other value (CSS Contain 2 §4).
        P::ContentVisibility => (ext_prop(a, prop) == Some("hidden")) != (ext_prop(b, prop) == Some("hidden")),
        P::OffsetPath | P::ShapeOutside => mix_shape(prop, a, b, 0.5).is_some(),
        p if is_ext_value_prop(p) => mix_ext_value(p, a, b, 0.5).is_some(),
        p if is_animatable(p) => makepad_web_css::is_interpolable_pair(p, a, b),
        P::Filter | P::BackdropFilter => FilterList::get(ba, prop).interpolable(FilterList::get(bb, prop)),
        P::BackgroundPositionX | P::BackgroundPositionY | P::ObjectPosition | P::PerspectiveOrigin | P::MaskPosition
            | P::OutlineWidth | P::OutlineColor | P::FloodColor | P::LightingColor => true,
        P::BackgroundSize => bg_sizes_interpolable(&ba.paint.background_sizes, &bb.paint.background_sizes),
        P::MaskSize => bg_sizes_interpolable(&ba.mask_layers().sizes, &bb.mask_layers().sizes),
        P::Perspective => ba.perspective().is_some() && bb.perspective().is_some(),
        P::Clip => clip_interpolable(ba.fx.clip, bb.fx.clip),
        P::ClipPath => {
            let ((x, bx), (y, by)) = (shape_box(ext_prop(a, prop)), shape_box(ext_prop(b, prop)));
            bx == by && (clip_path_interpolable(&ba.fx.clip_path, &bb.fx.clip_path)
                || x.zip(y).is_some_and(|(x,y)| commands_interpolable(x, y)))
        }
        P::ContainIntrinsicWidth | P::ContainIntrinsicHeight | P::ObjectViewBox =>
            mix_sizing_extra(prop, a, b, 0.5).is_some(),
        P::HyphenateLimitLines | P::HyphenateLimitChars => ext_prop(a, prop).zip(ext_prop(b, prop))
            .is_some_and(|(x, y)| mix_hyphen_limits(prop == P::HyphenateLimitLines, x, y, 0.5).is_some()),
        P::TextSizeAdjust => percentage(a, prop).is_some() && percentage(b, prop).is_some(),
        P::FitTolerance => ext_prop(a, prop).zip(ext_prop(b, prop)).is_some_and(|(x, y)| mix_fit_tolerance(x, y, 0.5).is_some()),
        P::MaskBorderSlice | P::MaskBorderWidth | P::MaskBorderOutset => mask_border_mix(prop, a, b, 0.5).is_some(),
        P::AspectRatio => aspect_ratio_interpolable(ba.limits.aspect_ratio, bb.limits.aspect_ratio),
        P::GridTemplateColumns => grid_tracks_interpolable(&ba.grid.grid_template_columns, &bb.grid.grid_template_columns),
        P::GridTemplateRows => grid_tracks_interpolable(&ba.grid.grid_template_rows, &bb.grid.grid_template_rows),
        P::TabSize => matches!((a.inherited.tab_size, b.inherited.tab_size), (TabSize::Spaces(_), TabSize::Spaces(_)) | (TabSize::Px(_), TabSize::Px(_))),
        P::VerticalAlign => vertical_shift(ba.misc.vertical_align).is_some() && vertical_shift(bb.misc.vertical_align).is_some(),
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

/// The baseline shift a `vertical-align` interpolates by: `baseline` is the zero shift
/// (CSS Inline 3 §4.3 `baseline-shift`), other keywords do not interpolate.
pub(crate) fn vertical_shift(v: VerticalAlign) -> Option<f32> {
    match v { VerticalAlign::Baseline => Some(0.), VerticalAlign::Length(x) => Some(x), _ => None }
}

/// The slant of `normal` (0) or `oblique <angle>` (`oblique` alone is 14deg); `None` for `italic`.
fn oblique_angle(s: &ComputedStyle) -> Option<f32> {
    if !s.inherited.font_italic { return Some(0.0); }
    match ext_prop(s, P::FontStyle)? {
        "oblique" => Some(14.0),
        css => css.strip_prefix("oblique ")?.strip_suffix("deg")?.parse().ok(),
    }
}

fn percentage(style: &ComputedStyle, prop: P) -> Option<f32> {
    ext_prop(style, prop)?.strip_suffix('%')?.parse().ok()
}

/// The computed `letter-spacing` or `word-spacing`: a length, or a sum with a percentage of the font size.
pub(crate) fn spacing(s: &ComputedStyle, prop: P) -> LengthPercentage {
    let (inh, ext) = (&s.inherited, s.inherited.ext.as_deref());
    let (px, lp) = if prop == P::LetterSpacing { (inh.letter_spacing, ext.and_then(|e| e.letter_spacing_lp.as_ref())) }
        else { (inh.word_spacing, ext.and_then(|e| e.word_spacing_lp.as_ref())) };
    lp.cloned().unwrap_or(LengthPercentage::Px(px))
}

pub(crate) fn set_spacing(out: &mut ComputedStyle, prop: P, value: LengthPercentage) {
    let inh = Arc::make_mut(&mut out.inherited);
    let (px, lp) = match value {
        LengthPercentage::Px(px) => (px, None),
        lp => (lp.resolve(inh.font_size), Some(lp)),
    };
    if prop == P::LetterSpacing { inh.letter_spacing = px } else { inh.word_spacing = px }
    if lp.is_some() || inh.ext.is_some() {
        let ext = Arc::make_mut(inh.ext.get_or_insert_with(Default::default));
        if prop == P::LetterSpacing { ext.letter_spacing_lp = lp } else { ext.word_spacing_lp = lp }
    }
}

fn copy_ext_prop(src: &ComputedStyle, out: &mut ComputedStyle, id: P) {
    set_ext_prop(out, id, ext_prop(src, id).map(str::to_owned));
}

fn set_ext_prop(out: &mut ComputedStyle, id: P, val: Option<String>) {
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
    // CSS Values 5 §11.1: `interpolate-size` is not animatable, not even discretely.
    if prop == P::InterpolateSize { return false; }
    if is_animatable(prop) {
        if prop.is_box_size() && ext_prop(a, prop) != ext_prop(b, prop) { return true; }
        if matches!(prop, P::LetterSpacing | P::WordSpacing) { return spacing(a, prop) != spacing(b, prop); }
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
        P::CaretColor => ia.caret_color != ib.caret_color,
        P::AccentColor => ia.accent_color != ib.accent_color,
        P::TextShadow => ia.text_shadow != ib.text_shadow,
        P::Filter | P::BackdropFilter => FilterList::get(ba, prop) != FilterList::get(bb, prop),
        P::BackgroundPositionX | P::BackgroundPositionY => {
            let is_y = prop == P::BackgroundPositionY;
            ba.bg_position_axis_iter(is_y).ne(bb.bg_position_axis_iter(is_y))
        }
        P::BackgroundSize => bg_sizes_differ(&ba.paint.background_sizes, &bb.paint.background_sizes),
        P::ObjectPosition => ba.misc.object_position != bb.misc.object_position,
        P::Perspective => ba.perspective() != bb.perspective(),
        P::PerspectiveOrigin => ba.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()) != bb.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()),
        P::Clip => ba.fx.clip != bb.fx.clip,
        P::ClipPath => ba.fx.clip_path != bb.fx.clip_path || ext_prop(a, prop) != ext_prop(b, prop),
        P::AspectRatio => ba.limits.aspect_ratio != bb.limits.aspect_ratio,
        P::GridTemplateColumns => ba.grid.grid_template_columns != bb.grid.grid_template_columns,
        P::GridTemplateRows => ba.grid.grid_template_rows != bb.grid.grid_template_rows,
        P::TabSize => ia.tab_size != ib.tab_size,
        P::OutlineWidth => ba.paint.outline_width != bb.paint.outline_width,
        P::OutlineColor => ba.paint.outline_color != bb.paint.outline_color,
        P::VerticalAlign => ba.misc.vertical_align != bb.misc.vertical_align,
        P::Display => ba.display != bb.display || ba.ext.as_ref().and_then(|e| e.display_css) != bb.ext.as_ref().and_then(|e| e.display_css),
        P::Position => ba.position != bb.position,
        P::Float => ba.float != bb.float || ba.ext.as_ref().and_then(|e| e.float_logical) != bb.ext.as_ref().and_then(|e| e.float_logical),
        P::Clear => ba.clear != bb.clear || ba.ext.as_ref().and_then(|e| e.clear_logical) != bb.ext.as_ref().and_then(|e| e.clear_logical),
        P::BoxSizing => ba.limits.box_sizing != bb.limits.box_sizing,
        P::BorderTopStyle => ba.paint.border_style[0] != bb.paint.border_style[0],
        P::BorderRightStyle => ba.paint.border_style[1] != bb.paint.border_style[1],
        P::BorderBottomStyle => ba.paint.border_style[2] != bb.paint.border_style[2],
        P::BorderLeftStyle => ba.paint.border_style[3] != bb.paint.border_style[3],
        P::BorderCollapse => ia.border_collapse != ib.border_collapse,
        P::FlexDirection => ba.flex_direction != bb.flex_direction,
        P::FlexWrap => ba.flex_wrap != bb.flex_wrap,
        P::BackfaceVisibility => ba.fx.backface_hidden != bb.fx.backface_hidden,
        P::BackgroundClip => ba.paint.background_clips != bb.paint.background_clips || ba.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref()) != bb.ext.as_ref().and_then(|e| e.bg_clips_css.as_ref()),
        P::BackgroundOrigin => ba.paint.background_origins != bb.paint.background_origins,
        P::BackgroundRepeat => ba.paint.background_repeats != bb.paint.background_repeats,
        P::BackgroundImage => ba.paint.background_images != bb.paint.background_images
            || ba.ext.as_ref().and_then(|e| e.bg_cross_fades.as_ref()) != bb.ext.as_ref().and_then(|e| e.bg_cross_fades.as_ref())
            || ext_prop(a, P::BackgroundImage) != ext_prop(b, P::BackgroundImage),
        P::GridAutoColumns => ba.grid.grid_auto_columns != bb.grid.grid_auto_columns,
        P::GridAutoRows => ba.grid.grid_auto_rows != bb.grid.grid_auto_rows,
        P::GridAutoFlow => ba.grid.grid_auto_flow != bb.grid.grid_auto_flow,
        P::GridColumnStart => ba.grid.grid_column_start != bb.grid.grid_column_start,
        P::GridColumnEnd => ba.grid.grid_column_end != bb.grid.grid_column_end,
        P::GridRowStart => ba.grid.grid_row_start != bb.grid.grid_row_start,
        P::GridRowEnd => ba.grid.grid_row_end != bb.grid.grid_row_end,
        P::GridTemplateAreas => ba.grid.grid_template_areas != bb.grid.grid_template_areas || ba.ext.as_ref().and_then(|e| e.grid_areas_dims) != bb.ext.as_ref().and_then(|e| e.grid_areas_dims),
        P::ObjectFit => ba.misc.object_fit != bb.misc.object_fit || ba.ext.as_ref().and_then(|e| e.object_fit_css) != bb.ext.as_ref().and_then(|e| e.object_fit_css),
        P::OverflowX => ba.overflow_x != bb.overflow_x,
        P::OverflowY => ba.overflow_y != bb.overflow_y,
        P::TableLayout => ba.misc.table_layout != bb.misc.table_layout,
        P::TextAlign => ia.text_align != ib.text_align || ia.ext.as_ref().and_then(|e| e.text_align_css) != ib.ext.as_ref().and_then(|e| e.text_align_css),
        P::TextTransform => ia.text_transform != ib.text_transform || ia.ext.as_ref().and_then(|e| e.text_transform_css.as_deref()) != ib.ext.as_ref().and_then(|e| e.text_transform_css.as_deref()),
        P::TextOverflow => ba.misc.text_overflow != bb.misc.text_overflow || ba.ext.as_ref().and_then(|e| e.text_overflow_str.as_deref()) != bb.ext.as_ref().and_then(|e| e.text_overflow_str.as_deref()),
        P::TextDecorationLine => ba.paint.text_decoration_line != bb.paint.text_decoration_line,
        P::TextDecorationStyle => ba.paint.text_decoration_style != bb.paint.text_decoration_style,
        P::WordBreak => ia.word_break != ib.word_break || ia.ext.as_ref().and_then(|e| e.word_break_css) != ib.ext.as_ref().and_then(|e| e.word_break_css),
        P::OverflowWrap => ia.overflow_wrap != ib.overflow_wrap,
        P::Hyphens => ia.hyphens != ib.hyphens,
        P::Isolation => ba.fx.isolation != bb.fx.isolation,
        P::MixBlendMode => ba.fx.mix_blend_mode != bb.fx.mix_blend_mode,
        P::PointerEvents => ia.pointer_events != ib.pointer_events,
        P::ListStyleType => ia.list_style_type != ib.list_style_type,
        P::OutlineStyle => ba.paint.outline_style != bb.paint.outline_style || ba.paint.outline_auto != bb.paint.outline_auto,
        P::Appearance => ba.paint.appearance_none != bb.paint.appearance_none,
        P::FontStyle => ia.font_italic != ib.font_italic || ext_prop(a, prop) != ext_prop(b, prop),
        P::FontFamily => ia.font_family != ib.font_family,
        P::Content => ba.misc.content != bb.misc.content,
        P::CounterReset => ba.misc.counter_reset != bb.misc.counter_reset,
        P::CounterIncrement => ba.misc.counter_increment != bb.misc.counter_increment,
        P::CounterSet => ba.misc.counter_set != bb.misc.counter_set,
        P::MaskSize => bg_sizes_differ(&ba.mask_layers().sizes, &bb.mask_layers().sizes),
        P::MaskPosition => ba.mask_layers().positions != bb.mask_layers().positions,
        P::MaskImage | P::MaskMode | P::MaskRepeat | P::MaskOrigin | P::MaskClip | P::MaskComposite => {
            ba.fx.mask != bb.fx.mask || ba.ext.as_ref().and_then(|e| e.mask_composites_css.as_ref()) != bb.ext.as_ref().and_then(|e| e.mask_composites_css.as_ref())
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

/// Interpolates any core, extended, or discrete CSS property into `out`.
pub(crate) fn interpolate_any(prop: P, a: &ComputedStyle, b: &ComputedStyle, progress: Progress, out: &mut ComputedStyle) {
    if sample_box_length(prop, a, b, progress, out) { return; }
    let p = progress.fraction();
    if matches!(prop, P::OffsetPath | P::ShapeOutside | P::ShapeMargin) {
        return match if prop == P::ShapeMargin { mix_ext_value(prop, a, b, p) } else { mix_shape(prop, a, b, p) } {
            Some(value) => store_ext_value(out, prop, value),
            None => copy_ext_prop(if p < 0.5 { a } else { b }, out, prop),
        };
    }
    // Handle core properties where we need identity padding, unit-axis normalization,
    // `calc()` simplification, `Max(sum, 0px)` ordering, or `StyleExt`/`InheritedExt` fields.
    match prop {
        P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
            let side = prop as usize - P::PaddingTop as usize;
            *out.box_style.padding.side_mut(side) = mix_lp(a.box_style.padding.side(side), b.box_style.padding.side(side), p, true);
            return;
        }
        P::RowGap | P::ColumnGap if !is_continuously_interpolable(prop, a, b) => {
            let pick = &if p < 0.5 { a } else { b }.box_style.limits;
            let limits = out.box_style.limits_mut();
            if prop == P::RowGap {
                (limits.row_gap, limits.row_gap_normal) = (pick.row_gap.clone(), pick.row_gap_normal);
            } else {
                (limits.column_gap, limits.column_gap_normal) = (pick.column_gap.clone(), pick.column_gap_normal);
            }
            return;
        }
        P::LetterSpacing | P::WordSpacing => {
            set_spacing(out, prop, mix_lp(&spacing(a, prop), &spacing(b, prop), p, false));
            return;
        }
        P::RowGap => { out.box_style.limits_mut().row_gap = mix_lp(&a.box_style.limits.row_gap, &b.box_style.limits.row_gap, p, true); return; }
        P::ColumnGap => { out.box_style.limits_mut().column_gap = mix_lp(&a.box_style.limits.column_gap, &b.box_style.limits.column_gap, p, true); return; }
        P::BorderTopLeftRadius | P::BorderTopRightRadius | P::BorderBottomRightRadius | P::BorderBottomLeftRadius => {
            let corner = prop as usize - P::BorderTopLeftRadius as usize;
            combine_corner(corner, &a.box_style, &b.box_style, &mut out.box_style, |x, y| mix_lp(x, y, p, true));
            return;
        }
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
            out.box_style.fx_mut().transform = crate::anim_transform3d::mix_transform_list(&a.box_style, &b.box_style, p);
            return;
        }
        P::Translate => {
            if a.box_style.fx.translate.is_none() && b.box_style.fx.translate.is_none() {
                out.box_style.fx_mut().translate = None;
            } else {
                let zero = (LengthPercentage::ZERO, LengthPercentage::ZERO, 0.0);
                let (ax, ay, az) = a.box_style.fx.translate.as_ref().unwrap_or(&zero);
                let (bx, by, bz) = b.box_style.fx.translate.as_ref().unwrap_or(&zero);
                out.box_style.fx_mut().translate = Some((mix_lp(ax, bx, p, false), mix_lp(ay, by, p, false), lerp(*az, *bz, p)));
            }
            return;
        }
        P::Scale if (p == 0.0 || p == 1.0) && (a.box_style.fx.scale.is_some() != b.box_style.fx.scale.is_some()) => {
            let side = if p == 0.0 { a.box_style.fx.scale } else { b.box_style.fx.scale };
            out.box_style.fx_mut().scale = Some(side.unwrap_or([1.0, 1.0, 1.0]));
            return;
        }
        P::Rotate => {
            out.box_style.fx_mut().rotate = mix_rotate_f64(a.box_style.fx.rotate, b.box_style.fx.rotate, p);
            return;
        }
        P::BoxShadow => {
            out.box_style.paint_mut().box_shadow = mix_shadows_padded(&a.box_style.paint.box_shadow, &b.box_style.paint.box_shadow, p);
            if shadows_interpolable(&a.box_style.paint.box_shadow, &b.box_style.paint.box_shadow) {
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
        P::Filter | P::BackdropFilter => {
            let x = FilterList::get(&a.box_style, prop);
            let y = FilterList::get(&b.box_style, prop);
            Blend::Mix(p).filter_list(x, y, &mut out.box_style, prop);
        }
        P::BackgroundPositionX | P::BackgroundPositionY => {
            Blend::Mix(p).bg_axis(&a.box_style, &b.box_style, &mut out.box_style, prop == P::BackgroundPositionY);
        }
        P::BackgroundSize => {
            out.box_style.paint_mut().background_sizes = Blend::Mix(p).bg_sizes(&a.box_style.paint.background_sizes, &b.box_style.paint.background_sizes).into();
        }
        P::ObjectPosition => {
            out.box_style.misc_mut().object_position = ObjectPosition {
                x: mix_lp(&a.box_style.misc.object_position.x, &b.box_style.misc.object_position.x, p, false),
                y: mix_lp(&a.box_style.misc.object_position.y, &b.box_style.misc.object_position.y, p, false),
            };
        }
        P::Perspective => {
            if let (Some(x), Some(y)) = (a.box_style.perspective(), b.box_style.perspective()) {
                let value = format!("{}px", positive(x, y, p));
                out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value));
            } else { copy_ext_prop(pick, out, prop); }
        }
        P::PerspectiveOrigin => Blend::Mix(p).perspective_origin(&a.box_style, &b.box_style, &mut out.box_style),
        P::Clip => out.box_style.fx_mut().clip = mix_clip(a.box_style.fx.clip, b.box_style.fx.clip, p),
        P::ClipPath => sample_clip_path(a, b, Blend::Mix(p), out),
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
        P::TextSizeAdjust => set_ext_prop(out, prop, percentage(a, prop).zip(percentage(b, prop))
            .map(|(x, y)| format!("{}%", positive(x, y, p))).or_else(|| ext_prop(pick, prop).map(str::to_owned))),
        P::FitTolerance => set_ext_prop(out, prop, ext_prop(a, prop).zip(ext_prop(b, prop))
            .and_then(|(x, y)| mix_fit_tolerance(x, y, p)).or_else(|| ext_prop(pick, prop).map(str::to_owned))),
        P::MaskBorderSlice | P::MaskBorderWidth | P::MaskBorderOutset => match mask_border_mix(prop, a, b, p) {
            Some(css) => set_mask_border(&mut out.box_style, prop, css),
            None => copy_ext_prop(pick, out, prop),
        },
        P::AspectRatio => out.box_style.limits_mut().aspect_ratio = mix_aspect_ratio(a.box_style.limits.aspect_ratio, b.box_style.limits.aspect_ratio, p),
        P::GridTemplateColumns => out.box_style.grid_mut().grid_template_columns = Blend::Mix(p).grid_tracks(&a.box_style.grid.grid_template_columns, &b.box_style.grid.grid_template_columns),
        P::GridTemplateRows => out.box_style.grid_mut().grid_template_rows = Blend::Mix(p).grid_tracks(&a.box_style.grid.grid_template_rows, &b.box_style.grid.grid_template_rows),
        P::TabSize => {
            let v = match (a.inherited.tab_size, b.inherited.tab_size) {
                (TabSize::Spaces(x), TabSize::Spaces(y)) => TabSize::Spaces(positive(x, y, p)),
                (TabSize::Px(x), TabSize::Px(y)) => TabSize::Px(positive(x, y, p)),
                _ => pick.inherited.tab_size,
            };
            Arc::make_mut(&mut out.inherited).tab_size = v;
        }
        P::OutlineWidth => out.box_style.paint_mut().outline_width = positive(a.box_style.paint.outline_width, b.box_style.paint.outline_width, p),
        P::OutlineColor => {
            out.box_style.paint_mut().outline_color = mix_color(a.box_style.paint.outline_color, b.box_style.paint.outline_color, p);
            update_color_ext(P::OutlineColor, a, b, p, out);
        }
        P::CaretColor | P::AccentColor => {
            let get = |s: &ComputedStyle| if prop == P::CaretColor { s.inherited.caret_color } else { s.inherited.accent_color };
            let value = match (get(a), get(b)) {
                (Some(x), Some(y)) => Some(mix_color(x, y, p)),
                _ => get(pick),
            };
            let inh = Arc::make_mut(&mut out.inherited);
            if prop == P::CaretColor { inh.caret_color = value } else { inh.accent_color = value }
        }
        P::TextShadow => Arc::make_mut(&mut out.inherited).text_shadow = mix_text_shadows(a, b, p).into(),
        P::FloodColor | P::LightingColor => {
            let parse = |s: &ComputedStyle| ext_prop(s, prop).and_then(makepad_web_css::values::parse_color_str).unwrap_or(if prop == P::FloodColor { Color::BLACK } else { Color::WHITE });
            let c = mix_color(parse(a), parse(b), p);
            let s = if c.a == 255 { format!("rgb({}, {}, {})", c.r, c.g, c.b) } else { format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, (f64::from(c.a) / 255.0 * 1000.0).round() / 1000.0) };
            out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(s));
        }
        P::VerticalAlign => {
            out.box_style.misc_mut().vertical_align = match (vertical_shift(a.box_style.misc.vertical_align), vertical_shift(b.box_style.misc.vertical_align)) {
                (Some(x), Some(y)) => VerticalAlign::Length(lerp(x, y, p)),
                _ => pick.box_style.misc.vertical_align,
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
        P::ContentVisibility => {
            let hidden = |s: &ComputedStyle| ext_prop(s, prop) == Some("hidden");
            let chosen = match (hidden(a), hidden(b)) {
                (true, false) => if p <= 0.0 { a } else { b },
                (false, true) => if p >= 1.0 { b } else { a },
                _ => pick,
            };
            copy_ext_prop(chosen, out, prop);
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
        P::BoxSizing => out.box_style.limits_mut().box_sizing = pick.box_style.limits.box_sizing,
        P::BorderTopStyle | P::BorderRightStyle | P::BorderBottomStyle | P::BorderLeftStyle => {
            let side = prop as usize - P::BorderTopStyle as usize;
            let bs = &mut out.box_style;
            let style = pick.box_style.paint.border_style[side];
            bs.paint_mut().border_style[side] = style;
            // A side without a line is zero wide, whatever its width computes to.
            let shown = !matches!(style, BorderStyle::None | BorderStyle::Hidden);
            let (used, computed) = (&mut bs.border_width, &bs.paint.border_width_computed);
            let (used, computed) = match side {
                0 => (&mut used.top, computed.top),
                1 => (&mut used.right, computed.right),
                2 => (&mut used.bottom, computed.bottom),
                _ => (&mut used.left, computed.left),
            };
            *used = if shown { computed } else { 0.0 };
        }
        P::BorderCollapse => Arc::make_mut(&mut out.inherited).border_collapse = pick.inherited.border_collapse,
        P::FlexDirection => out.box_style.flex_direction = pick.box_style.flex_direction,
        P::FlexWrap => out.box_style.flex_wrap = pick.box_style.flex_wrap,
        P::BackfaceVisibility => out.box_style.fx_mut().backface_hidden = pick.box_style.fx.backface_hidden,
        P::BackgroundClip => {
            out.box_style.paint_mut().background_clips.clone_from(&pick.box_style.paint.background_clips);
            let c = pick.box_style.ext.as_ref().and_then(|e| e.bg_clips_css.clone());
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).bg_clips_css = c; }
        }
        P::BackgroundOrigin => out.box_style.paint_mut().background_origins.clone_from(&pick.box_style.paint.background_origins),
        P::BackgroundRepeat => out.box_style.paint_mut().background_repeats.clone_from(&pick.box_style.paint.background_repeats),
        P::BackgroundImage => {
            // A `cross-fade()` layer keeps its blend beside the image list, which holds its fallback.
            out.box_style.paint_mut().background_images.clone_from(&pick.box_style.paint.background_images);
            let c = pick.box_style.ext.as_ref().and_then(|e| e.bg_cross_fades.clone());
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).bg_cross_fades = c; }
            copy_ext_prop(pick, out, prop);
        }
        P::GridAutoColumns => out.box_style.grid_mut().grid_auto_columns.clone_from(&pick.box_style.grid.grid_auto_columns),
        P::GridAutoRows => out.box_style.grid_mut().grid_auto_rows.clone_from(&pick.box_style.grid.grid_auto_rows),
        P::GridAutoFlow => out.box_style.grid_mut().grid_auto_flow = pick.box_style.grid.grid_auto_flow,
        P::GridColumnStart => out.box_style.grid_mut().grid_column_start.clone_from(&pick.box_style.grid.grid_column_start),
        P::GridColumnEnd => out.box_style.grid_mut().grid_column_end.clone_from(&pick.box_style.grid.grid_column_end),
        P::GridRowStart => out.box_style.grid_mut().grid_row_start.clone_from(&pick.box_style.grid.grid_row_start),
        P::GridRowEnd => out.box_style.grid_mut().grid_row_end.clone_from(&pick.box_style.grid.grid_row_end),
        P::GridTemplateAreas => {
            out.box_style.grid_mut().grid_template_areas.clone_from(&pick.box_style.grid.grid_template_areas);
            let dims = pick.box_style.ext.as_ref().and_then(|e| e.grid_areas_dims);
            if dims.is_some() || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).grid_areas_dims = dims;
            }
        }
        P::ObjectFit => {
            out.box_style.misc_mut().object_fit = pick.box_style.misc.object_fit;
            let c = pick.box_style.ext.as_ref().and_then(|e| e.object_fit_css);
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).object_fit_css = c; }
        }
        P::OverflowX => out.box_style.overflow_x = pick.box_style.overflow_x,
        P::OverflowY => out.box_style.overflow_y = pick.box_style.overflow_y,
        P::TableLayout => out.box_style.misc_mut().table_layout = pick.box_style.misc.table_layout,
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
            out.box_style.misc_mut().text_overflow = pick.box_style.misc.text_overflow;
            let c = pick.box_style.ext.as_ref().and_then(|e| e.text_overflow_str.clone());
            if c.is_some() || out.box_style.ext.is_some() { out.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = c; }
        }
        P::TextDecorationLine => out.box_style.paint_mut().text_decoration_line = pick.box_style.paint.text_decoration_line,
        P::TextDecorationStyle => out.box_style.paint_mut().text_decoration_style = pick.box_style.paint.text_decoration_style,
        P::WordBreak => {
            let inh = Arc::make_mut(&mut out.inherited);
            inh.word_break = pick.inherited.word_break;
            let c = pick.inherited.ext.as_ref().and_then(|e| e.word_break_css);
            if c.is_some() || inh.ext.is_some() { Arc::make_mut(inh.ext.get_or_insert_with(|| Arc::new(Default::default()))).word_break_css = c; }
        }
        P::OverflowWrap => Arc::make_mut(&mut out.inherited).overflow_wrap = pick.inherited.overflow_wrap,
        P::Hyphens => Arc::make_mut(&mut out.inherited).hyphens = pick.inherited.hyphens,
        P::Isolation => out.box_style.fx_mut().isolation = pick.box_style.fx.isolation,
        P::MixBlendMode => out.box_style.fx_mut().mix_blend_mode = pick.box_style.fx.mix_blend_mode,
        P::PointerEvents => Arc::make_mut(&mut out.inherited).pointer_events = pick.inherited.pointer_events,
        P::ListStyleType => Arc::make_mut(&mut out.inherited).list_style_type = pick.inherited.list_style_type,
        P::OutlineStyle => {
            out.box_style.paint_mut().outline_style = pick.box_style.paint.outline_style;
            out.box_style.paint_mut().outline_auto = pick.box_style.paint.outline_auto;
        }
        P::Appearance => out.box_style.paint_mut().appearance_none = pick.box_style.paint.appearance_none,
        P::FontStyle => {
            let (italic, css) = match oblique_angle(a).zip(oblique_angle(b)) {
                Some((x, y)) => {
                    let deg = lerp(x, y, p).clamp(-90.0, 90.0);
                    let css = if deg == 0.0 { None } else if deg == 14.0 { Some("oblique".to_owned()) } else { Some(format!("oblique {deg}deg")) };
                    (deg != 0.0, css)
                }
                None => (pick.inherited.font_italic, ext_prop(pick, prop).map(str::to_owned)),
            };
            Arc::make_mut(&mut out.inherited).font_italic = italic;
            set_ext_prop(out, prop, css);
        }
        P::FontFamily => Arc::make_mut(&mut out.inherited).font_family.clone_from(&pick.inherited.font_family),
        P::Content => out.box_style.misc_mut().content.clone_from(&pick.box_style.misc.content),
        P::CounterReset => out.box_style.misc_mut().counter_reset.clone_from(&pick.box_style.misc.counter_reset),
        P::CounterIncrement => out.box_style.misc_mut().counter_increment.clone_from(&pick.box_style.misc.counter_increment),
        P::CounterSet => out.box_style.misc_mut().counter_set.clone_from(&pick.box_style.misc.counter_set),
        P::MaskPosition | P::MaskSize | P::MaskImage | P::MaskMode | P::MaskRepeat
        | P::MaskOrigin | P::MaskClip | P::MaskComposite => {
            let mask = Arc::make_mut(out.box_style.fx_mut().mask.get_or_insert_with(Default::default));
            let (ma, mb) = (a.box_style.mask_layers(), b.box_style.mask_layers());
            match prop {
                P::MaskPosition => {
                    let initial = BackgroundPosition::default();
                    mask.positions = layer_pairs(ma.positions.iter(), mb.positions.iter(), &initial)
                        .map(|(x, y)| Blend::Mix(p).position(x, y)).collect();
                }
                P::MaskSize => mask.sizes = Blend::Mix(p).bg_sizes(&ma.sizes, &mb.sizes),
                _ => mask.copy_list(prop, pick.box_style.mask_layers()),
            }
            if prop == P::MaskComposite {
                let css = pick.box_style.ext.as_ref().and_then(|e| e.mask_composites_css.clone());
                out.box_style.set_mask_composites(css);
            }
        }
        _ => copy_ext_prop(pick, out, prop),
    }
}

/// The `text-shadow` lists of `a` and `b` mixed item by item, the shorter padded with
/// transparent zero shadows; `currentcolor` items take each side's color.
fn mix_text_shadows(a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Vec<TextShadow> {
    let (la, lb) = (&a.inherited.text_shadow, &b.inherited.text_shadow);
    let none = TextShadow { x: 0.0, y: 0.0, blur: 0.0, color: Some(Color::TRANSPARENT) };
    (0..la.len().max(lb.len())).map(|i| {
        let (x, y) = (la.get(i).copied().unwrap_or(none), lb.get(i).copied().unwrap_or(none));
        TextShadow {
            x: lerp(x.x, y.x, p),
            y: lerp(x.y, y.y, p),
            blur: positive(x.blur, y.blur, p),
            color: Some(mix_color(x.color.unwrap_or(a.inherited.color), y.color.unwrap_or(b.inherited.color), p)),
        }
    }).collect()
}

/// A longhand can have both core interpolation and extended or discrete handling.
pub(crate) fn each_transition_prop(mut f: impl FnMut(P)) {
    let mut seen = [false; P::COUNT];
    for &p in animatable_props().iter().chain(EXTRA_PROPS) {
        if !std::mem::replace(&mut seen[p as usize], true) { f(p); }
    }
}

/// CSS Transitions §3 uses the last matching item, once per longhand.
/// A named transition need not inspect the whole property registry.
pub(crate) fn each_matching_transition(specs: &[TransitionSpec], mut f: impl FnMut(P, usize, &TransitionSpec)) {
    let mut handle = |prop| {
        if let Some((i, spec)) = specs.iter().enumerate().rev().find(|(_, s)| s.property.matches(prop)) {
            f(prop, i, spec);
        }
    };
    if specs.iter().any(|s| matches!(s.property, TransitionProp::All)) {
        return each_transition_prop(handle);
    }
    let mut seen = [false; P::COUNT];
    for spec in specs {
        let properties = match &spec.property {
            TransitionProp::Property(p) => std::slice::from_ref(p),
            TransitionProp::Shorthand(list) => *list,
            _ => continue,
        };
        for &prop in properties {
            if !std::mem::replace(&mut seen[prop as usize], true) { handle(prop); }
        }
    }
}

#[test]
fn extended_keyframes_keep_declaration_order_and_skip_important_longhands() {
    let mut base = ComputedStyle::default();
    base.box_style.ext.get_or_insert_with(Default::default).set_important(P::OverflowX);
    let decls = makepad_web_css::parse_inline_style(
        "width:30px; overflow:hidden; overflow-block:auto; -webkit-filter:blur(1px);
         background-position:0 10%; filter:none; border-inline:solid; border-right:dashed;
         text-decoration:underline; position:fixed !important; place-content:center");
    let mut props = Vec::new();
    extend_keyframe_props(&mut props, &decls, &base);
    assert_eq!(props, [P::OverflowY, P::Filter, P::BackgroundPositionX, P::BackgroundPositionY,
        P::BorderLeftStyle, P::BorderRightStyle, P::TextDecorationLine, P::TextDecorationStyle]);
}
