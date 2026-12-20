#![forbid(unsafe_code)]
//! `align-content: baseline` on grid items (CSS Align 3 §9.3): the item joins
//! its track's baseline group and pads its contents, while its box stays put.

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};

#[derive(Clone, Copy)]
struct Div;

impl SelectorElement for Div {
    fn local_name(&self) -> &str { "div" }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { false }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

enum Node {
    Div(u32, String, Vec<Node>),
    Text(u32, &'static str),
}

fn block(id: u32, css: &str, children: Vec<Node>) -> Node {
    Node::Div(id, css.into(), children)
}

fn root(css: &str, children: Vec<Node>) -> PaintableTree {
    fn build(engine: &StyleEngine, node: Node, parent: Option<&ComputedStyle>) -> LayoutInputNode {
        match node {
            Node::Text(id, text) => LayoutInputNode::text(id, text),
            Node::Div(id, css, children) => {
                let s = engine.compute_style(Div, parent, &parse_inline_style(&css), ViewportCtx::default());
                let children = children.into_iter().map(|n| build(engine, n, Some(&s))).collect();
                LayoutInputNode::element(id, "div", s, children)
            }
        }
    }
    compute_layout(&build(&StyleEngine::new(), block(0, css, children), None), Size::new(300.0, 200.0), &mut FixedTextMeasurer)
}

fn rect(t: &PaintableTree, id: u32) -> Rect {
    t.border_box(LayoutNodeId(id)).unwrap()
}

fn text_item(id: u32, css: &str, text: &'static str) -> Node {
    block(id, css, vec![Node::Text(id + 100, text)])
}

/// The first or last line box of an item, in document coordinates.
fn line(t: &PaintableTree, id: u32, last: bool) -> (Rect, f32) {
    let lines = &t.find(LayoutNodeId(id)).unwrap().lines;
    let l = if last { lines.last() } else { lines.first() }.unwrap();
    (l.rect, l.baseline)
}

const ROW: &str = "display:grid; grid-template-columns:50px 50px 50px; width:150px; font:10px/10px monospace";
const BIG: &str = "font:30px/30px monospace";

fn row(items: [&str; 3]) -> PaintableTree {
    let items = items.iter().zip(1..).map(|(css, id)| text_item(id, css, "X")).collect();
    root(ROW, items)
}

#[test]
fn first_content_baseline_pads_the_item_and_keeps_its_box_at_the_row_start() {
    let content = "align-self:start; align-content:baseline";
    let t = row([&format!("{BIG}; {content}"), content, "align-self:start"]);
    assert_eq!(line(&t, 2, false).1, line(&t, 1, false).1);
    let shim = line(&t, 2, false).1 - line(&t, 3, false).1;
    assert!(shim > 0.0);
    assert_eq!(rect(&t, 2).y, 0.0);
    assert_eq!(rect(&t, 2).height, 10.0 + shim);
    assert_eq!(rect(&t, 1).height, 30.0);
    assert_eq!(rect(&t, 3).height, 10.0);
}

#[test]
fn content_and_self_aligned_items_share_one_group() {
    let t = row([&format!("{BIG}; align-self:baseline"), "align-self:start; align-content:first baseline", "align-self:baseline"]);
    assert_eq!(line(&t, 2, false).1, line(&t, 1, false).1);
    assert_eq!(line(&t, 3, false).1, line(&t, 1, false).1);
    assert_eq!(rect(&t, 2).y, 0.0);
    assert!(rect(&t, 3).y > 0.0, "a self-aligned item moves instead");
}

#[test]
fn a_stretched_item_shifts_its_contents_only() {
    let t = row([&format!("{BIG}; align-self:start; align-content:baseline"), "align-content:baseline", ""]);
    assert_eq!(line(&t, 2, false).1, line(&t, 1, false).1);
    assert_eq!((rect(&t, 2).y, rect(&t, 2).height), (0.0, 30.0));
    assert_eq!(line(&t, 3, false).0.y, 0.0);
}

#[test]
fn last_content_baseline_pads_below_and_keeps_the_box_at_the_row_end() {
    let content = "align-self:end; align-content:last baseline";
    let t = row([&format!("{BIG}; {content}"), content, "height:40px"]);
    assert_eq!(line(&t, 2, true).1, line(&t, 1, true).1);
    for id in [1, 2] {
        assert_eq!(rect(&t, id).y + rect(&t, id).height, 40.0);
    }
    assert!(rect(&t, 2).height > 10.0);
}

#[test]
fn the_shim_is_part_of_the_row_size() {
    let content = "align-self:start; align-content:baseline";
    // The deepest baseline and the tallest content below it are different items.
    let t = root("display:grid; grid-template-columns:50px 50px; width:100px; font:10px/10px monospace", vec![
        text_item(1, &format!("{BIG}; {content}"), "X"),
        block(2, content, vec![
            text_item(3, "", "X"),
            block(4, "height:40px", vec![]),
        ]),
        text_item(5, "grid-column:1", "X"),
    ]);
    let shim = rect(&t, 2).height - 50.0;
    assert!(shim > 0.0);
    assert_eq!(rect(&t, 5).y, 50.0 + shim);
}

/// Vertical items stacked in one column align along x, in the column's group.
fn column(a: &str, b: &str) -> PaintableTree {
    root("display:grid; grid-template-columns:max-content; grid-auto-rows:50px; width:200px; font:10px/10px monospace", vec![
        text_item(1, &format!("writing-mode:vertical-lr; {BIG}; justify-self:start; {a}"), "X"),
        text_item(2, &format!("writing-mode:vertical-lr; justify-self:start; {b}"), "X"),
    ])
}

#[test]
fn orthogonal_items_share_a_column_baseline_like_self_aligned_ones() {
    let content = column("align-content:baseline", "align-content:baseline");
    let own = column("justify-self:baseline", "justify-self:baseline");
    for id in [1, 2] {
        assert_eq!(line(&content, id, false).0.x, line(&own, id, false).0.x);
        assert_eq!(rect(&content, id).x, 0.0);
    }
    let shim = rect(&own, 2).x;
    assert!(shim > 0.0);
    assert_eq!(rect(&content, 2).width, rect(&own, 2).width + shim);
}

#[test]
fn vertical_grid_items_share_a_row_baseline_along_x() {
    let grid = |a: &str| {
        root("display:grid; writing-mode:vertical-lr; grid-template-rows:max-content; grid-template-columns:50px 50px; width:200px; height:100px; font:10px/10px monospace", vec![
            text_item(1, &format!("{BIG}; {a}"), "X"),
            text_item(2, a, "X"),
        ])
    };
    let content = grid("align-self:start; align-content:baseline");
    let own = grid("align-self:baseline");
    for id in [1, 2] {
        assert_eq!(line(&content, id, false).0.x, line(&own, id, false).0.x);
        assert_eq!(rect(&content, id).x, 0.0);
    }
    assert!(rect(&own, 2).x > 0.0);
}

#[test]
fn a_percentage_height_item_does_not_share_a_content_baseline() {
    // Its height depends on the row the shim would size (Grid 1 §11.5).
    let content = "align-self:start; align-content:baseline";
    let t = row([&format!("{BIG}; {content}"), &format!("height:50%; {content}"), content]);
    assert_eq!(line(&t, 2, false).0.y, 0.0);
    assert!(line(&t, 3, false).0.y > 0.0);
}
