#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};

#[derive(Clone, Copy)]
struct Tag(&'static str);

impl SelectorElement for Tag {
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

enum Node {
    Element(u32, Tag, &'static str, Vec<Node>),
    Text(u32, &'static str),
}

fn block(id: u32, css: &'static str, children: Vec<Node>) -> Node {
    Node::Element(id, Tag("div"), css, children)
}

fn layout(node: Node) -> PaintableTree {
    const VP: Size = Size::new(500.0, 400.0);
    fn build(engine: &StyleEngine, node: Node, parent: Option<&ComputedStyle>) -> LayoutInputNode {
        match node {
            Node::Element(id, tag, css, kids) => {
                let viewport = ViewportCtx {
                    width: VP.width,
                    height: VP.height,
                    dpi: 1.0,
                    dark_mode: false,
                };
                let style = engine.compute_style(tag, parent, &parse_inline_style(css), viewport);
                let children = kids.into_iter().map(|n| build(engine, n, Some(&style))).collect();
                LayoutInputNode::element(id, tag.0, style, children)
            }
            Node::Text(id, text) => LayoutInputNode::text(id, text),
        }
    }
    compute_layout(&build(&StyleEngine::new(), node, None), VP, &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("missing layout box")
}

fn tracks(tree: &PaintableTree, id: u32) -> &(Vec<f32>, Vec<f32>) {
    tree.find(LayoutNodeId(id)).unwrap().grid_tracks.as_ref().unwrap()
}

#[test]
fn nested_subgrid_names_margins_and_gutters() {
    let t = layout(block(1, "display:grid; grid-template-columns:30px [edge] 45px 60px 75px; column-gap:10px", vec![
        block(2, "display:grid; grid-column:2/-1; grid-template-columns:subgrid repeat(auto-fill,[slot]) [end]; column-gap:6px; padding-left:3px; margin-right:4px", vec![
            block(3, "display:grid; grid-column:edge/end; grid-template-columns:subgrid; position:relative", vec![
                block(4, "grid-column:slot 2; height:12px", vec![]),
                block(5, "position:absolute; grid-column:slot 3/end; inset:0", vec![]),
            ]),
        ]),
    ]));
    assert_eq!(rect(&t, 2).x, 40.0);
    assert_eq!(rect(&t, 4), Rect::new(93.0, 0.0, 64.0, 12.0));
    assert_eq!(rect(&t, 5), Rect::new(163.0, 0.0, 73.0, 12.0));
}

#[test]
fn descendants_size_individual_parent_tracks_on_both_axes() {
    let t = layout(block(
        1,
        "display:inline-grid; width:max-content; grid-template:repeat(2,auto)/repeat(2,auto); gap:8px",
        vec![block(
            2,
            "display:grid; grid-area:1/1/-1/-1; grid-template:subgrid/subgrid; padding:2px 3px 4px 5px; gap:12px",
            vec![
                block(3, "grid-area:1/1; width:17px; height:11px", vec![]),
                block(4, "grid-area:2/2; width:31px; height:19px", vec![]),
            ],
        )],
    ));
    assert_eq!(tracks(&t, 1), &(vec![24.0, 36.0], vec![15.0, 25.0]));
    assert_eq!(rect(&t, 4), Rect::new(34.0, 25.0, 31.0, 19.0));
}

#[test]
fn regular_grid_and_waterfall_share_tracks_in_either_direction() {
    for (parent, child) in [
        (
            "display:grid; grid-template-columns:20px 50px",
            "display:grid-lanes; grid-template-columns:subgrid; grid-column:1/-1",
        ),
        (
            "display:grid-lanes; grid-template-columns:20px 50px",
            "display:grid; grid-template-columns:subgrid; grid-column:1/-1",
        ),
    ] {
        let t = layout(block(
            1,
            parent,
            vec![block(
                2,
                child,
                vec![
                    block(3, "grid-column:1; height:70px", vec![]),
                    block(4, "grid-column:2; height:10px", vec![]),
                    block(5, "grid-column:2; height:12px", vec![]),
                ],
            )],
        ));
        assert_eq!(rect(&t, 5).x, 20.0);
        assert_eq!(rect(&t, 5).width, 50.0);
        let y = if child.starts_with("display:grid-lanes") {
            10.0
        } else {
            70.0
        };
        assert_eq!(rect(&t, 5).y, y);
    }
}

#[test]
fn row_baseline_shares_subgrid_edges_and_column_baseline_shares_border_edges() {
    let t = layout(block(1, "display:grid; grid-template-columns:80px 80px; align-items:baseline; font:10px/10px monospace", vec![
        block(2, "", vec![Node::Text(3,"X")]),
        block(4, "display:grid; grid-template-rows:subgrid; align-items:baseline; margin-top:5px; padding-top:7px; border-top:3px solid", vec![
            block(5, "", vec![Node::Text(6,"X")]),
        ]),
    ]));
    assert_eq!(rect(&t, 2).y, 15.0);
    assert_eq!(rect(&t, 2).y, rect(&t, 5).y);
    let t = layout(block(
        1,
        "display:grid; grid-template-columns:100px; justify-items:baseline",
        vec![
            block(2, "width:20px; margin-left:5px; height:10px", vec![]),
            block(3, "width:25px; margin-left:15px; height:10px", vec![]),
            block(
                4,
                "width:18px; justify-self:last baseline; margin-right:2px; height:10px",
                vec![],
            ),
            block(5, "width:27px; justify-self:last baseline; height:10px", vec![]),
        ],
    ));
    assert_eq!(rect(&t, 2).x, 15.0);
    assert_eq!(rect(&t, 3).x, 15.0);
    assert_eq!(rect(&t, 4).x, 73.0);
    assert_eq!(rect(&t, 5).x, 73.0);
    let t = layout(block(
        1,
        "display:inline-grid; width:max-content; grid-template-columns:auto; justify-items:baseline",
        vec![
            block(
                2,
                "display:grid; grid-template-columns:subgrid; padding-left:12px; justify-items:baseline",
                vec![block(3, "width:40px; margin-left:9px; height:10px", vec![])],
            ),
            block(4, "width:10px; margin-left:33px; height:10px", vec![]),
        ],
    ));
    assert_eq!(rect(&t, 3).x, 33.0);
    assert_eq!(rect(&t, 4).x, 33.0);
    assert_eq!(tracks(&t, 1).0, [73.0]);
}

#[test]
fn clipped_named_area_and_safe_abspos_alignment() {
    let t = layout(block(1, "display:grid; grid-template-columns:10px 20px 30px 40px; grid-template-areas:'band band band .'; grid-template-rows:40px", vec![
        block(2, "display:grid; grid-template-columns:subgrid; grid-column:2/5; grid-row:1", vec![
            block(3, "display:grid; grid-column:band; grid-template-columns:subgrid; position:relative; height:40px", vec![
                block(4, "position:absolute; grid-column:band; width:80px; height:60px; justify-self:safe end; align-self:safe center", vec![]),
                block(5, "position:absolute; grid-column:band; width:10px; height:12px; align-self:last baseline; justify-self:end", vec![]),
            ]),
        ]),
    ]));
    assert_eq!(rect(&t, 3), Rect::new(10.0, 0.0, 50.0, 40.0));
    assert_eq!(rect(&t, 4), Rect::new(10.0, 0.0, 80.0, 60.0));
    assert_eq!(rect(&t, 5), Rect::new(50.0, 28.0, 10.0, 12.0));
}
