#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, ImageHandle, Rect, Size};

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

/// Items are numbered from 2; 1 is the lane container. The "img" fixture
/// has intrinsic dimensions of 80 by 40 and all text uses fixed metrics.
fn lane_box(engine: &StyleEngine, vp: ViewportCtx, css: &str, items: &[(&'static str, &str, &str)]) -> LayoutInputNode {
    let parent = engine.compute_style(Tag("div"), None, &parse_inline_style(css), vp);
    let children = items
        .iter()
        .enumerate()
        .map(|(i, &(tag, decl, text))| {
            let id = i as u32 + 2;
            let style = engine.compute_style(Tag(tag), Some(&parent), &parse_inline_style(decl), vp);
            let text = if text.is_empty() {
                vec![]
            } else {
                vec![LayoutInputNode::text(100 + id, text)]
            };
            let mut node = LayoutInputNode::element(id, tag, style, text);
            if tag == "img" {
                if let LayoutInputNode::Element {
                    intrinsic_size, image, ..
                } = &mut node
                {
                    *intrinsic_size = Some(Size::new(80.0, 40.0));
                    *image = Some(ImageHandle(1));
                }
            }
            node
        })
        .collect();
    LayoutInputNode::element(1, "div", parent, children)
}

fn viewport() -> ViewportCtx {
    ViewportCtx {
        width: 400.0,
        height: 300.0,
        dpi: 1.0,
        dark_mode: false,
    }
}

fn scene(css: &str, items: &[(&'static str, &str, &str)]) -> PaintableTree {
    let vp = viewport();
    let node = lane_box(&StyleEngine::new(), vp, css, items);
    compute_layout(&node, Size::new(vp.width, vp.height), &mut FixedTextMeasurer)
}

fn rect(t: &PaintableTree, id: u32) -> Rect {
    t.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn shortest_eligible_span_uses_cursor_order_tolerance_and_gutters() {
    let t = scene(
        "display:grid-lanes; grid-template-columns:30px 30px 30px; gap:4px 5px; font-size:10px",
        &[
            ("div", "height:27px", ""),
            ("div", "height:20px", ""),
            ("div", "height:60px", ""),
            ("div", "height:8px; grid-column:span 2", ""),
            ("div", "height:6px; order:-1; position:absolute", ""),
            ("div", "height:3px", ""),
        ],
    );
    // The span starts above the maximum of the first two running positions.
    assert_eq!(rect(&t, 5), Rect::new(0.0, 31.0, 65.0, 8.0));
    assert_eq!(rect(&t, 7), Rect::new(0.0, 43.0, 30.0, 3.0));
    assert_eq!(rect(&t, 1).height, 60.0);

    let t = scene(
        "display:grid-lanes; grid-template-columns:repeat(2, 20px); font-size:10px",
        &[
            ("div", "height:22px", ""),
            ("div", "height:15px", ""),
            ("div", "height:21px", ""),
        ],
    );
    assert_eq!(
        rect(&t, 4),
        Rect::new(0.0, 22.0, 20.0, 21.0),
        "the first lane ties within 1em"
    );
}

#[test]
fn dense_backfill_preserves_breadth_and_fits_between_gutters() {
    let t = scene(
        "display:grid-lanes; grid-auto-flow:dense; grid-template-columns:20px 30px 20px; row-gap:5px",
        &[
            ("div", "grid-column:1; height:45px", ""),
            ("div", "grid-column:span 3; height:15px", ""),
            ("div", "width:100%; height:12px; align-self:end", ""),
            ("div", "grid-column:2; height:30px", ""),
        ],
    );
    assert_eq!(rect(&t, 3).y, 50.0);
    // An auto item normally goes in a 20px lane. The hole in the 30px
    // middle lane cannot take it. End-align in the hole before the gutter.
    assert_eq!(rect(&t, 4), Rect::new(50.0, 33.0, 20.0, 12.0));
    assert_eq!(rect(&t, 5), Rect::new(20.0, 0.0, 30.0, 30.0));
    assert_eq!(rect(&t, 1).height, 65.0);
}

#[test]
fn row_lanes_use_container_percentage_basis_and_mirror_the_stacking_axis() {
    let t = scene(
        "display:grid-lanes; direction:rtl; width:160px; grid-template-rows:20px 30px; column-gap:5px",
        &[
            ("div", "grid-row:1; width:25%", ""),
            ("div", "grid-row:2; width:60px", ""),
            ("div", "grid-row:span 2; width:10px", ""),
        ],
    );
    assert_eq!(rect(&t, 2), Rect::new(120.0, 0.0, 40.0, 20.0));
    assert_eq!(rect(&t, 3), Rect::new(100.0, 20.0, 60.0, 30.0));
    assert_eq!(rect(&t, 4), Rect::new(85.0, 0.0, 10.0, 50.0));
}

#[test]
fn align_the_whole_stack_then_align_items_inside_their_open_space() {
    let t = scene(
        "display:grid-lanes; width:100px; height:120px; align-content:center; grid-template-columns:50px 50px",
        &[
            ("div", "grid-column:1; height:40px", ""),
            ("div", "grid-column:2; align-self:stretch", ""),
            ("div", "grid-column:span 2; height:20px", ""),
        ],
    );
    assert_eq!(rect(&t, 2).y, 30.0);
    assert_eq!(rect(&t, 3), Rect::new(50.0, 30.0, 50.0, 40.0));
    assert_eq!(rect(&t, 4).y, 70.0);
}

#[test]
fn baseline_shims_participate_in_row_sizing() {
    let t = scene(
        "display:grid-lanes; grid-template-rows:auto auto; align-items:baseline; font:10px/10px monospace",
        &[
            ("div", "grid-row:1 / 3; padding-top:20px", "A"),
            ("div", "grid-row:1", "B"),
            ("div", "grid-row:2", "C"),
        ],
    );
    assert_eq!(rect(&t, 1).height, 40.0);
    assert_eq!(rect(&t, 3).y, 20.0);
    assert_eq!(rect(&t, 4).y, 30.0);
}

#[test]
fn auto_items_size_each_lane_and_percentage_rows_resolve_against_intrinsic_height() {
    let t = scene(
        "display:grid-lanes; width:160px; grid-template-columns:auto auto; justify-content:start",
        &[
            ("div", "width:40px; height:10px", ""),
            ("div", "width:70px; grid-column:2", ""),
        ],
    );
    assert_eq!(
        t.find(LayoutNodeId(1)).unwrap().grid_tracks.as_ref().unwrap().0,
        [40.0, 70.0]
    );
    let t = scene(
        "display:grid-lanes; grid-template-rows:50%; font:10px/20px monospace",
        &[("div", "", "X")],
    );
    assert_eq!((rect(&t, 1).height, rect(&t, 2).height), (20.0, 10.0));
}

#[test]
fn intrinsic_row_container_uses_stacking_range_and_sizes_replaced_items_inline_first() {
    let t = scene(
        "display:inline-grid-lanes; width:max-content; grid-template-rows:20px 30px; column-gap:4px",
        &[
            ("div", "grid-row:1; width:40px", ""),
            ("div", "grid-row:2; width:20px", ""),
            ("div", "grid-row:span 2; width:10px", ""),
        ],
    );
    assert_eq!(rect(&t, 1).width, 54.0);
    let t = scene(
        "display:inline-grid-lanes; width:max-content; grid-template-rows:minmax(auto,0px)",
        &[("img", "align-self:stretch; justify-self:stretch; border:2px solid", "")],
    );
    assert_eq!(rect(&t, 2).width, 84.0);
    assert_eq!(rect(&t, 2).height, 4.0);
}

#[test]
fn negative_outer_size_does_not_move_the_next_item_backwards() {
    let t = scene(
        "display:grid-lanes; grid-template-columns:20px; row-gap:4px",
        &[
            ("div", "height:20px; order:2", ""),
            ("div", "height:10px; margin-bottom:-30px", ""),
        ],
    );
    assert_eq!(rect(&t, 2).y, 4.0);
    assert_eq!(rect(&t, 1).height, 24.0);
}

#[test]
fn absolute_grid_area_uses_the_aligned_stacking_range() {
    let t = scene(
        "display:grid-lanes; position:relative; height:80px; align-content:end; grid-template-columns:20px 30px",
        &[
            ("div", "height:25px", ""),
            (
                "div",
                "position:absolute; inset:0; grid-column:2 / 3; grid-row:1 / -1",
                "",
            ),
        ],
    );
    assert_eq!(rect(&t, 3), Rect::new(20.0, 55.0, 30.0, 25.0));
}

#[test]
fn dense_intrinsic_width_uses_the_same_backfill_as_layout() {
    let t = scene(
        "display:inline-grid-lanes; width:max-content; grid-template-rows:20px 20px; grid-auto-flow:dense",
        &[
            ("div", "grid-row:1; width:80px", ""),
            ("div", "grid-row:span 2; width:10px", ""),
            ("div", "width:65px", ""),
        ],
    );
    assert_eq!(rect(&t, 1).width, 90.0);
    assert_eq!(rect(&t, 4), Rect::new(0.0, 20.0, 65.0, 20.0));
}

#[test]
fn automatic_spans_reserve_auto_fit_lanes_and_implicit_tracks_extend_the_grid() {
    let t = scene(
        "display:grid-lanes; width:100px; grid-template-columns:repeat(auto-fit, 20px)",
        &[
            ("div", "grid-column:4; height:40px", ""),
            ("div", "grid-column:span 2; height:20px", ""),
        ],
    );
    assert_eq!(
        t.find(LayoutNodeId(1)).unwrap().grid_tracks.as_ref().unwrap().0,
        [20.0, 20.0, 0.0, 20.0, 0.0]
    );
    assert_eq!(rect(&t, 2).x, 40.0);
    assert_eq!(rect(&t, 3).width, 40.0);

    let t = scene(
        "display:grid-lanes; width:100px; grid-template-columns:minmax(0px,1fr); grid-auto-columns:30px",
        &[
            ("div", "grid-column:2; height:40px", ""),
            ("div", "height:20px", ""),
            ("div", "height:10px", ""),
        ],
    );
    assert_eq!(rect(&t, 2).x, 70.0);
    assert_eq!(rect(&t, 4), Rect::new(0.0, 20.0, 70.0, 10.0));
}

#[test]
fn cyclic_stacking_gap_uses_the_intrinsic_container_height() {
    let t = scene(
        "display:grid-lanes; grid-template-columns:20px; row-gap:20%",
        &[("div", "height:20px", ""), ("div", "height:30px", "")],
    );
    assert_eq!(rect(&t, 1).height, 50.0);
    assert_eq!(rect(&t, 3).y, 30.0);
    assert_eq!(t.find(LayoutNodeId(1)).unwrap().overflow_rect.height, 60.0);
}

#[test]
fn fractional_rows_share_height_and_implicit_columns_follow_definite_placements() {
    let t = scene(
        "display:grid-lanes; height:120px; grid-template-rows:1fr 2fr",
        &[
            ("div", "width:40px", ""),
            ("div", "width:15px", ""),
            ("div", "width:5px", ""),
        ],
    );
    assert_eq!(rect(&t, 4), Rect::new(15.0, 40.0, 5.0, 80.0));
    let t = scene(
        "display:inline-grid-lanes; width:max-content",
        &[
            ("div", "grid-column:1; width:45px; height:10px", ""),
            ("div", "grid-column:2; width:30px; height:30px", ""),
            ("div", "grid-column:1; height:10px", ""),
        ],
    );
    assert_eq!(rect(&t, 1).width, 75.0);
    assert_eq!(rect(&t, 4), Rect::new(0.0, 10.0, 45.0, 10.0));
}

#[test]
fn parent_grid_receives_first_and_last_lane_container_baselines() {
    let vp = viewport();
    let engine = StyleEngine::new();
    let check = |alignment: &str, lanes: &str, target: u32| {
        let css =
            format!("display:grid; grid-template-columns:auto auto; align-items:{alignment}; font:10px/10px monospace");
        let parent = engine.compute_style(Tag("div"), None, &parse_inline_style(&css), vp);
        let sibling = engine.compute_style(Tag("div"), Some(&parent), &parse_inline_style(""), vp);
        let items = [
            ("div", "padding-top:2px; align-self:start", "A"),
            ("div", "padding-top:12px; align-self:baseline", "B"),
            ("div", "padding-top:4px; align-self:start", "C"),
        ];
        let child = lane_box(&engine, vp, lanes, &items);
        let marker = LayoutInputNode::element(10, "div", sibling, vec![LayoutInputNode::text(11, "X")]);
        let root = LayoutInputNode::element(0, "div", parent, vec![child, marker]);
        let t = compute_layout(&root, Size::new(vp.width, vp.height), &mut FixedTextMeasurer);
        let baseline = |id| t.find(LayoutNodeId(id)).unwrap().lines[0].baseline;
        assert_eq!(baseline(10), baseline(target), "{alignment} with {lanes}");
    };
    let rows = "display:grid-lanes; grid-template-rows:40px; font:10px/10px monospace";
    check("baseline", rows, 3);
    check("last baseline", rows, 3);
    let columns = "display:grid-lanes; grid-template-columns:repeat(3, 30px); font:10px/10px monospace";
    check("baseline", columns, 2);
    check("last baseline", columns, 3);
}

#[test]
fn equal_flexible_columns_pack_auto_items_at_the_resolved_fraction() {
    let t = scene(
        "display:grid-lanes; width:124px; grid-template-columns:repeat(2, 1fr); column-gap:4px",
        &[
            ("div", "height:50px", "A"),
            ("div", "height:18px", "B"),
            ("div", "height:7px", "C"),
        ],
    );
    assert_eq!(rect(&t, 4), Rect::new(64.0, 18.0, 60.0, 7.0));
}
