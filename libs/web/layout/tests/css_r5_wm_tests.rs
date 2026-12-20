#![forbid(unsafe_code)]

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

/// An element (id, tag, declarations, children) or a text run.
enum N {
    E(u32, &'static str, &'static str, Vec<N>),
    T(u32, &'static str),
}

fn node(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    match n {
        N::T(id, text) => LayoutInputNode::text(*id, *text),
        N::E(id, tag, decl, children) => {
            let style = engine.compute_style(Div, parent, &parse_inline_style(decl), ViewportCtx::default());
            let kids = children.iter().map(|c| node(engine, c, Some(&style))).collect();
            LayoutInputNode::element(*id, *tag, style, kids)
        }
    }
}

fn layout(root: N) -> PaintableTree {
    let engine = StyleEngine::new();
    compute_layout(&node(&engine, &root, None), Size::new(800.0, 600.0), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn multiline_input_buttons_use_the_longest_line_along_the_inline_axis() {
    let engine = StyleEngine::new();
    let measure = |mode: &str, label: &str| {
        let css = format!("display:inline-block;writing-mode:{mode};line-height:20px");
        let style = engine.compute_style(Div, None, &parse_inline_style(&css), ViewportCtx::default());
        let mut button = LayoutInputNode::element(2, "input", style, vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut button {
            replaced.content = Some(makepad_web_layout::PaintContent::Form(makepad_web_types::FormControlKind::Button { label: label.to_owned(), pressed: false }.into()));
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![button]);
        rect(&compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer), 2)
    };
    let one = measure("horizontal-tb", "long");
    let two = measure("horizontal-tb", "a\r\nlong");
    assert_eq!((one.width, 40.), (two.width, two.height));
    let vertical = measure("vertical-rl", "long\na");
    assert_eq!((vertical.width, vertical.height), (two.height, two.width));
}

#[test]
fn the_body_writing_mode_is_the_principal_one() {
    let page = |root: &'static str| layout(N::E(0, "html", root, vec![
        N::E(1, "div", "display:block;width:100px;height:100px", vec![]),
        N::E(2, "body", "display:block;margin:8px;writing-mode:vertical-lr", vec![
            N::E(3, "div", "display:block;width:40px;height:20px", vec![]),
        ]),
    ]));
    let tree = page("display:block");
    assert_eq!(rect(&tree, 1), Rect::new(0.0, 0.0, 100.0, 100.0));
    assert_eq!(rect(&tree, 3).x, 108.0, "the root's blocks progress rightwards");
    let contained = page("display:block;contain:size");
    assert_eq!(rect(&contained, 2).x, 8.0, "containment stops the propagation");
}

#[test]
fn a_vertical_table_runs_its_rows_across_and_its_cells_down() {
    let cell = |id| N::E(id, "td", "display:table-cell;width:16px;height:20px", vec![]);
    let row = |id: u32| N::E(id, "tr", "display:table-row", vec![cell(id + 1), cell(id + 2)]);
    let table = |id: u32| N::E(id, "table", "display:table;writing-mode:vertical-rl;float:left;border-spacing:0", vec![
        N::E(id + 1, "tbody", "display:table-row-group", vec![row(id + 2), row(id + 5)]),
    ]);
    let tree = layout(N::E(0, "html", "display:block", vec![N::E(1, "body", "display:block;margin:0", vec![table(10), table(30)])]));
    assert_eq!(rect(&tree, 10), Rect::new(0.0, 0.0, 32.0, 40.0));
    assert_eq!(rect(&tree, 30).x, 32.0, "floats sit side by side");
    assert_eq!(rect(&tree, 13), Rect::new(16.0, 0.0, 16.0, 20.0), "the first row is rightmost");
    assert_eq!(rect(&tree, 14), Rect::new(16.0, 20.0, 16.0, 20.0), "columns run down");
    assert_eq!(rect(&tree, 16).x, 0.0);
}

#[test]
fn a_vertical_rtl_static_position_follows_the_text_before_it() {
    let tree = layout(N::E(0, "html", "display:block", vec![N::E(1, "body", "display:block;margin:0", vec![
        N::E(2, "div", "display:block;writing-mode:vertical-lr;direction:rtl;position:relative;width:320px;height:192px;font-size:80px;line-height:1", vec![
            N::T(3, "1 2 34"),
            N::E(4, "span", "display:inline;position:absolute;left:1em", vec![N::T(5, "X")]),
        ]),
    ])]));
    // A block-axis inset leaves the position along the line static: before "34", bottom to top.
    assert_eq!(rect(&tree, 4), Rect::new(80.0, 48.0, 80.0, 48.0));
}

#[test]
fn an_orthogonal_child_fits_its_lines_in_the_containing_max_height() {
    let tree = layout(N::E(0, "html", "display:block;font-size:20px;line-height:20px", vec![
        N::E(1, "div", "display:block;max-height:20px", vec![
            N::E(2, "div", "display:block;writing-mode:vertical-rl", vec![N::T(3, "a b c")]),
        ]),
    ]));
    assert_eq!(rect(&tree, 2).width, 60.0, "one word to a column");
}

#[test]
fn an_inline_box_anchors_and_resolves_inside_an_inline_containing_block() {
    let tree = layout(N::E(0, "html", "display:block;font-size:20px;line-height:20px", vec![
        N::E(1, "span", "display:inline;position:relative", vec![
            N::T(2, "12"),
            N::E(3, "span", "display:inline;anchor-name:--a", vec![N::T(4, "a1")]),
            N::E(5, "span", "display:inline;position:absolute;left:anchor(--a left);width:anchor-size(--a width);height:5px", vec![]),
        ]),
    ]));
    assert_eq!((rect(&tree, 5).x, rect(&tree, 5).width), (24.0, 24.0));
}

#[test]
fn a_vertical_box_contains_and_clears_its_floats() {
    let float = |id| N::E(id, "div", "display:block;float:left;width:100px;height:100px", vec![]);
    let tree = layout(N::E(0, "html", "display:block", vec![N::E(1, "body", "display:block;margin:0", vec![
        N::E(2, "div", "display:block;writing-mode:vertical-rl;height:299px", vec![float(3), float(4), float(5)]),
        N::E(6, "div", "display:flow-root;writing-mode:vertical-lr;height:100px", vec![
            float(7), N::E(8, "div", "display:block;clear:left;width:10px", vec![]),
        ]),
    ])]));
    assert_eq!(rect(&tree, 2), Rect::new(0.0, 0.0, 200.0, 299.0), "two columns of floats");
    assert_eq!(rect(&tree, 4), Rect::new(100.0, 100.0, 100.0, 100.0), "the second float is below the first");
    assert_eq!(rect(&tree, 5), Rect::new(0.0, 0.0, 100.0, 100.0), "the third wraps leftwards");
    assert_eq!(rect(&tree, 8).x, 100.0, "clearance moves past the float");
}

#[test]
fn a_vertical_cell_in_a_horizontal_table_is_as_wide_as_its_lines() {
    let tree = layout(N::E(0, "html", "display:block;font-size:20px;line-height:1", vec![N::E(1, "body", "display:block;margin:0", vec![
        N::E(2, "table", "display:table;border-spacing:0", vec![N::E(3, "tbody", "display:table-row-group", vec![
            N::E(4, "tr", "display:table-row", vec![
                N::E(5, "td", "display:table-cell;writing-mode:vertical-rl;padding:0", vec![N::T(6, "XXXXX")]),
                N::E(7, "td", "display:table-cell;width:20px;padding:0", vec![]),
            ]),
        ])]),
        N::E(8, "div", "display:block;writing-mode:vertical-lr;float:left;height:300px", vec![
            N::E(9, "div", "display:block;float:left;margin-left:23px", vec![N::E(10, "div", "display:block;width:40px;height:40px", vec![])]),
        ]),
    ])]));
    assert_eq!(rect(&tree, 5).width, 20.0, "one line");
    assert_eq!(rect(&tree, 9).x, 23.0, "a float among floats keeps its margin");
}
