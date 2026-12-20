#![forbid(unsafe_code)]
//! What one box paints inside itself and where it clips: replaced and form-control
//! content fitted with `object-fit` / `object-view-box`, the content-box radii, the
//! `overflow` clip rectangle and the scroll offset a scroll container applies.

use crate::background::{backdrop_with_color, content_radii_of, inner_radii, radii};
use crate::painter::visible;
use makepad_web_css::{ObjectFit, ObjectPosition};
use makepad_web_layout::{PaintContent, PaintNode};
use makepad_web_types::{BorderRadii, Color, DisplayItem, FormControlData, FormControlKind, Point, Rect, Size};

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

pub(crate) const RANGE_ACCENT: Color = Color::rgb(0x1a, 0x73, 0xe8);

/// Slider geometry in inline coordinates. The thumb's edges reach the two track ends.
pub(crate) fn range_thumb(rect: Rect, value: f32) -> Rect {
    let diameter = rect.height.clamp(12., 20.).min(rect.width);
    let pos = if value.is_finite() { value.clamp(0., 1.) } else { 0.5 };
    Rect::new(rect.x + (rect.width - diameter) * pos, rect.y + (rect.height - diameter) * 0.5, diameter, diameter)
}

/// True when a form control is drawn with its native look. A button, text field or select with
/// an author background or border, and any control with `appearance: none`, is its CSS box
/// instead (CSS UI 4 §7.2).
pub(crate) fn has_face(bs: &makepad_web_css::BoxStyle, kind: &FormControlKind) -> bool {
    if bs.paint.appearance_none { return false; }
    // A menulist button uses the CSS border and background around its label.
    if matches!(kind, FormControlKind::Select { .. })
        && bs.ext.as_ref().is_some_and(|e| !e.select_listbox
            && e.extra(makepad_web_css::PropId::Appearance) == Some("menulist-button"))
    {
        return false;
    }
    !(text_control(kind) && bs.paint.author_face)
}

pub(crate) fn content(n: &PaintNode, texts: &mut makepad_web_types::DisplayList, out: &mut Vec<DisplayItem>) {
    // Inline `<svg>` handles `visibility: hidden` per-node inside `software_svg` so hidden
    // shapes with filters (e.g. `<feFlood>`) and `visibility="visible"` descendants still render.
    let inline_svg = matches!(n.content, PaintContent::Svg(svg) if (svg.0 & (1u64 << 63)) != 0);
    if !visible(&n.style) && !inline_svg {
        return;
    }
    let bs = &n.style.box_style;
    if let PaintContent::Form(kind) = &n.content {
        backdrop_with_color(bs, n.border_box, radii(&n.style, n.border_box), n.style.inherited.color, out);
        let face = has_face(bs, kind);
        // Center the single em box within the field's line height. During
        // editing the control renderer scrolls the text to keep the caret in view.
        if let FormControlKind::TextInput { value, focused: false, password: false, .. } = &**kind {
            if !value.is_empty() && bs.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::Appearance)) == Some("base") {
                let area = n.content_rect();
                let ink = &n.style.inherited;
                let font = ink.font();
                let origin = Point::new(area.x, area.y + (area.height - font.size_px) * 0.5);
                out.push(DisplayItem::PushClip { rect: area, radii: content_radii(n) });
                out.push(texts.text_run(origin, area.width, value, &font, ink.color, Default::default()));
                out.push(DisplayItem::PopClip);
                return;
            }
        }
        let scheme = n.style.inherited.color_scheme;
        if face && scheme.is_dark(scheme.prefers_dark) {
            if let FormControlKind::Checkbox { checked } | FormControlKind::Radio { checked } = &**kind {
                // Emit the themed face as primitives so all backends see the same palette.
                let rect = n.border_box;
                let radii = if matches!(&**kind, FormControlKind::Radio { .. }) {
                    BorderRadii::all(rect.width.min(rect.height) * 0.5)
                } else { BorderRadii::ZERO };
                out.push(DisplayItem::FillRect { rect, radii, color: scheme.system_color("field").unwrap() });
                out.push(DisplayItem::from(makepad_web_types::BorderData {
                    rect, radii, widths: makepad_web_types::EdgeSizes::all(1.0),
                    colors: [scheme.system_color("buttonborder").unwrap(); 4],
                    styles: [makepad_web_types::BorderStyle::Solid; 4],
                }));
                if *checked {
                    let color = n.style.inherited.accent_color.unwrap_or_else(|| scheme.system_color("accentcolor").unwrap());
                    let rect = Rect::new(rect.x + 3., rect.y + 3., (rect.width - 6.).max(0.), (rect.height - 6.).max(0.));
                    out.push(DisplayItem::FillRect { rect, radii, color });
                }
                return;
            }
        }
        let mut rect = n.border_box;
        let mut transform = None;
        if let FormControlKind::Range { value, .. } = &**kind {
            // The minimum is at inline-start. Both renderers draw a slider
            // left to right, so turn its local axis along with the thumb.
            let mode = n.style.inherited.writing_mode();
            let reverse = mode.is_inline_reversed(n.style.inherited.direction);
            if mode.is_vertical() {
                let (dy, y) = if reverse { (-1., rect.bottom()) } else { (1., rect.y) };
                transform = Some([0., dy, -1., 0., rect.right(), y]);
                rect = Rect::new(0., 0., rect.height, rect.width);
            } else if reverse {
                transform = Some([-1., 0., 0., 1., rect.right(), rect.y]);
                rect = Rect::new(0., 0., rect.width, rect.height);
            }
            if let Some(matrix) = transform { out.push(DisplayItem::PushTransform(matrix)); }
            if !face {
                // Removing the track's appearance leaves the slider thumb.
                let rect = range_thumb(rect, *value);
                let color = n.style.inherited.accent_color.unwrap_or(RANGE_ACCENT);
                out.push(DisplayItem::FillRect { rect, radii: BorderRadii::all(rect.width * 0.5), color });
            }
        }
        if face || text_control(kind) {
            out.push(DisplayItem::from(FormControlData {
                rect,
                kind: (**kind).clone(),
                font_size: n.style.inherited.font_size,
                disabled: false,
                face,
                accent: n.style.inherited.accent_color,
                ink: n.style.inherited.color,
            }));
        }
        if transform.is_some() { out.push(DisplayItem::PopTransform); }
        return;
    }
    let area = n.content_rect();
    // `object-view-box` (CSS Images 5 §3): the view box stands in for the natural size, and
    // the whole picture is drawn scaled and placed with it; the content edge clips it.
    let view = resolved_view_box(bs, n);
    let intrinsic = view.map_or(n.intrinsic_size(), |(_, v)| Some(Size::new(v.width, v.height)));
    // With cover scale-down use the smaller of the cover and none concrete sizes.
    let fit = if bs.ext.as_deref().and_then(|e| e.object_fit_css) == Some("cover scale-down")
        && intrinsic.is_some_and(|s| s.width < area.width || s.height < area.height) {
        ObjectFit::None
    } else {
        bs.misc.object_fit
    };
    let fitted = fit_object(area, intrinsic, fit, &bs.misc.object_position);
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
    // Keep the content-edge rounding of a fitted picture. A picture that
    // overflows visibly can extend past that edge unless a view box crops it.
    // Inline SVG with a single clipped axis has no rounded clip (CSSWG #7434).
    let visible_overflow = overflows && !inline_svg && !cx && !cy && view.is_none();
    let clip = if (inline_svg && single_axis_clip) || visible_overflow {
        false
    } else {
        (radii != BorderRadii::ZERO || (overflows && !already_clipped)) && !own_overflow_clip_is(n, area, radii)
    };
    if clip {
        out.push(crate::corner_shape::box_clip(n, area, radii));
    }
    // Raster pictures only: a vector image redraws at every scale.
    let pixelated = !matches!(n.content, PaintContent::Svg(_)) && pixelated(&n.style);
    if pixelated {
        out.push(DisplayItem::SetImageRendering { pixelated: true });
    }
    // Inline SVG user units live in the element's local viewport. A zoom
    // changes the mapping to the document, including unitless path data.
    let viewport = view.map(|(natural, _)| natural).or_else(|| {
        if !inline_svg { return None }
        let z = n.style.inherited.effective_zoom() as f32;
        (z != 1.0 && rect.width > 0. && rect.height > 0.).then(|| Size::new(rect.width / z, rect.height / z))
    });
    if let (PaintContent::Svg(svg), Some(natural)) = (&n.content, viewport) {
        // Resolve percentages and the SVG viewBox in the original viewport. The
        // view rectangle may then scale that image differently along the two axes.
        out.push(DisplayItem::PushTransform([rect.width / natural.width, 0., 0., rect.height / natural.height, rect.x, rect.y]));
        out.push(DisplayItem::DrawSvg { rect: Rect::new(0., 0., natural.width, natural.height), svg: *svg });
        out.push(DisplayItem::PopTransform);
    } else {
        out.push(item);
    }
    if pixelated {
        out.push(DisplayItem::SetImageRendering { pixelated: false });
    }
    if clip {
        out.push(DisplayItem::PopClip);
    }
}

/// Whether `style` asks for pictures resampled nearest neighbour (CSS Images 3
/// `image-rendering: pixelated | crisp-edges`).
pub(crate) fn pixelated(style: &makepad_web_css::ComputedStyle) -> bool {
    matches!(style.inherited.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::ImageRendering)), Some("pixelated" | "crisp-edges"))
}

/// Returns the natural picture size and the view rectangle in that picture's pixels.
fn resolved_view_box(bs: &makepad_web_css::BoxStyle, n: &PaintNode) -> Option<(Size, Rect)> {
    let raw = bs.ext.as_deref()?.extra(makepad_web_css::PropId::ObjectViewBox)?;
    if let Some(applied) = parse_applied_view_box(raw) {
        return Some(applied);
    }
    // A direct layout caller supplies the picture's natural dimensions. An SVG carrying
    // the default object size has no natural dimensions to crop.
    let natural = n.intrinsic_size()
        .filter(|s| !(matches!(n.content, PaintContent::Svg(_)) && *s == Size::new(300.0, 150.0)))
        .filter(|s| s.width.is_finite() && s.height.is_finite() && s.width > 0.0 && s.height > 0.0)?;
    Some((natural, view_box(bs, natural)?))
}

/// Reads the four pixel insets and two natural dimensions recorded on runtime's used style.
fn parse_applied_view_box(raw: &str) -> Option<(Size, Rect)> {
    let mut parts = raw.strip_prefix("inset(")?.strip_suffix(')')?.split(' ');
    let mut nums = [0.0f32; 6];
    for slot in &mut nums {
        let v = parts.next()?.strip_suffix("px")?.parse::<f32>().ok()?;
        if !v.is_finite() {
            return None;
        }
        *slot = v;
    }
    if parts.next().is_some() {
        return None;
    }
    let [t, r, b, l, nw, nh] = nums;
    let (w, h) = (nw - l - r, nh - t - b);
    (nw > 0.0 && nh > 0.0 && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0)
        .then(|| (Size::new(nw, nh), Rect::new(l, t, w, h)))
}

/// The `object-view-box` of a replaced box in its natural `size`'s pixels, `None` for `none`
/// or an empty box. Insets are from the natural edges, percentages of the natural size.
fn view_box(bs: &makepad_web_css::BoxStyle, size: Size) -> Option<Rect> {
    let makepad_web_css::ObjectViewBox::Inset { edges: [t, r, b, l] } = bs.object_view_box() else { return None };
    let (x, y) = (l.resolve(size.width), t.resolve(size.height));
    let w = size.width - x - r.resolve(size.width);
    let h = size.height - y - b.resolve(size.height);
    (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then(|| Rect::new(x, y, w, h))
}

/// The radii of the content edge of a box.
fn content_radii(n: &PaintNode) -> BorderRadii {
    content_radii_of(radii(&n.style, n.border_box), n.border_box, n.content_rect())
}

pub(crate) fn line_clamp_float_clip(n: &PaintNode) -> Rect {
    let x0 = n.content_rect().x.min(0.0) - 65536.0;
    let y0 = n.content_rect().y.min(0.0) - 65536.0;
    let x1 = n.content_rect().right().max(0.0) + 65536.0;
    Rect::new(x0, y0, (x1 - x0).max(0.0), (n.content_rect().bottom() - y0).max(0.0))
}

pub(crate) fn styled_scrollbar(n: &PaintNode) -> bool {
    n.style.box_style.scrollbar_thickness(&n.style.inherited) > 0.
}

pub(crate) fn scrollbars(tree: &makepad_web_layout::PaintableTree, i: usize, viewport: Size, items: &mut Vec<DisplayItem>) {
    use makepad_web_css::{Direction, Overflow};
    use makepad_web_types::Color;
    let Some(n) = tree.nodes.get(i) else { return };
    let thickness = n.style.box_style.scrollbar_thickness(&n.style.inherited);
    if thickness == 0. || !visible(&n.style) { return; }
    let bs = &n.style.box_style;
    let axes = (bs.overflow_x, bs.overflow_y);
    let (outer, port, size, offset, (ox, oy)) = if i == 0 {
        (Rect::new(0., 0., viewport.width, viewport.height), tree.viewport, tree.content_size, tree.viewport_scroll, tree.body_overflow.unwrap_or(axes))
    } else {
        let (r, b) = (n.border_box, bs.border_width);
        let outer = Rect::new(r.x + b.left, r.y + b.top, r.width - b.horizontal(), r.height - b.vertical());
        (outer, Size::new(n.padding_box.width, n.padding_box.height), n.scroll_size(), effective_scroll_offset(n), axes)
    };
    let show = |o, delta| o == Overflow::Scroll || (o == Overflow::Auto || (i == 0 && o == Overflow::Visible)) && delta > 0.;
    let dx = (size.width - port.width).max(0.);
    let dy = (size.height - port.height).max(0.);
    let (x, y) = (show(ox, dx), show(oy, dy));
    if !(x || y) || outer.width <= 0. || outer.height <= 0. { return; }
    let thickness = outer.width.min(outer.height).min(thickness);
    let left = !n.style.inherited.writing_mode().is_vertical() && n.style.inherited.direction == Direction::Rtl;
    let [thumb, track] = n.style.inherited.scrollbar_colors().unwrap_or([Color::rgb(120, 120, 120), Color::rgb(240, 240, 240)]);
    let (min, _) = crate::scroll_bounds(&n.style, Point::new(dx, dy));
    if i != 0 {
        items.push(crate::corner_shape::box_clip(n, outer, overflow_clip(n).1));
    }
    let mut bar = |horizontal: bool, length: f32, extent: f32, delta: f32, pos: f32| {
        if length <= 0. { return; }
        let rect = |start, len| if horizontal {
            let x = outer.x + if y && left { thickness } else { 0. };
            Rect::new(x + start, outer.bottom() - thickness, len, thickness)
        } else {
            Rect::new(if left { outer.x } else { outer.right() - thickness }, outer.y + start, thickness, len)
        };
        items.push(DisplayItem::FillRect { rect: rect(0., length), color: track, radii: BorderRadii::ZERO });
        if delta > 0. {
            let len = (length * extent / (extent + delta)).max(thickness).min(length);
            let start = (length - len) * (pos / delta).clamp(0., 1.);
            items.push(DisplayItem::FillRect { rect: rect(start, len), color: thumb, radii: BorderRadii::ZERO });
        }
    };
    if x { bar(true, outer.width - if y { thickness } else { 0. }, port.width, dx, offset.x - min.x); }
    if y { bar(false, outer.height - if x { thickness } else { 0. }, port.height, dy, offset.y - min.y); }
    if i != 0 { items.push(DisplayItem::PopClip); }
}

pub(crate) fn effective_scroll_offset(n: &PaintNode) -> Point {
    n.effective_scroll_offset()
}

/// The overflow clip edge of a box: its padding box, or on an axis with `overflow: clip` its
/// `overflow-clip-margin` (CSS Overflow 3 §3.2): the visual box pushed out by the margin, its
/// corners following the visual box's, each nonzero radius grown as `outset_radius` says.
/// Whether the box's own overflow clip, which stacking opens around its content, is already
/// exactly `rect` with `radii`: a second identical rounded clip would multiply the corners'
/// antialiased coverage by itself (`c` becomes `c²`).
pub(crate) fn own_overflow_clip_is(n: &PaintNode, rect: Rect, radii: BorderRadii) -> bool {
    let (cx, cy) = n.style.box_style.clip_axes();
    let contained = n.style.box_style.has_paint_containment();
    let (cx, cy) = (cx || contained, cy || contained);
    cx && cy && n.parent.is_some() && effective_scroll_offset(n) == Point::ZERO && overflow_clip(n) == (rect, radii)
}

/// Whether the box clips its contents: an `overflow` other than `visible` on an axis, or paint
/// containment, which clips both like `overflow: clip` (CSS Contain 2 §3.3).
pub(crate) fn clips_contents(bs: &makepad_web_css::BoxStyle) -> bool {
    bs.clips_overflow() || bs.has_paint_containment()
}

pub(crate) fn overflow_clip(n: &PaintNode) -> (Rect, BorderRadii) {
    use makepad_web_css::{Overflow, VisualBox};
    let bs = &n.style.box_style;
    let contained = bs.has_paint_containment();
    let (clip_x, clip_y) = bs.clip_axes();
    let (clip_x, clip_y) = (clip_x || contained, clip_y || contained);
    let scrolls = |o| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
    let outer = radii(&n.style, n.border_box);
    if scrolls(bs.overflow_x) || scrolls(bs.overflow_y) {
        // CSS Overflow 4 §3.2: a scroll container's overflow clip edge may move in from its
        // padding box (to its content box, or by a negative margin) but never past it; a
        // `border-box` value is ignored, offset and all.
        let (visual, margin) = bs.overflow_clip_margin();
        let inner = inner_radii(&n.style, outer);
        let (edge, edge_radii) = match visual {
            VisualBox::ContentBox => (n.content_rect(), content_radii_of(outer, n.border_box, n.content_rect())),
            VisualBox::PaddingBox if margin < 0.0 => (n.padding_box, inner),
            _ => return (n.padding_box, inner),
        };
        let pad = n.padding_box;
        let (x0, y0) = ((edge.x - margin).max(pad.x), (edge.y - margin).max(pad.y));
        let (x1, y1) = ((edge.right() + margin).min(pad.right()), (edge.bottom() + margin).min(pad.bottom()));
        let rect = Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
        let grow = |r: f32| crate::effects::outset_radius(r, margin, edge.width.min(edge.height));
        let r = edge_radii;
        return (rect, BorderRadii { tl: grow(r.tl), tr: grow(r.tr), br: grow(r.br), bl: grow(r.bl) });
    }
    let (margin_x, margin_y) = (bs.overflow_x == Overflow::Clip || contained, bs.overflow_y == Overflow::Clip || contained);
    let (visual, margin) = if margin_x || margin_y { bs.overflow_clip_margin() } else { (VisualBox::PaddingBox, 0.0) };
    let edge = match visual {
        VisualBox::BorderBox => n.border_box,
        VisualBox::PaddingBox => n.padding_box,
        VisualBox::ContentBox => n.content_rect(),
    };
    let mut rect = n.padding_box;
    if margin_x { (rect.x, rect.width) = (edge.x - margin, edge.width + 2.0 * margin); }
    if margin_y { (rect.y, rect.height) = (edge.y - margin, edge.height + 2.0 * margin); }
    if clip_x && clip_y {
        if !(margin_x && margin_y) {
            return (rect, inner_radii(&n.style, outer));
        }
        // The edge's corners are the padding box's, moved out by the margin and by how far the
        // visual box lies outside the padding box (in for the content box): outward like a
        // box-shadow spread, inward by plain subtraction (CSS Overflow 4 §3.2).
        let pad = n.padding_box;
        let inner = inner_radii(&n.style, outer);
        let offset = |side_edge: f32, side_pad: f32| side_pad - side_edge;
        let shift = |a: f32, b: f32| margin + a.max(b);
        let (l, t) = (offset(edge.x, pad.x), offset(edge.y, pad.y));
        let (r_, b_) = (offset(pad.right(), edge.right()), offset(pad.bottom(), edge.bottom()));
        let min_side = pad.width.min(pad.height);
        let corner = |r: f32, d: f32| if d >= 0.0 { crate::effects::outset_radius(r, d, min_side) } else { (r + d).max(0.0) };
        return (rect, BorderRadii {
            tl: corner(inner.tl, shift(l, t)),
            tr: corner(inner.tr, shift(r_, t)),
            br: corner(inner.br, shift(r_, b_)),
            bl: corner(inner.bl, shift(l, b_)),
        });
    }
    if !clip_x { (rect.x, rect.width) = (-1.0e6, 2.0e6); }
    if !clip_y { (rect.y, rect.height) = (-1.0e6, 2.0e6); }
    (rect, BorderRadii::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, Edges, LengthOrAuto, LengthPercentage, Overflow, PropId};
    use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_types::{FixedTextMeasurer, ImageHandle, PictureRef, SvgHandle};

    fn picture_items(picture: PictureRef, raw: &str, intrinsic: Size, area: Size, fit: ObjectFit) -> Vec<DisplayItem> {
        let mut bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(area.width), height: LengthOrAuto::px(area.height), ..Default::default() }.with_misc(|g| g.object_fit = fit);
        bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ObjectViewBox, Some(raw.to_owned()));
        let mut img = LayoutInputNode::element(2, "img", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut img {
            match picture {
                PictureRef::Image(handle) => replaced.content = Some(makepad_web_layout::PaintContent::Image(handle)),
                PictureRef::Svg(handle) => replaced.content = Some(makepad_web_layout::PaintContent::Svg(handle)),
            }
            replaced.intrinsic_size = Some(intrinsic);
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![img]);
        let tree = compute_layout(&root, area, &mut FixedTextMeasurer);
        crate::build_display_list(&tree, area).items
    }

    #[test]
    fn object_view_box_raw_percent_raw_px_and_runtime_encoded_produce_identical_draw_rects() {
        let image = PictureRef::Image(ImageHandle(1));
        let natural = Size::new(100.0, 50.0);
        let assert_draw = |raw, intrinsic, area, fit, expected| {
            let items = picture_items(image, raw, intrinsic, area, fit);
            let rect = items.iter().find_map(|i| match i {
                DisplayItem::DrawImage { rect, .. } => Some(*rect),
                _ => None,
            });
            assert_eq!(rect, Some(expected), "{raw}");
        };
        for (raw, intrinsic) in [
            ("inset(0px 0px 0px 50%)", natural),
            ("inset(0px 0px 0px 50px)", natural),
            ("inset(0px 0px 0px 50px 100px 50px)", Size::new(50.0, 50.0)),
        ] {
            assert_draw(raw, intrinsic, Size::new(100.0, 100.0), ObjectFit::Contain, Rect::new(-100.0, 0.0, 200.0, 100.0));
        }
        let expanded = Size::new(150.0, 100.0);
        for (raw, intrinsic) in [
            ("inset(-25px -25px -25px -25px)", natural),
            ("inset(-25px -25px -25px -25px 100px 50px)", expanded),
        ] {
            assert_draw(raw, intrinsic, expanded, ObjectFit::Fill, Rect::new(25.0, 25.0, 100.0, 50.0));
        }

        let (left, top) = (33.333332f32, 16.666666f32);
        let encoded = format!("inset({top}px 1px 2px {left}px 100px 50px)");
        assert_eq!(parse_applied_view_box(&encoded),
            Some((natural, Rect::new(left, top, 100.0 - left - 1.0, 50.0 - top - 2.0))), "fractional insets round-trip");
        for invalid in [
            "inset(0px 0px 0px 0px)",
            "inset(0px 0px 0px 0px 100px 50px 0px)",
            "inset(0px 40px 0px 60px 100px 50px)",
            "inset(25px 0px 25px 0px 100px 50px)",
            "inset(-1px -1px -1px -1px 0px 50px)",
            "inset(NaNpx 0px 0px 0px 100px 50px)",
        ] {
            assert_eq!(parse_applied_view_box(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn visible_overflow_keeps_the_whole_object_outside_a_rounded_box() {
        let mut style = ComputedStyle::default().anonymous_block();
        style.box_style.width = LengthOrAuto::px(30.);
        style.box_style.height = LengthOrAuto::px(20.);
        style.box_style.misc_mut().object_fit = ObjectFit::None;
        style.box_style.paint_mut().border_radius = std::array::from_fn(|_| LengthPercentage::Px(4.));
        let mut img = LayoutInputNode::element(2, "img", style, vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut img {
            replaced.content = Some(makepad_web_layout::PaintContent::Image(ImageHandle(1)));
            replaced.intrinsic_size = Some(Size::new(60., 40.));
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![img]);
        let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        let list = crate::build_display_list(&tree, tree.viewport);
        assert!(list.items.iter().any(|i| matches!(i, DisplayItem::DrawImage { rect, .. } if rect.width == 60.)));
        assert!(!list.items.iter().any(|i| matches!(i, DisplayItem::PushClip { .. } | DisplayItem::PushClipShape(_))));
    }

    #[test]
    fn inline_svg_maps_local_user_units_through_zoom() {
        let mut style = ComputedStyle::default().anonymous_block();
        style.box_style.width = LengthOrAuto::px(30.);
        style.box_style.height = LengthOrAuto::px(20.);
        style.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::Zoom, Some("2".into()));
        let mut node = LayoutInputNode::element(2, "svg", style, vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut node { replaced.content = Some(makepad_web_layout::PaintContent::Svg(SvgHandle(1 << 63))); }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![node]);
        let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
        let list = crate::build_display_list(&tree, tree.viewport);
        assert!(list.items.windows(3).any(|items| matches!(items,
            [DisplayItem::PushTransform(m), DisplayItem::DrawSvg { rect, .. }, DisplayItem::PopTransform]
                if *m == [2., 0., 0., 2., 0., 0.] && *rect == Rect::new(0., 0., 30., 20.))));
    }

    #[test]
    fn object_view_box_svg_default_300x150_ignored_while_applied_300x150_view_preserved() {
        let svg = PictureRef::Svg(SvgHandle(1));
        let size = Size::new(300.0, 150.0);
        let raw = picture_items(svg, "inset(0px 0px 0px 50%)", size, size, ObjectFit::Fill);
        assert!(!raw.iter().any(|i| matches!(i, DisplayItem::PushTransform(_))), "default SVG size has no crop");
        assert!(raw.iter().any(|i| matches!(i, DisplayItem::DrawSvg { rect, .. } if *rect == Rect::new(0.0, 0.0, 300.0, 150.0))));
        let applied = picture_items(svg, "inset(-25px -100px -25px -100px 100px 100px)", size, size, ObjectFit::Fill);
        assert!(applied.windows(3).any(|items| matches!(items,
            [DisplayItem::PushTransform(matrix), DisplayItem::DrawSvg { rect, .. }, DisplayItem::PopTransform]
                if *matrix == [1.0, 0.0, 0.0, 1.0, 100.0, 25.0] && *rect == Rect::new(0.0, 0.0, 100.0, 100.0))),
            "the expanded view places the original SVG viewport at (100, 25)");
    }

    #[test]
    fn overflow_clip_margin_corners_grow_like_a_spread_and_shrink_by_subtraction() {
        let clip = |margin: &str| {
            let px = LengthPercentage::Px;
            let mut bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(100.0), height: LengthOrAuto::px(80.0), padding: Edges { top: px(10.0), right: px(10.0), bottom: px(10.0), left: px(10.0) }, overflow_x: Overflow::Clip, overflow_y: Overflow::Clip, ..Default::default() }.with_paint(|g| g.border_radius = [px(30.0), px(30.0), px(30.0), px(2.0)]);
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::OverflowClipMargin, Some(margin.into()));
            let style = ComputedStyle { box_style: bs, ..Default::default() };
            let root = LayoutInputNode::element(1, "div", style, vec![]);
            let tree = compute_layout(&root, Size::new(200.0, 200.0), &mut FixedTextMeasurer);
            let n = tree.nodes.iter().find(|n| n.id == Some(LayoutNodeId(1))).expect("box");
            (overflow_clip(n), n.padding_box)
        };
        let ((rect, r), pad) = clip("4px");
        assert_eq!(rect, Rect::new(pad.x - 4.0, pad.y - 4.0, pad.width + 8.0, pad.height + 8.0));
        assert_eq!((r.tl, r.br), (34.0, 34.0), "a radius larger than the margin grows by it");
        assert!(r.bl > 2.0 && r.bl < 6.0, "a small radius grows less than the margin, as a spread does: {}", r.bl);
        let ((_, r), _) = clip("content-box");
        assert_eq!((r.tl, r.bl), (20.0, 0.0), "the content box's corners are the padding box's less the padding, down to 0");
    }
}
