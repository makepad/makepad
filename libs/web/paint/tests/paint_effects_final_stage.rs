#![forbid(unsafe_code)]
//! Pixel checks at the CSS/layout/display-list boundary.
use makepad_web_css::{parse_inline_style, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_paint::{build_display_list, rasterize_display_list, RgbaFramebuffer, SoftwareResources};
use makepad_web_types::{CanvasHandle, Color, DisplayItem, DisplayList, FixedTextMeasurer, ImageHandle, Point, Rect, Size, SvgFilterData, SvgHandle};

const VIEW: Size = Size::new(128.0, 128.0);
const GREEN: Color = Color::rgb(0, 128, 0);
const RED: Color = Color::rgb(255, 0, 0);

#[derive(Clone, Copy)]
struct Tag(&'static str);

impl SelectorElement for Tag {
    fn local_name(&self) -> &str { self.0 }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn element(id: u32, tag: &'static str, css: &str, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    let style = StyleEngine::new().compute_style(Tag(tag), None, &parse_inline_style(css), ViewportCtx::default());
    LayoutInputNode::element(id, tag, style, children)
}

fn page(child: LayoutInputNode) -> PaintableTree {
    let root = element(1, "div", "display:block; background:white; width:128px; height:128px", vec![child]);
    compute_layout(&root, VIEW, &mut FixedTextMeasurer)
}

fn pixels(tree: &PaintableTree) -> RgbaFramebuffer {
    rasterize_display_list(&build_display_list(tree, VIEW), &SoftwareResources::default())
}

#[test]
fn clip_path_shape_and_reference_boxes_rasterize_accurately() {
    for (reference, lo, hi) in [("margin-box", 10, 90), ("content-box", 20, 100)] {
        let css = format!("display:block; background:green; width:90px; height:90px; margin:5px; padding:5px;
            clip-path:shape(from 10px 10px, hline to 90px, vline to 90px, hline to 10px, close) {reference}");
        let fb = pixels(&page(element(2, "div", &css, vec![])));
        for y in 0..110 {
            for x in 0..110 {
                let inside = (lo..hi).contains(&x) && (lo..hi).contains(&y);
                assert_eq!(fb.pixel(x,y), if inside { GREEN } else { Color::WHITE }, "{reference} ({x},{y})");
            }
        }
    }
}

#[test]
fn mask_composite_subtract_intersect_exclude_pixel_exact() {
    for (op, expected) in [
        ("add", [true, true, true]), ("subtract", [true, false, false]),
        ("intersect", [false, true, false]), ("exclude", [true, false, true]),
    ] {
        let css = format!("display:block; width:12px; height:4px; background:green;
            mask-image:linear-gradient(black,black),linear-gradient(black,black);
            mask-size:8px 4px; mask-repeat:no-repeat; mask-position:left top,right top; mask-composite:{op}");
        let fb = pixels(&page(element(2, "div", &css, vec![])));
        assert_eq!([1, 5, 10].map(|x| fb.pixel(x, 2)), expected.map(|on| if on { GREEN } else { Color::WHITE }), "{op}");
    }
}

#[test]
fn svg_filter_feflood_on_empty_element_and_linear_rgb() {
    let mut res = SoftwareResources::default();
    res.put_svg(SvgHandle::DOC_DEFS, r##"<svg><filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="12" height="8">
        <feFlood flood-color="green" x="0" y="0" width="4" height="8" result="green"/>
        <feFlood flood-color="white" x="4" y="0" width="4" height="8"/>
        <feComponentTransfer><feFuncR type="linear" slope=".5"/><feFuncG type="linear" slope=".5"/><feFuncB type="linear" slope=".5"/></feComponentTransfer>
        <feMerge><feMergeNode in="green"/><feMergeNode/></feMerge>
        </filter></svg>"##);
    let bbox = Rect::new(7., 8., 0., 0.);
    let list = DisplayList { viewport: VIEW, content_size: VIEW, background: Color::WHITE, items: vec![
        DisplayItem::from(SvgFilterData { bounds: bbox, bbox, svg: SvgHandle::DOC_DEFS, filter: "url(#f)".into(), current_color: Color::BLACK }),
        DisplayItem::PopFilter,
    ], ..Default::default() };
    let fb = rasterize_display_list(&list, &res);
    assert_eq!(fb.pixel(8,10), GREEN, "green generated from an empty SourceGraphic");
    assert_eq!(fb.pixel(12,10), Color::rgb(188,188,188), "half linear light converted to sRGB");
    assert_eq!(fb.pixel(16,10), Color::WHITE, "outside the primitive subregions");
}

#[test]
fn backdrop_filter_respects_backdrop_root_isolation() {
    for (alpha, expected) in [("0.99", RED), ("1", Color::rgb(0, 255, 255))] {
        let child = element(4, "div", "display:block; width:24px; height:24px; border-radius:8px; backdrop-filter:invert(1)", vec![]);
        let root = element(3, "div", &format!("display:block; opacity:{alpha}"), vec![child]);
        let fb = pixels(&page(element(2, "div", "display:block; background:red; width:24px; height:24px", vec![root])));
        assert_eq!(fb.pixel(12,12), expected, "opacity {alpha}");
        assert_eq!(fb.pixel(0,0), RED, "rounded corner");
    }
}

#[test]
fn transform_3d_perspective_origin_and_zero_clamp() {
    let render = |d: u32, origin: &str| {
        let child = element(3, "div", "display:block; background:green; width:40px; height:40px; transform:translateZ(-1px)", vec![]);
        let css = format!("display:block; width:40px; height:40px; perspective:{d}px; perspective-origin:{origin}");
        pixels(&page(element(2, "div", &css, vec![child])))
    };
    let fb = render(0, "0px 0px");
    assert_eq!(fb, render(1, "0px 0px"));
    assert_eq!([fb.pixel(1,1),fb.pixel(19,19),fb.pixel(20,20)], [GREEN,GREEN,Color::WHITE]);
    let fb = render(0, "40px 40px");
    assert_eq!([fb.pixel(19,19),fb.pixel(20,20),fb.pixel(39,39)], [Color::WHITE,GREEN,GREEN]);
}

#[test]
fn object_view_box_fill_and_contain_on_canvas_and_img() {
    let mut picture = RgbaFramebuffer::new(8, 4, RED);
    for row in picture.rgba.chunks_exact_mut(8 * 4) {
        for p in row[4 * 4..].chunks_exact_mut(4) { p.copy_from_slice(&[0,128,0,255]); }
    }
    let mut res = SoftwareResources::default();
    res.images.insert(ImageHandle(2), picture.clone());
    res.canvases.insert(CanvasHandle(2), picture);
    for tag in ["canvas","img"] {
        for fit in ["fill","contain"] {
            let css = format!("display:block; width:24px; height:12px; object-fit:{fit}; object-view-box:inset(0 0 0 50%)");
            let mut node = element(2, tag, &css, vec![]);
            if let LayoutInputNode::Element { replaced, .. } = &mut node {
                replaced.intrinsic_size = Some(Size::new(8.,4.));
                if tag == "img" { replaced.content = Some(makepad_web_layout::PaintContent::Image(ImageHandle(2))); } else { replaced.content = Some(makepad_web_layout::PaintContent::Canvas(CanvasHandle(2))); }
            }
            let fb = rasterize_display_list(&build_display_list(&page(node), VIEW), &res);
            assert_eq!(fb.pixel(10,6), GREEN, "{tag} {fit} inside view box");
            assert_eq!(fb.pixel(3,6), if fit == "fill" { GREEN } else { RED }, "{tag} {fit} aligned source");
            assert_eq!(fb.pixel(24,6), Color::WHITE, "clipped at content edge");
        }
    }
}

#[test]
fn background_attachment_local_scrolls_with_content() {
    for attachment in ["local","scroll"] {
        let css = format!("display:block; width:20px; height:20px; overflow:auto;
            background:linear-gradient(to bottom, green 0px, green 10px, red 10px) {attachment}");
        let child = element(3,"div","display:block; height:40px",vec![]);
        let mut tree = page(element(2,"div",&css,vec![child]));
        assert_eq!(pixels(&tree).pixel(5,5), GREEN);
        assert_eq!(tree.set_scroll_offset(LayoutNodeId(2), Point::new(0.,10.)), Some(Point::new(0.,10.)));
        let fb = pixels(&tree);
        assert_eq!(fb.pixel(5,5), if attachment == "local" { RED } else { GREEN }, "{attachment}");
        assert_eq!(fb.pixel(5,21), Color::WHITE, "padding box clips the scrolled background");
    }
}

#[test]
fn svg_image_masks_tile_in_the_stroke_box_and_local_references_stay_in_scope() {
    let source = r##"<svg width="20" height="10"><rect x="2" y="2" width="16" height="6" fill="green"
        stroke="green" stroke-width="2" style="mask-image:url('data:image/svg+xml,%3Csvg%20width=%222%22%20height=%222%22%3E%3Crect%20width=%221%22%20height=%222%22/%3E%3C/svg%3E');mask-repeat:round;mask-origin:stroke-box;mask-clip:stroke-box"/></svg>"##;
    let mut res = SoftwareResources::default();
    let external = SvgHandle(37);
    let inline = SvgHandle((1 << 63) | 37);
    let rect = Rect::new(0.,0.,20.,10.);
    let list = |svg| DisplayList { viewport: VIEW, content_size: VIEW, background: Color::WHITE,
        items: vec![DisplayItem::DrawSvg { rect, svg }], ..Default::default() };
    res.put_svg(external, source);
    let fb = rasterize_display_list(&list(external), &res);
    assert_eq!([1,2,3,4].map(|x| fb.pixel(x,4)), [GREEN, Color::WHITE, GREEN, Color::WHITE]);

    let local = r##"<svg width="20" height="10"><rect width="20" height="10" fill="green" clip-path="url(#left)"/></svg>"##;
    res.put_svg(SvgHandle::DOC_DEFS, r##"<svg><clipPath id="left"><rect width="10" height="10"/></clipPath></svg>"##);
    res.put_svg(inline, local);
    res.put_svg(external, local);
    let page = rasterize_display_list(&list(inline), &res);
    let image = rasterize_display_list(&list(external), &res);
    assert_eq!([page.pixel(5,5), page.pixel(15,5)], [GREEN, Color::WHITE]);
    assert_eq!(image.pixel(15,5), GREEN, "external image has its own document");
}
