//! Wheel scrolling a tall expanded page through the windowed display list, driven as the
//! runtime drives it (its overscan and recentre rule). Asserts the shifted pixels and prints the
//! per-phase costs (`--release --nocapture` for the numbers).
#![forbid(unsafe_code)]

use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto, Overflow, Position};
use makepad_web_layout::{compute_layout, LayoutInputNode, PaintableTree};
use makepad_web_paint::{build_display_list, build_display_list_windowed, rasterize_display_list, PaintIndex, WindowedDisplayList};
use makepad_web_types::{Color, FixedTextMeasurer, Point, Rect, Size};
use std::time::Instant;

fn block(id: u32, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    let display = if bs.display == Display::Flex { Display::Flex } else { Display::Block };
    LayoutInputNode::element(id, "div", ComputedStyle { box_style: BoxStyle { display, ..bs }, ..Default::default() }, children)
}

fn sized(w: Option<f32>, h: Option<f32>, color: Color) -> BoxStyle {
    let px = |v: Option<f32>| v.map_or(LengthOrAuto::Auto, LengthOrAuto::px);
    BoxStyle { width: px(w), height: px(h), ..Default::default() }.with_paint(|g| g.background_color = color)
}

/// A results page: a fixed header, a sticky bar, and 150 results of a title, a text block and a
/// flex row of chips. `clipping_body` wraps it in an `overflow-x: hidden` box, as most sites do.
fn page(clipping_body: bool) -> LayoutInputNode {
    let mut id = 10;
    let mut next = || {
        id += 1;
        id
    };
    let links = (0..8).map(|i| block(next(), sized(Some(80.0), Some(20.0), Color::rgb(60, 70, 90)), vec![LayoutInputNode::text(next(), &format!("Nav {i}"))])).collect();
    let header = block(next(), BoxStyle { display: Display::Flex, position: Position::Fixed, ..sized(Some(800.0), Some(40.0), Color::rgb(20, 40, 80)) }, links);
    let mut bar = BoxStyle { position: Position::Sticky, ..sized(Some(600.0), Some(28.0), Color::rgb(230, 234, 240)) };
    bar.pos_mut().inset.top = LengthOrAuto::px(40.0);
    // The app root many sites have around their header: a positioned box holding a positioned,
    // stacked layer holding the fixed header.
    let mut layer = BoxStyle { position: Position::Relative, ..sized(None, Some(40.0), Color::TRANSPARENT) };
    layer.pos_mut().z_index = Some(1);
    let outer = BoxStyle { position: Position::Relative, ..sized(None, Some(40.0), Color::TRANSPARENT) };
    let app = block(next(), outer, vec![block(next(), layer, vec![header])]);
    let mut children = vec![app, block(next(), bar, vec![LayoutInputNode::text(next(), "All Images Videos")])];
    for r in 0..150 {
        let chips = (0..13)
            .map(|c| {
                let label = block(next(), sized(None, None, Color::TRANSPARENT), vec![LayoutInputNode::text(next(), &format!("chip {c}"))]);
                block(next(), sized(Some(58.0), Some(18.0), Color::rgb(238, 240, 244)), vec![label])
            })
            .collect();
        children.push(block(next(), sized(None, None, Color::WHITE), vec![
            block(next(), sized(None, Some(22.0), Color::TRANSPARENT), vec![LayoutInputNode::text(next(), &format!("Result title {r}"))]),
            block(next(), sized(None, Some(36.0), Color::TRANSPARENT), vec![LayoutInputNode::text(next(), "A snippet describing the result at some length, as result pages do.")]),
            block(next(), BoxStyle { display: Display::Flex, ..sized(None, Some(20.0), Color::TRANSPARENT) }, chips),
        ]));
    }
    let body = BoxStyle { overflow_x: if clipping_body { Overflow::Hidden } else { Overflow::Visible }, ..sized(None, None, Color::WHITE) };
    block(1, sized(None, None, Color::WHITE), vec![block(2, body, children)])
}

const VIEWPORT: Size = Size::new(800.0, 800.0);
/// `overscan_for` in the runtime's `scroll_fast`.
const OVERSCAN: Size = Size::new(200.0, 600.0);
/// Half as much again vertically, to measure what a taller window costs and saves.
const TALL_OVERSCAN: Size = Size::new(200.0, 900.0);

/// `needs_recenter` in the runtime's `scroll_fast`, along y.
fn needs_recenter(window: Rect, scroll: Point, content: Size) -> bool {
    let hy = OVERSCAN.height * 0.5;
    (scroll.y - window.y < hy && window.y > 0.0) || (window.bottom() - (scroll.y + VIEWPORT.height) < hy && window.bottom() < content.height)
}

struct Wheel {
    rebuilds: u32,
    build_us: f64,
    shift_us: f64,
    total_ms: f64,
}

/// 50 wheel ticks of 200 px; returns the costs and the last list.
fn wheel(tree: &mut PaintableTree, index: &PaintIndex, overscan: Size) -> (Wheel, WindowedDisplayList) {
    tree.set_viewport_scroll(Point::ZERO);
    let mut win = build_display_list_windowed(tree, index, VIEWPORT, overscan);
    let (mut rebuilds, mut build, mut shift) = (0, 0.0, 0.0);
    for tick in 1..=50 {
        let s = tree.set_viewport_scroll(Point::new(0.0, tick as f32 * 200.0));
        let t = Instant::now();
        if win.can_shift_scroll(VIEWPORT, s) && !needs_recenter(win.window_rect, s, tree.content_size) && win.shift_scroll(s) {
            shift += t.elapsed().as_secs_f64();
        } else {
            win = build_display_list_windowed(tree, index, VIEWPORT, overscan);
            build += t.elapsed().as_secs_f64();
            rebuilds += 1;
        }
    }
    let shifts = 50 - rebuilds;
    let cost = Wheel {
        rebuilds,
        build_us: build * 1e6 / rebuilds.max(1) as f64,
        shift_us: shift * 1e6 / shifts.max(1) as f64,
        total_ms: (build + shift) * 1e3,
    };
    (cost, win)
}

#[test]
fn tall_page_wheel_scroll_shifts_and_paints_the_full_walk() {
    for (name, clipping_body) in [("plain", false), ("clipping_body", true)] {
        let mut tree = compute_layout(&page(clipping_body), VIEWPORT, &mut FixedTextMeasurer);
        assert!(tree.nodes.len() > 4000 && tree.content_size.height > 10_800.0, "{} nodes, {:?}", tree.nodes.len(), tree.content_size);
        let t = Instant::now();
        let index = PaintIndex::build(&tree);
        let index_us = t.elapsed().as_secs_f64() * 1e6;
        for overscan in [OVERSCAN, TALL_OVERSCAN] {
            tree.set_viewport_scroll(Point::ZERO);
            let initial = build_display_list_windowed(&tree, &index, VIEWPORT, overscan);
            let (cost, win) = wheel(&mut tree, &index, overscan);
            eprintln!(
                "WINDOW_SCROLL page={name} margin={} nodes={} initial_items={} index_build_us={index_us:.0} windowed_build_us={:.0} scroll_shift_us={:.2} rebuilds={}/50 wheel50_ms={:.2}",
                overscan.height, tree.nodes.len(), initial.list.items.len(), cost.build_us, cost.shift_us, cost.rebuilds, cost.total_ms
            );
            let full = rasterize_display_list(&build_display_list(&tree, VIEWPORT), &Default::default());
            assert!(full.rgba == rasterize_display_list(&win.list, &Default::default()).rgba, "{name}: scrolled pixels");
        }
    }
}
