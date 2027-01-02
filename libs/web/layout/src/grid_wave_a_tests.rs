#![forbid(unsafe_code)]

use makepad_compact_str::CompactStr;
use super::*;
use crate::grid_size::flex;
use makepad_web_css::{GridAutoFlow, GridLine, LengthPercentage, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};

impl<'a> Grid<'a> {
    fn new(b: &'a BoxNode<'a>, width: Option<f32>, height: Option<f32>) -> Self {
        let mut ctx = Ctx {
            measurer: &mut makepad_web_types::FixedTextMeasurer,
            viewport: makepad_web_types::Size::ZERO,
            clamp: Default::default(),
            orthogonal_limit: None,
            frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default(),
        };
        Self::new_bounded(&mut ctx, b, width, height, (0.0, f32::INFINITY), (0.0, f32::INFINITY))
    }
}

fn expand(entries: &[TrackEntry], available: Option<f32>, gap: f32) -> (Vec<Track>, Vec<(CompactStr, usize)>) {
    expand_bounded(entries, available, 0.0, f32::INFINITY, gap, None, None)
}

#[test]
fn grid_minmax_auto_fixed_grows_to_fixed_breadth_and_clamps_auto_min() {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size};

    let mut grid = ComputedStyle::default();
    grid.box_style.display = Display::Grid;
    grid.box_style.grid_mut().grid_auto_rows = vec![TrackSize::MinMax(
        TrackBreadth::Auto,
        TrackBreadth::Length(LengthPercentage::Px(40.0)),
    )];
    grid.box_style.limits_mut().row_gap = LengthPercentage::Px(10.0);
    let mut items = Vec::new();
    for (id, content_height, span) in [(1, 10.0, 1), (2, 100.0, 1), (3, 200.0, 2)] {
        let mut item = ComputedStyle::default();
        item.box_style.grid_mut().grid_row_end = GridLine::Span(span);
        let mut content = ComputedStyle::default();
        content.box_style.height = LengthOrAuto::px(content_height);
        let content = LayoutInputNode::element(id + 3, "div", content, vec![]);
        items.push(LayoutInputNode::element(id, "div", item, vec![content]));
    }
    let grid = LayoutInputNode::element(0, "div", grid, items);
    let tree = compute_layout(&grid, Size::new(200.0, 300.0), &mut FixedTextMeasurer);
    for (id, expected, reason) in [
        (1, 40.0, "short content allows the row to grow to its fixed maximum"),
        (2, 40.0, "an automatic minimum is clamped by the fixed maximum"),
        (3, 90.0, "two fixed maxima include the intervening gutter"),
    ] {
        assert_eq!(tree.find(LayoutNodeId(id)).unwrap().border_box.height, expected, "{reason}");
    }
}

#[test]
fn footer_spanning_full_row_follows_auto_items() {
    use crate::{box_tree::build_box_tree, LayoutInputNode};
    use makepad_web_css::{ComputedStyle, Display};
    let mut shell = ComputedStyle::default();
    shell.box_style.display = Display::Grid;
    shell.box_style.grid_mut().grid_template_columns =
        vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto)); 2];
    let mut footer = ComputedStyle::default();
    footer.box_style.grid_mut().grid_column_start = GridLine::Line(1);
    footer.box_style.grid_mut().grid_column_end = GridLine::Line(-1);
    let children = vec![
        LayoutInputNode::element(1, "aside", Default::default(), vec![]),
        LayoutInputNode::element(2, "main", Default::default(), vec![]),
        LayoutInputNode::element(3, "footer", footer, vec![]),
    ];
    let input = LayoutInputNode::element(0, "div", shell, children);
    let tree = build_box_tree(&input).unwrap();
    let grid = Grid::new(&tree, None, None);
    assert_eq!(grid.items[0].area, [0..1, 0..1]);
    assert_eq!(grid.items[1].area, [1..2, 0..1]);
    assert_eq!(grid.items[2].area, [0..2, 1..2]);
}

#[test]
fn repeat_counts_include_other_tracks_and_pattern_gutters() {
    let size = TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(40.0)));
    let entries =
        [TrackEntry::Size(size.clone()), TrackEntry::Repeat(TrackRepeat::AutoFill, vec![size.clone(), size])];
    assert_eq!(expand(&entries, Some(250.0), 10.0).0.len(), 5);
    assert_eq!(expand(&entries, None, 10.0).0.len(), 3);
}

#[test]
fn used_explicit_tracks_after_auto_repeat_and_placement() {
    use crate::{compute_layout, LayoutInputNode};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size};

    let px = |n| TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(n)));
    for (width, columns, placements, expected_cols, expected_row) in [
        (
            400.0,
            vec![TrackEntry::Repeat(TrackRepeat::AutoFit, vec![px(100.0)])],
            [(0, 0), (0, 0)],
            vec![100.0, 100.0, 0.0, 0.0],
            60.0,
        ),
        (
            200.0,
            vec![TrackEntry::Size(px(30.0)), TrackEntry::Repeat(TrackRepeat::AutoFill, vec![px(50.0)])],
            [(-6, -3), (6, 3)],
            vec![30.0, 50.0, 50.0, 50.0],
            36.0,
        ),
    ] {
        let mut s = ComputedStyle::default();
        s.box_style.display = Display::Grid;
        s.box_style.height = LengthOrAuto::px(60.0);
        s.box_style.grid_mut().grid_template_columns = columns;
        s.box_style.grid_mut().grid_template_rows = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.0)))];
        let kids = placements
            .into_iter()
            .enumerate()
            .map(|(i, (column, row))| {
                let mut s = ComputedStyle::default();
                s.box_style.height = LengthOrAuto::px(12.0);
                if column != 0 {
                    s.box_style.grid_mut().grid_column_start = GridLine::Line(column);
                    s.box_style.grid_mut().grid_row_start = GridLine::Line(row);
                }
                LayoutInputNode::element(i as u32 + 1, "div", s, vec![])
            })
            .collect();
        let grid = LayoutInputNode::element(0, "div", s, kids);
        let tree = compute_layout(&grid, Size::new(width, 100.0), &mut FixedTextMeasurer);
        let (cols, rows) = tree.root().unwrap().grid_tracks().unwrap();
        assert_eq!(cols, &expected_cols, "used explicit columns at width {width}");
        assert_eq!(rows, &[expected_row], "explicit row after implicit rows are sized");
    }
}

#[test]
fn negative_grid_end_and_flexible_track_freeze() {
    let req = request(&GridLine::Line(1), &GridLine::Line(-1), 4, &[]);
    assert_eq!((req.start, req.count), (Some(0), 4));
    let req = request(&GridLine::Span(2), &GridLine::Span(4), 4, &[]);
    assert_eq!((req.start, req.count), (None, 2), "two spans drop the end one");
    let names = [("a".into(), 1), ("a-end".into(), 3)];
    let req = request(&GridLine::Named("a".into(), 0), &GridLine::Named("a".into(), 0), 4, &names);
    assert_eq!((req.start, req.count), (Some(1), 2), "a bare name prefers the -end line on the end side");
    let fr = Track::new(&TrackSize::Single(TrackBreadth::Fr(1.0)), Some(110.0), false);
    let mut tracks = [fr.clone(), fr];
    tracks[0].base = 80.0;
    flex(&mut tracks, 110.0);
    assert_eq!((tracks[0].base, tracks[1].base), (80.0, 30.0));
}

#[test]
fn dense_unit_items_fill_in_order_and_overlapping_spans_use_sparse_rows() {
    use crate::{box_tree::build_box_tree, grid_place::Slots, LayoutInputNode};
    use makepad_web_css::{ComputedStyle, Display};

    let mut style = ComputedStyle::default();
    style.box_style.display = Display::Grid;
    style.box_style.grid_mut().grid_auto_flow = GridAutoFlow::RowDense;
    style.box_style.grid_mut().grid_template_columns =
        vec![TrackEntry::Repeat(TrackRepeat::Count(7), vec![TrackSize::Single(TrackBreadth::Auto)])];
    let child = ComputedStyle::default();
    let children = (1..=35).map(|id| LayoutInputNode::element(id, "div", child.clone(), vec![])).collect();
    let input = LayoutInputNode::element(0, "div", style, children);
    let b = build_box_tree(&input).unwrap();
    let g = Grid::new(&b, None, None);
    assert_eq!(g.items.len(), 35);
    for (i, it) in g.items.iter().enumerate() {
        assert_eq!((it.area[0].start, it.area[1].start), (i % 7, i / 7));
    }
    let mut slots = Slots::default();
    let entire = 0..MAX_GRID_TRACKS;
    slots.occupy(entire.clone(), entire.clone());
    slots.occupy(entire.clone(), entire.clone());
    slots.occupy(10..20, 1..900);
    assert_eq!(slots.next_minor(entire.clone(), 999..1000), Some(MAX_GRID_TRACKS));
    assert_eq!(slots.used.len(), MAX_GRID_TRACKS, "overlapping full-grid spans stay sparse");
}

fn fixed(n: f32) -> TrackEntry {
    TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(n))))
}

fn grid_style() -> makepad_web_css::ComputedStyle {
    let mut style = makepad_web_css::ComputedStyle::default();
    style.box_style.display = makepad_web_css::Display::Grid;
    style
}

fn vertical(style: &mut makepad_web_css::ComputedStyle) {
    use std::sync::Arc;
    let inherited = Arc::make_mut(&mut style.inherited);
    Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
        .set_extra(makepad_web_css::PropId::WritingMode, Some("vertical-rl".into()));
}

fn context(measurer: &mut makepad_web_types::FixedTextMeasurer) -> Ctx<'_> {
    Ctx {
        measurer,
        viewport: makepad_web_types::Size::new(300.0, 300.0),
        clamp: Default::default(),
        orthogonal_limit: None,
        frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default(),
    }
}

fn inner<'a>(tree: &'a BoxNode<'a>, width: f32, height: Option<f32>) -> Inner<'a> {
    layout_grid(&mut context(&mut makepad_web_types::FixedTextMeasurer), tree, width, height, 0.0, f32::INFINITY, box_edges(&tree.style, width).padding)
}

#[test]
fn grid_spanning_unspanned_track_growth_limit_order() {
    let tracks = vec![Track::new(&TrackSize::Single(TrackBreadth::Auto), None, false); 4];
    let value = |span, width| Contribution { span, min: width, max: width, auto_min: width,
        outer_pb: 0.0, is_auto_min: false };
    let values = [value(0..2, 100.0), value(1..4, 300.0)];
    for mut items in [values.clone(), [values[1].clone(), values[0].clone()]] {
        let mut tracks = tracks.clone();
        size_intrinsic(&mut tracks, 0.0, &mut items, 0);
        let sizes: Vec<_> = tracks.iter().map(|track| track.base).collect();
        assert_eq!(sizes, [50.0, 50.0, 125.0, 125.0], "only unspanned tracks absorb the excess");
    }
}

#[test]
fn grid_baseline_shims_grow_intrinsic_tracks_and_respect_cyclic_opt_out() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.align_items = AlignItems::Baseline;
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.0), fixed(20.0)];
    let cell = |id, padding_top, padding_bottom| {
        let mut style = makepad_web_css::ComputedStyle::default();
        style.box_style.padding.top = LengthPercentage::Px(padding_top);
        style.box_style.padding.bottom = LengthPercentage::Px(padding_bottom);
        Node::element(id, "div", style, vec![Node::text(id+2, "X")])
    };
    let input = Node::element(0, "div", grid, vec![cell(1, 10.0, 0.0), cell(2, 0.0, 15.0)]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 40.0, None);
    let (a, b) = (&result.children[0], &result.children[1]);
    assert!((b.pos.y - a.pos.y - 10.0).abs() < crate::bfc::EPS, "top padding aligns the second item's baseline");
    assert!((result.height - b.pos.y - b.size.height).abs() < crate::bfc::EPS, "track encloses the displaced bottom edge");

    let mut cyclic = grid_style();
    cyclic.box_style.align_items = AlignItems::Baseline;
    cyclic.box_style.grid_mut().grid_template_columns = vec![fixed(20.0); 2];
    let mut percentage = cell(2, 0.0, 15.0);
    if let Node::Element { style, .. } = &mut percentage {
        let style = std::sync::Arc::make_mut(style);
        style.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(50.0));
        vertical(style);
    }
    let input = Node::element(0, "div", cyclic, vec![cell(1, 25.0, 0.0), percentage]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 40.0, None);
    assert_eq!(result.children[1].pos.y, 0.0, "a synthesized cyclic baseline falls back to start");

    // A row of the horizontal parent is a column of its orthogonal subgrid.
    let mut parent = grid_style();
    parent.box_style.align_items = AlignItems::Baseline;
    parent.box_style.grid_mut().grid_template_columns = vec![fixed(20.0); 2];
    let mut sub = grid_style();
    vertical(&mut sub);
    let ext = sub.box_style.ext.get_or_insert_with(Default::default);
    ext.set_extra(makepad_web_css::PropId::JustifyItems, Some("baseline".into()));
    ext.set_extra(makepad_web_css::PropId::GridTemplateColumns, Some("subgrid".into()));
    let input = Node::element(0, "div", parent, vec![
        cell(1, 10.0, 0.0), Node::element(5, "div", sub, vec![cell(2, 0.0, 15.0)]),
    ]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 40.0, None);
    let sibling = &result.children[0];
    let sub = &result.children[1];
    let grandchild = &sub.children[0];
    assert_eq!(sibling.pos.y + sibling.first_baseline.unwrap(),
        sub.pos.y + grandchild.pos.y + grandchild.first_baseline.unwrap(), "baseline shared across writing modes");
    assert_eq!(result.height, sub.pos.y + grandchild.pos.y + grandchild.size.height, "track includes the descendant's shim");

    // Vertical row lanes share a physical x baseline before stacking along y.
    let mut grid = grid_style();
    vertical(&mut grid);
    grid.box_style.align_items = AlignItems::Baseline;
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(50.0)];
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    let child = |id, width| {
        let mut style = makepad_web_css::ComputedStyle::default();
        style.box_style.grid_mut().grid_row_start = GridLine::Line(1);
        style.box_style.width = LengthOrAuto::px(width);
        style.box_style.height = LengthOrAuto::px(10.0);
        Node::element(id, "div", style, vec![])
    };
    let input = Node::element(0, "div", grid, vec![child(1, 20.0), child(2, 50.0)]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 50.0, Some(20.0));
    assert_eq!(result.children[0].pos.x, 15.0, "narrow item shares the central baseline");
    assert_eq!(result.children[1].pos.x, 0.0, "wide item defines the sharing group");
}

#[test]
fn grid_subgrid_orthogonal_axis_projection_and_smaller_gap() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::PropId;
    let mut grid = grid_style();
    grid.box_style.limits_mut().column_gap = LengthPercentage::Px(12.0);
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.0), fixed(20.0)];
    let mut child = grid_style();
    vertical(&mut child);
    child.box_style.grid_mut().grid_column_end = GridLine::Span(2);
    child.box_style.limits_mut().row_gap = LengthPercentage::Px(4.0);
    child.box_style.padding.right = LengthPercentage::Px(3.0);
    child.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::GridTemplateRows, Some("subgrid".into()));
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", child, vec![])]);
    let tree = build_box_tree(&input).unwrap();
    let parent = Grid::new(&tree, Some(52.0), None);
    let projection = subgrid::ortho::project_subgrid_axis(&parent, parent.items[0].node, 0, 52.0).unwrap();
    assert_eq!((projection.child_axis, projection.reverse), (1, true), "vertical rows advance right to left");
    assert_eq!(projection.mbp, [3.0, 0.0]);
    assert_eq!(projection.half_gap_delta, -4.0);
}

#[test]
fn subgrid_reuses_row_contributions_until_the_parent_tracks_change() {
    use crate::{box_tree::build_box_tree, measure_cache::MeasureVal, profile::ProfiledPass, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, PropId};
    let mut child = grid_style();
    child.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::GridTemplateRows, Some("subgrid".into()));
    let mut content = ComputedStyle::default();
    content.box_style.height = LengthOrAuto::px(34.0);
    let input = Node::element(0, "div", grid_style(), vec![Node::element(1, "div", child,
        vec![Node::element(2, "div", content, vec![])])]);
    let tree = build_box_tree(&input).unwrap();
    let mut parent = Grid::new(&tree, Some(120.0), None);
    let c = Constraint { cb_width: 120.0, cb_height: None, width: WidthMode::Forced(120.0), forced_height: None, independent: true };
    let probe = |grid: &Grid<'_>| {
        let item = &grid.items[0];
        let profile = ProfiledPass::begin();
        let (f, rows) = subgrid::layout_item(&mut context(&mut makepad_web_types::FixedTextMeasurer),
            grid, item, &item.area, [None, None], &c, None);
        (MeasureVal::of(&f), rows.unwrap(), profile.finish().grid_boxes)
    };
    let (a, first, cold) = probe(&parent);
    let (b, second, hot) = probe(&parent);
    assert!(cold > 0 && first.iter().any(|r| r.value.max >= 34.0));
    assert!(a == b && first == second, "the hit replays all projected row contributions");
    assert_eq!(hot, 0, "identical parent tracks need no new grid layout");
    parent.tracks[1][0].base += 30.0;
    assert!(probe(&parent).2 > 0, "track inputs changed at the same containing width");
}

#[test]
fn repeated_grid_item_probes_cover_vertical_writing_size_containers_and_tables() {
    use crate::{bfc::Pass, box_tree::build_box_tree, measure_cache::MeasureVal, profile::ProfiledPass, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, ContainerType, Display};
    let mut upright = grid_style();
    vertical(&mut upright);
    let mut container = ComputedStyle::default().anonymous_block();
    container.box_style.fx_mut().container_type = ContainerType::Size;
    let mut table = ComputedStyle::default();
    table.box_style.display = Display::Table;
    let c = Constraint { cb_width: 120.0, cb_height: None, width: WidthMode::Forced(120.0), forced_height: None, independent: true };
    for mut style in [upright, container, table] {
        style.box_style.height = LengthOrAuto::px(40.0);
        let input = Node::element(1, "div", style, vec![Node::text(2, "cell")]);
        let tree = build_box_tree(&input).unwrap();
        // A box tree's interned font ids belong to the same layout pass as its probes.
        let mut measurer = makepad_web_types::FixedTextMeasurer;
        let mut ctx = context(&mut measurer);
        let mut probe = |limit| {
            ctx.orthogonal_limit = limit;
            let profile = ProfiledPass::begin();
            let f = crate::grid_wm::layout_grid_item_with_pass(&mut ctx, &tree, &c, 120.0,
                Pass { measure_only: true, ..Default::default() });
            let p = profile.finish();
            (MeasureVal::of(&f), p.grid_boxes + p.bfc_boxes + p.ifc_boxes + p.table_boxes)
        };
        let (a, cold) = probe(None);
        let (b, hot) = probe(None);
        assert!(cold > 0);
        assert_eq!(a, b);
        assert_eq!(hot, 0);
        assert!(probe(Some((80.0, false))).1 > 0, "orthogonal fallback entered the key");
        assert!(probe(Some((80.0, true))).1 > 0, "scrollport fallback entered the key");
        assert_eq!(probe(Some((80.0, true))).1, 0);
    }
}

#[test]
fn grid_lanes_fill_reverse_align_items_start_and_stretch_slack() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::PropId;
    for (align, expected_height) in [(AlignItems::FlexStart, 0.0), (AlignItems::Stretch, 30.0)] {
        let mut grid = grid_style();
        grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.0), fixed(20.0)];
        grid.box_style.align_items = align;
        let ext = grid.box_style.ext.get_or_insert_with(Default::default);
        ext.display_css = Some("grid-lanes");
        if align == AlignItems::FlexStart { ext.set_extra(PropId::AlignItems, Some("start".into())); }
        ext.set_extra(PropId::GridLanesDirection, Some("column fill-reverse".into()));
        let mut tall = makepad_web_css::ComputedStyle::default();
        tall.box_style.height = LengthOrAuto::px(30.0);
        let mut spanning = tall.clone();
        spanning.box_style.grid_mut().grid_column_end = GridLine::Span(2);
        let input = Node::element(0, "div", grid, vec![Node::element(1, "div", Default::default(), vec![]),
            Node::element(2, "div", tall, vec![]), Node::element(3, "div", spanning, vec![])]);
        let tree = build_box_tree(&input).unwrap();
        let result = inner(&tree, 40.0, Some(60.0));
        assert_eq!(result.children[0].pos.y, 30.0, "start edge of the mirrored area");
        assert_eq!(result.children[0].size.height, expected_height, "slack bounded by the spanning item");
        assert_eq!(result.children[2].pos.y, 0.0);
    }
}

#[test]
fn grid_lanes_container_first_and_last_baseline_across_lanes() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.0), fixed(20.0)];
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    let child = |id, height| {
        let mut s = makepad_web_css::ComputedStyle::default();
        s.box_style.height = LengthOrAuto::px(height);
        Node::element(id, "div", s, vec![])
    };
    let input = Node::element(0, "div", grid, vec![child(1, 20.0), child(2, 10.0), child(3, 30.0)]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 40.0, None);
    assert_eq!(result.first_baseline, Some(10.0), "highest first-item under edge");
    assert_eq!(result.last_baseline, Some(result.height), "lowest last-item under edge");
}

#[test]
fn grid_vertical_items_resolve_percent_margins_against_inline_area() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    vertical(&mut grid);
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(80.0)];
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(50.0)];
    let mut child = makepad_web_css::ComputedStyle::default();
    child.box_style.margin.top = LengthOrAuto::Length(LengthPercentage::Percent(25.0));
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", child, vec![])]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 50.0, Some(80.0));
    assert_eq!(result.children[0].pos.y, 20.0, "margin resolves against the 80px column");
}

#[test]
fn grid_abspos_line_edges_vs_padding_edge_and_safe_outer_cb() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{Position, PropId};
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(30.0)];
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(20.0)];
    grid.box_style.padding.left = LengthPercentage::Px(3.0);
    grid.box_style.padding.right = LengthPercentage::Px(5.0);
    let mut auto = makepad_web_css::ComputedStyle::default();
    auto.box_style.position = Position::Absolute;
    auto.box_style.align_self = makepad_web_css::AlignSelf::FlexEnd;
    auto.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::AlignSelf, Some("safe end".into()));
    let mut explicit = auto.clone();
    explicit.box_style.grid_mut().grid_column_start = GridLine::Line(1);
    explicit.box_style.grid_mut().grid_column_end = GridLine::Line(-1);
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", auto, vec![]),
        Node::element(2, "div", explicit, vec![])]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 30.0, Some(20.0));
    let meta = result.grid_abspos.as_ref().unwrap();
    let a = meta.area_for(&tree.children[0]);
    let b = meta.area_for(&tree.children[1]);
    assert_eq!((a.x, a.width), (0.0, 38.0), "auto edges bound the padding box");
    assert_eq!((b.x, b.width), (3.0, 30.0), "explicit lines bound the content");
    let safe = result.abs[0].static_align.unwrap();
    assert_eq!((safe.y, safe.safe_y, safe.align_in_cb), (1.0, Some(0.0), false));
}

#[test]
fn grid_lanes_fit_tolerance_and_negative_outer_size_advance() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, PropId};
    for (tolerance, lane_x) in [("0", 40.0), ("0em", 40.0), ("1em", 0.0)] {
        let mut grid = grid_style();
        grid.box_style.grid_mut().grid_template_columns = vec![fixed(40.0); 2];
        grid.box_style.limits_mut().row_gap = LengthPercentage::Px(10.0);
        let ext = grid.box_style.ext.get_or_insert_with(Default::default);
        ext.display_css = Some("grid-lanes");
        ext.set_extra(PropId::FitTolerance, Some(tolerance.into()));
        let child = |id, column, height, margin| {
            let mut s = ComputedStyle::default();
            if column != 0 { s.box_style.grid_mut().grid_column_start = GridLine::Line(column); }
            s.box_style.height = LengthOrAuto::px(height);
            s.box_style.margin.top = LengthOrAuto::px(margin);
            Node::element(id, "div", s, vec![])
        };
        let input = Node::element(0, "div", grid, vec![child(1, 1, 15.0, 0.0),
            child(2, 2, 8.0, 0.0), child(3, 0, 5.0, -15.0), child(4, 1, 10.0, 0.0)]);
        let tree = build_box_tree(&input).unwrap();
        let result = inner(&tree, 80.0, None);
        assert_eq!(result.children[2].pos.x, lane_x, "lane selected at {tolerance}");
        assert_eq!(result.children[3].pos.y, 25.0, "negative outer size offsets the gap");
    }
}

#[test]
fn grid_lanes_track_reverse_default_item_and_static_position() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, Position, PropId};
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(60.0); 2];
    let ext = grid.box_style.ext.get_or_insert_with(Default::default);
    ext.display_css = Some("grid-lanes");
    ext.set_extra(PropId::GridLanesDirection, Some("column track-reverse".into()));
    let mut item = ComputedStyle::default();
    item.box_style.width = LengthOrAuto::px(10.0);
    let mut abs = item.clone();
    abs.box_style.position = Position::Absolute;
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", item, vec![]),
        Node::element(2, "div", abs, vec![])]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 120.0, None);
    assert_eq!(result.children[0].pos.x, 60.0, "track start of the second column");
    assert_eq!(result.abs[0].static_align.unwrap().x, 1.0, "reversed flow-start static position");
}

#[test]
fn grid_lanes_block_min_content_keeps_indefinite_flex_fraction() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.height = LengthOrAuto::MinContent;
    grid.box_style.grid_mut().grid_template_rows = [1.0, 2.0].into_iter()
        .map(|fr| TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(fr)))).collect();
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    let mut cell = makepad_web_css::ComputedStyle::default();
    cell.box_style.grid_mut().grid_row_start = GridLine::Line(1);
    cell.box_style.height = LengthOrAuto::px(10.0);
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", cell, vec![])]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 50.0, None);
    assert_eq!(result.grid_tracks.unwrap().1, [10.0, 20.0]);
}

#[test]
fn grid_lanes_stacking_axis_subgrid_uses_implicit_rows() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::PropId;
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.0); 2];
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    let mut sub = grid_style();
    sub.box_style.grid_mut().grid_column_end = GridLine::Span(2);
    let ext = sub.box_style.ext.get_or_insert_with(Default::default);
    ext.set_extra(PropId::GridTemplateColumns, Some("subgrid".into()));
    ext.set_extra(PropId::GridTemplateRows, Some("subgrid".into()));
    ext.set_extra(PropId::FitTolerance, Some("0px".into()));
    let cells = [30.0, 10.0, 8.0].into_iter().enumerate().map(|(i, h)| {
        let mut cell = makepad_web_css::ComputedStyle::default();
        cell.box_style.height = LengthOrAuto::px(h);
        Node::element(2 + i as u32, "div", cell, vec![])
    }).collect();
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", sub, cells)]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 40.0, None);
    assert_eq!(result.children[0].children[2].pos, Point::new(0.0, 30.0));
}

#[test]
fn contained_percentage_rows_use_the_empty_grid_height() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.ext.get_or_insert_with(Default::default).set_extra(makepad_web_css::PropId::Contain, Some("size".into()));
    grid.box_style.grid_mut().grid_template_rows = vec![
        TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Percent(50.0)))),
    ];
    let input = Node::element(1, "div", grid, vec![Node::text(2, "X")]);
    let tree = build_box_tree(&input).unwrap();
    let auto = inner(&tree, 100.0, None);
    assert_eq!(auto.height, 0.0);
    assert_eq!(auto.grid_tracks.unwrap().1, [0.0]);
    assert_eq!(inner(&tree, 100.0, Some(80.0)).grid_tracks.unwrap().1, [40.0]);
}

#[test]
fn grid_lanes_vertical_containment_sizes_anonymous_text() {
    use crate::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
    use makepad_web_css::PropId;
    let mut grid = grid_style();
    vertical(&mut grid);
    let ext = grid.box_style.ext.get_or_insert_with(Default::default);
    ext.display_css = Some("grid-lanes");
    ext.set_extra(PropId::Contain, Some("size".into()));
    ext.set_extra(PropId::ContainIntrinsicWidth, Some("55px".into()));
    ext.set_extra(PropId::ContainIntrinsicHeight, Some("66px".into()));
    let input = Node::element(0, "div", Default::default(), vec![
        Node::element(1, "div", grid, vec![Node::text(2, "X")])]);
    let tree = compute_layout(&input, makepad_web_types::Size::new(200.0, 200.0),
        &mut makepad_web_types::FixedTextMeasurer);
    let grid = tree.find(LayoutNodeId(1)).unwrap();
    assert_eq!((grid.border_box.width, grid.border_box.height), (55.0, 66.0));
    let child = &tree.nodes[grid.children[0]];
    assert_eq!(child.border_box.x, grid.border_box.x, "anonymous text starts inside the content box");
}

#[test]
fn grid_lanes_normal_and_start_stacking_alignment_in_both_directions() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, JustifySelf, PropId};
    for (direction, content, expected) in [(Direction::Ltr, "normal", 280.0),
        (Direction::Rtl, "normal", 0.0), (Direction::Ltr, "start", 80.0), (Direction::Rtl, "start", 200.0)] {
        let mut grid = grid_style();
        std::sync::Arc::make_mut(&mut grid.inherited).direction = direction;
        grid.box_style.grid_mut().grid_template_rows = vec![fixed(20.0); 2];
        let ext = grid.box_style.ext.get_or_insert_with(Default::default);
        ext.display_css = Some("grid-lanes");
        ext.set_extra(PropId::JustifyContent, Some(content.into()));
        let mut small = ComputedStyle::default();
        small.box_style.width = LengthOrAuto::px(20.0);
        small.box_style.grid_mut().justify_self = JustifySelf::End;
        let mut large = ComputedStyle::default();
        large.box_style.width = LengthOrAuto::px(100.0);
        let input = Node::element(0, "div", grid, vec![Node::element(1, "div", small, vec![]),
            Node::element(2, "div", large, vec![])]);
        let tree = build_box_tree(&input).unwrap();
        assert_eq!(inner(&tree, 300.0, None).children[0].pos.x, expected, "{direction:?} {content}");
    }
}

#[test]
fn grid_lanes_definite_minimum_and_container_text_baselines() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::ComputedStyle;
    let mut grid = grid_style();
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    grid.box_style.grid_mut().grid_template_rows = vec![TrackEntry::Size(TrackSize::MinMax(
        TrackBreadth::Auto, TrackBreadth::Length(LengthPercentage::Px(0.0))))];
    let mut definite = ComputedStyle::default();
    definite.box_style.height = LengthOrAuto::px(30.0);
    let input = Node::element(0, "div", grid.clone(), vec![Node::element(1, "div", definite.clone(), vec![])]);
    let tree = build_box_tree(&input).unwrap();
    assert_eq!(inner(&tree, 50.0, None).grid_tracks.unwrap().1, [30.0]);

    grid.box_style.grid_mut().grid_template_rows.clear();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(20.0); 2];
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", definite, vec![]),
        Node::element(2, "div", Default::default(), vec![Node::text(3, "X")])]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 40.0, None);
    assert_eq!(result.first_baseline, result.children[1].first_baseline);
    assert_eq!(result.last_baseline, result.children[1].last_baseline);
    assert!(result.last_baseline.unwrap() < 30.0, "a real line supplies the baseline before synthesis");
}

#[test]
fn grid_final_row_baseline_uses_the_resolved_orthogonal_height() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.align_items = AlignItems::Baseline;
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(40.0)];
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(60.0); 2];
    let mut ortho = makepad_web_css::ComputedStyle::default();
    vertical(&mut ortho);
    let input = Node::element(0, "div", grid, vec![
        Node::element(1, "div", ortho, vec![Node::text(2, "XX XX XX XX XX")]),
        Node::element(3, "div", Default::default(), vec![Node::text(4, "X")])]);
    let tree = build_box_tree(&input).unwrap();
    let result = inner(&tree, 120.0, None);
    let (a, b) = (&result.children[0], &result.children[1]);
    assert_eq!(a.size.height, 40.0);
    assert_eq!(a.pos.y, 0.0, "the initial unwrapped height contributes no final shim");
    assert_eq!(b.pos.y + b.first_baseline.unwrap(), a.size.height);
}

#[test]
fn grid_subgrid_containment_and_inherited_axis_auto_margins() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::PropId;
    for (contain, shares) in [("size", true), ("inline-size", true), ("paint", false),
        ("layout", false), ("strict", false), ("content", false)] {
        let mut grid = grid_style();
        grid.box_style.grid_mut().grid_template_columns = vec![fixed(50.0)];
        let mut child = grid_style();
        let ext = child.box_style.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::GridTemplateColumns, Some("subgrid".into()));
        ext.set_extra(PropId::Contain, Some(contain.into()));
        child.box_style.margin.left = LengthOrAuto::Auto;
        child.box_style.margin.top = LengthOrAuto::Auto;
        let input = Node::element(0, "div", grid, vec![Node::element(1, "div", child, vec![])]);
        let tree = build_box_tree(&input).unwrap();
        let g = Grid::new(&tree, Some(50.0), None);
        let c = g.items[0].node;
        assert_eq!(subgrid::template(c, 0).is_some(), shares, "{contain}");
        let e = subgrid::item_edges(&g, c, 50.0);
        assert_eq!((e.auto[3], e.auto[0]), (!shares, true), "{contain}");
    }
}

#[test]
fn grid_nested_empty_subgrid_propagates_only_the_intervening_gutters() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::PropId;
    let mut grid = grid_style();
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    grid.box_style.grid_mut().grid_template_columns = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto)); 3];
    grid.box_style.limits_mut().column_gap = LengthPercentage::Px(20.0);
    let mut sub = grid_style();
    sub.box_style.grid_mut().grid_column_end = GridLine::Span(3);
    sub.box_style.limits_mut().column_gap = LengthPercentage::Px(100.0);
    sub.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::GridTemplateColumns, Some("subgrid".into()));
    let mut padded = sub.clone();
    padded.box_style.grid_mut().grid_column_start = GridLine::Line(1);
    padded.box_style.padding.left = LengthPercentage::Px(8.0);
    padded.box_style.padding.right = LengthPercentage::Px(12.0);
    let input = Node::element(0, "div", grid.clone(), vec![Node::element(1, "div", padded, vec![])]);
    let tree = build_box_tree(&input).unwrap();
    let mut measurer = makepad_web_types::FixedTextMeasurer;
    assert_eq!(intrinsic_grid(&mut context(&mut measurer), &tree), (60.0, 60.0),
        "unoccupied edge tracks receive just their padding and retain the two parent gutters");

    let empty = Node::element(2, "div", sub.clone(), vec![]);
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", sub, vec![empty])]);
    let tree = build_box_tree(&input).unwrap();
    let widths = intrinsic_grid(&mut context(&mut measurer), &tree);
    assert_eq!(widths, (280.0, 280.0), "three 80px tracks and two 20px parent gutters");
}

#[test]
fn grid_abspos_coincident_lines_span_one_track() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    for (dir, widths, gap, start, end, expected) in [
        (Direction::Ltr, [30., 30.], 9., 2, GridLine::Line(2), (39., 30.)),
        (Direction::Rtl, [30., 30.], 9., 2, GridLine::Line(2), (0., 30.)),
        (Direction::Ltr, [50., 20.], 0., 1, GridLine::Line(1), (0., 50.)),
        (Direction::Ltr, [50., 20.], 0., 1, GridLine::Auto, (0., 70.)),
        (Direction::Ltr, [50., 20.], 0., 3, GridLine::Line(3), (70., 0.)),
        (Direction::Ltr, [50., 20.], 0., 5, GridLine::Line(5), (0., 70.)),
    ] {
        let mut grid = grid_style();
        std::sync::Arc::make_mut(&mut grid.inherited).direction = dir;
        grid.box_style.limits_mut().column_gap = LengthPercentage::Px(gap);
        grid.box_style.grid_mut().grid_template_columns = widths.into_iter().map(fixed).collect();
        let mut child = makepad_web_css::ComputedStyle::default();
        child.box_style.position = makepad_web_css::Position::Absolute;
        child.box_style.grid_mut().grid_column_start = GridLine::Line(start);
        child.box_style.grid_mut().grid_column_end = end;
        let input = Node::element(0, "div", grid, vec![Node::element(1, "div", child, vec![])]);
        let tree = build_box_tree(&input).unwrap();
        let area = inner(&tree, widths[0] + gap + widths[1], None).grid_abspos.unwrap().area_for(&tree.children[0]);
        assert_eq!((area.x, area.width), expected, "{dir:?}, start line {start}");
    }
}

#[test]
fn grid_orthogonal_row_estimate_maximizes_and_distributes_free_space_once() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(20.0), TrackEntry::Size(TrackSize::MinMax(
        TrackBreadth::Length(LengthPercentage::Px(30.0)), TrackBreadth::Length(LengthPercentage::Px(80.0))))];
    grid.box_style.limits_mut().row_gap = LengthPercentage::Px(10.0);
    let input = Node::element(0, "div", grid, vec![]);
    let tree = build_box_tree(&input).unwrap();
    let g = Grid::new(&tree, Some(40.0), Some(90.0));
    assert_eq!(definite_row_span_height(&g, &(1..2), Some(90.0), AlignContent::Stretch), Some(60.0));
    assert_eq!(definite_row_span_height(&g, &(0..2), Some(150.0), AlignContent::SpaceBetween), Some(150.0));
    assert_eq!(g.tracks[1][1].base, 30.0, "preview preserves the initial track bases");
}

#[test]
fn grid_lanes_reverse_track_overflow_and_replaced_stretch() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{AlignSelf, ComputedStyle, PropId};
    let mut grid = grid_style();
    grid.box_style.grid_mut().grid_template_columns = vec![fixed(40.0); 2];
    let ext = grid.box_style.ext.get_or_insert_with(Default::default);
    ext.display_css = Some("grid-lanes");
    ext.set_extra(PropId::GridLanesDirection, Some("column track-reverse".into()));
    for (overflow, x) in [(Overflow::Auto, -20.0), (Overflow::Visible, 0.0)] {
        grid.box_style.overflow_x = overflow;
        for (align, height) in [(AlignSelf::Normal, 10.0), (AlignSelf::Stretch, 50.0)] {
            let mut s = ComputedStyle::default();
            s.box_style.align_self = align;
            s.box_style.grid_mut().grid_column_start = GridLine::Line(1);
            let mut embedded = Node::element(1, "iframe", s, vec![]);
            if let Node::Element { replaced, .. } = &mut embedded {
                replaced.intrinsic_size = Some(makepad_web_types::Size::new(10.0, 10.0));
            }
            let input = Node::element(0, "div", grid.clone(), vec![embedded]);
            let tree = build_box_tree(&input).unwrap();
            let result = inner(&tree, 60.0, Some(50.0));
            assert_eq!(result.children[0].pos.x, x);
            assert_eq!(result.children[0].size.height, height);
        }
    }
}

#[test]
fn grid_orthogonal_line_baselines_use_central_and_sideways_font_metrics() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, LineHeight, PropId};
    for (orientation, expected) in [("mixed", 5.0), ("sideways", 8.0)] {
        let mut grid = grid_style();
        grid.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::JustifyItems, Some("baseline".into()));
        grid.box_style.grid_mut().grid_template_columns = vec![fixed(50.0)];
        grid.box_style.grid_mut().grid_template_rows = vec![fixed(30.0); 2];
        let child = |id, size| {
            let mut s = ComputedStyle::default();
            vertical(&mut s);
            let inherited = std::sync::Arc::make_mut(&mut s.inherited);
            inherited.font_size = size;
            inherited.line_height = LineHeight::Number(1.0);
            std::sync::Arc::make_mut(inherited.ext.as_mut().unwrap())
                .set_extra(PropId::TextOrientation, Some(orientation.into()));
            s.box_style.width = LengthOrAuto::px(size);
            Node::element(id, "div", s, vec![Node::text(id + 2, "X")])
        };
        let input = Node::element(0, "div", grid, vec![child(1, 10.0), child(2, 20.0)]);
        let tree = build_box_tree(&input).unwrap();
        let result = inner(&tree, 50.0, None);
        let a = &result.children[0];
        let b = &result.children[1];
        // Measured from the right, a central baseline is at half the font
        // size, and the sideways alphabetic baseline at the font ascent.
        let delta = (b.pos.x + b.size.width) - (a.pos.x + a.size.width);
        assert!((delta - expected).abs() <= EPS, "{orientation} right-edge separation {delta}");
    }
}

#[test]
fn grid_vertical_line_padding_uses_the_area_inline_basis() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    let mut s = makepad_web_css::ComputedStyle::default();
    vertical(&mut s);
    s.box_style.padding.left = LengthPercentage::Percent(25.0);
    let input = Node::element(0, "div", s, vec![Node::text(1, "X")]);
    let tree = build_box_tree(&input).unwrap();
    let mut c = Constraint { cb_width: 200.0, cb_height: Some(80.0), width: WidthMode::FitContent,
        independent: true, forced_height: None };
    let v = crate::grid_wm::fit_vertical_lines_in(&mut context(&mut makepad_web_types::FixedTextMeasurer),
        &tree, &mut c, 80.0).unwrap();
    let WidthMode::Forced(width) = c.width else { panic!("vertical lines have a definite thickness"); };
    assert!((width - v.block - 20.0).abs() <= EPS);
}

#[test]
fn grid_intrinsic_width_reflows_orthogonal_text_into_resolved_rows() {
    use crate::{box_tree::build_box_tree, LayoutInputNode as Node};
    use makepad_web_css::{ComputedStyle, LineHeight};
    let mut grid = grid_style();
    grid.box_style.height = LengthOrAuto::px(80.0);
    grid.box_style.grid_mut().grid_template_rows = vec![fixed(50.0), TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto))];
    let mut child = ComputedStyle::default();
    vertical(&mut child);
    let inherited = std::sync::Arc::make_mut(&mut child.inherited);
    inherited.font_size = 10.0;
    inherited.line_height = LineHeight::Px(10.0);
    child.box_style.grid_mut().grid_row_start = GridLine::Line(2);
    let input = Node::element(0, "div", grid, vec![Node::element(1, "div", child,
        vec![Node::text(2, "XXX XXX XXX")])]);
    let tree = build_box_tree(&input).unwrap();
    let widths = intrinsic_grid(&mut context(&mut makepad_web_types::FixedTextMeasurer), &tree);
    assert_eq!(widths, (30.0, 30.0), "the 30px row accommodates one word per vertical line");
}

#[path = "grid_b1d_tests.rs"]
mod wave_b;
