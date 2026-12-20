//! CSS to pixels for scrolled `background-attachment: local` clips, premultiplied
//! `cross-fade()`, an inline stacking context painting a reparented backdrop-filter child
//! as its backdrop root, fixed boxes captured by paint containment, and selectors that
//! name the `<foreignObject>` element around its HTML content.

#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_paint::{build_display_list, rasterize_display_list, RgbaFramebuffer, SoftwareResources};
use makepad_web_types::{
    BorderRadii, Color, DisplayItem, DisplayList, FixedTextMeasurer, Point, Rect, Size, SvgHandle,
};

const VIEW: Size = Size::new(128.0, 128.0);
const GREEN: Color = Color::rgb(0, 128, 0);
const RED: Color = Color::rgb(255, 0, 0);
const BLACK: Color = Color::rgb(0, 0, 0);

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

/// A 128×128 page with `root_css` on its root block, holding `child`.
fn page(root_css: &str, child: LayoutInputNode) -> PaintableTree {
    let css = format!("display:block; width:128px; height:128px; {root_css}");
    compute_layout(&element(1, "div", &css, vec![child]), VIEW, &mut FixedTextMeasurer)
}

fn pixels(tree: &PaintableTree) -> RgbaFramebuffer {
    rasterize_display_list(&build_display_list(tree, VIEW), &SoftwareResources::default())
}

fn index(tree: &PaintableTree, id: u32) -> usize {
    tree.index_of(LayoutNodeId(id)).expect("the box is in the tree")
}

/// The `PushClip` + `PushScroll` pairs of a scroller: one round its `local` background layer,
/// one round its content.
fn local_scroll_pairs(tree: &PaintableTree) -> Vec<(Rect, Point)> {
    let items = build_display_list(tree, VIEW).items;
    items.windows(2).filter_map(|w| match w {
        [DisplayItem::PushClip { rect, radii }, DisplayItem::PushScroll { offset, .. }] if *radii == BorderRadii::ZERO => {
            Some((*rect, *offset))
        }
        _ => None,
    }).collect()
}

/// `background-attachment: local` scrolls the layer with the content, clipped to the visible
/// padding box: a `padding-box` clip, a `content-box` clip that scrolls away from the visible
/// padding, and a right-to-left scroller whose content overflows to the left. A cross-fade of
/// two colours mixes premultiplied, so a nearly transparent red adds nearly no red.
#[test]
fn background_attachment_local_scroll_clip_and_cross_fade_premultiplied() {
    // The scroller's border box is (0, 0) 100×100: a 10px border, then a 10px padding round a
    // 60×60 content box, so the padding box is (10, 10) 80×80 and the content box (20, 20).
    let scroller = |dir: &str, clip: &str, gradient: &str, child: &str, offset: Point| {
        let css = format!("display:block; overflow:hidden; direction:{dir}; width:60px; height:60px;
            border:10px solid black; padding:10px; background-image:{gradient};
            background-attachment:local; background-clip:{clip}");
        let child = element(3, "div", &format!("display:block; {child}"), vec![]);
        let mut tree = page("background:white", element(2, "div", &css, vec![child]));
        tree.set_scroll_offset(LayoutNodeId(2), offset).expect("the scroller is in the tree");
        tree
    };
    // Red on the first 30px of the scrollable padding area, then green.
    let down = "linear-gradient(red 0 30px, green 30px)";
    let tall = "height:200px";
    let (padding, scrolled) = (Rect::new(10.0, 10.0, 80.0, 80.0), Point::new(0.0, 30.0));

    let at_top = scroller("ltr", "padding-box", down, tall, Point::ZERO);
    assert_eq!(local_scroll_pairs(&at_top), vec![(padding, Point::ZERO); 2], "the layer clips to the padding box");
    let fb = pixels(&at_top);
    assert_eq!((fb.pixel(50, 15), fb.pixel(50, 60)), (RED, GREEN), "unscrolled: red on the top 30px");

    let tree = scroller("ltr", "padding-box", down, tall, scrolled);
    assert_eq!(local_scroll_pairs(&tree), vec![(padding, scrolled); 2], "the layer scrolls with the content");
    let fb = pixels(&tree);
    assert_eq!(fb.pixel(50, 15), GREEN, "padding-box: the red scrolled out above the padding box");
    assert_eq!(fb.pixel(50, 85), GREEN, "padding-box: the layer reaches the visible bottom padding");
    assert_eq!((fb.pixel(5, 50), fb.pixel(50, 95)), (BLACK, BLACK), "the border is outside the clip");

    let at_top = pixels(&scroller("ltr", "content-box", down, tall, Point::ZERO));
    assert_eq!(at_top.pixel(50, 15), Color::WHITE, "content-box, unscrolled: the top padding is bare");
    let tree = scroller("ltr", "content-box", down, tall, scrolled);
    assert_eq!(local_scroll_pairs(&tree), vec![(padding, scrolled); 2], "content-box still clips to the padding box");
    let fb = pixels(&tree);
    assert_eq!(fb.pixel(50, 15), GREEN, "content-box: the content area scrolled up over the top padding");
    assert_eq!((fb.pixel(15, 50), fb.pixel(85, 50)), (Color::WHITE, Color::WHITE), "content-box: side padding stays bare");

    // Right to left, the content overflows to the left and scrolls by a negative x offset; the
    // gradient starts at the right edge of the padding area.
    let leftward = "linear-gradient(to left, red 0 30px, green 30px)";
    let wide = "width:200px; height:10px";
    let at_start = scroller("rtl", "padding-box", leftward, wide, Point::ZERO);
    assert_eq!(pixels(&at_start).pixel(75, 50), RED, "rtl, unscrolled: red on the right 30px");
    let back = Point::new(-30.0, 0.0);
    let tree = scroller("rtl", "padding-box", leftward, wide, back);
    assert_eq!(local_scroll_pairs(&tree), vec![(padding, back); 2], "rtl: the negative offset reaches the layer");
    let fb = pixels(&tree);
    assert_eq!((fb.pixel(75, 50), fb.pixel(15, 50)), (GREEN, GREEN), "rtl: the red scrolled out to the right");
    assert_eq!(fb.pixel(95, 50), BLACK, "rtl: the border is outside the clip");

    // Part B: 50% each of (1, 0, 0, 0.01) and (0, 1, 0, 1), premultiplied, is
    // (0.005, 0.5, 0) at alpha 0.505; over white that is (0.5, 0.995, 0.495).
    let faded = element(2, "div", "display:block; width:20px; height:20px;
        background-image:cross-fade(color(srgb 1 0 0 / 0.01), color(srgb 0 1 0 / 1))", vec![]);
    let px = pixels(&page("background:white", faded)).pixel(10, 10);
    assert!(px.g >= 254, "the green keeps its weight in premultiplied alpha: {px:?}");
    assert!(px.r.abs_diff(128) <= 1 && px.b.abs_diff(126) <= 1, "the red adds nearly nothing: {px:?}");
}

/// An inline with a `clip-path` is a stacking context and a backdrop root: it paints the
/// absolutely positioned box whose containing block lies outside it, inside its own clip, and
/// that box's `backdrop-filter` sees only the inline's content. A `position: fixed` box captured
/// by `contain: paint` does not follow the viewport scroll.
#[test]
fn inline_stacking_context_backdrop_root_and_non_viewport_fixed() {
    let abs = element(4, "div", "position:absolute; left:0; top:4px; width:70px; height:8px;
        backdrop-filter:invert(100%)", vec![]);
    let span = element(2, "span", "display:inline; clip-path:inset(-50px); background:magenta; color:magenta",
        vec![LayoutInputNode::text(3, "xxxx"), abs]);
    let mut tree = page("position:relative; background:yellow", span);
    let (span_i, abs_i) = (index(&tree, 2), index(&tree, 4));
    // Layout hands an out-of-flow box to the stacking context it sits in; set that by hand here,
    // since layout does not yet treat an inline as one.
    tree.nodes[abs_i].set_stacking_parent(Some(span_i));
    let fb = pixels(&tree);
    // Four 9.6px characters: the inline's background covers x < 38.4 on the first line.
    let yellow = Color::rgb(255, 255, 0);
    assert_eq!(fb.pixel(5, 8), Color::rgb(0, 255, 0), "the backdrop over the inline: magenta inverts to green");
    assert_eq!(fb.pixel(60, 8), yellow, "outside the inline the backdrop root is empty: the yellow is untouched");
    assert_eq!(fb.pixel(5, 15), Color::rgb(255, 0, 255), "the inline below the filtered box stays magenta");
    assert_eq!(fb.pixel(100, 8), yellow, "the page beside both stays yellow");

    let fixed = element(3, "div", "position:fixed; left:0; top:0; width:10px; height:10px; background:green", vec![]);
    let mut tree = page("", element(2, "div", "display:block; contain:paint; margin-top:40px; height:20px", vec![fixed]));
    tree.viewport_scroll = Point::new(0.0, 25.0);
    assert!(!tree.is_viewport_fixed(index(&tree, 3)), "contain: paint captures the fixed box");
    let items = build_display_list(&tree, VIEW).items;
    assert!(
        !items.iter().any(|i| matches!(i, DisplayItem::PushTransform { .. })),
        "a captured fixed box is not moved with the viewport scroll",
    );
    let at = |rect: &Rect| rect.y == 40.0 && rect.height == 10.0;
    assert!(
        items.iter().any(|i| matches!(i, DisplayItem::FillRect { rect, .. } if at(rect))),
        "it paints at its containing block's origin",
    );
}

/// A selector naming the `<foreignObject>` element matches the HTML content it holds.
#[test]
fn foreign_object_selector_names_the_element_around_its_content() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
        <style>foreignObject.mask > div.content { background-color: rgb(0, 128, 0); }</style>
        <foreignObject class="mask" x="0" y="0" width="20" height="20">
            <div xmlns="http://www.w3.org/1999/xhtml" class="content" style="width: 20px; height: 20px"></div>
        </foreignObject>
    </svg>"##;
    let mut res = SoftwareResources::default();
    let handle = SvgHandle((1u64 << 63) | 7);
    res.put_svg(handle, svg);
    let list = DisplayList {
        viewport: Size::new(40.0, 40.0),
        content_size: Size::ZERO,
        background: Color::WHITE,
        items: vec![DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, 40.0, 40.0), svg: handle }],
        ..Default::default()
    };
    let fb = rasterize_display_list(&list, &res);
    assert_eq!(fb.pixel(10, 10), GREEN, "`foreignObject.mask > div.content` matches the content");
    assert_eq!(fb.pixel(30, 30), Color::WHITE, "outside the element nothing is drawn");
}
