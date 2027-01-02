#![forbid(unsafe_code)]
//! Patching the laid-out tree for style changes that only repaint.
//!
//! [`crate::style_restyle::recompute_subtrees`] says whether a restyle changed only paint
//! (colours, decorations, cursor, opacity).
//! [`commit_paint_only_updates`] then patches `WebHost::styles` and the
//! `PaintableTree` in place, dropping the paint index when stacking changes.
//!
//! Cost: a patch is O(patched boxes + the lines of their blocks).

use crate::js_host::WebHost;
use crate::transform_patch::{copy_transform_props, refold_overflow_up, transform_overflow, transform_props_differ, TransformOverflow};
use crate::tree_build::{layout_id, Styles};
pub(crate) use crate::tree_build::prune_cached_styles;
use makepad_web_css::restyle_damage::PAINT_ONLY_IMPORTANT_PROPS;
use makepad_web_css::style_ext::{InheritedExt, StyleExt};
use makepad_web_css::{BackgroundImage, BoxStyle, ComputedStyle, Display, Float, Position, PropId};
use makepad_web_dom::{Dom, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree, TextFragment};
use makepad_web_types::TextDecoration;
use std::collections::HashSet;
use std::sync::Arc;

/// Keep a dropdown-sized patch incremental even in a small document.
pub(crate) fn patch_budget(styles: &Styles) -> usize {
    (styles.elements.len() / 2).max(512)
}

pub(crate) struct NodeStyleUpdate {
    pub node: NodeId,
    pub paint_idx: Option<usize>,
    pub old_style: ComputedStyle,
    pub new_style: ComputedStyle,
    pub paint_only: bool,
    pub text_or_deco_changed: bool,
    /// True when changed paint bounds require refreshing this subtree in the spatial index.
    pub bounds_changed: bool,
}

pub(crate) use makepad_web_css::restyle_damage::is_paint_only_anim_prop;

/// True when an outline, shadow, filter or transform change can move the painted bounds.
pub(crate) fn paint_bounds_changed(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let (a, b) = (&old.box_style, &new.box_style);
    a.paint.outline_width != b.paint.outline_width
        || a.paint.outline_style != b.paint.outline_style
        || a.paint.outline_auto != b.paint.outline_auto
        || a.paint.outline_offset != b.paint.outline_offset
        || (a.paint.outline_color.a == 0) != (b.paint.outline_color.a == 0)
        || decoration_geometry_changed(old, new)
        || a.paint.box_shadow != b.paint.box_shadow
        || a.fx.filter != b.fx.filter
        || transform_props_differ(a, b)
}

/// True when `old` and `new` decorate text with other lines, or lines of another thickness or
/// offset: where the text runs' decorations reach changes.
fn decoration_geometry_changed(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let (a, b) = (&old.box_style.paint, &new.box_style.paint);
    a.text_decoration_line != b.text_decoration_line
        || a.text_decoration_thickness != b.text_decoration_thickness
        || a.text_underline_offset != b.text_underline_offset
}

/// True when `old` and `new` differ in what the text runs draw: colour or decoration.
pub(crate) fn text_or_decoration_changed(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let (a, b) = (&old.box_style.paint, &new.box_style.paint);
    old.inherited.color != new.inherited.color
        || decoration_geometry_changed(old, new)
        || a.text_decoration_color != b.text_decoration_color
        || a.text_decoration_style != b.text_decoration_style
}

/// True when all background-image layers are pure CSS gradients / `none` (never `url(...)`).
fn gradient_only_bg(images: &[BackgroundImage]) -> bool {
    images.iter().all(|img| !matches!(img, BackgroundImage::Url(_)))
}

fn copy_inherited_paint(dst: &mut ComputedStyle, src: &ComputedStyle) {
    let src_css = src.inherited.ext.as_ref().and_then(|e| e.color_css.as_ref());
    let dst_css = dst.inherited.ext.as_ref().and_then(|e| e.color_css.as_ref());
    if dst.inherited.color != src.inherited.color
        || dst.inherited.cursor != src.inherited.cursor
        || dst.inherited.accent_color != src.inherited.accent_color
        || dst_css != src_css
    {
        let inh = Arc::make_mut(&mut dst.inherited);
        inh.color = src.inherited.color;
        inh.cursor = src.inherited.cursor;
        inh.accent_color = src.inherited.accent_color;
        let css = src_css.cloned();
        if inh.ext.as_ref().and_then(|e| e.color_css.as_ref()) != css.as_ref() {
            let ext = Arc::make_mut(inh.ext.get_or_insert_with(Default::default));
            ext.color_css = css;
            let empty = *ext == InheritedExt::default();
            if empty {
                inh.ext = None;
            }
        }
    }
    dst.box_style.inherits_color = src.box_style.inherits_color;
}

/// Copies the paint-only fields of `src` into `dst` (the `StyleExt` entries are
/// handled by [`strip_ext_paint`] / [`copy_ext_paint`]).
fn copy_paint_scalars(dst: &mut ComputedStyle, src: &ComputedStyle) {
    copy_inherited_paint(dst, src);
    let (b, s) = (&mut dst.box_style, &src.box_style);
    if !Arc::ptr_eq(&b.paint, &s.paint) {
        // The background shorthand also sets background-size. Without an image its
        // computed size can be copied exactly without changing any geometry.
        let copy_sizes = b.paint.background_sizes != s.paint.background_sizes && !b.has_background_image() && !s.has_background_image();
        let fixed_att = b.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundAttachment)).is_some_and(|v| v.contains("fixed"));
        let copy_images = gradient_only_bg(&b.paint.background_images) && gradient_only_bg(&s.paint.background_images)
            && (!fixed_att || b.has_background_image() == s.has_background_image());
        let (p, q) = (b.paint_mut(), &*s.paint);
        p.background_color = q.background_color;
        if copy_sizes {
            p.background_sizes = q.background_sizes.clone();
        }
        if copy_images {
            p.background_images = q.background_images.clone();
        }
        (p.border_color, p.outline_color, p.outline_width) = (q.border_color, q.outline_color, q.outline_width);
        (p.outline_style, p.outline_auto, p.outline_offset) = (q.outline_style, q.outline_auto, q.outline_offset);
        p.box_shadow = q.box_shadow.clone();
        (p.text_decoration_line, p.text_decoration_color) = (q.text_decoration_line, q.text_decoration_color);
        p.text_decoration_style = q.text_decoration_style;
        p.text_decoration_thickness = q.text_decoration_thickness.clone();
        p.text_underline_offset = q.text_underline_offset;
        // A non-form box gaining a background flips the face flag; forms only patch when `author_face` is unchanged.
        p.author_face = q.author_face;
    }
    if !Arc::ptr_eq(&b.fx, &s.fx) {
        let copy_filter = b.fx.filter.is_empty() == s.fx.filter.is_empty()
            && b.ext.as_ref().and_then(|e| e.filter_css.as_ref()).is_none()
            && s.ext.as_ref().and_then(|e| e.filter_css.as_ref()).is_none();
        // A patch carries a transform only once [`transform_patch`] cleared it.
        let copy_transform = transform_props_differ(b, s) && !b.transform_style_preserve_3d() && !s.transform_style_preserve_3d();
        let (f, g) = (b.fx_mut(), &*s.fx);
        if copy_filter {
            f.filter = g.filter.clone();
        }
        f.opacity = g.opacity;
        f.animated_opacity = g.animated_opacity;
        if copy_transform {
            copy_transform_props(b, s);
        }
    }
}

fn strip_ext_paint(style: &mut ComputedStyle) {
    let Some(ext) = style.box_style.ext.as_mut() else { return };
    ext.computed_colors.retain(|(p, _)| !is_paint_only_anim_prop(*p));
    ext.deferred_colors.retain(|(p, _)| !is_paint_only_anim_prop(*p));
    for p in PAINT_ONLY_IMPORTANT_PROPS {
        let idx = p as usize;
        if idx < 256 {
            ext.important_props[idx >> 6] &= !(1u64 << (idx & 63));
        }
    }
    if **ext == StyleExt::default() {
        style.box_style.ext = None;
    }
}

fn copy_ext_paint(dst: &mut ComputedStyle, src: &ComputedStyle) {
    strip_ext_paint(dst);
    let Some(from) = src.box_style.ext.as_deref() else { return };
    let colors: Vec<_> = from.computed_colors.iter().filter(|(p, _)| is_paint_only_anim_prop(*p)).cloned().collect();
    let deferred: Vec<_> = from.deferred_colors.iter().filter(|(p, _)| is_paint_only_anim_prop(*p)).cloned().collect();
    let has_important = PAINT_ONLY_IMPORTANT_PROPS.iter().any(|&p| from.is_important(p));
    if colors.is_empty() && deferred.is_empty() && !has_important {
        return;
    }
    let ext = dst.box_style.ext.get_or_insert_with(Default::default);
    ext.computed_colors.extend(colors);
    ext.deferred_colors.extend(deferred);
    for p in PAINT_ONLY_IMPORTANT_PROPS {
        if from.is_important(p) {
            ext.set_important(p);
        }
    }
}

/// A block crossing opacity 1 can change paint order without changing its boxes.
/// The caller must also rule out positioned descendants whose stacking parent
/// layout would need to reassign.
pub(crate) fn opacity_restack(n: &PaintNode, old: &ComputedStyle, new: &ComputedStyle) -> bool {
    if old.box_style.opacity_stacks() == new.box_style.opacity_stacks()
        || !matches!(old.box_style.display, Display::Block | Display::FlowRoot | Display::Flex | Display::Grid)
        || old.box_style.transform_style_preserve_3d()
        || n.fragment_count > 1 || n.inline_parent_id.is_some()
        || matches!(n.content, PaintContent::Form(_) | PaintContent::Inline)
    {
        return false;
    }
    same_except_opacity(old, new)
}

pub(crate) fn same_except_opacity(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let mut faded = old.clone();
    faded.box_style.fx_mut().opacity = new.box_style.fx.opacity;
    faded.box_style.fx_mut().animated_opacity = new.box_style.fx.animated_opacity;
    faded == *new
}

/// Whether only the transform properties that a paint patch copies differ.
pub(crate) fn transform_only(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    transform_props_differ(&old.box_style, &new.box_style) && old.inherited == new.inherited && {
        let mut b = new.box_style.clone();
        copy_transform_props(&mut b, &old.box_style);
        b == old.box_style
    }
}

/// Two samples inside the same 2D transform scope. The caller has already
/// checked the containing block, and still checks overflow after refolding.
fn stable_transform(n: &PaintNode, new: &ComputedStyle) -> bool {
    n.id.is_some() && n.fragment_count <= 1 && n.content != PaintContent::Inline
        && n.style.has_transform() && new.has_transform() && transform_only(&n.style, new)
        && [&n.style.box_style, &new.box_style].into_iter().all(|b|
            b.motion_path().is_none() && !b.transform_list().iter().any(|op| op.is_3d()))
}

/// Two samples of a transform, an opacity or both, inside the same scopes.
fn stable_effects(n: &PaintNode, new: &ComputedStyle) -> bool {
    if stable_transform(n, new) || opacity_scope(n, new) { return true; }
    let mut moved = new.clone();
    let (from, to) = (&n.style.box_style.fx, moved.box_style.fx_mut());
    (to.opacity, to.animated_opacity) = (from.opacity, from.animated_opacity);
    let mut faded = (*n.style).clone();
    copy_transform_props(&mut faded.box_style, &new.box_style);
    stable_transform(n, &moved) && opacity_values(n, new) && same_except_opacity(&faded, new)
}

/// Neither the stacking order nor a visible opacity scope changes shape.
pub(crate) fn stable_opacity(n: &PaintNode, new: &ComputedStyle) -> bool {
    // The windowed list may have skipped edits below an invisible parent.
    n.style.box_style.fx.opacity > 0. && new.box_style.fx.opacity > 0. && opacity_scope(n, new)
}

/// A scene keeps all of the ink under an opacity scope, including at zero.
fn opacity_scope(n: &PaintNode, new: &ComputedStyle) -> bool {
    opacity_values(n, new) && same_except_opacity(&n.style, new)
}

fn opacity_values(n: &PaintNode, new: &ComputedStyle) -> bool {
    let (from, to) = (n.style.box_style.fx.opacity, new.box_style.fx.opacity);
    (0.0..1.0).contains(&from) && (0.0..1.0).contains(&to) && from != to
        && n.style.inherited.visibility == makepad_web_css::Visibility::Visible
        && n.fragment_count <= 1 && n.content != PaintContent::Inline
}

/// Changing RGB leaves an existing paint run's sources in place. A
/// transparency change can introduce or remove drawing commands, and a
/// filter can read currentColor outside the box's own content.
fn stable_colors(n: &PaintNode, new: &ComputedStyle) -> bool {
    let old = &*n.style;
    let (a, b) = (&old.box_style, &new.box_style);
    if n.id.is_none() || n.fragment_count > 1 || !a.fx.filter.is_empty() || a.mask().is_some()
        || old.inherited.color.a != new.inherited.color.a || a.paint.background_color.a != b.paint.background_color.a
        || a.paint.outline_color.a != b.paint.outline_color.a
        || a.paint.border_color.map(|c| c.a) != b.paint.border_color.map(|c| c.a) {
        return false;
    }
    let mut changed = old.clone();
    copy_inherited_paint(&mut changed, new);
    if !Arc::ptr_eq(&a.paint, &b.paint) {
        let p = changed.box_style.paint_mut();
        p.background_color = b.paint.background_color;
        p.border_color = b.paint.border_color;
        p.outline_color = b.paint.outline_color;
        p.text_decoration_color = b.paint.text_decoration_color;
    }
    copy_ext_paint(&mut changed, new);
    changed == *new
}

/// True when `old` and `new` differ only in properties that repaint: no
/// geometry, no stacking (opacity/filter stacking status unchanged), the same animations.
pub(crate) fn is_paint_only_diff(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    is_paint_only_diff_inner(old, new, false)
}

/// Like [`is_paint_only_diff`], for [`crate::anim_patch`] where `AnimationEngine::sample`
/// has already propagated custom-property changes to every affected descendant.
pub(crate) fn is_paint_only_diff_for_anim(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    is_paint_only_diff_inner(old, new, true)
}

fn is_paint_only_diff_inner(old: &ComputedStyle, new: &ComputedStyle, allow_custom_props: bool) -> bool {
    let (a, b) = (&old.box_style, &new.box_style);
    // What a painter reads is not among the changes.
    if crate::paint_worklet_css::shown_by(b) { return false; }
    if a.anim != b.anim
        || (!allow_custom_props && !Arc::ptr_eq(&old.custom_properties, &new.custom_properties)
            && old.custom_properties != new.custom_properties)
    {
        return false;
    }
    // Every property the patch does not copy carries a layout or stacking bit; unchanged
    // reset groups are skipped by pointer. The transform properties are judged against the
    // laid-out tree ([`transform_patch`]), so they count here as already changed.
    if transform_props_differ(a, b) {
        let mut moved = old.clone();
        copy_transform_props(&mut moved.box_style, b);
        return moved.restyle_damage(new).is_paint_only();
    }
    old.restyle_damage(new).is_paint_only()
}

/// Whether the style pass lists `bs`'s box among the query containers: a size container, or,
/// while a sheet asks for containers by name alone (`named`), a box with a `container-name`.
pub(crate) fn holds_container(bs: &BoxStyle, named: bool) -> bool {
    bs.display != Display::None && (bs.is_query_container() || named && !bs.fx.container_names.is_empty())
}

pub(crate) fn in_multicol(tree: &PaintableTree, idx: usize) -> bool {
    std::iter::successors(Some(idx), |&p| tree.nodes[p].parent)
        .any(|p| !tree.nodes[p].column_boxes().is_empty())
}

/// A box a paint-only patch may touch: not the canvas, no block-in-inline wrapper around it
/// (or around the inline content it sits in, which may hold more of its fragments), not a form
/// control (whose face depends on the cascade).
pub(crate) fn valid_paint_target(tree: &PaintableTree, idx: usize) -> bool {
    let n = &tree.nodes[idx];
    let block_above = std::iter::successors(n.parent, |&p| tree.nodes[p].parent)
        .find(|&p| tree.nodes[p].content != PaintContent::Inline);
    tree.canvas_background_node != Some(idx)
        && !n.is_ib_wrapper()
        && !block_above.is_some_and(|p| tree.nodes[p].is_ib_wrapper())
        && !matches!(n.content, PaintContent::Form(_))
        && !in_multicol(tree, idx)
}

/// True when `tree.nodes[idx]` carries no layout-suppressed paint overrides and
/// changing its background will not alter canvas background propagation.
pub(crate) fn paint_target_preserves_layout(
    tree: &PaintableTree,
    idx: usize,
    owner: &makepad_web_dom::ElementData,
    old: &ComputedStyle,
    new: &ComputedStyle,
) -> bool {
    let n = &tree.nodes[idx];
    let (np, op, qp) = (&n.style.box_style.paint, &old.box_style.paint, &new.box_style.paint);
    if np.background_color != op.background_color
        || np.background_images != op.background_images
        || np.border_style != op.border_style
        || np.outline_style != op.outline_style
    {
        return false;
    }
    if tree.canvas_background_node.is_none()
        && (idx == 0 || n.parent == Some(0) && owner.tag.eq_ignore_ascii_case("body"))
        && (op.background_color != qp.background_color || op.background_images != qp.background_images)
    {
        return false;
    }
    true
}

/// Layout emits nested inline boxes as siblings of the same block. Their
/// inline links preserve the path over which text decorations propagate.
fn text_parent(tree: &PaintableTree, idx: usize) -> Option<usize> {
    let n = &tree.nodes[idx];
    n.inline_parent_id.and_then(|id| tree.index_of(id)).filter(|&p| p != idx).or(n.parent)
}

/// Whether a paint-only patch of paint node `idx` could make or break a lam-alef drawn as one
/// glyph across inline boxes. Layout ligates them only between runs that paint alike, through
/// boxes without paint effects, so a restyle there needs layout: when `idx` encloses a run of
/// such a ligature, or Arabic letters that meet those of another owner or across another box's
/// edge (an empty box's too), on one line or across a soft wrap (the reverse transition, runs
/// kept apart that the restyle lets ligate). Paint still splits a ligature whose runs stop
/// painting alike, should one reach it. Cost: one pass over the lines it reaches.
pub(crate) fn near_cross_owner_arabic(tree: &PaintableTree, idx: usize) -> bool {
    let id = tree.nodes[idx].id;
    let encloses = |mut x: usize| {
        for _ in 0..MAX_TREE_DEPTH {
            let n = &tree.nodes[x];
            if x == idx || (id.is_some() && n.id == id) {
                return true;
            }
            match text_parent(tree, x) {
                Some(p) => x = p,
                None => return false,
            }
        }
        false
    };
    let arabic = |c: char| matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0x0870..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF);
    let letters = |t: &TextFragment| t.text.chars().filter(|&c| !TextFragment::joins_transparently(c)).collect::<Vec<_>>();
    // A box and its pieces on later lines are one owner.
    let key = |o: usize| tree.nodes[o].id.ok_or(o);
    // Run `a`'s last letter meets run `b`'s first in logical order, across the edges and marks of
    // `between`: two owners there, one of them restyled.
    let meets = |(a, a_owner): (&[char], usize), between: &[usize], (b, b_owner): (&[char], usize)| {
        let owners = || std::iter::once(a_owner).chain(between.iter().copied()).chain(std::iter::once(b_owner));
        a.last().is_some_and(|&c| arabic(c)) && b.first().is_some_and(|&c| arabic(c))
            && owners().any(|o| key(o) != key(a_owner)) && owners().any(&encloses)
    };
    // From one end of a line in logical order: the first run with letters, and the boxes and
    // mark-only runs before it; nothing past an atomic inline. A lone hyphen may be the one a
    // discretionary break shows at the line's end: it goes away when the pair rejoins, so the
    // scan goes on past it.
    let edge = |items: &mut dyn Iterator<Item = &LineItem>| {
        let mut between = Vec::new();
        for item in items {
            match item {
                LineItem::Text(t) => match letters(t) {
                    own if own.is_empty() || own == ['-'] || own == ['\u{2010}'] => between.push(t.owner),
                    own => return Some((own, t.owner, between)),
                },
                LineItem::InlineBox { node, .. } => between.push(*node),
                LineItem::Atomic { .. } => return None,
            }
        }
        None
    };
    let root = match tree.nodes[idx].content {
        PaintContent::Inline => tree.nodes[idx].parent.unwrap_or(idx),
        _ => idx,
    };
    let mut stack = vec![root];
    while let Some(b) = stack.pop() {
        let n = &tree.nodes[b];
        stack.extend(n.children.iter().copied());
        let rtl = n.style.inherited.direction == makepad_web_css::Direction::Rtl;
        for (k, line) in n.lines.iter().enumerate() {
            // The last run with letters to the left, and the boxes and mark-only runs since.
            let mut left: Option<(Vec<char>, usize, Vec<usize>)> = None;
            for item in &line.items {
                let t = match item {
                    LineItem::Text(t) => t,
                    LineItem::InlineBox { node, .. } => {
                        if let Some((_, _, between)) = left.as_mut() {
                            between.push(*node);
                        }
                        continue;
                    }
                    LineItem::Atomic { .. } => {
                        left = None;
                        continue;
                    }
                };
                if (t.shaping_text.as_deref() == Some("") || t.shaping_advance > 0.0) && encloses(t.owner) {
                    return true;
                }
                let own = letters(t);
                if own.is_empty() {
                    if let Some((_, _, between)) = left.as_mut() {
                        between.push(t.owner);
                    }
                    continue;
                }
                // Runs with Arabic letters are right to left: this one, on the right, comes first.
                if let Some((a, owner, between)) = left.take() {
                    if meets((&own, t.owner), &between, (&a, owner)) {
                        return true;
                    }
                }
                left = Some((own, t.owner, Vec::new()));
            }
            // A soft wrap: this line's logical end meets the next line's logical start.
            let Some(next) = n.lines.get(k + 1) else { continue };
            let end = if rtl { edge(&mut line.items.iter()) } else { edge(&mut line.items.iter().rev()) };
            let start = if rtl { edge(&mut next.items.iter().rev()) } else { edge(&mut next.items.iter()) };
            if let (Some((a, a_owner, mut between)), Some((b, b_owner, after))) = (end, start) {
                between.extend(after);
                if meets((&a, a_owner), &between, (&b, b_owner)) {
                    return true;
                }
            }
        }
    }
    false
}

/// True when any flat-tree DOM ancestor above `node` applies `line-clamp` / `-webkit-line-clamp`
/// (crossing assigned `<slot>`s, shadow hosts, and out-of-flow containing-block boundaries).
pub(crate) fn has_ancestor_line_clamp_dom(
    dom: &Dom,
    shadow: &crate::shadow_js::DocumentShadow,
    styles: &Styles,
    node: NodeId,
) -> bool {
    let mut cur = node;
    for _ in 0..256 {
        let Some(next) = crate::relayout_local::flat_tree_parent(dom, shadow, cur) else {
            return false;
        };
        cur = next;
        if let Some(s) = styles.elements.get(&cur) {
            if s.box_style.misc.line_clamp.is_some() || s.box_style.misc.std_line_clamp.is_some() {
                return true;
            }
        }
    }
    true
}

/// True when paint-only color/text-decoration patching on `node` cannot safely recompute every
/// `TextFragment` under `node`'s paint subtree: a flat-tree `display: contents` ancestor with
/// `text-decoration-line`, a `::first-line`/`::first-letter` block on/above/below `node`,
/// a `display: contents` descendant or `::before`/`::after` pseudo anywhere inside `node`'s
/// non-`display: none` subtree (including inside atomic inlines, floats, abspos, and shadow
/// trees), a `<slot>` element, or an active CSS carousel.
pub(crate) fn has_contents_decoration_around(
    dom: &Dom,
    _shadow: &crate::shadow_js::DocumentShadow,
    styles: &Styles,
    has_carousel: bool,
    node: NodeId,
) -> bool {
    if has_carousel {
        return true;
    }
    let blocks = |bs: &BoxStyle| {
        matches!(bs.position, Position::Absolute | Position::Fixed)
            || bs.float != Float::None
            || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
    };
    let has_special_pseudo = |id: NodeId, s: Option<&ComputedStyle>| {
        s.is_some_and(|st| {
            st.box_style.first_letter.is_some()
                || st.box_style.ext.as_deref().is_some_and(|e| e.first_line.is_some())
        }) || styles.before.get(&id).is_some_and(|p| p.box_style.display == Display::Contents)
            || styles.after.get(&id).is_some_and(|p| p.box_style.display == Display::Contents)
    };
    if has_special_pseudo(node, styles.elements.get(&node))
        || dom.element_data(node).is_some_and(|e| e.is_html("slot"))
    {
        return true;
    }
    let mut cur = node;
    let mut anc_done = false;
    for _ in 0..256 {
        let Some(next) = dom.flat_tree_parent(cur) else {
            anc_done = true;
            break;
        };
        cur = next;
        let Some(s) = styles.elements.get(&cur) else { continue };
        if s.box_style.first_letter.is_some()
            || s.box_style.ext.as_deref().is_some_and(|e| e.first_line.is_some())
        {
            return true;
        }
        if s.box_style.display == Display::Contents {
            if !s.box_style.paint.text_decoration_line.is_none() {
                return true;
            }
        } else if blocks(&s.box_style) {
            anc_done = true;
            break;
        }
    }
    if !anc_done {
        return true;
    }
    let mut stack: Vec<NodeId> = Vec::new();
    if let Some(sr) = dom.shadow_root(node) {
        stack.push(sr);
    }
    stack.extend(dom.children(node));
    let mut visited = 0usize;
    while let Some(d) = stack.pop() {
        let Some(s) = styles.elements.get(&d) else {
            // Shadow roots without element styles still pass into their children.
            if dom.node(d).is_some_and(|n| n.is_shadow_root()) {
                stack.extend(dom.children(d));
            }
            continue;
        };
        visited += 1;
        if visited > patch_budget(styles) {
            return true;
        }
        if s.box_style.display == Display::None {
            continue;
        }
        if s.box_style.display == Display::Contents
            || has_special_pseudo(d, Some(s))
            || dom.element_data(d).is_some_and(|e| e.is_html("slot"))
        {
            // A `display: contents` descendant/pseudo, `<slot>`, or `::first-line`/`::first-letter`
            // has text whose color/decoration does not come solely from its paint-box owner.
            return true;
        }
        // `patch_paint_nodes` walks every descendant block (including inline-blocks, floats,
        // abspos, and shadow subtrees), so keep descending through all non-`display: none` boxes.
        if let Some(sr) = dom.shadow_root(d) {
            stack.push(sr);
        }
        stack.extend(dom.children(d));
    }
    false
}

pub(crate) fn blocks_decoration_propagation(node: &PaintNode) -> bool {
    let bs = &node.style.box_style;
    matches!(bs.position, Position::Absolute | Position::Fixed)
        || bs.float != Float::None
        || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable)
}

fn recompute_decoration(tree: &PaintableTree, owner: usize) -> TextDecoration {
    let mut chain = Vec::new();
    let mut cur = owner;
    loop {
        chain.push(cur);
        if blocks_decoration_propagation(&tree.nodes[cur]) {
            break;
        }
        let Some(p) = text_parent(tree, cur) else { break };
        cur = p;
    }
    let mut deco = TextDecoration::default();
    for &idx in chain.iter().rev() {
        let style = &tree.nodes[idx].style;
        let bs = &style.box_style;
        let line = bs.paint.text_decoration_line;
        if line.is_none() {
            continue;
        }
        deco = TextDecoration {
            underline: deco.underline || line.underline,
            overline: deco.overline || line.overline,
            line_through: deco.line_through || line.line_through,
            color: bs.paint.text_decoration_color.unwrap_or(style.inherited.color),
            style: bs.paint.text_decoration_style,
            thickness: bs.paint.text_decoration_thickness.as_ref().map(|t| t.resolve(style.inherited.font_size)),
            underline_offset: bs.paint.text_underline_offset,
        };
    }
    deco
}

fn patch_paint_style(pn: &mut PaintNode, new: &ComputedStyle) {
    let style = Arc::make_mut(&mut pn.style);
    copy_paint_scalars(style, new);
    copy_ext_paint(style, new);
}

fn patch_anonymous_children(tree: &mut PaintableTree, parent_idx: usize, src: &ComputedStyle) {
    let children = tree.nodes[parent_idx].children.clone();
    for c in children {
        if tree.nodes[c].id.is_none() {
            let style = Arc::make_mut(&mut tree.nodes[c].style);
            let inh = Arc::make_mut(&mut style.inherited);
            inh.color = src.inherited.color;
            inh.cursor = src.inherited.cursor;
            inh.caret_color = src.inherited.caret_color;
            inh.accent_color = src.inherited.accent_color;
            let css = src.inherited.ext.as_ref().and_then(|e| e.color_css.clone());
            if inh.ext.as_ref().and_then(|e| e.color_css.clone()) != css {
                Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).color_css = css;
            }
            patch_anonymous_children(tree, c, src);
        }
    }
}

fn is_descendant_or_self(tree: &PaintableTree, mut idx: usize, targets: &HashSet<usize>) -> bool {
    loop {
        if targets.contains(&idx) {
            return true;
        }
        let Some(p) = text_parent(tree, idx) else { return false };
        idx = p;
    }
}

fn collect_blocks_for_text_patch(tree: &PaintableTree, root_idx: usize, blocks: &mut HashSet<usize>) {
    // The nearest enclosing block with lines (for inline elements like `<a>`).
    let mut cur = Some(root_idx);
    while let Some(i) = cur {
        if !tree.nodes[i].lines.is_empty() {
            blocks.insert(i);
            break;
        }
        if tree.nodes[i].content != PaintContent::Inline {
            break;
        }
        cur = tree.nodes[i].parent;
    }
    // And every block with lines inside it.
    let mut stack = vec![root_idx];
    while let Some(i) = stack.pop() {
        if !tree.nodes[i].lines.is_empty() {
            blocks.insert(i);
        }
        stack.extend_from_slice(&tree.nodes[i].children);
    }
}

/// Pushes the boxes layout made of paint box `idx`'s box: every line fragment of an inline box,
/// all in the inline formatting context of the block above it. O(that context).
fn push_fragments(tree: &PaintableTree, idx: usize, out: &mut Vec<usize>) {
    let n = &tree.nodes[idx];
    let ifc = std::iter::successors(n.parent, |&p| tree.nodes[p].parent).find(|&p| tree.nodes[p].content != PaintContent::Inline);
    let (Some(id), PaintContent::Inline, Some(ifc)) = (n.id, &n.content, ifc) else {
        out.push(idx);
        return;
    };
    let mut stack = vec![ifc];
    while let Some(i) = stack.pop() {
        for &c in tree.nodes[i].children.iter().filter(|&&c| tree.nodes[c].content == PaintContent::Inline) {
            if tree.nodes[c].id == Some(id) {
                out.push(c);
            }
            stack.push(c);
        }
    }
}

/// Patches the paint-only fields of the given boxes (and every fragment of each) directly inside
/// `tree`, returning `Some((overflow_slots, transformed, bounds_fragments))` when exact without
/// layout, or `None` when a transform's overflow requires layout.
pub(crate) fn patch_paint_tree(
    tree: &mut PaintableTree,
    styles: &Styles,
    patches: &[(NodeId, usize, ComputedStyle, bool)],
    bounds_roots: &[usize],
) -> Option<(Vec<usize>, bool, Vec<usize>)> {
    let mut text_targets = HashSet::new();
    let mut text_blocks = HashSet::new();
    let mut marker_colors: Vec<(usize, makepad_web_types::Color)> = Vec::new();
    let mut refolds = Vec::new();
    let (mut exact, mut transformed) = (true, false);
    let mut fragments = Vec::new();
    for (node_id, paint_idx, new_style, text_or_deco_changed) in patches {
        if transform_props_differ(&tree.nodes[*paint_idx].style.box_style, &new_style.box_style) {
            transformed = true;
            match transform_overflow(tree, *paint_idx, new_style) {
                Some(TransformOverflow::Contained) => {}
                Some(TransformOverflow::Refold(p)) => refolds.push(p),
                None => exact = false,
            }
        }
        fragments.clear();
        push_fragments(tree, *paint_idx, &mut fragments);
        for &f in &fragments {
            patch_paint_style(&mut tree.nodes[f], new_style);
            patch_anonymous_children(tree, f, new_style);
            if *text_or_deco_changed {
                text_targets.insert(f);
                collect_blocks_for_text_patch(tree, f, &mut text_blocks);
            }
        }
        if *text_or_deco_changed {
            if tree.nodes[*paint_idx].marker().is_some() {
                let col = styles.marker.get(node_id).map_or(new_style.inherited.color, |ms| ms.inherited.color);
                marker_colors.push((*paint_idx, col));
            }
        }
    }
    // Every patch is in: each box the refolds reach folds once, after its children.
    let refolded = refold_overflow_up(tree, refolds);
    for (idx, col) in marker_colors {
        if let Some(m) = tree.nodes[idx].marker_mut() {
            m.color = col;
        }
    }
    for block_idx in text_blocks {
        for li in 0..tree.nodes[block_idx].lines.len() {
            for ii in 0..tree.nodes[block_idx].lines[li].items.len() {
                let LineItem::Text(t) = &tree.nodes[block_idx].lines[li].items[ii] else { continue };
                let owner = t.owner;
                if is_descendant_or_self(tree, owner, &text_targets) {
                    let color = tree.nodes[owner].style.inherited.color;
                    let decoration = recompute_decoration(tree, owner);
                    if let LineItem::Text(t) = &mut tree.nodes[block_idx].lines[li].items[ii] {
                        t.color = color;
                        t.decoration = decoration;
                    }
                }
            }
        }
    }
    fragments.clear();
    for &r in bounds_roots {
        push_fragments(tree, r, &mut fragments);
    }
    exact.then_some((refolded?, transformed, fragments))
}

/// Patches the paint-only fields of the given boxes, every fragment of each, in the laid-out
/// tree and refreshes the index where `bounds_roots` (and their fragments) changed their visual
/// bounds: no layout. The caller invalidates the frame's list; returns whether an ancestor's
/// overflow moved, or `None` when a transform's overflow is exact only from layout (which the
/// caller then runs).
pub(crate) fn patch_paint_nodes(host: &mut WebHost, patches: &[(NodeId, usize, ComputedStyle, bool)], bounds_roots: &[usize])
    -> Option<bool> {
    // The paint tree itself owns the reusable fragments. An opacity-only
    // sample or an RGB-only recolour already patches that tree and changes
    // no layout input. Keep any earlier dirty mark (a concurrent text edit, for example).
    let tree = &host.paint_tree;
    let toggled = patches.iter().any(|(_, i, new, _)| {
        let old = &tree.nodes[*i].style;
        !old.is_out_of_flow() && old.has_transform() != new.has_transform()
    });
    host.page.note_layout_changes(patches.iter().filter_map(|(node, i, new, text)| {
        let n = &tree.nodes[*i];
        let own = !*text && n.id == Some(layout_id(*node));
        let fade = own && n.style.box_style.fx.opacity != new.box_style.fx.opacity && same_except_opacity(&n.style, new);
        let recolor = own && bounds_roots.is_empty() && stable_colors(n, new);
        (!(fade || recolor)).then_some(*node)
    }));
    // Both an attribute change and an animation sample may change the paint order.
    let mut restacked = Vec::new();
    for (_, idx, style, _) in patches {
        let old = &host.paint_tree.nodes[*idx].style;
        if crate::transform_patch::transform_restacks(&host.paint_tree, *idx, style) {
            host.paint_cache.invalidate_layout();
            restacked.clear();
            break;
        }
        if old.box_style.opacity_stacks() != style.box_style.opacity_stacks() && !old.restyle_damage(style).is_paint_only() {
            restacked.push(*idx);
        }
    }
    use crate::site_host::SceneChange;
    let change = if host.paint_cache.scene.is_none() {
        SceneChange::Nodes
    } else if !bounds_roots.is_empty() {
        if patches.iter().all(|(_, idx, new, text)| !text && stable_transform(&host.paint_tree.nodes[*idx], new)) {
            SceneChange::Transforms
        } else if patches.iter().all(|(_, idx, new, text)| !text && stable_effects(&host.paint_tree.nodes[*idx], new)) {
            SceneChange::Effects
        } else {
            SceneChange::Nodes
        }
    } else if patches.iter().all(|(_, idx, new, _)| opacity_scope(&host.paint_tree.nodes[*idx], new)) {
        SceneChange::Opacity
    } else if patches.iter().all(|(_, idx, new, _)| stable_colors(&host.paint_tree.nodes[*idx], new)) {
        SceneChange::Colors
    } else {
        SceneChange::Nodes
    };
    let updated = patch_paint_tree(&mut host.paint_tree, &host.styles, patches, bounds_roots);
    let Some((overflow_moved, transformed, fragments)) = updated.filter(|(moved, _, _)| {
        // A running effect crossing the viewport still needs a layout pass.
        // For a restyle the last pass has the root's resolved margins.
        moved.last() != Some(&0) || toggled && host.page.layout_reuse.as_ref()
            .is_some_and(|r| r.cache.refresh_extent(&mut host.paint_tree).is_some())
    }) else {
        if !restacked.is_empty() { host.paint_cache.invalidate_layout(); }
        host.dirty.paint = true;
        return None;
    };
    if overflow_moved.last() == Some(&0) {
        let vp = host.paint_tree.viewport_scroll;
        if host.paint_tree.set_viewport_scroll(vp) != vp { host.queue_scroll_events(None, true); }
    }
    host.paint_cache.restack_opacity(&host.paint_tree, &restacked);
    if let Some(scene) = host.paint_cache.scene.as_mut() {
        // A transform can change an ordinary ancestor's layout overflow
        // without changing any of its ink. Scroll ranges, masks, filters
        // and 3D surfaces can read that overflow directly. Wheel regions
        // are checked against the listeners at scene publication.
        let overflow_inks = !overflow_moved.is_empty() && (!matches!(change, SceneChange::Transforms | SceneChange::Effects)
            || overflow_moved.iter().any(|&at| {
                let n = &host.paint_tree.nodes[at];
                let b = &n.style.box_style;
                n.content != PaintContent::Box || n.fragment_count > 1 || b.is_scroll_container()
                    || b.mask().is_some() || !b.fx.filter.is_empty() || !b.fx.backdrop_filter.is_empty()
                    || b.has_perspective() || b.transform_style_preserve_3d()
                    || b.transform_list().iter().any(|op| op.is_3d())
            }));
        scene.overflow_changed |= !overflow_moved.is_empty();
        for &(_, root, _, text) in patches {
            if text && !overflow_inks && change == SceneChange::Colors {
                scene.descendants(&host.paint_tree, root, change);
            } else if text || overflow_inks { scene.subtree(&host.paint_tree, root); }
            else { scene.node(&host.paint_tree, root, change); }
        }
    }
    let overflow_moved = !overflow_moved.is_empty();
    host.paint_cache.refresh_index(&host.paint_tree, &fragments);
    if transformed || overflow_moved {
        host.paint_cache.moved_geometry();
    }
    // A scroll range that moved can enable or disable a carousel's scroll buttons.
    host.input.carousel.needs_reconcile |= overflow_moved;
    host.dirty.paint = true;
    Some(overflow_moved)
}

/// Commits paint-only style updates: the computed styles (and the base styles
/// of an element under an animation), then the laid-out tree in place.
/// `bounds_roots` holds the `PaintableTree` indices whose visual overflow bounds
/// changed and need an incremental `PaintIndex` refresh.
pub(crate) fn commit_paint_only_updates(
    host: &mut WebHost,
    updates: &[(NodeId, usize, ComputedStyle, bool)],
    bounds_roots: &[usize],
) {
    for (node, _, style, _) in updates {
        // One allocation for both maps, never a copy of the old base just to overwrite it.
        let style = Arc::new(style.clone());
        if let Some(base) = host.base_styles.elements.get_arc_mut(node) { *base = Arc::clone(&style); }
        host.styles.insert_element_arc(*node, style);
    }
    if patch_paint_nodes(host, updates, bounds_roots).is_none() {
        host.dirty.layout = true;
    }
    host.paint_cache.drop_window();
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::Size;

    #[test]
    fn paint_only_diff_tolerates_unchanged_animations_and_rejects_stacking_flips() {
        let mut old = ComputedStyle::default();
        old.box_style.anim = Some(Default::default());
        let mut new = old.clone();
        Arc::make_mut(&mut new.inherited).color = makepad_web_types::Color::rgb(255, 0, 0);
        new.box_style.paint_mut().background_color = makepad_web_types::Color::rgb(0, 0, 255);
        new.box_style.paint_mut().author_face = true;
        assert!(is_paint_only_diff(&old, &new), "colour and face with the same transitions repaint only");
        new.box_style.fx_mut().opacity = 0.5;
        assert!(!is_paint_only_diff(&old, &new), "opacity crossing 1 makes a stacking context");
        old.box_style.fx_mut().opacity = 0.9;
        assert!(is_paint_only_diff(&old, &new), "opacity below 1 on both sides repaints only");
        new.box_style.anim = None;
        assert!(!is_paint_only_diff(&old, &new), "a changed transition list is more than paint");
        new.box_style.anim = old.box_style.anim.clone();
        new.box_style.padding.top = makepad_web_css::LengthPercentage::Px(3.0);
        assert!(!is_paint_only_diff(&old, &new), "geometry is never paint-only");

        // Opacity-only patch preserves shared `inherited` Arc and `!important` bits.
        let mut dst = old.clone();
        let mut src = old.clone();
        src.box_style.fx_mut().opacity = 0.5;
        src.box_style.ext.get_or_insert_with(Default::default).set_important(PropId::Opacity);
        copy_paint_scalars(&mut dst, &src);
        assert!(Arc::ptr_eq(&dst.inherited, &old.inherited), "inherited stays shared when unchanged");
        copy_ext_paint(&mut dst, &src);
        assert!(dst.box_style.ext.as_deref().is_some_and(|e| e.is_important(PropId::Opacity)));
    }

    #[test]
    fn a_restyle_beside_a_lam_alef_of_two_owners_needs_layout() {
        use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
        let style = |display, color| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            Arc::make_mut(&mut s.inherited).color = color;
            s
        };
        let (black, red) = (makepad_web_types::Color::BLACK, makepad_web_types::Color::rgb(255, 0, 0));
        let mut p = style(Display::Block, black);
        Arc::make_mut(&mut p.inherited).direction = makepad_web_css::Direction::Rtl;
        // `<p><span red>ل</span>ا <i>بب</i> <s>&#x301;</s><b>x</b></p>`: the red lam and the black
        // alef stay apart; turning the lam black would let them ligate.
        let root = Node::element(1, "p", p, vec![Node::element(2, "span", style(Display::Inline, red), vec![Node::text(3, "\u{644}")]),
            Node::text(4, "\u{627} "), Node::element(5, "i", style(Display::Inline, black), vec![Node::text(6, "\u{628}\u{628}")]),
            Node::text(7, " "), Node::element(8, "b", style(Display::Inline, black), vec![Node::text(9, "x")])]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let at = |id| tree.index_of(LayoutNodeId(id)).unwrap();
        assert!(near_cross_owner_arabic(&tree, at(2)), "the red lam's box");
        assert!(near_cross_owner_arabic(&tree, at(1)), "the paragraph around both runs");
        assert!(!near_cross_owner_arabic(&tree, at(5)), "an Arabic word that meets other owners only across spaces");
        assert!(!near_cross_owner_arabic(&tree, at(8)), "Latin text");
        // A mark of another owner between a lam and an alef of one owner: restyling the mark's box
        // decides whether the pair ligates.
        let root = Node::element(1, "p", style(Display::Block, black), vec![Node::text(2, "\u{644}"),
            Node::element(3, "span", style(Display::Inline, red), vec![Node::text(4, "\u{301}")]), Node::text(5, "\u{627}")]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        assert!(near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(3)).unwrap()), "the mark's box");
        // An empty box between a lam and an alef of one owner: its edges decide the pair too.
        let root = Node::element(1, "p", style(Display::Block, black), vec![Node::text(2, "\u{644}"),
            Node::element(3, "span", style(Display::Inline, black), vec![]), Node::text(4, "\u{627}"), Node::text(5, " x")]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let empty = tree.index_of(LayoutNodeId(3)).unwrap();
        assert!(tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
            .any(|i| matches!(i, LineItem::InlineBox { node, .. } if *node == empty)), "the empty box is on the line");
        assert!(near_cross_owner_arabic(&tree, empty), "the empty box between them");
    }

    #[test]
    fn a_restyle_across_a_soft_wrap_between_a_lam_and_an_alef_needs_layout() {
        use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
        let style = |display, color| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            Arc::make_mut(&mut s.inherited).color = color;
            s
        };
        let (black, red) = (makepad_web_types::Color::BLACK, makepad_web_types::Color::rgb(255, 0, 0));
        // `<p dir=rtl style="width:1px; overflow-wrap:anywhere"><span red>ل</span>ا<b>x</b></p>`: each
        // letter on a line of its own; turning the lam black lets the pair ligate onto one line.
        let mut p = style(Display::Block, black);
        p.box_style.width = makepad_web_css::LengthOrAuto::px(1.0);
        let inh = Arc::make_mut(&mut p.inherited);
        (inh.direction, inh.overflow_wrap) = (makepad_web_css::Direction::Rtl, makepad_web_css::OverflowWrap::Anywhere);
        let root = Node::element(1, "p", p, vec![Node::element(2, "span", style(Display::Inline, red), vec![Node::text(3, "\u{644}")]),
            Node::text(4, "\u{627}"), Node::element(5, "b", style(Display::Inline, black), vec![Node::text(6, "x")])]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let p = tree.index_of(LayoutNodeId(1)).unwrap();
        assert_eq!(tree.nodes[p].lines.len(), 3, "one letter per line");
        assert!(near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(2)).unwrap()), "the red lam's box, across the wrap");
        assert!(!near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(5)).unwrap()), "the Latin box after the alef");

        // `<p dir=rtl style="width:1px"><span red>ل&shy;</span>ا</p>`: the break shows a hyphen
        // after the lam, at the first line's logical end; the scan reads past it to the lam.
        let mut p = style(Display::Block, black);
        p.box_style.width = makepad_web_css::LengthOrAuto::px(1.0);
        Arc::make_mut(&mut p.inherited).direction = makepad_web_css::Direction::Rtl;
        let root = Node::element(1, "p", p, vec![Node::element(2, "span", style(Display::Inline, red), vec![Node::text(3, "\u{644}\u{AD}")]),
            Node::text(4, "\u{627}")]);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut makepad_web_types::FixedTextMeasurer);
        let lines = &tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].lines;
        let hyphen = |l: &makepad_web_layout::LineBox| l.items.iter().any(|i| matches!(i, LineItem::Text(t) if t.text == "\u{2010}" || t.text == "-"));
        assert!(lines.len() == 2 && hyphen(&lines[0]), "the lam and a hyphen, then the alef");
        assert!(near_cross_owner_arabic(&tree, tree.index_of(LayoutNodeId(2)).unwrap()), "the red lam's box, past the hyphen");
    }
}
