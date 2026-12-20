#![forbid(unsafe_code)]
//! What a style change costs: [`RestyleDamage`] between two computed styles of
//! one element.
//!
//! The reset groups of [`BoxStyle`] and the inherited and custom-property
//! `Arc`s are compared by pointer first, so an unchanged group costs O(1).
//! Inside a changed group each property is classified once.
//!
//! The paint-side bits (`REPAINT`, `REBUILD_DISPLAY_ITEMS`, `RECALC_OVERFLOW`,
//! `COMPOSITE_*`) go only to the properties an in-place paint update can apply
//! from the computed style: colours, outlines, shadows, decorations, opacity on
//! one side of 1, a transform that stays a transform, a gradient background, a
//! filter that stays a filter. Every other change carries a layout bit
//! (`RELAYOUT_*`, `REBUILD_BOX`) or `STACKING`, since the layout pass is what
//! rebuilds the laid-out tree those properties are read from.

use crate::layout_props::BorderCollapse;
use crate::style::*;
use crate::style_ext::{InheritedExt, StyleExt};
use crate::style_groups::{group_eq, opt_arc_eq};
use std::ops::{BitAnd, BitAndAssign, BitOrAssign};
use std::sync::Arc;

/// Shared operations on the bit masks for damage, invalidation reach and pseudo-class state.
macro_rules! mask_ops {
    ($mask:ty) => {
        impl $mask {
            #[inline]
            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }

            /// True when every bit of `other` is set.
            #[inline]
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }
        }

        impl std::ops::BitOr for $mask {
            type Output = Self;
            #[inline]
            fn bitor(self, rhs: Self) -> Self {
                Self(self.0 | rhs.0)
            }
        }
    };
}
pub(crate) use mask_ops;

/// Bit set of the work a style change needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RestyleDamage(pub u16);

mask_ops!(RestyleDamage);

impl RestyleDamage {
    /// Draw the box again with its new colours.
    pub const REPAINT: Self = Self(1 << 0);
    /// The box's display items change in kind or count.
    pub const REBUILD_DISPLAY_ITEMS: Self = Self(1 << 1);
    /// The painted bounds (ink overflow) may move.
    pub const RECALC_OVERFLOW: Self = Self(1 << 2);
    /// The box starts or stops being a stacking context, or moves between them.
    pub const STACKING: Self = Self(1 << 3);
    /// A transform that stays a transform changes: the compositor can apply it.
    pub const COMPOSITE_TRANSFORM: Self = Self(1 << 4);
    /// Opacity changes on one side of 1: the compositor can apply it.
    pub const COMPOSITE_OPACITY: Self = Self(1 << 5);
    /// The box's own geometry may change.
    pub const RELAYOUT_SELF: Self = Self(1 << 6);
    /// The descendants lay out again whatever the box's size.
    pub const RELAYOUT_SUBTREE: Self = Self(1 << 7);
    /// The box tree changes: boxes come, go or change kind.
    pub const REBUILD_BOX: Self = Self(1 << 8);

    /// Any of these needs the layout pass.
    pub const RELAYOUT: Self = Self(Self::RELAYOUT_SELF.0 | Self::RELAYOUT_SUBTREE.0 | Self::REBUILD_BOX.0);

    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// True when any bit of `other` is set.
    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// True when the in-place paint path can apply the change: nothing needs
    /// layout and no stacking context comes or goes.
    #[inline]
    pub const fn is_paint_only(self) -> bool {
        !self.intersects(Self(Self::RELAYOUT.0 | Self::STACKING.0))
    }
}

impl BitOrAssign for RestyleDamage {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for RestyleDamage {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for RestyleDamage {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

type D = RestyleDamage;

/// The properties a `@keyframes` or transition sample may change in place:
/// their colour and importance entries in `StyleExt` repaint only.
pub fn is_paint_only_anim_prop(prop: PropId) -> bool {
    matches!(
        prop,
        PropId::Color | PropId::BackgroundColor | PropId::BorderTopColor | PropId::BorderRightColor
            | PropId::BorderBottomColor | PropId::BorderLeftColor | PropId::OutlineColor | PropId::BoxShadow
            | PropId::TextDecorationColor | PropId::TextDecorationLine | PropId::TextDecorationStyle
            | PropId::CaretColor | PropId::AccentColor | PropId::Cursor | PropId::Opacity | PropId::Transform
    )
}

/// The properties whose `!important` bit alone repaints only.
pub const PAINT_ONLY_IMPORTANT_PROPS: [PropId; 19] = [
    PropId::Color, PropId::BackgroundColor, PropId::BorderTopColor, PropId::BorderRightColor,
    PropId::BorderBottomColor, PropId::BorderLeftColor, PropId::OutlineColor, PropId::OutlineWidth,
    PropId::OutlineStyle, PropId::OutlineOffset, PropId::BoxShadow, PropId::TextDecorationColor,
    PropId::TextDecorationLine, PropId::TextDecorationStyle, PropId::CaretColor, PropId::AccentColor,
    PropId::Cursor, PropId::Opacity, PropId::Transform,
];

/// `ext` without its paint-only colour and importance entries; `None` when nothing else is left.
pub fn ext_without_paint(ext: Option<&StyleExt>) -> Option<StyleExt> {
    let mut ext = ext?.clone();
    ext.computed_colors.retain(|(p, _)| !is_paint_only_anim_prop(*p));
    ext.deferred_colors.retain(|(p, _)| !is_paint_only_anim_prop(*p));
    for p in PAINT_ONLY_IMPORTANT_PROPS {
        ext.clear_important(p);
    }
    (ext != StyleExt::default()).then_some(ext)
}

/// True when `bs` is a stacking context for a reason other than `opacity`.
pub fn has_non_opacity_stacking_context(bs: &BoxStyle) -> bool {
    (bs.position != Position::Static && (bs.pos.z_index.is_some() || bs.will_change_any(&["z-index"])))
        || matches!(bs.position, Position::Fixed | Position::Sticky)
        || bs.has_transform()
        || !bs.fx.filter.is_empty()
        || !bs.fx.backdrop_filter.is_empty()
        || bs.fx.mask.is_some()
        || bs.fx.clip_path != ClipPath::None
        || bs.fx.mix_blend_mode != makepad_web_types::BlendMode::Normal
        || bs.fx.isolation == Isolation::Isolate
        || bs.will_change(false)
        || bs.has_perspective()
        || bs.has_paint_containment()
        || bs.has_layout_containment()
}

fn is_table_part(display: Display) -> bool {
    matches!(
        display,
        Display::Table | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup
            | Display::TableFooterGroup | Display::TableRow | Display::TableColumnGroup
            | Display::TableColumn | Display::TableCell
    )
}

fn gradient_only(images: &[BackgroundImage]) -> bool {
    images.iter().all(|img| !matches!(img, BackgroundImage::Url(_)))
}

fn when(changed: bool, damage: D) -> D {
    if changed { damage } else { D::empty() }
}

impl ComputedStyle {
    /// The work needed to go from `self` to `new`. Empty when the two are equal.
    pub fn restyle_damage(&self, new: &ComputedStyle) -> RestyleDamage {
        let mut d = D::empty();
        if !Arc::ptr_eq(&self.inherited, &new.inherited) {
            d |= inherited_damage(&self.inherited, &new.inherited);
        }
        if !group_eq(&self.custom_properties, &new.custom_properties) {
            // Their uses are already substituted into the values compared below.
            d |= D::REPAINT;
        }
        d | box_damage(&self.box_style, &new.box_style, self.inherited.border_collapse)
    }
}

/// `color`, `cursor`, `accent-color`, the serialized colour and the underline offset (its used
/// value is in the paint group) repaint; the rest lays out.
fn inherited_damage(a: &InheritedStyle, b: &InheritedStyle) -> D {
    let paint_ext = |s: &InheritedStyle| s.ext.as_ref().map_or((None, None), |e| (e.color_css.clone(), e.underline_offset.clone()));
    let paint_same = a.color == b.color && a.cursor == b.cursor && a.accent_color == b.accent_color
        && paint_ext(a) == paint_ext(b);
    if paint_same {
        return when(a != b, D::RELAYOUT_SUBTREE);
    }
    let mut masked = a.clone();
    masked.color = b.color;
    masked.cursor = b.cursor;
    masked.accent_color = b.accent_color;
    let paint = paint_ext(b);
    if paint_ext(&masked) != paint {
        let ext = Arc::make_mut(masked.ext.get_or_insert_with(Default::default));
        (ext.color_css, ext.underline_offset) = paint;
        if *ext == InheritedExt::default() {
            masked.ext = None;
        }
    }
    D::REPAINT | when(masked != *b, D::RELAYOUT_SUBTREE)
}

fn box_damage(a: &BoxStyle, b: &BoxStyle, border_collapse: BorderCollapse) -> D {
    let mut d = D::empty();
    let structural = D::REBUILD_BOX | D::RELAYOUT_SUBTREE | D::STACKING | D::REBUILD_DISPLAY_ITEMS;
    d |= when(a.display != b.display || a.position != b.position, structural);
    d |= when(a.float != b.float, D::REBUILD_BOX | D::RELAYOUT_SUBTREE);
    d |= when(a.clear != b.clear, D::RELAYOUT_SELF);
    if a.overflow_x != b.overflow_x || a.overflow_y != b.overflow_y {
        d |= if a.is_scroll_container() != b.is_scroll_container() {
            D::REBUILD_BOX | D::RELAYOUT_SUBTREE | D::STACKING | D::REBUILD_DISPLAY_ITEMS
        } else {
            D::RELAYOUT_SELF | D::REBUILD_DISPLAY_ITEMS | D::RECALC_OVERFLOW
        };
    }
    d |= when(
        a.flex_direction != b.flex_direction || a.flex_wrap != b.flex_wrap || a.justify_content != b.justify_content
            || a.justify_content_stretch != b.justify_content_stretch || a.align_items != b.align_items
            || a.align_content != b.align_content || a.inherits_font_size != b.inherits_font_size,
        D::RELAYOUT_SUBTREE,
    );
    d |= when(a.blockify_children != b.blockify_children, D::REBUILD_BOX | D::RELAYOUT_SUBTREE);
    d |= when(a.align_self != b.align_self, D::RELAYOUT_SELF);
    d |= when(a.width != b.width || a.height != b.height, D::RELAYOUT_SELF | D::RELAYOUT_SUBTREE);
    d |= when(a.margin != b.margin || a.padding != b.padding || a.border_width != b.border_width, D::RELAYOUT_SELF);
    d |= when(a.inherits_color != b.inherits_color, D::REPAINT);
    d |= when(!opt_arc_eq(&a.first_letter, &b.first_letter), D::REBUILD_BOX | D::RELAYOUT_SUBTREE);
    // A changed animation list samples new values later; the values now are compared here.
    d |= when(!opt_arc_eq(&a.anim, &b.anim), D::REPAINT);
    if a.ext != b.ext {
        let (ea, eb) = (ext_without_paint(a.ext.as_deref()), ext_without_paint(b.ext.as_deref()));
        d |= if ea == eb { D::REPAINT } else { structural };
    }
    if !Arc::ptr_eq(&a.limits, &b.limits) && a.limits != b.limits {
        let gaps = a.limits.row_gap != b.limits.row_gap || a.limits.column_gap != b.limits.column_gap
            || a.limits.row_gap_normal != b.limits.row_gap_normal || a.limits.column_gap_normal != b.limits.column_gap_normal;
        d |= D::RELAYOUT_SELF | when(gaps, D::RELAYOUT_SUBTREE);
    }
    if !Arc::ptr_eq(&a.pos, &b.pos) {
        let (p, q) = (&*a.pos, &*b.pos);
        d |= when(p.z_index != q.z_index, D::STACKING | D::REBUILD_DISPLAY_ITEMS);
        d |= when(p.order != q.order, D::RELAYOUT_SUBTREE | D::REBUILD_DISPLAY_ITEMS);
        d |= when(p.inset != q.inset || p.orig_display_inline != q.orig_display_inline, D::RELAYOUT_SELF);
    }
    if !Arc::ptr_eq(&a.grid, &b.grid) && a.grid != b.grid {
        d |= D::RELAYOUT_SELF | D::RELAYOUT_SUBTREE;
    }
    if !Arc::ptr_eq(&a.misc, &b.misc) {
        d |= misc_damage(&a.misc, &b.misc);
    }
    if !Arc::ptr_eq(&a.paint, &b.paint) {
        d |= paint_damage(a, b, border_collapse);
    }
    if !Arc::ptr_eq(&a.fx, &b.fx) {
        d |= fx_damage(a, b);
    }
    d
}

fn misc_damage(p: &MiscGroup, q: &MiscGroup) -> D {
    let MiscGroup {
        table_layout, vertical_align, content, counter_reset, counter_increment, counter_set, line_clamp,
        std_line_clamp, std_line_clamp_auto, box_orient_vertical, legacy_box, object_fit, object_position, text_overflow,
    } = p;
    let mut d = when(
        *content != q.content || *counter_reset != q.counter_reset || *counter_increment != q.counter_increment
            || *counter_set != q.counter_set,
        D::REBUILD_BOX | D::RELAYOUT_SUBTREE,
    );
    d |= when(
        *table_layout != q.table_layout || *line_clamp != q.line_clamp || *std_line_clamp != q.std_line_clamp
            || *std_line_clamp_auto != q.std_line_clamp_auto
            || *box_orient_vertical != q.box_orient_vertical || *legacy_box != q.legacy_box
            || *text_overflow != q.text_overflow,
        D::RELAYOUT_SUBTREE,
    );
    d | when(
        *vertical_align != q.vertical_align || *object_fit != q.object_fit || *object_position != q.object_position,
        D::RELAYOUT_SELF,
    )
}

fn paint_damage(a: &BoxStyle, b: &BoxStyle, border_collapse: BorderCollapse) -> D {
    let (p, q) = (&*a.paint, &*b.paint);
    let PaintGroup {
        background_color, background_images, background_pictures, background_sizes, background_positions,
        background_repeats, background_origins, background_clips, border_width_computed, border_style,
        border_color, border_color_current, border_radius, outline_width, outline_width_computed, outline_style,
        outline_auto, outline_color, outline_color_current, outline_offset, box_shadow, text_decoration_line, text_decoration_color,
        text_decoration_style, text_decoration_thickness, text_underline_offset, author_face, appearance_none,
    } = p;
    let mut d = when(
        *outline_color != q.outline_color
            || *text_decoration_color != q.text_decoration_color || *text_decoration_style != q.text_decoration_style,
        D::REPAINT,
    );
    if *background_color != q.background_color {
        let presence = (background_color.a == 0) != (q.background_color.a == 0);
        d |= D::REPAINT | when(presence, D::REBUILD_DISPLAY_ITEMS);
    }
    if *outline_color != q.outline_color
        && (outline_color.a == 0) != (q.outline_color.a == 0)
        && (*outline_width > 0.0 || *outline_auto || q.outline_width > 0.0 || q.outline_auto)
    {
        d |= D::REBUILD_DISPLAY_ITEMS | D::RECALC_OVERFLOW;
    }
    d |= when(*author_face != q.author_face, D::REPAINT | D::REBUILD_DISPLAY_ITEMS);
    // A decoration's lines, thickness and offset are drawn from the text runs' copy, which a
    // paint patch recomputes; they reach the ink overflow, not the boxes.
    d |= when(
        *text_decoration_line != q.text_decoration_line || *text_decoration_thickness != q.text_decoration_thickness
            || *text_underline_offset != q.text_underline_offset,
        D::REPAINT | D::REBUILD_DISPLAY_ITEMS | D::RECALC_OVERFLOW,
    );
    d |= when(
        *outline_width != q.outline_width || *outline_style != q.outline_style || *outline_auto != q.outline_auto
            || *outline_offset != q.outline_offset || *box_shadow != q.box_shadow,
        D::REPAINT | D::REBUILD_DISPLAY_ITEMS | D::RECALC_OVERFLOW,
    );
    if *border_color != q.border_color {
        // Collapsed table borders are resolved on the owning `<table>` (CSS 2.1 §17.6.2).
        // Non-table parts can locally compute `border-collapse: separate` inside a collapsed
        // table, so conservatively relayout their subtree unless it is a separate `<table>`.
        let may_collapse = is_table_part(a.display)
            && (!matches!(a.display, Display::Table | Display::InlineTable) || border_collapse == BorderCollapse::Collapse);
        if may_collapse {
            d |= D::RELAYOUT_SUBTREE;
        } else {
            let presence = (0..4).any(|i| (border_color[i].a == 0) != (q.border_color[i].a == 0));
            d |= D::REPAINT | when(presence, D::REBUILD_DISPLAY_ITEMS);
        }
    }
    if *background_images != q.background_images {
        // A `url()` layer is fetched and decoded for layout's copy of the style.
        let fixed = a.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundAttachment)).is_some_and(|v| v.contains("fixed"));
        d |= if gradient_only(background_images) && gradient_only(&q.background_images)
            && (!fixed || a.has_background_image() == b.has_background_image())
        {
            D::REPAINT | D::REBUILD_DISPLAY_ITEMS
        } else {
            D::RELAYOUT_SELF
        };
    }
    if *background_sizes != q.background_sizes {
        d |= if a.has_background_image() || b.has_background_image() { D::RELAYOUT_SELF } else { D::REPAINT };
    }
    d | when(
        *background_pictures != q.background_pictures || *background_positions != q.background_positions
            || *background_repeats != q.background_repeats || *background_origins != q.background_origins
            || *background_clips != q.background_clips || *border_width_computed != q.border_width_computed
            || *border_style != q.border_style || *border_color_current != q.border_color_current
            || *outline_color_current != q.outline_color_current
            || *border_radius != q.border_radius || *outline_width_computed != q.outline_width_computed
            || *appearance_none != q.appearance_none,
        D::RELAYOUT_SELF | D::REPAINT,
    )
}

/// True when `bs`'s transform is applied in a flat (2D) rendering context.
fn flat_transform(bs: &BoxStyle) -> bool {
    bs.has_transform() && !bs.transform_style_preserve_3d()
}

/// True when `bs` without its transform still forms a stacking context and contains its
/// absolutely positioned and fixed descendants, so gaining or losing a transform moves neither.
fn contexts_without_transform(bs: &BoxStyle) -> bool {
    let mut flat = bs.clone();
    let f = flat.fx_mut();
    (f.transform, f.translate, f.rotate, f.scale) = (Vec::new(), None, None, None);
    !bs.transform_style_preserve_3d() && (has_non_opacity_stacking_context(&flat) || flat.opacity_stacks())
        && flat.position != Position::Static && flat.establishes_abs_cb()
}

fn fx_damage(a: &BoxStyle, b: &BoxStyle) -> D {
    let (p, q) = (&*a.fx, &*b.fx);
    let EffectsGroup {
        opacity, animated_opacity, transform, transform_origin, translate, rotate, scale, backface_hidden, filter, backdrop_filter,
        mix_blend_mode, isolation, clip_path, clip, mask, will_change, container_type, container_names, container_font,
        scroll_state_container, anchored_container, scroll_state,
    } = p;
    let mut d = D::empty();
    if *opacity != q.opacity || *animated_opacity != q.animated_opacity {
        let crosses = a.opacity_stacks() != b.opacity_stacks();
        // A non-atomic inline box is no stacking context (a transform does not apply to it):
        // crossing 1 moves it into or out of its own paint group.
        let already_stacking = has_non_opacity_stacking_context(a) && has_non_opacity_stacking_context(b)
            && !a.transform_style_preserve_3d() && !b.transform_style_preserve_3d() && a.display != Display::Inline;
        d |= D::REPAINT;
        if crosses {
            d |= D::REBUILD_DISPLAY_ITEMS;
            if already_stacking {
                d |= D::COMPOSITE_OPACITY;
            } else {
                d |= D::STACKING;
            }
            if a.display == Display::Inline {
                // Non-atomic inline block-in-inline wrappers check `opacity < 1` and
                // exclude `transform` (`layout::box_tree`).
                let ib_wrap = |bs: &BoxStyle| matches!(bs.position, Position::Relative | Position::Sticky)
                    || bs.pos.z_index.is_some()
                    || !bs.fx.filter.is_empty()
                    || bs.fx.isolation == Isolation::Isolate;
                if !(ib_wrap(a) && ib_wrap(b)) {
                    d |= D::REBUILD_BOX | D::STACKING;
                }
            }
        } else {
            d |= D::COMPOSITE_OPACITY;
        }
    }
    if *transform != q.transform || *transform_origin != q.transform_origin || *translate != q.translate
        || *rotate != q.rotate || *scale != q.scale
    {
        d |= if (flat_transform(a) && flat_transform(b)) || (contexts_without_transform(a) && contexts_without_transform(b)) {
            D::COMPOSITE_TRANSFORM | D::RECALC_OVERFLOW | D::REPAINT
        } else if a.has_transform() || b.has_transform() {
            // Gaining or losing a transform makes a stacking context and a containing block.
            D::STACKING | D::REBUILD_DISPLAY_ITEMS | D::RELAYOUT_SUBTREE | D::RECALC_OVERFLOW
        } else {
            D::REPAINT
        };
    }
    if *filter != q.filter {
        let urls = a.ext.as_ref().and_then(|e| e.filter_css.as_ref()).is_some()
            || b.ext.as_ref().and_then(|e| e.filter_css.as_ref()).is_some();
        d |= if filter.is_empty() != q.filter.is_empty() {
            D::STACKING | D::REBUILD_DISPLAY_ITEMS | D::RELAYOUT_SUBTREE | D::RECALC_OVERFLOW
        } else if urls {
            D::RELAYOUT_SELF | D::REPAINT | D::RECALC_OVERFLOW
        } else {
            D::REPAINT | D::REBUILD_DISPLAY_ITEMS | D::RECALC_OVERFLOW
        };
    }
    if *backdrop_filter != q.backdrop_filter {
        d |= if backdrop_filter.is_empty() != q.backdrop_filter.is_empty() {
            D::STACKING | D::REBUILD_DISPLAY_ITEMS | D::RELAYOUT_SUBTREE
        } else {
            D::RELAYOUT_SELF | D::REPAINT
        };
    }
    d |= when(
        *mix_blend_mode != q.mix_blend_mode || *isolation != q.isolation || *clip_path != q.clip_path
            || *mask != q.mask,
        D::STACKING | D::REBUILD_DISPLAY_ITEMS | D::RECALC_OVERFLOW,
    );
    d |= when(*mask != q.mask || *clip != q.clip || *backface_hidden != q.backface_hidden, D::RELAYOUT_SELF | D::REPAINT);
    d |= when(*will_change != q.will_change, D::STACKING | D::RELAYOUT_SUBTREE);
    // A new state restyles the container's descendants; its own box is unchanged.
    d |= when(*scroll_state != q.scroll_state, D::REPAINT);
    d |= when(*container_font != q.container_font, D::RELAYOUT_SUBTREE);
    d | when(
        *container_type != q.container_type || *container_names != q.container_names
            || *scroll_state_container != q.scroll_state_container || *anchored_container != q.anchored_container,
        D::REBUILD_BOX | D::RELAYOUT_SUBTREE,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LengthPercentage, TransformOp};
    use makepad_web_types::Color;

    fn has(d: D, bits: D) -> bool {
        d.contains(bits)
    }

    #[test]
    fn restyle_damage_classifies_transform_opacity_paint_and_layout_via_ptr_eq() {
        let base = ComputedStyle::default();
        assert_eq!(base.restyle_damage(&base.clone()), D::empty(), "a clone is undamaged");
        assert_eq!(base.restyle_damage(&ComputedStyle::default()), D::empty(), "two defaults share every group");

        let layout_or_box = D::RELAYOUT_SELF | D::RELAYOUT_SUBTREE | D::REBUILD_BOX;
        let mut moved = base.clone();
        moved.box_style.fx_mut().transform = vec![TransformOp::Rotate(0.5)];
        let mut turned = moved.clone();
        turned.box_style.fx_mut().transform = vec![TransformOp::Rotate(1.0)];
        let d = moved.restyle_damage(&turned);
        assert!(has(d, D::COMPOSITE_TRANSFORM) && !d.intersects(layout_or_box | D::STACKING), "{d:?}");
        let d = base.restyle_damage(&moved);
        assert!(has(d, D::STACKING) && !d.contains(D::COMPOSITE_TRANSFORM), "gaining a transform: {d:?}");
        let mut slid = moved.clone();
        slid.box_style.fx_mut().translate = Some((LengthPercentage::Px(4.0), LengthPercentage::ZERO, 0.0));
        assert!(has(moved.restyle_damage(&slid), D::COMPOSITE_TRANSFORM), "an individual transform composites");
        let mut lone = base.clone();
        lone.box_style.fx_mut().translate = Some((LengthPercentage::Px(4.0), LengthPercentage::ZERO, 0.0));
        assert!(has_non_opacity_stacking_context(&lone.box_style), "`translate` alone makes a stacking context");

        // Already a stacking context and the containing block of its out-of-flow descendants:
        // gaining or losing a transform moves neither.
        let mut held = base.clone();
        held.box_style.position = Position::Relative;
        held.box_style.pos_mut().z_index = Some(1);
        held.box_style.fx_mut().filter = vec![crate::effects::Filter::Blur(1.0)];
        let mut held_moved = held.clone();
        held_moved.box_style.fx_mut().transform = vec![TransformOp::Rotate(0.5)];
        for d in [held.restyle_damage(&held_moved), held_moved.restyle_damage(&held)] {
            assert!(has(d, D::COMPOSITE_TRANSFORM) && d.is_paint_only(), "{d:?}");
        }
        let mut stacked = base.clone();
        stacked.box_style.position = Position::Relative;
        stacked.box_style.pos_mut().z_index = Some(1);
        let mut stacked_moved = stacked.clone();
        stacked_moved.box_style.fx_mut().transform = vec![TransformOp::Rotate(0.5)];
        assert!(!stacked.restyle_damage(&stacked_moved).is_paint_only(), "a transform also makes a fixed containing block");

        // A relative inline groups its sticky children by opacity alone, whatever its `translate`.
        let mut inline = base.clone();
        inline.box_style.display = Display::Inline;
        inline.box_style.position = Position::Relative;
        inline.box_style.fx_mut().translate = Some((LengthPercentage::ZERO, LengthPercentage::ZERO, 0.0));
        let mut inline_faded = inline.clone();
        inline_faded.box_style.fx_mut().opacity = 0.5;
        assert!(has(inline.restyle_damage(&inline_faded), D::STACKING), "an inline's opacity crossing restacks");

        let mut faded = base.clone();
        faded.box_style.fx_mut().opacity = 0.5;
        let mut fainter = faded.clone();
        fainter.box_style.fx_mut().opacity = 0.25;
        let d = faded.restyle_damage(&fainter);
        assert!(has(d, D::COMPOSITE_OPACITY) && !d.intersects(layout_or_box | D::STACKING), "{d:?}");
        assert!(d.is_paint_only());
        let d = base.restyle_damage(&faded);
        assert!(has(d, D::STACKING) && !d.is_paint_only(), "opacity crossing 1: {d:?}");
        assert!(has(faded.restyle_damage(&base), D::STACKING), "and back");

        let mut tinted = base.clone();
        tinted.box_style.paint_mut().background_color = Color::rgb(0, 0, 255);
        Arc::make_mut(&mut tinted.inherited).color = Color::rgb(255, 0, 0);
        let d = base.restyle_damage(&tinted);
        assert!(has(d, D::REPAINT) && !d.intersects(layout_or_box) && d.is_paint_only(), "{d:?}");

        let mut wide = base.clone();
        wide.box_style.width = crate::LengthOrAuto::px(100.0);
        assert!(base.restyle_damage(&wide).intersects(D::RELAYOUT_SELF | D::RELAYOUT_SUBTREE));
        let mut shown = base.clone();
        shown.box_style.display = Display::Block;
        assert!(has(base.restyle_damage(&shown), D::REBUILD_BOX));
        let mut animated = shown.clone();
        animated.box_style.fx_mut().animated_opacity = true;
        assert!(has(shown.restyle_damage(&animated), D::STACKING));
        let mut halfway = animated.clone();
        halfway.box_style.fx_mut().opacity = 0.5;
        assert!(animated.restyle_damage(&halfway).is_paint_only());

        // An unchanged group is skipped by pointer; a changed one is compared field by field.
        let mut same_values = base.clone();
        same_values.box_style.paint_mut().background_color = Color::TRANSPARENT;
        assert!(!Arc::ptr_eq(&same_values.box_style.paint, &base.box_style.paint));
        assert_eq!(base.restyle_damage(&same_values), D::empty(), "equal values in a copied group");

        let mut ops = D::REPAINT | D::STACKING;
        assert!(ops.contains(D::REPAINT) && ops.intersects(D::STACKING | D::REBUILD_BOX) && !ops.contains(D::REBUILD_BOX));
        ops.remove(D::STACKING);
        ops |= D::RECALC_OVERFLOW;
        assert_eq!(ops & D::RECALC_OVERFLOW, D::RECALC_OVERFLOW);
        assert_eq!(ops, D::REPAINT | D::RECALC_OVERFLOW);

        // Astra-audit soundness checks: outline alpha visibility, inline opacity crossing 1,
        // flex/grid `order`, and table-part collapsed border colors.
        let mut out_trans = base.clone();
        out_trans.box_style.paint_mut().outline_width = 2.0;
        out_trans.box_style.paint_mut().outline_style = makepad_web_types::BorderStyle::Solid;
        out_trans.box_style.paint_mut().outline_color = Color::rgba(0, 0, 0, 0);
        let mut out_vis = out_trans.clone();
        out_vis.box_style.paint_mut().outline_color = Color::rgb(255, 0, 0);
        assert!(has(out_trans.restyle_damage(&out_vis), D::RECALC_OVERFLOW | D::REBUILD_DISPLAY_ITEMS | D::REPAINT));

        // A decoration's thickness and offset reach its ink, not the boxes.
        let mut thick = base.clone();
        thick.box_style.paint_mut().text_decoration_thickness = Some(LengthPercentage::Px(2.0));
        thick.box_style.paint_mut().text_underline_offset = Some(3.0);
        let d = base.restyle_damage(&thick);
        assert!(has(d, D::RECALC_OVERFLOW | D::REBUILD_DISPLAY_ITEMS | D::REPAINT) && d.is_paint_only(), "{d:?}");
        // The offset is inherited: both ways only its ink changes, and a layout change beside it still lays out.
        let mut offset = base.clone();
        InheritedStyle::set_underline_offset(&mut offset.inherited, Some(LengthPercentage::Px(3.0)));
        assert!(base.restyle_damage(&offset).is_paint_only() && offset.restyle_damage(&base).is_paint_only());
        assert!(has(base.restyle_damage(&offset), D::REPAINT));
        Arc::make_mut(&mut offset.inherited).font_size += 1.0;
        assert!(has(base.restyle_damage(&offset), D::RELAYOUT_SUBTREE));

        let d_fade = base.restyle_damage(&faded);
        assert!(has(d_fade, D::REBUILD_BOX | D::STACKING) && !d_fade.contains(D::COMPOSITE_OPACITY));

        let mut reordered = base.clone();
        reordered.box_style.pos_mut().order = 2;
        assert!(has(base.restyle_damage(&reordered), D::RELAYOUT_SUBTREE | D::REBUILD_DISPLAY_ITEMS));

        let mut td_a = base.clone();
        td_a.box_style.display = Display::TableCell;
        let mut td_b = td_a.clone();
        td_b.box_style.paint_mut().border_color = [Color::rgb(0, 0, 255); 4];
        assert!(has(td_a.restyle_damage(&td_b), D::RELAYOUT_SUBTREE));
    }
}
