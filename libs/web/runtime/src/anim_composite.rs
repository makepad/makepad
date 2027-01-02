#![forbid(unsafe_code)]
//! Web Animations / CSS Animations `composite: add | accumulate` value composition.

use crate::anim_extra::CompositeOp;
use crate::anim_transform3d::{compose_rotate, compose_transforms};
use crate::anim_interp::{add_color, add_lp, Blend, FilterList};
use makepad_web_css::layout_props::{AspectRatio, ObjectPosition};
use makepad_web_css::{
    ComputedStyle, LengthPercentage, LineHeight, PropId, TransformOrigin, VerticalAlign,
};
use makepad_web_types::Color;
use std::sync::Arc;
use PropId as P;

#[test]
fn grid_addition_can_cross_repeat_boundaries_but_interpolation_cannot() {
    use crate::anim_interp::grid_tracks_interpolable;
    use makepad_web_css::layout_props::{TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
    let px = |x| TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(x)));
    let name = |s: &str| TrackEntry::LineNames(vec![s.to_owned()]);
    let pair = |x| TrackEntry::Repeat(TrackRepeat::Count(2), vec![px(x)]);
    let a = [name("a"), pair(2.)];
    let b = [pair(6.), name("b")];
    assert!(grid_tracks_interpolable(&a, &b));
    assert_eq!(Blend::Mix(0.25).grid_tracks(&a, &b), [name("a"), pair(3.)]);
    assert_eq!(Blend::Mix(0.5).grid_tracks(&a, &b), [pair(4.), name("b")]);
    assert_eq!(Blend::Add.grid_tracks(&a, &b), [pair(8.), name("b")]);

    let different = [TrackEntry::Size(px(1.)), TrackEntry::Size(px(2.))];
    assert!(!grid_tracks_interpolable(&different, &b));
    assert_eq!(Blend::Mix(0.25).grid_tracks(&different, &b), different);
    assert_eq!(Blend::Add.grid_tracks(&different, &b), [TrackEntry::Size(px(7.)), TrackEntry::Size(px(8.)), name("b")]);
    assert_eq!(Blend::Add.grid_tracks(&different[..1], &b), b);
    let auto = [TrackEntry::Repeat(TrackRepeat::AutoFill, vec![px(1.)])];
    assert!(!grid_tracks_interpolable(&auto, &auto));
    assert_eq!(Blend::Add.grid_tracks(&auto, &b), b);
}

/// Composes `kf` onto `underlying` for `prop` using `op` (`Add` or `Accumulate`).
pub(crate) fn compose_property(
    prop: P,
    underlying: &ComputedStyle,
    kf: &ComputedStyle,
    op: CompositeOp,
) -> ComputedStyle {
    if op == CompositeOp::Replace {
        return kf.clone();
    }
    let mut out = kf.clone();
    if crate::anim_extra::composite_size_value(prop, underlying, kf, &mut out) {
        return out;
    }
    let (ub, kb) = (&underlying.box_style, &kf.box_style);
    if let Some(x) = ub.box_length(prop) {
        let y = kb.box_length(prop).expect("box length");
        *out.box_style.box_length_mut(prop).expect("box length") = Blend::Add.size(x, y, prop.is_box_size());
        return out;
    }
    let (ui, ki) = (&underlying.inherited, &kf.inherited);
    match prop {
        P::Color => {
            let inh = Arc::make_mut(&mut out.inherited);
            inh.color = add_color(ui.color, ki.color);
            if let Some(ext) = inh.ext.as_mut() { Arc::make_mut(ext).color_css = None; }
        }
        P::FontSize => Arc::make_mut(&mut out.inherited).font_size = (ui.font_size + ki.font_size).max(0.0),
        P::FontWeight => Arc::make_mut(&mut out.inherited).set_computed_font_weight((ui.computed_font_weight() + ki.computed_font_weight()).clamp(1., 1000.)),
        P::LineHeight => {
            Arc::make_mut(&mut out.inherited).line_height = match (ui.line_height, ki.line_height) {
                (LineHeight::Px(x), LineHeight::Px(y)) => LineHeight::Px((x + y).max(0.0)),
                (LineHeight::Number(x), LineHeight::Number(y)) => LineHeight::Number((x + y).max(0.0)),
                _ => ki.line_height,
            };
        }
        P::LetterSpacing | P::WordSpacing => {
            use crate::anim_extra::{set_spacing, spacing};
            set_spacing(&mut out, prop, add_lp(&spacing(underlying, prop), &spacing(kf, prop), false));
        }
        P::TextIndent => {
            let fu = ui.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            let fk = ki.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            if fu == fk {
                Arc::make_mut(&mut out.inherited).text_indent = add_lp(&ui.text_indent, &ki.text_indent, false);
            }
        }
        P::BorderSpacingH => Arc::make_mut(&mut out.inherited).border_spacing_h = (ui.border_spacing_h + ki.border_spacing_h).max(0.0),
        P::BorderSpacingV => Arc::make_mut(&mut out.inherited).border_spacing_v = (ui.border_spacing_v + ki.border_spacing_v).max(0.0),
        // Percentages have already computed to lengths; keywords only replace.
        P::VerticalAlign => {
            if let (Some(x), Some(y)) = (crate::anim_extra::vertical_shift(ub.misc.vertical_align), crate::anim_extra::vertical_shift(kb.misc.vertical_align)) {
                out.box_style.misc_mut().vertical_align = VerticalAlign::Length(x + y);
            }
        }
        P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
            let side = prop as usize - P::PaddingTop as usize;
            *out.box_style.padding.side_mut(side) = add_lp(ub.padding.side(side), kb.padding.side(side), true);
        }
        P::BorderTopWidth => out.box_style.border_width.top = (ub.border_width.top + kb.border_width.top).max(0.0),
        P::BorderRightWidth => out.box_style.border_width.right = (ub.border_width.right + kb.border_width.right).max(0.0),
        P::BorderBottomWidth => out.box_style.border_width.bottom = (ub.border_width.bottom + kb.border_width.bottom).max(0.0),
        P::BorderLeftWidth => out.box_style.border_width.left = (ub.border_width.left + kb.border_width.left).max(0.0),
        P::BorderTopColor => out.box_style.paint_mut().border_color[0] = add_color(ub.paint.border_color[0], kb.paint.border_color[0]),
        P::BorderRightColor => out.box_style.paint_mut().border_color[1] = add_color(ub.paint.border_color[1], kb.paint.border_color[1]),
        P::BorderBottomColor => out.box_style.paint_mut().border_color[2] = add_color(ub.paint.border_color[2], kb.paint.border_color[2]),
        P::BorderLeftColor => out.box_style.paint_mut().border_color[3] = add_color(ub.paint.border_color[3], kb.paint.border_color[3]),
        P::BorderTopLeftRadius | P::BorderTopRightRadius | P::BorderBottomRightRadius | P::BorderBottomLeftRadius => {
            let corner = prop as usize - P::BorderTopLeftRadius as usize;
            crate::anim_interp::combine_corner(corner, ub, kb, &mut out.box_style, |x, y| add_lp(x, y, true));
        }
        P::BackgroundColor => out.box_style.paint_mut().background_color = add_color(ub.paint.background_color, kb.paint.background_color),
        P::TextDecorationColor => {
            let uc = ub.paint.text_decoration_color.unwrap_or(ui.color);
            let kc = kb.paint.text_decoration_color.unwrap_or(ki.color);
            out.box_style.paint_mut().text_decoration_color = Some(add_color(uc, kc));
        }
        P::Opacity => out.box_style.fx_mut().opacity = (ub.fx.opacity + kb.fx.opacity).clamp(0.0, 1.0),
        P::FlexGrow => out.box_style.limits_mut().flex_grow = (ub.limits.flex_grow + kb.limits.flex_grow).max(0.0),
        P::FlexShrink => out.box_style.limits_mut().flex_shrink = (ub.limits.flex_shrink + kb.limits.flex_shrink).max(0.0),
        P::ColumnGap if !ub.limits.column_gap_normal && !kb.limits.column_gap_normal => {
            out.box_style.limits_mut().column_gap = add_lp(&ub.limits.column_gap, &kb.limits.column_gap, true);
        }
        P::RowGap if !ub.limits.row_gap_normal && !kb.limits.row_gap_normal => {
            out.box_style.limits_mut().row_gap = add_lp(&ub.limits.row_gap, &kb.limits.row_gap, true);
        }
        P::Order => out.box_style.pos_mut().order = ub.pos.order.saturating_add(kb.pos.order),
        P::ZIndex => {
            out.box_style.pos_mut().z_index = match (ub.pos.z_index, kb.pos.z_index) {
                (Some(x), Some(y)) => Some(x.saturating_add(y)),
                _ => kb.pos.z_index,
            };
        }
        P::ClipPath => crate::anim_extra::sample_clip_path(underlying, kf, Blend::Add, &mut out),
        P::Transform => {
            out.box_style.fx_mut().transform = compose_transforms(&ub.fx.transform, &kb.fx.transform, op);
            if op != CompositeOp::Accumulate {
                let text = crate::anim_transform3d::concat_slot_text(ub, kb);
                if text.is_some() || out.box_style.ext.is_some() {
                    out.box_style.ext.get_or_insert_with(Default::default).set_extra(P::Transform, text);
                }
            }
        }
        P::Translate => {
            let zero = (LengthPercentage::ZERO, LengthPercentage::ZERO, 0.0);
            out.box_style.fx_mut().translate = if ub.fx.translate.is_none() && kb.fx.translate.is_none() {
                None
            } else {
                let (ux, uy, uz) = ub.fx.translate.as_ref().unwrap_or(&zero);
                let (kx, ky, kz) = kb.fx.translate.as_ref().unwrap_or(&zero);
                Some((add_lp(ux, kx, false), add_lp(uy, ky, false), uz + kz))
            };
        }
        P::Scale => {
            out.box_style.fx_mut().scale = if ub.fx.scale.is_none() && kb.fx.scale.is_none() {
                None
            } else {
                let u = ub.fx.scale.unwrap_or([1.0, 1.0, 1.0]);
                let k = kb.fx.scale.unwrap_or([1.0, 1.0, 1.0]);
                Some(if op == CompositeOp::Accumulate {
                    [u[0] + k[0] - 1.0, u[1] + k[1] - 1.0, u[2] + k[2] - 1.0]
                } else {
                    [u[0] * k[0], u[1] * k[1], u[2] * k[2]]
                })
            };
        }
        P::Rotate => out.box_style.fx_mut().rotate = compose_rotate(ub.fx.rotate, kb.fx.rotate),
        P::TransformOrigin => {
            out.box_style.fx_mut().transform_origin = TransformOrigin {
                x: add_lp(&ub.fx.transform_origin.x, &kb.fx.transform_origin.x, false),
                y: add_lp(&ub.fx.transform_origin.y, &kb.fx.transform_origin.y, false),
            };
            let zu = ub.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let zk = kb.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let z = zu + zk;
            if z != 0.0 || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).transform_origin_z = z;
            }
        }
        P::PerspectiveOrigin => Blend::Add.perspective_origin(ub, kb, &mut out.box_style),
        P::ObjectPosition => {
            out.box_style.misc_mut().object_position = ObjectPosition {
                x: add_lp(&ub.misc.object_position.x, &kb.misc.object_position.x, false),
                y: add_lp(&ub.misc.object_position.y, &kb.misc.object_position.y, false),
            };
        }
        P::BackgroundPositionX | P::BackgroundPositionY => {
            Blend::Add.bg_axis(ub, kb, &mut out.box_style, prop == P::BackgroundPositionY);
        }
        P::BackgroundSize => {
            out.box_style.paint_mut().background_sizes = Blend::Add.bg_sizes(&ub.paint.background_sizes, &kb.paint.background_sizes).into();
        }
        P::BoxShadow => {
            let mut list = ub.paint.box_shadow.clone();
            list.extend_from_slice(&kb.paint.box_shadow);
            out.box_style.paint_mut().box_shadow = list;
        }
        P::Filter | P::BackdropFilter => {
            let a = FilterList::get(ub, prop);
            let b = FilterList::get(kb, prop);
            // URLs prevent accumulation. Addition concatenates both the CSS
            // representation and the paintable operations on either side.
            if op == CompositeOp::Accumulate {
                if a.css.is_some() || b.css.is_some() { return out; }
                if !a.list.is_empty() && !b.list.is_empty() {
                    Blend::Add.filter_list(a, b, &mut out.box_style, prop);
                    return out;
                }
            }
            let css = (a.css.is_some() || b.css.is_some()).then(|| {
                let css = |style| makepad_web_css::serialize_computed_property(style, None, None, Default::default(), prop.name());
                [css(underlying), css(kf)].into_iter().filter(|s| s != "none").collect::<Vec<_>>().join(" ")
            });
            FilterList::store(&mut out.box_style, prop, [a.list, b.list].concat(), css);
        }
        P::AspectRatio => {
            if ub.limits.aspect_ratio.auto == kb.limits.aspect_ratio.auto {
                if let (Some((w1, h1)), Some((w2, h2))) = (ub.limits.aspect_ratio.ratio, kb.limits.aspect_ratio.ratio) {
                    let (r1, r2) = (w1 / h1, w2 / h2);
                    if r1.is_finite() && r1 > 0.0 && r2.is_finite() && r2 > 0.0 {
                        out.box_style.limits_mut().aspect_ratio = AspectRatio { auto: ub.limits.aspect_ratio.auto, ratio: Some((r1 * r2, 1.0)) };
                    }
                }
            }
        }
        P::GridTemplateColumns => out.box_style.grid_mut().grid_template_columns = Blend::Add.grid_tracks(&ub.grid.grid_template_columns, &kb.grid.grid_template_columns),
        P::GridTemplateRows => out.box_style.grid_mut().grid_template_rows = Blend::Add.grid_tracks(&ub.grid.grid_template_rows, &kb.grid.grid_template_rows),
        P::Clip => {
            if let (Some(u), Some(k)) = (ub.fx.clip, kb.fx.clip) {
                if (0..4).all(|i| u[i].is_some() == k[i].is_some()) {
                    out.box_style.fx_mut().clip = Some(std::array::from_fn(|i| match (u[i], k[i]) {
                        (Some(x), Some(y)) => Some(x + y),
                        _ => None,
                    }));
                }
            }
        }
        P::CaretColor | P::AccentColor => {
            let inh = Arc::make_mut(&mut out.inherited);
            if prop == P::CaretColor {
                if let (Some(u), Some(k)) = (ui.caret_color, ki.caret_color) { inh.caret_color = Some(add_color(u, k)); }
            } else if let (Some(u), Some(k)) = (ui.accent_color, ki.accent_color) {
                inh.accent_color = Some(add_color(u, k));
            }
        }
        P::TextShadow => {
            let resolve = |list: &[makepad_web_css::TextShadow], current| list.iter()
                .map(|s| makepad_web_css::TextShadow { color: Some(s.color.unwrap_or(current)), ..*s }).collect::<Vec<_>>();
            let (u, k) = (resolve(&ui.text_shadow, ui.color), resolve(&ki.text_shadow, ki.color));
            let list = if op == CompositeOp::Accumulate && u.len() == k.len() {
                u.iter().zip(&k).map(|(x, y)| makepad_web_css::TextShadow {
                    x: x.x + y.x, y: x.y + y.y, blur: (x.blur + y.blur).max(0.0),
                    color: Some(add_color(x.color.unwrap_or(Color::TRANSPARENT), y.color.unwrap_or(Color::TRANSPARENT))),
                }).collect()
            } else {
                u.into_iter().chain(k).collect::<Vec<_>>()
            };
            Arc::make_mut(&mut out.inherited).text_shadow = list.into();
        }
        P::OutlineWidth => out.box_style.paint_mut().outline_width = (ub.paint.outline_width + kb.paint.outline_width).max(0.0),
        P::OutlineColor => out.box_style.paint_mut().outline_color = add_color(ub.paint.outline_color, kb.paint.outline_color),
        // The `inset` keyword does not add: the keyframe value replaces it.
        P::OutlineOffset if [ub, kb].iter().all(|s| s.ext.as_ref().and_then(|e| e.extra(prop)).is_none()) =>
            out.box_style.paint_mut().outline_offset = ub.paint.outline_offset + kb.paint.outline_offset,
        // `none` does not add: the keyframe value replaces it.
        P::Perspective => {
            if let (Some(u), Some(k)) = (ub.perspective(), kb.perspective()) {
                out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(format!("{}px", u + k)));
            }
        }
        P::MaskBorderSlice | P::MaskBorderWidth | P::MaskBorderOutset => {
            if let Some(css) = makepad_web_css::mask_border_add(prop, underlying, kf) {
                makepad_web_css::set_mask_border(&mut out.box_style, prop, css);
            }
        }
        _ if crate::anim_extra::adds_ext_value(prop) => {
            if let Some(css) = crate::anim_extra::add_ext_value(prop, underlying, kf) {
                crate::anim_extra::store_ext_value(&mut out, prop, css);
            }
        }
        _ => {}
    }
    out
}
