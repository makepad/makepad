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
use makepad_web_css::MaskStyle;
use makepad_web_layout::PaintNode;
use makepad_web_types::{BorderRadii, Color, DisplayItem, Rect};

pub(crate) struct MaskGroup {
    /// Where the mask can leave anything of the content: the clip areas of its layers.
    pub(crate) bounds: Rect,
    /// How the source is read.
    pub(crate) luminance: bool,
    pub(crate) source: Vec<DisplayItem>,
}

fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

pub(crate) fn mask_group(n: &PaintNode, mask: &MaskStyle) -> MaskGroup {
    let count = mask.images.len();
    // `no-clip` leaves the mask as far as the box's contents reach.
    let area = |i: usize| match mask.clips[i % mask.clips.len()] {
        Some(edge) => layer_box(&n.style, edge, n.border_box, n.content_box),
        None => (union(n.border_box, n.overflow_rect), BorderRadii::ZERO),
    };
    let bounds = (0..count).map(|i| area(i).0).reduce(union).unwrap_or(Rect::ZERO);
    // A layer without a picture stays empty: transparent black, which masks everything out.
    let layer = |i: usize| {
        let mut items = Vec::new();
        let (origin, _) = layer_box(&n.style, mask.origins[i % mask.origins.len()], n.border_box, n.content_box);
        let (clip, radii) = area(i);
        image_layer(Layers::mask(mask), i, origin, clip, radii, &mut items);
        items
    };
    if count == 1 {
        return MaskGroup { bounds, luminance: mask.luminance(0), source: layer(0) };
    }
    let group = |content: Vec<DisplayItem>, luminance: bool, source: Vec<DisplayItem>| {
        let mut items = vec![DisplayItem::PushMask { bounds }];
        items.extend(content);
        items.push(DisplayItem::MaskSource { luminance });
        items.extend(source);
        items.push(DisplayItem::PopMask);
        items
    };
    let mut coverage = Vec::new();
    for i in (0..count).rev() {
        let (items, luminance) = (layer(i), mask.luminance(i));
        if i + 1 < count && mask.intersects(i) {
            coverage = group(coverage, luminance, items);
        } else if luminance {
            let black = DisplayItem::FillRect { rect: bounds, color: Color::BLACK, radii: BorderRadii::ZERO };
            coverage.extend(group(vec![black], true, items));
        } else {
            coverage.extend(items);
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
        let root = element(1, BoxStyle { background_color: Color::BLACK, ..Default::default() }, boxes);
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
            DisplayItem::FillGradient { .. } => "gradient",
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
            let bs = BoxStyle { height: LengthOrAuto::px(1.0), background_color: Color::WHITE, mask: Some(Arc::new(mask)), ..Default::default() };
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
    }

    #[test]
    fn blending_box_isolates_its_stacking_context() {
        let blended = |id| element(id, BoxStyle { height: LengthOrAuto::px(1.0), mix_blend_mode: BlendMode::Multiply, ..Default::default() }, vec![]);
        let context = element(2, BoxStyle { isolation: Isolation::Isolate, ..Default::default() }, vec![blended(3)]);
        assert_eq!(names(&page(vec![context]).items), "- isolate blend pop pop -", "the context bounds what its box blends with");
        assert_eq!(names(&page(vec![blended(2)]).items), "- blend pop -", "on the root the box blends with the page");
        let nested = element(2, BoxStyle { mix_blend_mode: BlendMode::Screen, ..Default::default() }, vec![blended(3)]);
        assert_eq!(names(&page(vec![nested]).items), "- blend blend pop pop -", "a blending context is its own group");
    }
}
