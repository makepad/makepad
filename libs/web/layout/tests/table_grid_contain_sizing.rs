#![forbid(unsafe_code)]

use makepad_web_css::{
    BoxSizing, ComputedStyle, Display, LengthOrAuto, LengthPercentage, PropId, TableLayout, TrackBreadth,
    TrackEntry, TrackSize,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{FixedTextMeasurer, Size};
use std::sync::Arc;

fn style(display: Display) -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.display = display;
    style
}

fn node(id: u32, style: ComputedStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", style, children)
}

fn layout(children: Vec<LayoutInputNode>) -> makepad_web_layout::PaintableTree {
    let root = node(0, style(Display::Block), children);
    compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer)
}

fn size(tree: &makepad_web_layout::PaintableTree, id: u32) -> (f32, f32) {
    let rect = tree.border_box(LayoutNodeId(id)).unwrap();
    (rect.width, rect.height)
}

/// A block `width` wide and 10px tall.
fn bar(id: u32, width: f32) -> LayoutInputNode {
    let mut bar = style(Display::Block);
    bar.box_style.width = LengthOrAuto::px(width);
    bar.box_style.height = LengthOrAuto::px(10.);
    node(id, bar, vec![])
}

#[test]
fn fixed_table_layout_needs_a_size_other_than_auto_or_max_content() {
    let table = |id, width: LengthOrAuto| {
        let mut table = style(Display::Table);
        table.box_style.width = width;
        table.box_style.misc_mut().table_layout = TableLayout::Fixed;
        let mut first = style(Display::TableCell);
        first.box_style.width = LengthOrAuto::px(50.);
        let first = node(id + 1, first, vec![bar(id + 2, 100.)]);
        node(id, table, vec![first])
    };
    let tree = layout(vec![table(1, LengthOrAuto::MaxContent), table(4, LengthOrAuto::px(10.))]);
    assert_eq!(size(&tree, 1).0, 100., "max-content keeps automatic layout");
    assert_eq!(size(&tree, 4).0, 50., "a length takes the first row's widths");
}

#[test]
fn percentage_cell_padding_resolves_against_the_table_without_outer_spacing() {
    let mut table = style(Display::Table);
    table.box_style.width = LengthOrAuto::px(120.);
    Arc::make_mut(&mut table.inherited).border_spacing_h = 10.;
    let mut cell = style(Display::TableCell);
    cell.box_style.padding.left = LengthPercentage::Percent(30.);
    let cell = node(2, cell, vec![bar(3, 10.)]);
    let tree = layout(vec![node(1, table, vec![cell])]);
    assert_eq!(size(&tree, 2).0, 100.);
    assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap().x - tree.border_box(LayoutNodeId(2)).unwrap().x, 30.);
}

#[test]
fn fixed_layout_content_box_percentage_columns_add_padding() {
    let mut table = style(Display::Table);
    table.box_style.width = LengthOrAuto::px(500.);
    table.box_style.misc_mut().table_layout = TableLayout::Fixed;
    let cell = |id, width, sizing| {
        let mut cell = style(Display::TableCell);
        cell.box_style.width = width;
        cell.box_style.limits_mut().box_sizing = sizing;
        cell.box_style.padding.left = LengthPercentage::Px(20.);
        cell.box_style.padding.right = LengthPercentage::Px(20.);
        node(id, cell, vec![])
    };
    let percent = LengthOrAuto::Length(LengthPercentage::Percent(60.));
    let cells = vec![cell(2, percent, BoxSizing::ContentBox), cell(3, LengthOrAuto::Auto, BoxSizing::ContentBox)];
    let tree = layout(vec![node(1, table, cells)]);
    assert_eq!((size(&tree, 2).0, size(&tree, 3).0), (340., 160.));
}

#[test]
fn size_contained_grids_keep_their_tracks_and_captions_stay_empty() {
    let contain = |style: &mut ComputedStyle| {
        style.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::Contain, Some("size".into()));
    };
    let track = |px| vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(px))))];
    let mut grid = style(Display::Grid);
    grid.box_style.width = LengthOrAuto::MaxContent;
    grid.box_style.grid_mut().grid_template_columns = track(100.);
    grid.box_style.grid_mut().grid_template_rows = track(50.);
    contain(&mut grid);
    let grid = node(1, grid, vec![bar(2, 300.)]);
    let mut caption = style(Display::TableCaption);
    contain(&mut caption);
    let caption = node(4, caption, vec![bar(5, 100.)]);
    let mut lanes = style(Display::Grid);
    lanes.box_style.width = LengthOrAuto::MaxContent;
    lanes.box_style.grid_mut().grid_template_rows = track(35.);
    lanes.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    contain(&mut lanes);
    let lanes = node(6, lanes, vec![bar(7, 20.)]);
    let tree = layout(vec![grid, node(3, style(Display::Table), vec![caption]), lanes]);
    assert_eq!(size(&tree, 1), (100., 50.), "the item adds nothing to the grid's size");
    assert_eq!(size(&tree, 6), (0., 35.), "row lanes keep their tracks too");
    assert_eq!(size(&tree, 4), (0., 0.));
}

#[test]
fn a_percentage_column_does_not_make_a_flex_item_unboundedly_wide() {
    let mut flex = style(Display::Flex);
    flex.box_style.width = LengthOrAuto::px(100.);
    let mut table = style(Display::Table);
    table.box_style.height = LengthOrAuto::px(50.);
    table.box_style.limits_mut().flex_shrink = 0.;
    let mut wide = style(Display::TableCell);
    wide.box_style.width = LengthOrAuto::Length(LengthPercentage::Percent(100.));
    let cells = vec![node(3, wide, vec![bar(4, 10.)]), node(5, style(Display::TableCell), vec![bar(6, 10.)])];
    let tree = layout(vec![node(1, flex, vec![node(2, table, cells)])]);
    assert!(size(&tree, 2).0 <= 100., "table width {}", size(&tree, 2).0);
}
