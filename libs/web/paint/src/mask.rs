#![forbid(unsafe_code)]
//! Masks as display items (CSS Masking 1 §6).
//!
//! A masked box is drawn as `PushMask`, its content, `MaskSource`, its mask, `PopMask`: the
//! content is scaled by the coverage of what is drawn after `MaskSource`, read as alpha or as
//! luminance. The mask layers are the gradient and image fills that paint a background.
//!
//! Several layers are composited as coverage, bottom layer first (§6.8), in a source that is
//! read as alpha. `add` is source-over, so the layer is drawn onto the ones under it.
//! `intersect` nests: the layers under it are the content of an inner mask whose source is the
//! layer. A luminance layer among several is turned into alpha the same way, as black under
//! an inner luminance mask. The operator of the bottom layer has nothing to act on.

use crate::background::{image_layer, layer_box, Layers};
use makepad_web_css::{BackgroundImage, MaskMode, MaskStyle};
use makepad_web_layout::PaintNode;
use makepad_web_types::{BlendMode, BorderRadii, Color, DisplayItem, Rect, SvgHandle, SvgMaskData};

#[path = "mask_composite.rs"]
pub(crate) mod composite;
use composite::MaskComposite;

/// Clip-free mask layers and SVG mask references can reveal ink outside layout overflow.
pub(crate) fn mask_ink_bounds(n: &PaintNode, border: Rect) -> Rect {
    let mut bounds = union(border, n.overflow_rect);
    for shadow in n.style.box_style.paint.box_shadow.iter().filter(|s| !s.inset && s.color.a != 0) {
        let reach = shadow.spread + 3.0 * (shadow.blur.max(0.0) * 0.5).round();
        let ink = Rect::new(border.x + shadow.offset_x - reach, border.y + shadow.offset_y - reach,
            border.width + 2.0 * reach, border.height + 2.0 * reach);
        if ink.width > 0.0 && ink.height > 0.0 {
            bounds = union(bounds, ink);
        }
    }
    bounds
}

/// The id of mask layer `i` when it names an SVG `<mask>` of the document: `url(#id)`.
fn svg_layer(mask: &MaskStyle, i: usize) -> Option<&str> {
    let BackgroundImage::Url(url) = mask.images.get(i)? else { return None };
    url.trim().strip_prefix('#').filter(|id| !id.is_empty())
}

pub(crate) struct MaskGroup {
    /// Where the mask can leave anything of the content: the clip areas of its layers.
    pub(crate) bounds: Rect,
    /// How the source is read.
    pub(crate) luminance: bool,
    pub(crate) source: Vec<DisplayItem>,
}

pub(crate) fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

pub(crate) fn mask_group(n: &PaintNode, mask: &MaskStyle) -> MaskGroup {
    mask_group_in(n, mask, n.border_box, n.content_rect(), None)
}

/// Mask group for one fragment of a multi-line inline box (`box-decoration-break: slice`),
/// positioned relative to the unbroken virtual box `origin_border` and clipped to `clip_box`.
pub(crate) fn mask_group_sliced(n: &PaintNode, mask: &MaskStyle, origin_border: Rect, clip_box: Rect) -> MaskGroup {
    let border = n.border_box;
    let content = n.content_rect();
    let origin_content = Rect::new(
        origin_border.x + (content.x - border.x),
        origin_border.y + (content.y - border.y),
        (origin_border.width - (border.width - content.width)).max(0.0),
        (origin_border.height - (border.height - content.height)).max(0.0),
    );
    mask_group_in(n, mask, origin_border, origin_content, Some(clip_box))
}

/// One mask group over several fragments of a sliced inline box: each slice (`origin_border`,
/// `clip_box`, as [`mask_group_sliced`]) drawn into one source, so it masks content in any of
/// them.
pub(crate) fn mask_group_slices(n: &PaintNode, mask: &MaskStyle, slices: impl IntoIterator<Item = (Rect, Rect)>) -> MaskGroup {
    let mut out: Option<MaskGroup> = None;
    for (origin_border, clip_box) in slices {
        let g = mask_group_sliced(n, mask, origin_border, clip_box);
        out = Some(match out {
            None => g,
            Some(mut o) => {
                o.bounds = union(o.bounds, g.bounds);
                o.source.extend(g.source);
                o
            }
        });
    }
    out.unwrap_or_else(|| mask_group(n, mask))
}

fn mask_group_in(n: &PaintNode, mask: &MaskStyle, origin_border: Rect, origin_content: Rect, clip_override: Option<Rect>) -> MaskGroup {
    let count = mask.images.len();
    // `no-clip` leaves the mask as far as the box's contents reach.
    let ink = mask_ink_bounds(n, origin_border);
    let area = |i: usize| match (clip_override, mask.clips[i % mask.clips.len()]) {
        (Some(clip), _) => (clip, BorderRadii::ZERO),
        (None, _) if svg_layer(mask, i).is_some() => (ink, BorderRadii::ZERO),
        (None, Some(edge)) => layer_box(&n.style, edge, origin_border, origin_content),
        (None, None) => (ink, BorderRadii::ZERO),
    };
    let bounds = (0..count).map(|i| area(i).0).reduce(union).unwrap_or(Rect::ZERO);
    // A layer without a picture stays empty: transparent black, which masks everything out.
    let layer = |i: usize| {
        let mut items = Vec::new();
        let (origin, _) = layer_box(&n.style, mask.origins[i % mask.origins.len()], origin_border, origin_content);
        let (clip, radii) = area(i);
        if let Some(mask_id) = svg_layer(mask, i) {
            // An SVG `<mask>` layer is its coverage of white, read as the `<mask>` says unless
            // `mask-mode` names a mode (§7.1): the layer is then alpha.
            let luminance = match mask.modes[i % mask.modes.len().max(1)] {
                MaskMode::Alpha => Some(false),
                MaskMode::Luminance => Some(true),
                MaskMode::MatchSource => None,
            };
            let svg = SvgHandle::DOC_DEFS;
            items.push(DisplayItem::from(SvgMaskData { bounds: clip, bbox: origin_border, svg, mask_id: mask_id.to_owned(), luminance }));
            items.push(DisplayItem::FillRect { rect: clip, color: Color::WHITE, radii });
            items.push(DisplayItem::PopMask);
            return items;
        }
        image_layer(Layers::mask(mask).styled(&n.style, true), i, origin, clip, radii, &mut items);
        items
    };
    let luminance_of = |i: usize| svg_layer(mask, i).is_none() && mask.luminance(i);
    if count == 1 {
        return MaskGroup { bounds, luminance: luminance_of(0), source: layer(0) };
    }
    let group = |content: Vec<DisplayItem>, luminance: bool, source: Vec<DisplayItem>| {
        let mut items = vec![DisplayItem::PushMask { bounds }];
        items.extend(content);
        items.push(DisplayItem::MaskSource { luminance });
        items.extend(source);
        items.push(DisplayItem::PopMask);
        items
    };
    let to_alpha = |items: Vec<DisplayItem>, luminance: bool| -> Vec<DisplayItem> {
        if luminance {
            let black = DisplayItem::FillRect { rect: bounds, color: Color::BLACK, radii: BorderRadii::ZERO };
            group(vec![black], true, items)
        } else {
            items
        }
    };
    let to_opaque_gray = |items: Vec<DisplayItem>, luminance: bool, invert: bool| -> Vec<DisplayItem> {
        let (bg, fg) = if invert { (Color::WHITE, Color::BLACK) } else { (Color::BLACK, Color::WHITE) };
        let mut out = vec![DisplayItem::FillRect { rect: bounds, color: bg, radii: BorderRadii::ZERO }];
        out.extend(group(
            vec![DisplayItem::FillRect { rect: bounds, color: fg, radii: BorderRadii::ZERO }],
            luminance,
            items,
        ));
        out
    };
    let operators = n.style.box_style.ext.as_deref().and_then(|e| e.mask_composites_css.as_deref());
    let mut coverage = Vec::new();
    for i in (0..count).rev() {
        let (items, luminance) = (layer(i), luminance_of(i));
        if i + 1 == count {
            coverage.extend(to_alpha(items, luminance));
            continue;
        }
        match MaskComposite::for_layer(mask, operators, i) {
            MaskComposite::Add => coverage.extend(to_alpha(items, luminance)),
            MaskComposite::Intersect => coverage = group(coverage, luminance, items),
            MaskComposite::Subtract => {
                let src = to_alpha(items, luminance);
                let inv_dst = to_opaque_gray(coverage, false, true);
                coverage = group(src, true, inv_dst);
            }
            MaskComposite::Exclude => {
                let mut xor_lum = vec![DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true }];
                xor_lum.extend(to_opaque_gray(coverage, false, false));
                xor_lum.push(DisplayItem::PushGroup { blend: BlendMode::Exclusion, isolate: true });
                xor_lum.extend(to_opaque_gray(items, luminance, false));
                xor_lum.push(DisplayItem::PopGroup);
                xor_lum.push(DisplayItem::PopGroup);
                let black = DisplayItem::FillRect { rect: bounds, color: Color::BLACK, radii: BorderRadii::ZERO };
                coverage = group(vec![black], true, xor_lum);
            }
        }
    }
    MaskGroup { bounds, luminance: false, source: coverage }
}

#[cfg(test)]
mod tests {
    use crate::{build_display_list, rasterize_display_list};
    use makepad_web_css::{
        BackgroundImage, BoxStyle, ComputedStyle, Display, Gradient, GradientShape, GradientStopSpec, Isolation, LengthOrAuto,
        MaskComposite, MaskMode, MaskStyle,
    };
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{BlendMode, Color, DisplayItem, FixedTextMeasurer, Size};
    use std::sync::Arc;

    fn fade(from: Color, to: Color) -> BackgroundImage {
        let stop = |color| GradientStopSpec { color, pos: None, hint: None };
        BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg: 90.0 }, repeating: false, stops: vec![stop(from), stop(to)] })
    }

    fn element(id: u32, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let bs = BoxStyle { display: Display::Block, ..bs };
        LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
    }

    /// The items of a 4 by 1 page: black, with `boxes` in it.
    fn page(boxes: Vec<LayoutInputNode>) -> makepad_web_types::DisplayList {
        let root = element(1, BoxStyle::default().with_paint(|g| g.background_color = Color::BLACK), boxes);
        let size = Size::new(4.0, 1.0);
        build_display_list(&compute_layout(&root, size, &mut FixedTextMeasurer), size)
    }

    fn names(items: &[DisplayItem]) -> String {
        items.iter().map(|item| match item {
            DisplayItem::PushMask { .. } => "mask",
            DisplayItem::MaskSource { luminance: false } => "alpha",
            DisplayItem::MaskSource { luminance: true } => "luminance",
            DisplayItem::PopMask => "end",
            DisplayItem::FillRect { .. } => "fill",
            DisplayItem::FillGradient(_) => "gradient",
            DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true } => "isolate",
            DisplayItem::PushGroup { .. } => "blend",
            DisplayItem::PopGroup => "pop",
            _ => "-",
        }).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn masked_box_fades_and_nests_its_layers() {
        let clear = Color::rgba(0, 0, 0, 0);
        let white = |mask: MaskStyle| {
            let bs = BoxStyle { height: LengthOrAuto::px(1.0), ..Default::default() }.with_paint(|g| g.background_color = Color::WHITE).with_fx(|g| g.mask = Some(Arc::new(mask)));
            let list = page(vec![element(2, bs, vec![])]);
            let fb = rasterize_display_list(&list, &Default::default());
            (names(&list.items), [0, 1, 2, 3].map(|x| fb.pixel(x, 0).r))
        };
        let one = white(MaskStyle { images: vec![fade(Color::BLACK, clear)], ..Default::default() });
        assert_eq!(one, ("- mask fill alpha gradient end -".into(), [223, 159, 96, 32]), "content, then the mask as its source");
        // A fade to the right by alpha, intersected with a fade to the left by luminance.
        let two = white(MaskStyle {
            images: vec![fade(clear, Color::BLACK), fade(Color::WHITE, Color::BLACK)],
            modes: vec![MaskMode::Alpha, MaskMode::Luminance],
            composites: vec![MaskComposite::Intersect],
            ..Default::default()
        });
        assert_eq!(two.0, "- mask fill alpha mask mask fill luminance gradient end alpha gradient end end -",
            "the luminance layer becomes alpha under black; the layer above takes it as content");
        assert_eq!(two.1, [28, 60, 60, 28], "coverage is the product of the two");
        let empty = white(MaskStyle { images: vec![BackgroundImage::Url("missing.png".into())], ..Default::default() });
        assert_eq!(empty.1, [0; 4], "a layer without a picture is transparent black");

        // Verify `subtract` (S * (1 - D)) and `exclude` (S + D - 2*S*D) via `mask_composites_css`.
        let solid = |color| BackgroundImage::Gradient(Gradient {
            shape: GradientShape::Linear { angle_deg: 90.0 },
            repeating: false,
            stops: vec![
                GradientStopSpec { color, pos: None, hint: None },
                GradientStopSpec { color, pos: None, hint: None },
            ],
        });
        let run_comp = |op: &'static str, top_a: u8, bot_a: u8| {
            let mut bs = BoxStyle { height: LengthOrAuto::px(1.0), ..Default::default() }.with_paint(|g| g.background_color = Color::WHITE).with_fx(|g| g.mask = Some(Arc::new(MaskStyle {
                    images: vec![solid(Color::rgba(0, 0, 0, top_a)), solid(Color::rgba(0, 0, 0, bot_a))],
                    ..Default::default()
                })));
            bs.ext.get_or_insert_with(Default::default).mask_composites_css = Some(vec![op]);
            let fb = rasterize_display_list(&page(vec![element(2, bs, vec![])]), &Default::default());
            fb.pixel(0, 0).r
        };
        assert_eq!(run_comp("subtract", 255, 255), 0);
        assert_eq!(run_comp("subtract", 255, 0), 255);
        assert!((run_comp("subtract", 128, 128) as i32 - 64).abs() <= 2);
        assert_eq!(run_comp("exclude", 255, 255), 0);
        assert_eq!(run_comp("exclude", 255, 0), 255);
        assert_eq!(run_comp("exclude", 0, 255), 255);
        assert!((run_comp("exclude", 128, 128) as i32 - 128).abs() <= 2);
    }

    #[test]
    fn blending_box_isolates_its_stacking_context() {
        let blended = |id| element(id, BoxStyle { height: LengthOrAuto::px(1.0), ..Default::default() }.with_fx(|g| g.mix_blend_mode = BlendMode::Multiply), vec![]);
        let context = element(2, BoxStyle::default().with_fx(|g| g.isolation = Isolation::Isolate), vec![blended(3)]);
        assert_eq!(names(&page(vec![context]).items), "- isolate blend pop pop -", "the context bounds what its box blends with");
        assert_eq!(names(&page(vec![blended(2)]).items), "- blend pop -", "on the root the box blends with the page");
        let nested = element(2, BoxStyle::default().with_fx(|g| g.mix_blend_mode = BlendMode::Screen), vec![blended(3)]);
        assert_eq!(names(&page(vec![nested]).items), "- blend blend pop pop -", "a blending context is its own group");
    }
}
