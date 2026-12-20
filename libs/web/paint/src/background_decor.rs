#![forbid(unsafe_code)]

use makepad_web_types::{BackdropFilterData, BorderData, BoxShadowData, SvgFilterData};
use super::*;
use crate::corner_shape::Shaped;

pub(crate) fn outer_shadows(style: &ComputedStyle, rect: Rect, outer: BorderRadii, out: &mut Vec<DisplayItem>) {
    paint_outer_shadows(style, rect, outer, false, out);
}

// An opaque border-box background covers the inside of a shadow. Knocking it
// out as well would multiply antialias coverage twice along the same curve.
fn opaque_border_box(bs: &BoxStyle, skip_background: bool) -> bool {
    !skip_background && bs.paint.background_color.a == 255 && bs.background_clip() == BackgroundClip::BorderBox
        && bs.fx.backdrop_filter.is_empty() && !has_special_bg_clip(bs)
        && attachment_at(bs, bs.paint.background_images.len().saturating_sub(1)) != BgAttachment::Local
}

fn paint_outer_shadows(style: &ComputedStyle, rect: Rect, outer: BorderRadii, opaque: bool, out: &mut Vec<DisplayItem>) {
    for s in style.box_style.paint.box_shadow.iter().rev().filter(|s| !s.inset) {
        if rect.width + 2.0 * s.spread <= 0.0 || rect.height + 2.0 * s.spread <= 0.0 {
            continue;
        }
        if opaque && outer != BorderRadii::ZERO && s.blur == 0.0 && s.spread > 0.0 {
            let mut bounds = crate::corner_shape::grow(rect, s.spread);
            bounds.x += s.offset_x;
            bounds.y += s.offset_y;
            out.push(DisplayItem::FillRect {
                rect: bounds,
                radii: crate::corner_shape::spread_radii(rect, outer, s.spread),
                color: s.color,
            });
            continue;
        }
        out.push(DisplayItem::from(BoxShadowData {
            rect,
            offset: Point::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: s.color,
            radii: outer,
            inset: false,
        }));
    }
}

pub(crate) fn inset_shadows(style: &ComputedStyle, rect: Rect, outer: BorderRadii, out: &mut Vec<DisplayItem>) {
    let bs = &style.box_style;
    let w = bs.border_width;
    let padding_rect = Rect::new(
        rect.x + w.left,
        rect.y + w.top,
        (rect.width - w.horizontal()).max(0.0),
        (rect.height - w.vertical()).max(0.0),
    );
    for s in bs.paint.box_shadow.iter().rev().filter(|s| s.inset) {
        out.push(DisplayItem::from(BoxShadowData {
            rect: padding_rect,
            offset: Point::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: s.color,
            radii: inner_radii(style, outer),
            inset: true,
        }));
    }
}

/// Shadows, background and borders of a box or inline box fragment.
pub(crate) fn decor(
    style: &ComputedStyle,
    rect: Rect,
    content: Rect,
    skip_background: bool,
    is_root: bool,
    ctx: BgContext<'_>,
    out: &mut Vec<DisplayItem>,
) {
    if !visible(style) {
        return;
    }
    let bs = &style.box_style;
    let empty = rect.width <= 0.0 && rect.height <= 0.0;
    let outer = if empty { BorderRadii::ZERO } else { radii(style, rect) };
    // `border-shape` replaces the corners (CSS Borders 4 §border-shape-radius-interaction).
    if let Some(shape) = crate::border_shape::Shaped::of(style, rect, content) {
        shape.decor(style, rect, content, skip_background, ctx, out);
        return;
    }
    if let Some(shape) = Shaped::of(style, rect) {
        shaped_decor(&shape, style, rect, content, (skip_background, is_root), ctx, out);
        return;
    }
    // The first shadow in the list is the topmost. An empty box can still cast a spread shadow.
    if !bs.paint.box_shadow.is_empty() {
        paint_outer_shadows(style, rect, outer, opaque_border_box(bs, skip_background), out);
    }
    if empty {
        // An outset border image still has an area around an empty box.
        crate::border_image::paint(style, rect, out);
        return;
    }
    // Filter Effects 2 §3: backdrop-filter on the root element has no backdrop to filter.
    if !is_root {
        backdrop_with_color(bs, rect, outer, style.inherited.color, out);
    }
    if !skip_background {
        paint_background(style, rect, content, ctx, out);
    }
    inset_shadows(style, rect, outer, out);
    if crate::border_image::paint(style, rect, out) {
        return;
    }
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    let drawn = (0..4).any(|i| {
        widths[i] > 0.0
            && !matches!(bs.paint.border_style[i], BorderStyle::None | BorderStyle::Hidden)
            && bs.paint.border_color[i].a > 0
    });
    if drawn {
        out.push(DisplayItem::from(BorderData {
            rect,
            widths: w,
            colors: bs.paint.border_color,
            styles: bs.paint.border_style,
            radii: outer,
        }));
    }
}

/// [`decor`] for a `<fieldset>` with a rendered legend (HTML §15.5.4): the box is drawn
/// from where its top border is centred on the legend, and that border stops at the legend.
pub(crate) fn fieldset_decor(style: &ComputedStyle, rect: Rect, content: Rect, legend: Rect,
    skip_background: bool, is_root: bool, ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
    let top = style.box_style.border_width.top;
    let drop = ((legend.height - top) * 0.5).max(0.0).round();
    let lowered = Rect::new(rect.x, rect.y + drop, rect.width, (rect.height - drop).max(0.0));
    let content = Rect::new(content.x, content.y + drop, content.width, (content.height - drop).max(0.0));
    let mark = out.len();
    decor(style, lowered, content, skip_background, is_root, ctx, out);
    if out.len() == mark || !matches!(out.last(), Some(DisplayItem::Border(_))) { return }
    let Some(border) = out.pop() else { return };
    const FAR: f32 = 1.0e6;
    let (left, right, below) = (rect.x + legend.x, rect.x + legend.x + legend.width, lowered.y + top);
    for clip in [
        Rect::new(-FAR, -FAR, left + FAR, 2.0 * FAR),
        Rect::new(right, -FAR, FAR - right, 2.0 * FAR),
        Rect::new(left, below, legend.width, FAR - below),
    ] {
        out.push(DisplayItem::PushClip { rect: clip, radii: BorderRadii::ZERO });
        out.push(border.clone());
        out.push(DisplayItem::PopClip);
    }
}

/// The decorations of a box, drawn on `rect`.
pub(crate) fn node_decor(n: &makepad_web_layout::PaintNode, rect: Rect, content: Rect,
    skip_background: bool, is_root: bool, ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
    // A skipped legend leaves no gap.
    match n.fieldset_legend().filter(|_| !crate::skips_node_contents(n)) {
        Some(legend) => fieldset_decor(&n.style, rect, content, legend, skip_background, is_root, ctx, out),
        None => decor(&n.style, rect, content, skip_background, is_root, ctx, out),
    }
}

/// [`decor`] for a box with `corner-shape` corners: every edge is a polygon.
fn shaped_decor(
    shape: &Shaped,
    style: &ComputedStyle,
    rect: Rect,
    content: Rect,
    (skip_background, is_root): (bool, bool),
    ctx: BgContext<'_>,
    out: &mut Vec<DisplayItem>,
) {
    let bs = &style.box_style;
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    if !bs.paint.box_shadow.is_empty() {
        shape.outer_shadows(style, opaque_border_box(bs, skip_background), out);
    }
    if !is_root && !bs.fx.backdrop_filter.is_empty() {
        // A non-isolating group: the filter reads what is under the shape's clip layer.
        out.push(DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: false });
        out.push(shape.clip([0.0; 4]));
        backdrop_with_color(bs, rect, BorderRadii::ZERO, style.inherited.color, out);
        out.push(DisplayItem::PopClip);
        out.push(DisplayItem::PopGroup);
    }
    let painted = bs.paint.background_color.a > 0 || !bs.paint.background_images.is_empty();
    if !skip_background && painted && has_special_bg_clip(bs) {
        // `border-area` and `text` mask the background with shapes of their own.
        paint_background(style, rect, content, ctx, out);
    }
    // An opaque border of one colour round an opaque background is painted as the whole shape
    // with the background on top, so the background never shows through its antialiased edge.
    let color = bs.paint.border_color[0];
    let image = style.border_image().is_some();
    let underlay = !image && !skip_background && !has_special_bg_clip(bs) && bs.paint.background_color.a == 255 && color.a == 255
        && (0..4).all(|i| widths[i] > 0.0 && bs.paint.border_color[i] == color && bs.paint.border_style[i] == BorderStyle::Solid)
        && !bs.paint.box_shadow.iter().any(|s| s.inset);
    if underlay {
        out.push(shape.clip([0.0; 4]));
        out.push(DisplayItem::FillRect { rect, color, radii: BorderRadii::ZERO });
        out.push(DisplayItem::PopClip);
    }
    if !skip_background && painted && !has_special_bg_clip(bs) {
        // The background takes its shape from the clip, so it is painted square.
        let mut square = style.clone();
        square.box_style.paint_mut().border_radius = Default::default();
        if let Some(ext) = square.box_style.ext.as_mut() {
            ext.border_radius_v = None;
        }
        let insets = match bs.background_clip() {
            BackgroundClip::BorderBox if underlay => widths,
            BackgroundClip::BorderBox => [0.0; 4],
            BackgroundClip::PaddingBox => widths,
            BackgroundClip::ContentBox => [content.y - rect.y, rect.right() - content.right(),
                rect.bottom() - content.bottom(), content.x - rect.x],
        };
        out.push(shape.clip(insets));
        paint_background(&square, rect, content, ctx, out);
        out.push(DisplayItem::PopClip);
    }
    shape.inset_shadows(style, out);
    // A border image is not clipped by the corner shapes (CSS Backgrounds 3 §5).
    if !underlay && !(image && crate::border_image::paint(style, rect, out)) {
        shape.border([0.0; 4], widths, bs.paint.border_color, bs.paint.border_style, out);
    }
}

/// CSS Break 3 §5.4 (`box-decoration-break: slice`) for a multi-line inline fragment:
/// shadows are computed on the unbroken virtual strip and sliced at fragment breaks.
pub(crate) fn inline_decor_sliced(
    style: &ComputedStyle,
    rect: Rect,
    content: Rect,
    virt: Rect,
    is_first: bool,
    is_last: bool,
    ctx: BgContext<'_>,
    out: &mut Vec<DisplayItem>,
) {
    if !visible(style) {
        return;
    }
    let bs = &style.box_style;
    if rect.width <= 0.0 && rect.height <= 0.0 {
        return;
    }
    let x0 = if is_first { -1.0e6 } else { rect.x };
    let x1 = if is_last { 1.0e6 } else { rect.right() };
    let slice_clip = Rect::new(x0, -1.0e6, (x1 - x0).max(0.0), 2.0e6);
    let virt_outer = radii(style, virt);
    if bs.paint.box_shadow.iter().any(|s| !s.inset) {
        out.push(DisplayItem::PushClip { rect: slice_clip, radii: BorderRadii::ZERO });
        outer_shadows(style, virt, virt_outer, out);
        out.push(DisplayItem::PopClip);
    }
    backdrop_with_color(bs, rect, radii(style, rect), style.inherited.color, out);
    let virtual_content = Rect::new(virt.x + content.x - rect.x, content.y,
        (virt.width - (rect.width - content.width)).max(0.0), content.height);
    let start = out.len();
    out.push(DisplayItem::PushClip { rect, radii: BorderRadii::ZERO });
    paint_background(style, virt, virtual_content, ctx, out);
    inset_shadows(style, virt, virt_outer, out);
    let image = crate::border_image::paint(style, virt, out);
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    if !image && (0..4).any(|i| widths[i] > 0.0 && !matches!(bs.paint.border_style[i], BorderStyle::None | BorderStyle::Hidden)
        && bs.paint.border_color[i].a > 0) {
        out.push(DisplayItem::from(BorderData { rect: virt, widths: w, colors: bs.paint.border_color, styles: bs.paint.border_style, radii: virt_outer }));
    }
    if out.len() == start + 1 { out.pop(); } else { out.push(DisplayItem::PopClip); }
}

pub(crate) fn has_outline(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    bs.paint.outline_width > 0.0 && bs.paint.outline_color.a > 0 && visible(style)
        && !matches!(bs.paint.outline_style, BorderStyle::None | BorderStyle::Hidden)
}

pub(crate) fn backdrop(bs: &BoxStyle, rect: Rect, radii: BorderRadii, out: &mut Vec<DisplayItem>) {
    backdrop_with_color(bs, rect, radii, Color::BLACK, out);
}

pub(crate) fn backdrop_with_color(bs: &BoxStyle, rect: Rect, radii: BorderRadii, color: Color, out: &mut Vec<DisplayItem>) {
    if let Some(css) = crate::software::svg_defs_bridge::svg_backdrop_filter(bs) {
        // Capture the backdrop as SourceGraphic inside the SVG filter. Clip its result,
        // including pixels generated by a flood outside the original source.
        out.push(DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: false });
        out.push(DisplayItem::PushClip { rect, radii });
        out.push(DisplayItem::from(SvgFilterData { bounds: rect, bbox: rect, svg: makepad_web_types::SvgHandle::DOC_DEFS,
            filter: css.to_owned(), current_color: color }));
        out.push(DisplayItem::from(BackdropFilterData { rect, radii: BorderRadii::ZERO, ops: vec![makepad_web_types::FilterOp::Blur(0.0)] }));
        out.push(DisplayItem::PopFilter);
        out.push(DisplayItem::PopClip);
        out.push(DisplayItem::PopGroup);
    } else if !bs.fx.backdrop_filter.is_empty() {
        out.push(DisplayItem::from(BackdropFilterData { rect, radii, ops: crate::effects::filter_ops(&bs.fx.backdrop_filter) }));
    }
}

/// Stands in for the content box where only the border box is at hand.
fn padding_box(style: &ComputedStyle, rect: Rect) -> Rect {
    let w = style.box_style.border_width;
    Rect::new(rect.x + w.left, rect.y + w.top, (rect.width - w.horizontal()).max(0.0), (rect.height - w.vertical()).max(0.0))
}

pub(crate) fn outline(style: &ComputedStyle, rect: Rect, out: &mut Vec<DisplayItem>) {
    let bs = &style.box_style;
    let outer = radii(style, rect);
    if let Some(shape) = crate::border_shape::Shaped::of(style, rect, padding_box(style, rect)) {
        shape.outline(style, out);
        return;
    }
    if let Some(shape) = Shaped::of(style, rect) {
        shape.outline(style, out);
        return;
    }
    let outset = bs.paint.outline_offset + bs.paint.outline_width;
    let corner = |radius: f32| if radius > 0.0 { (radius + outset).max(0.0) } else { 0.0 };
    out.push(DisplayItem::from(BorderData {
        rect: Rect::new(rect.x - outset, rect.y - outset,
                        (rect.width + 2.0 * outset).max(0.0), (rect.height + 2.0 * outset).max(0.0)),
        widths: EdgeSizes::all(bs.paint.outline_width),
        colors: [bs.paint.outline_color; 4],
        styles: [bs.paint.outline_style; 4],
        radii: BorderRadii { tl: corner(outer.tl), tr: corner(outer.tr), br: corner(outer.br), bl: corner(outer.bl) },
    }));
}

pub(crate) fn content_radii_of(outer: BorderRadii, border: Rect, content: Rect) -> BorderRadii {
    let (left, top) = (content.x - border.x, content.y - border.y);
    let (right, bottom) = (border.right() - content.right(), border.bottom() - content.bottom());
    let inner = |r: f32, a: f32, b: f32| (r - a.max(b)).max(0.0);
    BorderRadii {
        tl: inner(outer.tl, top, left),
        tr: inner(outer.tr, top, right),
        br: inner(outer.br, bottom, right),
        bl: inner(outer.bl, bottom, left),
    }
}

/// Reconstruct each fragmented box in its original block direction, once per display list.
/// Each slice gets the origin of the stitched box in its own column's coordinates.
pub(crate) fn stitched_boxes(tree: &makepad_web_layout::PaintableTree) -> std::collections::HashMap<usize, Rect> {
    let mut groups = std::collections::HashMap::<_, Vec<usize>>::new();
    for (i, n) in tree.nodes.iter().enumerate() {
        if n.fragment_count <= 1 { continue }
        // The grid box of a captioned table is anonymous: it goes by its wrapper.
        let wrapper = n.parent.map(|p| &tree.nodes[p])
            .filter(|p| n.id.is_none() && p.style.box_style.display == makepad_web_css::Display::Table);
        if let Some(id) = n.id.or_else(|| wrapper.and_then(|p| p.id)) {
            groups.entry((id, n.fragment_count, n.id.is_none())).or_default().push(i);
        }
    }
    let mut result = std::collections::HashMap::new();
    for slices in groups.values_mut() {
        slices.sort_by_key(|&i| tree.nodes[i].fragment_index);
        let mode = tree.nodes[slices[0]].style.inherited.writing_mode();
        let vertical = mode.is_vertical();
        let extent = |r: Rect| if vertical { r.width } else { r.height };
        let total: f32 = slices.iter().map(|&i| extent(tree.nodes[i].border_box)).sum();
        let mut offset = 0.0;
        for &i in slices.iter() {
            let r = tree.nodes[i].border_box;
            let virt = if mode == makepad_web_css::WritingMode::VerticalRl {
                Rect::new(r.right() + offset - total, r.y, total, r.height)
            } else if vertical {
                Rect::new(r.x - offset, r.y, total, r.height)
            } else {
                Rect::new(r.x, r.y - offset, r.width, total)
            };
            result.insert(i, virt);
            offset += extent(r);
        }
    }
    result
}

pub(crate) fn block_decor_sliced(n: &makepad_web_layout::PaintNode, virt: Rect, skip_bg: bool,
    root: bool, ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
    let r = n.border_box;
    // Leave exterior shadows visible at real edges, and cut only at column breaks.
    let x0 = if virt.x < r.x - 0.01 { r.x } else { -1.0e6 };
    let y0 = if virt.y < r.y - 0.01 { r.y } else { -1.0e6 };
    let x1 = if virt.right() > r.right() + 0.01 { r.right() } else { 1.0e6 };
    let y1 = if virt.bottom() > r.bottom() + 0.01 { r.bottom() } else { 1.0e6 };
    let c = n.content_rect();
    let content = Rect::new(virt.x + c.x - r.x, virt.y + c.y - r.y,
        virt.width + c.width - r.width, virt.height + c.height - r.height);
    out.push(DisplayItem::PushClip { rect: Rect::new(x0, y0, x1 - x0, y1 - y0), radii: BorderRadii::ZERO });
    node_decor(n, virt, content, skip_bg, root, ctx, out);
    out.push(DisplayItem::PopClip);
}
