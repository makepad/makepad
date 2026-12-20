#![forbid(unsafe_code)]

use makepad_web_css::style_ext::StyleExt;
use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, LengthPercentage, PropId};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_paint::{build_display_list, rasterize_display_list, RgbaFramebuffer, SoftwareResources};
use makepad_web_types::{BorderStyle, Color, EdgeSizes, FixedTextMeasurer, ImageHandle, Size};

const COLORS: [Color; 9] = [
    Color::rgb(255, 0, 0), Color::rgb(0, 255, 0), Color::rgb(0, 0, 255),
    Color::rgb(255, 255, 0), Color::rgb(0, 255, 255), Color::rgb(255, 0, 255),
    Color::rgb(128, 0, 0), Color::rgb(0, 128, 0), Color::rgb(0, 0, 128),
];

/// Renders one `width` by `height` block at the origin of a 100px page. Its picture 1 is 30px
/// square, in nine 10px blocks of [`COLORS`].
fn render(width: f32, height: f32, edit: impl FnOnce(&mut ComputedStyle)) -> RgbaFramebuffer {
    let mut style = ComputedStyle::default();
    (style.box_style.display, style.box_style.width, style.box_style.height) =
        (Display::Block, LengthOrAuto::px(width), LengthOrAuto::px(height));
    edit(&mut style);
    let node = LayoutInputNode::element(2, "div", style, vec![]);
    let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![node]);
    let tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
    let rgba = (0..900).flat_map(|i| {
        let c = COLORS[i / 300 * 3 + i % 30 / 10];
        [c.r, c.g, c.b, c.a]
    }).collect();
    let mut resources = SoftwareResources::default();
    resources.images.insert(ImageHandle(1), RgbaFramebuffer { width: 30, height: 30, rgba });
    rasterize_display_list(&build_display_list(&tree, tree.viewport), &resources)
}

fn extras(style: &mut ComputedStyle, values: &[(PropId, &str)]) {
    let ext = style.box_style.ext.get_or_insert_with(|| Box::new(StyleExt::default()));
    for &(id, value) in values {
        ext.set_extra(id, Some(value.into()));
    }
}

const PICTURE: &str = "url(\"makepad-picture:i:1:30:30:1\")";

#[test]
fn border_image_stretches_nine_slices_and_fills_the_middle() {
    for fill in [false, true] {
        let fb = render(20.0, 20.0, |s| {
            s.box_style.border_width = EdgeSizes::all(20.0);
            extras(s, &[(PropId::BorderImageSource, PICTURE), (PropId::BorderImageSlice, if fill { "10 fill" } else { "10" })]);
        });
        for (i, color) in COLORS.into_iter().enumerate() {
            let expected = if i == 4 && !fill { Color::WHITE } else { color };
            let (x, y) = (i as u32 % 3 * 20, i as u32 / 3 * 20);
            assert_eq!((fb.pixel(x + 1, y + 1), fb.pixel(x + 18, y + 18)), (expected, expected), "part {i}, fill {fill}");
        }
    }
}

#[test]
fn zoom_scales_border_image_lengths_but_keeps_source_slices_in_image_pixels() {
    let fb = render(30., 30., |s| {
        extras(s, &[(PropId::Zoom, "2"), (PropId::BorderImageSource, PICTURE),
            (PropId::BorderImageSlice, "10"), (PropId::BorderImageWidth, "5px"),
            (PropId::BorderImageOutset, "3px")]);
    });
    // The box ends at 60, the outset at 66, and the 10px wide edge begins at 56.
    assert_eq!(fb.pixel(54, 30), Color::WHITE);
    assert_eq!((fb.pixel(57, 30), fb.pixel(64, 30)), (COLORS[5], COLORS[5]));
    assert_eq!(fb.pixel(66, 30), Color::WHITE);
}

#[test]
fn border_image_edges_repeat_round_and_space() {
    // Top edge from x = 10 to 60: 50px for tiles of 20px (the slice at its own size times two).
    let edge = |repeat: &str| render(50.0, 20.0, |s| {
        s.box_style.border_width = EdgeSizes::all(20.0);
        extras(s, &[(PropId::BorderImageSource, PICTURE), (PropId::BorderImageSlice, "10"), (PropId::BorderImageRepeat, repeat)]);
    });
    let painted = |fb: &RgbaFramebuffer| (20..70).filter(|&x| fb.pixel(x, 5) == COLORS[1]).collect::<Vec<_>>();
    for filled in ["stretch", "repeat", "round"] {
        let fb = edge(filled);
        assert_eq!(painted(&fb).len(), 50, "{filled} covers the edge: {:?}", (20..70).map(|x| (x, fb.pixel(x, 5))).filter(|p| p.1 != COLORS[1]).collect::<Vec<_>>());
    }
    // `space`: two whole tiles with three equal gaps of 3.33px.
    let spaced = painted(&edge("space"));
    assert!(spaced.len() >= 38 && spaced.len() <= 42 && !spaced.contains(&21) && !spaced.contains(&45) && !spaced.contains(&68), "{spaced:?}");
}

#[test]
fn border_image_takes_a_gradient_and_an_outset_round_an_empty_box() {
    let fb = render(0.0, 0.0, |s| {
        s.box_style.margin.top = LengthOrAuto::px(30.0);
        s.box_style.margin.left = LengthOrAuto::px(30.0);
        extras(s, &[(PropId::BorderImageSource, "linear-gradient(rgb(0, 128, 0), rgb(0, 128, 0))"),
            (PropId::BorderImageSlice, "10"), (PropId::BorderImageWidth, "20px"), (PropId::BorderImageOutset, "20px")]);
    });
    assert_eq!((fb.pixel(11, 11), fb.pixel(48, 48), fb.pixel(9, 9)), (COLORS[7], COLORS[7], Color::WHITE));
}

#[test]
fn elliptical_radii_round_each_axis_of_both_border_edges() {
    let fb = render(80.0, 40.0, |s| {
        let black = Color::BLACK;
        s.box_style.border_width = EdgeSizes::all(10.0);
        let paint = s.box_style.paint_mut();
        (paint.border_color, paint.border_style, paint.background_color) =
            ([black; 4], [BorderStyle::Solid; 4], Color::rgb(0, 255, 0));
        paint.border_radius = [(); 4].map(|_| LengthPercentage::Px(50.0));
        s.box_style.ext.get_or_insert_with(Default::default).border_radius_v = Some([(); 4].map(|_| LengthPercentage::Px(30.0)));
    });
    // The 100 by 60 border box has outer radii 50 by 30 and inner radii 40 by 20.
    assert_eq!(fb.pixel(8, 8), Color::WHITE, "outside the outer ellipse");
    assert_eq!(fb.pixel(30, 6), Color::BLACK, "in the straight-looking top of the ring");
    assert_eq!(fb.pixel(15, 18), Color::BLACK, "between the two ellipses");
    assert_eq!((fb.pixel(30, 18), fb.pixel(50, 30)), (Color::rgb(0, 255, 0), Color::rgb(0, 255, 0)));
}

#[test]
fn a_shaped_box_filters_the_backdrop_under_its_shape() {
    for opacity in [1.0, 0.5] {
        let fb = render(40.0, 40.0, |s| {
            s.box_style.fx_mut().opacity = opacity;
            let paint = s.box_style.paint_mut();
            paint.border_radius = [(); 4].map(|_| LengthPercentage::Px(10.0));
            s.box_style.fx_mut().backdrop_filter = vec![makepad_web_css::Filter::Brightness(0.0)];
            extras(s, &[(PropId::CornerTopLeftShape, "superellipse(0)")]);
        });
        let filtered = fb.pixel(20, 20);
        assert!(filtered.r < 140 && (opacity < 1.0 || filtered == Color::BLACK), "{opacity}: {filtered:?}");
        assert_eq!(fb.pixel(1, 1), Color::WHITE, "cut off by the bevel");
    }
}

#[test]
fn a_border_shape_takes_the_place_of_the_border_box() {
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    let shaped = |value: &str| render(60.0, 60.0, |s| {
        s.box_style.border_width = EdgeSizes::all(10.0);
        let paint = s.box_style.paint_mut();
        paint.border_style = [BorderStyle::Solid; 4];
        paint.border_color = [red; 4];
        paint.background_color = blue;
        extras(s, &[(PropId::BorderShape, value)]);
    });
    // Two shapes: the border lies between the circles and the background inside the inner one.
    let fb = shaped("circle(40px at 40px 40px) circle(20px at 40px 40px)");
    assert_eq!((fb.pixel(2, 2), fb.pixel(40, 10), fb.pixel(40, 40)), (Color::WHITE, red, blue));
    // One shape is stroked with the width of a side.
    let fb = shaped("circle(30px at 40px 40px)");
    assert_eq!((fb.pixel(40, 12), fb.pixel(40, 25), fb.pixel(3, 40)), (red, blue, Color::WHITE));
}

#[derive(Clone, Copy)]
struct Tag(&'static str);

impl makepad_web_css::SelectorElement for Tag {
    fn local_name(&self) -> &str { self.0 }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { false }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> makepad_web_css::PseudoState { Default::default() }
}

/// Renders `(id, parent id, tag, declarations)` boxes, id 1 the root, on a 100px page.
fn page(boxes: &[(u32, u32, &'static str, &str)]) -> RgbaFramebuffer {
    fn node(boxes: &[(u32, u32, &'static str, &str)], id: u32, parent: Option<&ComputedStyle>) -> LayoutInputNode {
        let &(_, _, tag, css) = boxes.iter().find(|b| b.0 == id).unwrap();
        let style = makepad_web_css::StyleEngine::new()
            .compute_style(Tag(tag), parent, &makepad_web_css::parse_inline_style(css), Default::default());
        let children = boxes.iter().filter(|b| b.1 == id).map(|b| node(boxes, b.0, Some(&style))).collect();
        LayoutInputNode::element(id, tag, style, children)
    }
    let tree = compute_layout(&node(boxes, 1, None), Size::new(100.0, 100.0), &mut FixedTextMeasurer);
    rasterize_display_list(&build_display_list(&tree, tree.viewport), &SoftwareResources::default())
}

#[test]
fn fieldset_border_is_centred_on_the_legend_and_stops_at_it() {
    let fb = page(&[
        (1, 0, "div", "display:block"),
        (2, 1, "fieldset", "display:block;margin:0;padding:0;border:2px solid #f00;width:60px;height:30px"),
        (3, 2, "legend", "display:block;margin:0 0 0 20px;padding:0;width:10px;height:10px"),
    ]);
    let red = Color::rgb(255, 0, 0);
    assert_eq!((fb.pixel(1, 1), fb.pixel(1, 4)), (Color::WHITE, red), "the box starts at half the legend");
    assert_eq!((fb.pixel(18, 4), fb.pixel(27, 4), fb.pixel(35, 4)), (red, Color::WHITE, red));
}

#[test]
fn a_row_parted_by_columns_keeps_one_background() {
    let fb = page(&[
        (1, 0, "div", "display:block;columns:2;column-fill:auto;column-gap:0;width:80px;height:30px"),
        (2, 1, "div", "display:table;width:40px;border-spacing:0"),
        (3, 2, "div", "display:table-row;height:50px;background:linear-gradient(#f00 0 20px, #00f 20px)"),
        (4, 3, "div", "display:table-cell"),
    ]);
    // The second column shows the row from 30px on, past the red.
    assert_eq!((fb.pixel(10, 10), fb.pixel(10, 25), fb.pixel(50, 5)),
        (Color::rgb(255, 0, 0), Color::rgb(0, 0, 255), Color::rgb(0, 0, 255)));
}

#[test]
fn a_clipping_fieldset_keeps_its_legend_in_the_border() {
    let fb = page(&[
        (1, 0, "div", "display:block"),
        (2, 1, "fieldset", "display:block;overflow:hidden;margin:0;padding:0;border:10px solid #f00;width:60px;height:30px"),
        (3, 2, "legend", "display:block;margin:0 0 0 20px;padding:0;width:10px;height:10px;background:#00f"),
    ]);
    let (red, blue) = (Color::rgb(255, 0, 0), Color::rgb(0, 0, 255));
    assert_eq!((fb.pixel(5, 5), fb.pixel(45, 5)), (red, red));
    assert_eq!(fb.pixel(35, 5), blue, "the legend shows inside the border");
}
