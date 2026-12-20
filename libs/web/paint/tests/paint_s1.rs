#![forbid(unsafe_code)]
//! Slice 1 painting: Appendix E paint order, overflow clips and scrolling
//! in the display list, and hit testing over the same order.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_paint::{build_display_list, hit_test, HitResult};
use makepad_web_types::{
    Color, CursorKind, DisplayItem, FixedTextMeasurer, FormControlKind, ImageHandle, Point, Rect, ScrollId,
    Size,
};

/// An element that matches by tag only: enough for the UA sheet.
#[derive(Clone, Copy)]
struct El(&'static str);

impl SelectorElement for El {
    fn local_name(&self) -> &str {
        self.0
    }
    fn id(&self) -> Option<&str> {
        None
    }
    fn has_class(self, _: &str) -> bool {
        false
    }
    fn attr(&self, _: &str) -> Option<&str> {
        None
    }
    fn parent_element(self) -> Option<Self> {
        None
    }
    fn prev_element_sibling(self) -> Option<Self> {
        None
    }
    fn next_element_sibling(self) -> Option<Self> {
        None
    }
    fn first_element_child(self) -> Option<Self> {
        None
    }
    fn is_empty(self) -> bool {
        false
    }
    fn is_root(self) -> bool {
        false
    }
    fn pseudo_state(self) -> PseudoState {
        PseudoState::default()
    }
}

enum N {
    El(u32, &'static str, Vec<N>),
    Text(u32, &'static str),
    Img(u32, &'static str),
    Button(u32, &'static str),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N {
    N::El(id, css, kids)
}

fn text(id: u32, t: &'static str) -> N {
    N::Text(id, t)
}

const VIEWPORT: Size = Size::new(800.0, 600.0);

fn build(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    let vp = ViewportCtx { width: VIEWPORT.width, height: VIEWPORT.height, dpi: 1.0, dark_mode: false };
    let style = |tag: &'static str, css: &str| engine.compute_style(El(tag), parent, &parse_inline_style(css), vp);
    match n {
        N::Text(id, t) => LayoutInputNode::text(*id, t),
        N::El(id, css, kids) => {
            let style = style("div", css);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::element(*id, "div", style, children)
        }
        N::Img(id, css) => {
            let mut node = LayoutInputNode::element(*id, "img", style("img", css), Vec::new());
            if let LayoutInputNode::Element { replaced, .. } = &mut node {
                replaced.intrinsic_size = Some(Size::new(40.0, 30.0));
                replaced.content = Some(makepad_web_layout::PaintContent::Image(ImageHandle(9)));
            }
            node
        }
        N::Button(id, label) => {
            let mut node = LayoutInputNode::element(*id, "button", style("button", ""), Vec::new());
            if let LayoutInputNode::Element { replaced, .. } = &mut node {
                replaced.content = Some(makepad_web_layout::PaintContent::Form(FormControlKind::Button { label: label.to_string(), pressed: false }.into()));
            }
            node
        }
    }
}

fn layout(root: N) -> PaintableTree {
    let input = build(&StyleEngine::new(), &root, None);
    compute_layout(&input, VIEWPORT, &mut FixedTextMeasurer)
}

/// One word per display item: enough to read the paint order off.
fn trace(tree: &PaintableTree) -> Vec<String> {
    let list = build_display_list(tree, VIEWPORT);
    list.items
        .iter()
        .map(|item| match item {
            DisplayItem::FillRect { color, .. } => format!("fill {:02x}{:02x}{:02x}", color.r, color.g, color.b),
            DisplayItem::TextRun { span, .. } => format!("text {}", list.text(*span)),
            DisplayItem::PushOpacity(v) => format!("opacity {v}"),
            DisplayItem::PopOpacity => "pop-opacity".to_string(),
            DisplayItem::PushClip { rect, .. } => format!("clip {} {} {} {}", rect.x, rect.y, rect.width, rect.height),
            DisplayItem::PopClip => "pop-clip".to_string(),
            DisplayItem::PushScroll { id, offset } => format!("scroll {} {} {}", id.0, offset.x, offset.y),
            DisplayItem::PopScroll => "pop-scroll".to_string(),
            DisplayItem::PushTransform(m) => format!("transform {} {}", m[4], m[5]),
            DisplayItem::PopTransform => "pop-transform".to_string(),
            DisplayItem::Border(b) => format!("border {}", b.widths.top),
            DisplayItem::BoxShadow(s) => format!("shadow {} {}", s.blur, s.inset),
            DisplayItem::DrawImage { image, .. } => format!("image {}", image.0),
            DisplayItem::FormControl(_) => "control".to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn hit(tree: &PaintableTree, x: f32, y: f32) -> Option<u32> {
    hit_test(tree, Point::new(x, y)).map(|h| h.node.0)
}

#[test]
fn inset_outline_uses_the_rounded_border_box() {
    let tree = layout(el(1, "", vec![el(2,
        "width:40px;height:30px;border-radius:8px;outline-offset:inset;outline:4px solid red", vec![])]));
    let rect = tree.find(LayoutNodeId(2)).unwrap().border_box;
    let list = build_display_list(&tree, VIEWPORT);
    assert!(list.items.iter().any(|item| matches!(item, DisplayItem::Border(b)
        if b.rect == rect && b.widths.top == 4.0 && b.radii.tl == 8.0)));
}

#[test]
fn stacking_context_z_index_paint_order() {
    let tree = layout(el(
        1,
        "background:#fefefe",
        vec![
            el(2, "height:50px;background:#111111", vec![]),
            el(3, "position:absolute;top:0;left:0;width:30px;height:30px;z-index:2;background:#222222", vec![]),
            el(
                4,
                "position:absolute;top:0;left:0;width:30px;height:30px;z-index:1;background:#333333",
                vec![el(40, "position:absolute;z-index:99;width:5px;height:5px;background:#777777", vec![])],
            ),
            el(5, "position:absolute;top:0;left:0;width:30px;height:30px;z-index:-1;background:#444444", vec![]),
            el(6, "position:relative;height:10px;background:#555555", vec![]),
            el(7, "height:20px;background:#666666;opacity:0.5", vec![]),
            el(8, "", vec![text(80, "hi")]),
        ],
    ));
    assert_eq!(
        trace(&tree),
        [
            "scroll 0 0 0",
            // Negative z-index first, then in-flow block backgrounds, then
            // inline content, then z-index auto and 0 in tree order, then
            // positive z-index. #40's z-index: 99 stays inside #4's context.
            "fill 444444",
            "fill 111111",
            "text hi",
            "fill 555555",
            "opacity 0.5",
            "fill 666666",
            "pop-opacity",
            "fill 333333",
            "fill 777777",
            "fill 222222",
            "pop-scroll",
        ],
        "Appendix E paint order"
    );
    let list = build_display_list(&tree, VIEWPORT);
    assert_eq!(list.background, Color::rgb(0xfe, 0xfe, 0xfe), "the root's background becomes the canvas");
    assert_eq!(list.viewport, VIEWPORT);
    assert_eq!(list.content_size, tree.content_size);

    // What one box emits, back to front, and replaced content.
    let tree = layout(el(
        1,
        "",
        vec![
            el(
                2,
                "width:100px;height:40px;background:#abcdef;border:2px solid #ff0000;border-radius:4px;\
                 box-shadow:0 0 4px #000000, inset 0 0 2px #000000",
                vec![],
            ),
            el(3, "", vec![N::Img(30, ""), N::Button(31, "OK")]),
            el(4, "position:fixed;top:0;left:0;width:10px;height:10px;background:#123456", vec![]),
            el(5, "visibility:hidden;height:10px;background:#999999", vec![text(50, "unseen")]),
        ],
    ));
    assert_eq!(
        trace(&tree),
        [
            "scroll 0 0 0",
            "shadow 4 false",
            "fill abcdef",
            "shadow 2 true",
            "border 2",
            "image 9",
            "control",
            "transform 0 0",
            "fill 123456",
            "pop-transform",
            "pop-scroll",
        ],
        "shadow, background, inset shadow, border; then content; a fixed box undoes the viewport scroll"
    );
    let list = build_display_list(&tree, VIEWPORT);
    let image = list.items.iter().find_map(|i| match i {
        DisplayItem::DrawImage { rect, .. } => Some(*rect),
        _ => None,
    });
    assert_eq!(image.map(|r| (r.width, r.height)), Some((40.0, 30.0)), "an image is drawn at its content box");
    let fill = list.items.iter().find_map(|i| match i {
        DisplayItem::FillRect { rect, radii, .. } => Some((*rect, radii.tl)),
        _ => None,
    });
    assert_eq!(fill, Some((Rect::new(0.0, 0.0, 104.0, 44.0), 4.0)), "the background fills the border box");

    // The canvas takes the root's colour; its gradient is still painted. A
    // rounded picture is clipped at the radii of its content edge.
    let tree = layout(el(
        1,
        "background-color:#fefefe;background-image:linear-gradient(red, blue)",
        vec![el(2, "", vec![N::Img(20, "border-radius:8px;padding:2px")])],
    ));
    let items = build_display_list(&tree, VIEWPORT).items;
    assert!(items.iter().any(|i| matches!(i, DisplayItem::FillGradient(_))), "the root keeps its gradient");
    assert!(!items.iter().any(|i| matches!(i, DisplayItem::FillRect { .. })), "its colour is the canvas's");
    let image = items.iter().position(|i| matches!(i, DisplayItem::DrawImage { .. })).expect("the picture");
    let DisplayItem::DrawImage { rect, .. } = &items[image] else { unreachable!() };
    assert!(
        matches!(&items[image - 1], DisplayItem::PushClip { rect: clip, radii } if clip == rect && radii.tl == 6.0),
        "the rounded clip: {:?}",
        items[image - 1]
    );
    assert_eq!(items[image + 1], DisplayItem::PopClip);

    // Min-content counts each inline box's right edge on the line it closes on.
    let tree = layout(el(
        1,
        "width:0",
        vec![el(
            2,
            "display:inline-block",
            vec![
                el(3, "display:inline;padding:0 5px", vec![text(30, "ab")]),
                text(31, " "),
                el(4, "display:inline;padding:0 5px", vec![text(40, "cd")]),
            ],
        )],
    ));
    let width = tree.border_box(LayoutNodeId(2)).expect("the inline block").width;
    assert!((width - 29.2).abs() < 0.01, "one padded word wide, not {width}");
}

#[test]
fn overflow_hidden_clip_and_hit_test() {
    let mut tree = layout(el(
        1,
        "",
        vec![
            el(
                2,
                "width:100px;height:100px;overflow:hidden;background:#eeeeee",
                vec![el(3, "width:300px;height:300px;background:#aabbcc", vec![])],
            ),
            el(4, "height:50px", vec![]),
            el(5, "width:80px;height:80px;overflow:scroll;border:1px solid #000000", vec![el(6, "height:20px;background:#00ff00", vec![])]),
            el(7, "height:1000px", vec![]),
        ],
    ));
    assert_eq!(
        trace(&tree),
        [
            "scroll 0 0 0",
            "fill eeeeee",
            // The overflowing child is painted inside the clip of #2's
            // padding box, under #2's scroll offset.
            "clip 0 0 100 100",
            "scroll 3 0 0",
            "fill aabbcc",
            "pop-scroll",
            "pop-clip",
            "border 1",
            // Nothing to scroll in #5: a clip, and no scroll scope.
            "clip 1 151 80 80",
            "fill 00ff00",
            "pop-clip",
            "pop-scroll",
        ],
        "overflow clips in the display list"
    );

    assert_eq!(hit(&tree, 50.0, 50.0), Some(3), "inside the clip the child is hit");
    assert_eq!(hit(&tree, 150.0, 50.0), Some(1), "outside the clip the overflowing child is not");
    assert_eq!(hit(&tree, 50.0, 120.0), Some(4), "below the clip the next box is hit, not the overflow");
    assert_eq!(hit(&tree, 40.0, 160.0), Some(6), "content of the scroll box");
    assert_eq!(hit(&tree, 40.0, 200.0), Some(5), "the scroll box itself below its content");

    // Scrolling the clipped box moves its content under the point.
    assert_eq!(tree.set_scroll_offset(LayoutNodeId(2), Point::new(0.0, 40.0)), Some(Point::new(0.0, 40.0)));
    let h: HitResult = hit_test(&tree, Point::new(50.0, 50.0)).expect("a hit");
    assert_eq!((h.node, h.local), (LayoutNodeId(3), Point::new(50.0, 90.0)), "the hit sees the scroll offset");
    assert_eq!(h.point, Point::new(50.0, 90.0), "the point comes back in document coordinates");
    assert!(trace(&tree).contains(&"scroll 3 0 40".to_string()), "the offset reaches the display list");
    assert_eq!(
        tree.set_scroll_offset(LayoutNodeId(2), Point::new(0.0, 900.0)),
        Some(Point::new(0.0, 200.0)),
        "a scroll offset is clamped to the overflow"
    );

    // Scrolling the viewport moves everything.
    assert_eq!(tree.set_viewport_scroll(Point::new(0.0, 120.0)), Point::new(0.0, 120.0));
    assert_eq!(hit(&tree, 10.0, 10.0), Some(4), "viewport y 10 is document y 130");
    let list = build_display_list(&tree, VIEWPORT);
    assert_eq!(
        list.items.first(),
        Some(&DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, 120.0) }),
        "the viewport scroll wraps the whole list"
    );
}

#[test]
fn hit_test_respects_z_index_and_pointer_events_none() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(2, "position:absolute;left:0;top:0;width:100px;height:100px;z-index:1", vec![]),
            el(3, "position:absolute;left:50px;top:50px;width:100px;height:100px;z-index:2", vec![]),
            el(
                4,
                "position:absolute;left:0;top:0;width:60px;height:60px;z-index:3;pointer-events:none",
                vec![el(40, "height:20px", vec![])],
            ),
            el(5, "margin-top:200px;cursor:pointer", vec![text(50, "hello")]),
            el(6, "", vec![text(60, "plain")]),
            el(7, "position:absolute;left:300px;top:0;width:50px;height:50px;visibility:hidden", vec![]),
            el(8, "position:absolute;left:400px;top:200px;width:50px;height:50px;z-index:-1", vec![]),
        ],
    ));
    assert_eq!(hit(&tree, 75.0, 75.0), Some(3), "the higher z-index wins where two boxes overlap");
    assert_eq!(hit(&tree, 120.0, 120.0), Some(3), "the higher box alone");
    assert_eq!(hit(&tree, 25.0, 25.0), Some(2), "pointer-events: none lets the hit through to the box below");
    assert_eq!(hit(&tree, 10.0, 10.0), Some(2), "pointer-events: none is inherited by the children");
    assert_eq!(hit(&tree, 55.0, 55.0), Some(3), "under the ignored box the z order still decides");
    assert_eq!(hit(&tree, 310.0, 10.0), Some(1), "a hidden box is not hit");
    assert_eq!(hit(&tree, 410.0, 205.0), Some(5), "a negative z-index box lies under the in-flow blocks");
    assert_eq!(hit(&tree, 410.0, 245.0), Some(8), "and is hit where nothing covers it");
    assert_eq!(hit(&tree, 700.0, 500.0), None, "nothing below the document's boxes");

    let on_text = hit_test(&tree, Point::new(10.0, 205.0)).expect("a hit on the text");
    assert_eq!(on_text.node, LayoutNodeId(5), "text hits resolve to the element");
    assert_eq!(on_text.text_node, Some(LayoutNodeId(50)), "and name the text node");
    assert_eq!(on_text.cursor, CursorKind::Pointer, "the element's cursor");
    let plain = hit_test(&tree, Point::new(10.0, 225.0)).expect("a hit on the second line of text");
    assert_eq!((plain.node, plain.cursor), (LayoutNodeId(6), CursorKind::Text), "cursor: auto over text");
    let beside = hit_test(&tree, Point::new(400.0, 225.0)).expect("a hit beside the text");
    assert_eq!((beside.text_node, beside.cursor), (None, CursorKind::Default), "cursor: auto beside the text");
}
