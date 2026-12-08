//! What one box paints inside itself and where it clips: replaced and form-control
//! content fitted with `object-fit` / `object-view-box`, the content-box radii, the
//! `overflow` clip rectangle and the scroll offset a scroll container applies.

use crate::background::{backdrop_with_color, content_radii_of, inner_radii, radii};
use crate::painter::visible;
use makepad_web_css::{ObjectFit, ObjectPosition};
use makepad_web_layout::{PaintContent, PaintNode};
use makepad_web_types::{BorderRadii, DisplayItem, FormControlKind, Point, Rect, Size};

pub(crate) fn fit_object(content: Rect, intrinsic: Option<Size>, fit: ObjectFit, position: &ObjectPosition) -> Rect {
    let available = Size::new(content.width, content.height);
    let size = match (fit, intrinsic) {
        (ObjectFit::Fill, _) | (_, None) => available,
        (ObjectFit::None, Some(natural)) => natural,
        (_, Some(natural)) if natural.width > 0.0 && natural.height > 0.0 => {
            let x = content.width / natural.width;
            let y = content.height / natural.height;
            let scale = match fit {
                ObjectFit::Cover => x.max(y),
                ObjectFit::ScaleDown => x.min(y).min(1.0),
                _ => x.min(y),
            };
            Size::new(natural.width * scale, natural.height * scale)
        }
        (ObjectFit::ScaleDown, Some(natural)) => Size::new(
            natural.width.min(content.width), natural.height.min(content.height),
        ),
        _ => available,
    };
    Rect::new(content.x + position.x.resolve(content.width - size.width),
              content.y + position.y.resolve(content.height - size.height), size.width, size.height)
}

fn text_control(kind: &FormControlKind) -> bool {
    matches!(kind, FormControlKind::Button { .. } | FormControlKind::TextInput { .. } | FormControlKind::Select { .. })
}

/// True when a form control is drawn with its native look. A button, text field or select with
/// an author background or border, and any control with `appearance: none`, is its CSS box
/// instead (CSS UI 4 §7.2).
pub(crate) fn has_face(bs: &makepad_web_css::BoxStyle, kind: &FormControlKind) -> bool {
    !bs.appearance_none && !(text_control(kind) && bs.author_face)
}

pub(crate) fn content(n: &PaintNode, out: &mut Vec<DisplayItem>) {
    // Inline `<svg>` handles `visibility: hidden` per-node inside `software_svg` so hidden
    // shapes with filters (e.g. `<feFlood>`) and `visibility="visible"` descendants still render.
    let inline_svg = matches!(n.content, PaintContent::Svg(svg) if (svg.0 & (1u64 << 63)) != 0);
    if !visible(&n.style) && !inline_svg {
        return;
    }
    let bs = &n.style.box_style;
    if let PaintContent::Form(kind) = &n.content {
        backdrop_with_color(bs, n.border_box, radii(&n.style, n.border_box), n.style.inherited.color, out);
        // Without its native look only the text of a text control is left of the control itself.
        let face = has_face(bs, kind);
        if face || text_control(kind) {
            out.push(DisplayItem::FormControl {
                rect: n.border_box,
                kind: kind.clone(),
                font_size: n.style.inherited.font_size,
                disabled: false,
                face,
                accent: n.style.inherited.accent_color,
                ink: n.style.inherited.color,
            });
        }
        return;
    }
    let area = n.content_box;
    // `object-view-box` (CSS Images 5 §3): the view box stands in for the natural size, and
    // the whole picture is drawn scaled and placed with it; the content edge clips it.
    // An SVG without natural dimensions comes with the 300×150 default object size, which is
    // not a natural size to take a view box of.
    let natural = n.intrinsic_size.filter(|s| !(matches!(n.content, PaintContent::Svg(_)) && *s == Size::new(300.0, 150.0)));
    let view = natural.filter(|s| s.width > 0. && s.height > 0.).and_then(|natural| view_box(bs, natural).map(|v| (natural, v)));
    let intrinsic = view.map_or(n.intrinsic_size, |(_, v)| Some(Size::new(v.width, v.height)));
    // With cover scale-down use the smaller of the cover and none concrete sizes.
    let fit = if bs.ext.as_deref().and_then(|e| e.object_fit_css) == Some("cover scale-down")
        && intrinsic.is_some_and(|s| s.width < area.width || s.height < area.height) {
        ObjectFit::None
    } else {
        bs.object_fit
    };
    let fitted = fit_object(area, intrinsic, fit, &bs.object_position);
    let rect = match view {
        Some((natural, v)) => {
            let (sx, sy) = (fitted.width / v.width, fitted.height / v.height);
            Rect::new(fitted.x - v.x * sx, fitted.y - v.y * sy, natural.width * sx, natural.height * sy)
        }
        None => fitted,
    };
    let item = match n.content {
        PaintContent::Image(image) => DisplayItem::DrawImage { rect, image },
        PaintContent::Svg(svg) => DisplayItem::DrawSvg { rect, svg },
        PaintContent::Canvas(canvas) => DisplayItem::DrawCanvas { rect, canvas },
        PaintContent::Video(video) => DisplayItem::DrawVideo { rect, video },
        _ => return,
    };
    let radii = content_radii(n);
    let overflows = area.x - rect.x > 1e-3 || area.y - rect.y > 1e-3
        || rect.right() - area.right() > 1e-3 || rect.bottom() - area.bottom() > 1e-3;
    // The usual overflow clip is at the padding edge, before scrolling.
    // Reuse it only when it already clips the same content rectangle.
    let (cx, cy) = bs.clip_axes();
    let single_axis_clip = cx != cy;
    let already_clipped = cx && cy && n.parent.is_some()
        && n.padding_box == area && effective_scroll_offset(n) == Point::ZERO;
    // CSS Overflow 3 / CSSWG #7434: mixing `overflow: clip` and `visible` on perpendicular
    // axes must not round the clipping region or clip the visible axis on inline `<svg>`.
    let clip = if inline_svg && single_axis_clip {
        false
    } else {
        radii != BorderRadii::ZERO || (overflows && !already_clipped)
    };
    if clip {
        out.push(DisplayItem::PushClip { rect: area, radii });
    }
    if let (PaintContent::Svg(svg), Some((natural, _))) = (&n.content, view) {
        // Resolve percentages and the SVG viewBox in the original viewport. The
        // view rectangle may then scale that image differently along the two axes.
        out.push(DisplayItem::PushTransform([rect.width / natural.width, 0., 0., rect.height / natural.height, rect.x, rect.y]));
        out.push(DisplayItem::DrawSvg { rect: Rect::new(0., 0., natural.width, natural.height), svg: *svg });
        out.push(DisplayItem::PopTransform);
    } else {
        out.push(item);
    }
    if clip {
        out.push(DisplayItem::PopClip);
    }
}

/// The `object-view-box` of a replaced box in its natural `size`'s pixels, `None` for `none`
/// or an empty box. Insets are from the natural edges, percentages of the natural size.
fn view_box(bs: &makepad_web_css::BoxStyle, size: Size) -> Option<Rect> {
    let makepad_web_css::ObjectViewBox::Inset { edges: [t, r, b, l] } = bs.object_view_box() else { return None };
    let (x, y) = (l.resolve(size.width), t.resolve(size.height));
    let w = size.width - x - r.resolve(size.width);
    let h = size.height - y - b.resolve(size.height);
    (w > 0.0 && h > 0.0).then(|| Rect::new(x, y, w, h))
}

/// The radii of the content edge of a box.
fn content_radii(n: &PaintNode) -> BorderRadii {
    content_radii_of(radii(&n.style, n.border_box), n.border_box, n.content_box)
}

pub(crate) fn line_clamp_float_clip(n: &PaintNode) -> Rect {
    let x0 = n.content_box.x.min(0.0) - 65536.0;
    let y0 = n.content_box.y.min(0.0) - 65536.0;
    let x1 = n.content_box.right().max(0.0) + 65536.0;
    Rect::new(x0, y0, (x1 - x0).max(0.0), (n.content_box.bottom() - y0).max(0.0))
}

pub(crate) fn effective_scroll_offset(n: &PaintNode) -> Point {
    let bs = &n.style.box_style;
    let scrollable = |o| matches!(
        o,
        makepad_web_css::Overflow::Hidden | makepad_web_css::Overflow::Scroll | makepad_web_css::Overflow::Auto
    );
    Point::new(
        if scrollable(bs.overflow_x) { n.scroll_offset.x } else { 0.0 },
        if scrollable(bs.overflow_y) { n.scroll_offset.y } else { 0.0 },
    )
}

/// The overflow clip edge of a box: its padding box, or on an axis with `overflow: clip` its
/// `overflow-clip-margin` (CSS Overflow 3 §3.2): the visual box pushed out by the margin, its
/// corners following the visual box's, each nonzero radius grown as `outset_radius` says.
pub(crate) fn overflow_clip(n: &PaintNode) -> (Rect, BorderRadii) {
    use makepad_web_css::{Overflow, VisualBox};
    let bs = &n.style.box_style;
    let (clip_x, clip_y) = bs.clip_axes();
    let (margin_x, margin_y) = (bs.overflow_x == Overflow::Clip, bs.overflow_y == Overflow::Clip);
    let (visual, margin) = if margin_x || margin_y { bs.overflow_clip_margin() } else { (VisualBox::PaddingBox, 0.0) };
    let outer = radii(&n.style, n.border_box);
    let (edge, edge_radii) = match visual {
        VisualBox::BorderBox => (n.border_box, outer),
        VisualBox::PaddingBox => (n.padding_box, inner_radii(&n.style, outer)),
        VisualBox::ContentBox => (n.content_box, content_radii_of(outer, n.border_box, n.content_box)),
    };
    let mut rect = n.padding_box;
    if margin_x { (rect.x, rect.width) = (edge.x - margin, edge.width + 2.0 * margin); }
    if margin_y { (rect.y, rect.height) = (edge.y - margin, edge.height + 2.0 * margin); }
    if clip_x && clip_y {
        if !(margin_x && margin_y) {
            return (rect, inner_radii(&n.style, outer));
        }
        let grow = |r: f32| crate::effects::outset_radius(r, margin, edge.width.min(edge.height));
        let r = edge_radii;
        return (rect, BorderRadii { tl: grow(r.tl), tr: grow(r.tr), br: grow(r.br), bl: grow(r.bl) });
    }
    if !clip_x { (rect.x, rect.width) = (-1.0e6, 2.0e6); }
    if !clip_y { (rect.y, rect.height) = (-1.0e6, 2.0e6); }
    (rect, BorderRadii::ZERO)
}
