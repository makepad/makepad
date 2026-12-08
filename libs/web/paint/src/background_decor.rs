#![forbid(unsafe_code)]

use super::*;

pub(crate) fn outer_shadows(style: &ComputedStyle, rect: Rect, outer: BorderRadii, out: &mut Vec<DisplayItem>) {
    for s in style.box_style.box_shadow.iter().rev().filter(|s| !s.inset) {
        if rect.width + 2.0 * s.spread <= 0.0 || rect.height + 2.0 * s.spread <= 0.0 {
            continue;
        }
        out.push(DisplayItem::BoxShadow {
            rect,
            offset: Point::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: s.color,
            radii: outer,
            inset: false,
        });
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
    for s in bs.box_shadow.iter().rev().filter(|s| s.inset) {
        out.push(DisplayItem::BoxShadow {
            rect: padding_rect,
            offset: Point::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: s.color,
            radii: inner_radii(style, outer),
            inset: true,
        });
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
    // The first shadow in the list is the topmost. An empty box can still cast a spread shadow.
    outer_shadows(style, rect, outer, out);
    if empty {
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
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    let drawn = (0..4).any(|i| {
        widths[i] > 0.0
            && !matches!(bs.border_style[i], BorderStyle::None | BorderStyle::Hidden)
            && bs.border_color[i].a > 0
    });
    if drawn {
        out.push(DisplayItem::Border {
            rect,
            widths: w,
            colors: bs.border_color,
            styles: bs.border_style,
            radii: outer,
        });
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
    if bs.box_shadow.iter().any(|s| !s.inset) {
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
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    if (0..4).any(|i| widths[i] > 0.0 && !matches!(bs.border_style[i], BorderStyle::None | BorderStyle::Hidden)
        && bs.border_color[i].a > 0) {
        out.push(DisplayItem::Border { rect: virt, widths: w, colors: bs.border_color, styles: bs.border_style, radii: virt_outer });
    }
    if out.len() == start + 1 { out.pop(); } else { out.push(DisplayItem::PopClip); }
}

pub(crate) fn has_outline(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    bs.outline_width > 0.0 && bs.outline_color.a > 0 && visible(style)
        && !matches!(bs.outline_style, BorderStyle::None | BorderStyle::Hidden)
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
        out.push(DisplayItem::PushSvgFilter { bounds: rect, bbox: rect, svg: makepad_web_types::SvgHandle::DOC_DEFS,
            filter: css.to_owned(), current_color: color });
        out.push(DisplayItem::BackdropFilter { rect, radii: BorderRadii::ZERO, ops: vec![makepad_web_types::FilterOp::Blur(0.0)] });
        out.push(DisplayItem::PopFilter);
        out.push(DisplayItem::PopClip);
        out.push(DisplayItem::PopGroup);
    } else if !bs.backdrop_filter.is_empty() {
        out.push(DisplayItem::BackdropFilter { rect, radii, ops: crate::effects::filter_ops(&bs.backdrop_filter) });
    }
}

pub(crate) fn outline(style: &ComputedStyle, rect: Rect, out: &mut Vec<DisplayItem>) {
    let bs = &style.box_style;
    let outer = radii(style, rect);
    let outset = bs.outline_offset + bs.outline_width;
    let corner = |radius: f32| if radius > 0.0 { (radius + outset).max(0.0) } else { 0.0 };
    out.push(DisplayItem::Border {
        rect: Rect::new(rect.x - outset, rect.y - outset,
                        (rect.width + 2.0 * outset).max(0.0), (rect.height + 2.0 * outset).max(0.0)),
        widths: EdgeSizes::all(bs.outline_width),
        colors: [bs.outline_color; 4],
        styles: [bs.outline_style; 4],
        radii: BorderRadii { tl: corner(outer.tl), tr: corner(outer.tr), br: corner(outer.br), bl: corner(outer.bl) },
    });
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
        if let Some(id) = n.id.filter(|_| n.fragment_count > 1) {
            groups.entry((id, n.fragment_count)).or_default().push(i);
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
    let c = n.content_box;
    let content = Rect::new(virt.x + c.x - r.x, virt.y + c.y - r.y,
        virt.width + c.width - r.width, virt.height + c.height - r.height);
    out.push(DisplayItem::PushClip { rect: Rect::new(x0, y0, x1 - x0, y1 - y0), radii: BorderRadii::ZERO });
    decor(&n.style, virt, content, skip_bg, root, ctx, out);
    out.push(DisplayItem::PopClip);
}
