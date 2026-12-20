#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, ContainerType, Direction, Display, Float, LengthOrAuto, LengthPercentage, Overflow, Position, PropId};
use makepad_web_layout::{
    compute_layout, compute_layout_with_cache, LayoutInputNode as Node, LayoutNodeId as Id,
    LineItem, PaintableTree, PrevLayout,
};
use makepad_web_types::{FixedTextMeasurer, FontMetrics, FontSpec, Rect, Size, TextMeasurer};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn element(id: u32, display: Display, children: Vec<Node>) -> Node {
    let mut style = ComputedStyle::default();
    style.box_style.display = display;
    Node::element(id, "div", style, children)
}

fn style(node: &mut Node) -> &mut ComputedStyle {
    let Node::Element { style, .. } = node else { panic!() };
    Arc::make_mut(style)
}

fn kids(node: &mut Node) -> &mut Vec<Node> {
    let Node::Element { children, .. } = node else { panic!() };
    children
}

fn para(id: u32, text: &str) -> Node {
    element(id, Display::Block, vec![Node::text(id + 1, text)])
}

fn card(id: u32) -> Node {
    let mut link = element(id + 3, Display::Inline, vec![Node::text(id + 4, "wrapping link text")]);
    Arc::make_mut(&mut style(&mut link).inherited).font_size = 13.3;
    let title = element(id + 1, Display::Block, vec![
        Node::text(id + 2, "A long heading with "), link, Node::text(id + 5, " and a preview"),
        element(id + 6, Display::InlineBlock, vec![Node::text(id + 7, "badge")]),
    ]);
    let flex = element(id + 10, Display::Flex, vec![para(id + 11, "left"), para(id + 13, "right")]);
    let grid = element(id + 20, Display::Grid, vec![flex, para(id + 21, "next row")]);
    let mut node = element(id, Display::FlowRoot, vec![title, grid]);
    let s = style(&mut node);
    s.box_style.padding.left = LengthPercentage::Px(4.3);
    s.box_style.padding.top = LengthPercentage::Px(2.7);
    s.box_style.margin.bottom = LengthOrAuto::px(1.7);
    s.box_style.border_width.top = 1.1;
    if id % 300 == 0 { Arc::make_mut(&mut s.inherited).direction = Direction::Rtl; }
    if id % 400 == 0 {
        s.box_style.overflow_y = Overflow::Auto;
        s.box_style.height = LengthOrAuto::px(49.7);
    }
    node
}

fn equal(a: &PaintableTree, b: &PaintableTree) {
    // PartialEq covers styles, flags, rare data, indices, owners and the font
    // table. Check float bits as well, including signed zeros.
    let rect = |r: Rect| [r.x, r.y, r.width, r.height].map(f32::to_bits);
    assert_eq!(a.nodes.len(), b.nodes.len());
    for (i, (x, y)) in a.nodes.iter().zip(&b.nodes).enumerate() {
        let bounds = |n: &makepad_web_layout::PaintNode|
            [n.border_box, n.padding_box, n.content_box, n.overflow_rect].map(rect);
        assert_eq!(bounds(x), bounds(y), "geometry at {i} {:?}", x.id);
        for (u, v) in x.lines.iter().zip(&y.lines) {
            assert_eq!(rect(u.rect), rect(v.rect));
            assert_eq!(u.baseline.to_bits(), v.baseline.to_bits());
            for (p, q) in u.items.iter().zip(&v.items) {
                match (p, q) {
                    (LineItem::Text(p), LineItem::Text(q)) => {
                        assert_eq!(rect(p.rect), rect(q.rect));
                        let bits = |t: &makepad_web_layout::TextFragment| [
                            t.baseline_from_over, t.natural_horizontal_advance, t.shaping_offset, t.shaping_advance,
                        ].map(f32::to_bits);
                        assert_eq!(bits(p), bits(q));
                    }
                    (LineItem::InlineBox { rect: p, .. }, LineItem::InlineBox { rect: q, .. }) =>
                        assert_eq!(rect(*p), rect(*q)),
                    _ => {}
                }
            }
        }
        assert_eq!(x, y, "node {i}");
    }
    let size = |s: Size| [s.width.to_bits(), s.height.to_bits()];
    assert_eq!(size(a.content_size), size(b.content_size));
    assert_eq!(a, b);
}

fn assert_same_rows(tree: &PaintableTree, fresh: &PaintableTree) {
    assert_eq!(tree.nodes.len(), fresh.nodes.len());
    assert_eq!(tree.content_size, fresh.content_size);
    for n in &fresh.nodes {
        let Some(id) = n.id else { continue };
        let actual = tree.find(id).unwrap();
        assert_eq!(actual.tree_order, n.tree_order, "{id:?}");
        assert_eq!(actual.border_box, n.border_box, "{id:?}");
        assert_eq!(actual.overflow_rect, n.overflow_rect, "{id:?}");
        assert_eq!(actual.lines.len(), n.lines.len(), "{id:?}");
        for (shifted, laid) in actual.lines.iter().zip(n.lines.iter()) {
            assert_eq!((shifted.rect, shifted.baseline), (laid.rect, laid.baseline), "{id:?}");
        }
    }
}

#[test]
fn spliced_rows_preserve_tree_order_after_out_of_order_insertions() {
    let viewport = Size::new(280., 160.);
    let row = |id| element(id, Display::FlowRoot, vec![
        element(id + 1, Display::Flex, vec![para(id + 2, "left"), para(id + 4, "right")]),
        para(id + 6, "bottom"),
    ]);
    let mut list = element(1, Display::Block, vec![row(10), row(20), row(30)]);
    let layout = |n: &Node| compute_layout_with_cache(n, viewport, &mut FixedTextMeasurer, None);
    let (mut tree, mut cache) = layout(&list);
    for (at, id) in [(0, 40), (2, 50), (5, 60), (3, 70), (3, 0), (5, 0), (2, 0), (0, 0)] {
        let rows = kids(&mut list);
        let (remove, added) = if id != 0 {
            rows.insert(at, row(id));
            (at..at, Some(layout(&element(2, Display::Block, vec![row(id)]))))
        } else {
            rows.remove(at);
            (at..at + 1, None)
        };
        assert_eq!(cache.splice_blocks(&mut tree, 0, remove, added), Some(rows.len() - usize::from(id != 0)));
        let (fresh, _) = layout(&list);
        assert_same_rows(&tree, &fresh);
    }
}

#[test]
fn ordinary_rows_keep_exact_line_positions_across_reorders_and_appends() {
    let viewport = Size::new(340., 240.);
    let row = |id, text: &str| {
        let mut r = para(id, text);
        style(&mut r).box_style.margin.top = LengthOrAuto::px(4.3);
        style(&mut r).box_style.margin.bottom = LengthOrAuto::px(2.7);
        r
    };
    let list = |id, rows| {
        let mut list = element(id, Display::Block, rows);
        style(&mut list).box_style.width = LengthOrAuto::px(113.5);
        list
    };
    let layout = |n: &Node| {
        let (tree, cache, _) = makepad_web_layout::compute_layout_reusing(
            n, viewport, &mut FixedTextMeasurer, None, makepad_web_layout::Reuse::Blocks, None);
        (tree, cache)
    };
    let mut column = list(2, vec![row(10, "one"), row(20, "two words and a wrapped line"), row(30, "three")]);
    style(&mut column).box_style.margin.left = LengthOrAuto::px(13.37);
    let mut doc = element(1, Display::Block, vec![column, para(40, "following")]);
    let (mut tree, mut cache) = layout(&doc);
    let parent = tree.index_of(Id(2)).unwrap();
    for id in [50, 60] {
        let rows = kids(&mut kids(&mut doc)[0]);
        let at = rows.len();
        let added = row(id, "more words to wrap");
        let scratch = layout(&list(3, vec![added.clone()]));
        assert_eq!(cache.splice_blocks(&mut tree, parent, at..at, Some(scratch)), Some(at));
        rows.push(added);
        rows.rotate_left(1);
        let order: Vec<_> = rows.iter().map(|n| tree.index_of(n.id()).unwrap()).collect();
        let moved = rows.last().unwrap();
        let changed = layout(&list(3, vec![row(moved.id().0, "edit")]));
        let before = tree.clone();
        assert_eq!(cache.reorder_blocks(&mut tree, parent, order.clone(), Some(changed)), None);
        assert_eq!(tree, before);
        let checked = layout(&list(3, vec![moved.clone()]));
        assert_eq!(cache.reorder_blocks(&mut tree, parent, order, Some(checked)), Some(at + 1));
        let fresh = compute_layout(&doc, viewport, &mut FixedTextMeasurer);
        assert_same_rows(&tree, &fresh);
    }
}

#[test]
fn randomized_edits_match_fresh_frames() {
    let viewport = Size::new(357.3, 560.0);
    let mut overlay = para(10, "autocomplete");
    style(&mut overlay).box_style.position = Position::Absolute;
    let mut sticky = para(20, "header");
    style(&mut sticky).box_style.position = Position::Sticky;
    let mut float = para(30, "float");
    style(&mut float).box_style.float = Float::Left;
    let table = element(40, Display::Table, vec![element(41, Display::TableRow, vec![
        element(42, Display::TableCell, vec![Node::text(43, "cell")]),
    ])]);
    let mut children = vec![sticky, overlay, para(50, "before")];
    const CARDS: usize = 12;
    children.extend((1..=CARDS).map(|k| card(k as u32 * 100)));
    children.extend([float, table]);
    let mut root = element(1, Display::Block, children);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
    let mut seed = 24317_u32;
    let mut rand = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 8
    };
    let (mut hits, mut unchanged) = (0, 0);
    for step in 0..64 {
        let mut dirty = HashSet::new();
        let children = kids(&mut root);
        let mut touched = HashSet::new();
        for _ in 0..1 + rand() % 3 {
            let k = rand() as usize % CARDS;
            let c = &mut children[3 + k];
            let id = c.id().0;
            touched.insert(k);
            match rand() % 5 {
                0 => {
                    kids(&mut kids(c)[0])[0] = Node::text(id + 2, &"edited ".repeat(1 + step % 8));
                    dirty.insert(Id(id + 2));
                }
                1 => {
                    style(c).box_style.width = LengthOrAuto::px(120.3 + (rand() % 180) as f32);
                    dirty.insert(Id(id));
                }
                2 => {
                    if kids(c).len() == 2 { kids(c).push(para(id + 30, "new row")); }
                    else { kids(c).pop(); }
                    dirty.insert(Id(id));
                }
                3 => {
                    let display = &mut style(&mut kids(c)[1]).box_style.display;
                    *display = if *display == Display::None { Display::Grid } else { Display::None };
                    dirty.insert(Id(id + 20));
                }
                _ => {
                    style(c).box_style.margin.left = LengthOrAuto::px((rand() % 19) as f32 * 0.3);
                    dirty.insert(Id(id));
                }
            }
        }
        if step % 2 == 0 {
            kids(&mut children[1])[0] = Node::text(11, &format!("suggestion {step}"));
            dirty.insert(Id(11));
        }
        if step % 3 == 0 {
            let prefix = &mut children[2];
            Arc::make_mut(&mut style(prefix).inherited).font_size = 12.1 + step as f32;
            style(prefix).box_style.display = if step % 6 == 0 { Display::None } else { Display::Block };
            dirty.insert(Id(50));
        }
        tree.set_scroll_offset(Id(400), makepad_web_types::Point::new(0.0, 10.0));
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        unchanged += CARDS - touched.len();
        for k in 0..CARDS {
            let hit = cache.reused(Id((k as u32 + 1) * 100));
            assert_eq!(hit, !touched.contains(&k), "frame {step}, card {k}");
            hits += usize::from(hit);
        }
    }
    assert!(hits * 100 >= unchanged * 85);
    eprintln!("unchanged cards reused {hits}/{unchanged}");
}

#[derive(Default)]
struct Count(usize);

impl TextMeasurer for Count {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics { FixedTextMeasurer.font_metrics(font) }
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        self.0 += 1;
        FixedTextMeasurer.measure_width(font, text)
    }
}

#[test]
fn local_float_lookup_ignores_unrelated_contexts() {
    let float = |id| {
        let mut node = element(id, Display::Block, vec![]);
        let bs = &mut style(&mut node).box_style;
        bs.float = Float::Left;
        bs.width = LengthOrAuto::px(30.);
        bs.height = LengthOrAuto::px(10.);
        node
    };
    let mut children = vec![
        element(2, Display::FlowRoot, vec![
            element(3, Display::Block, vec![float(4)]),
            element(5, Display::Block, vec![]),
        ]),
        element(6, Display::FlowRoot, vec![]),
    ];
    children.extend((7..2000).step_by(2).map(|id| element(id, Display::FlowRoot, vec![float(id + 1)])));
    let root = element(1, Display::Block, children);
    let mut tree = compute_layout(&root, Size::new(400., 300.), &mut FixedTextMeasurer);
    assert_eq!(tree.nodes.len(), 2000);
    let [local, wrapper, exclusion, candidate, empty] = [2, 3, 4, 5, 6].map(|id| tree.index_of(Id(id)).unwrap());
    assert_eq!(tree.bfc_root_of(wrapper), local);
    assert_eq!(tree.floats_in_bfc(local).collect::<Vec<_>>(), [exclusion]);
    assert_eq!(tree.floats_in_bfc(empty).len(), 0);
    assert_eq!(tree.floats_in_bfc(0).len(), 0);
    assert!(tree.float_overlaps(candidate, 8.));
    // The following flow roots' floats still intersect the expanded candidate.
    // Moving this context's one float must be enough to clear the conflict.
    tree.nodes[exclusion].border_box.y += 32.;
    assert!(!tree.float_overlaps(candidate, 30.));
    assert!(tree.float_overlaps(candidate, 40.));
}

#[test]
fn float_index_tracks_implicit_roots_across_relayout() {
    let mut floated = element(4, Display::Block, vec![]);
    style(&mut floated).box_style.float = Float::Left;
    style(&mut floated).box_style.width = LengthOrAuto::px(30.);
    style(&mut floated).box_style.height = LengthOrAuto::px(10.);
    let mut item = element(3, Display::Block, vec![floated]);
    style(&mut item).box_style.float = Float::Right;
    let mut root = element(1, Display::Block, vec![element(2, Display::Flex, vec![item])]);
    let viewport = Size::new(320., 240.);
    let (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    let [container, item, float] = [2, 3, 4].map(|id| tree.index_of(Id(id)).unwrap());
    assert_eq!(tree.floats_in_bfc(container).len(), 0, "float does not apply to a flex item");
    assert_eq!(tree.floats_in_bfc(item).collect::<Vec<_>>(), [float]);
    style(&mut kids(&mut root)[0]).box_style.display = Display::Block;
    let dirty = HashSet::from([Id(2)]);
    let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
    let (next, _) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
    let [item, float] = [3, 4].map(|id| next.index_of(Id(id)).unwrap());
    assert_eq!(next.floats_in_bfc(0).collect::<Vec<_>>(), [item]);
    assert_eq!(next.floats_in_bfc(item).collect::<Vec<_>>(), [float]);
}

#[test]
fn identical_generated_boxes_survive_dirty_ids_but_not_input_changes() {
    use makepad_web_css::{Content, ContentItem};
    let pseudo = |tag, id, text: &str| {
        let mut s = ComputedStyle::default();
        s.box_style.misc_mut().content = if tag == "::before" { Content::Text(text.into()) }
            else { Content::Items(vec![ContentItem::Text(text.into())]) };
        Node::element(id, tag, s, vec![Node::text(id + 1, text)])
    };
    let mut root = element(1, Display::Block, vec![
        element(2, Display::FlowRoot, vec![pseudo("::before", 10, "prefix"), Node::text(3, " body "),
            pseudo("::after", 12, "suffix")]),
        para(4, "sibling"),
    ]);
    let viewport = Size::new(320., 240.);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    for (step, hit) in [1, 2, 0, 0, 0, 0].into_iter().enumerate() {
        let mut dirty = HashSet::from([Id(10), Id(11), Id(12), Id(13)]);
        match step {
            0 => root = root.clone(),
            1 => {
                kids(&mut kids(&mut root)[1])[0] = Node::text(5, "edited");
                dirty.insert(Id(5));
            }
            2 => kids(&mut kids(&mut kids(&mut root)[0])[0])[0] = Node::text(11, "changed"),
            3 => style(&mut kids(&mut kids(&mut root)[0])[2]).box_style.padding.left = LengthPercentage::Px(4.),
            4 => {
                let Node::Element { id, children, .. } = &mut kids(&mut kids(&mut root)[0])[2] else { panic!() };
                *id = Id(14);
                children[0] = Node::text(15, "suffix");
                dirty = HashSet::from([Id(10), Id(11), Id(14), Id(15)]);
            }
            _ => {
                kids(&mut kids(&mut root)[0]).pop();
                dirty = HashSet::from([Id(10), Id(11)]);
            }
        }
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        let mut count = Count::default();
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut count, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        if hit == 0 { assert_eq!(cache.hits(), 0, "frame {step}"); }
        else { assert!(cache.reused(Id(hit)), "frame {step}"); }
        if step == 0 { assert_eq!(count.0, 0); }
    }
}

#[test]
fn nested_entries_survive_and_constraints_invalidate() {
    let mut root = element(1, Display::Block, vec![card(100), card(200)]);
    let mut viewport = Size::new(480.0, 360.0);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    for (step, expected) in [1, 1, 2, 0, 0, 0, 1].into_iter().enumerate() {
        let mut dirty = HashSet::new();
        match step {
            2 => {
                kids(&mut kids(&mut kids(&mut root)[0])[0])[0] = Node::text(102, "new");
                dirty.insert(Id(102));
            }
            3 => viewport.height += 0.01,
            4 => {
                style(&mut root).box_style.width = LengthOrAuto::px(390.3);
                dirty.insert(Id(1));
            }
            5 => Arc::make_mut(&mut style(&mut root).inherited).root_font_size += 1.0,
            _ => {}
        }
        let mut count = Count::default();
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut count, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(cache.hits(), expected, "frame {step}");
        assert_eq!(count.0 == 0, matches!(step, 0 | 1 | 6));
    }
}

#[test]
fn dependent_descendants_exclude_their_ancestors() {
    for case in 0..10 {
        let mut leaf = para(3, "dependent");
        let s = style(&mut leaf);
        match case {
            0 => s.box_style.position = Position::Fixed,
            1 => s.box_style.position = Position::Sticky,
            2 => s.box_style.float = Float::Right,
            3 => s.box_style.misc_mut().counter_increment.push(("section".into(), 1)),
            4 => s.box_style.misc_mut().line_clamp = Some(2),
            5 => s.box_style.fx_mut().anchored_container = true,
            6 => s.box_style.position = Position::Absolute,
            _ => {
                let (prop, value) = match case {
                    7 => (PropId::AnchorName, "--item"),
                    8 => (PropId::ColumnCount, "2"),
                    _ => {
                        s.box_style.display = Display::Grid;
                        (PropId::GridTemplateRows, "subgrid")
                    }
                };
                s.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value.to_owned()));
            }
        }
        let root = element(1, Display::Block, vec![element(2, Display::FlowRoot, vec![leaf])]);
        let (_, cache) = compute_layout_with_cache(&root, Size::new(300., 200.), &mut FixedTextMeasurer, None);
        assert!(!cache.contains(Id(1)) && !cache.contains(Id(2)), "case {case}");
    }
}

#[test]
fn paired_dropdown_layout() {
    let timed = std::env::var_os("MAKEPAD_LAYOUT_BENCH").is_some();
    let (cards, rows, edits) = if timed { (50, 38, 20) } else { (3, 2, 2) };
    let viewport = Size::new(1024., 768.);
    let mut dropdown = element(2, Display::Block, (0..48).map(|i| para(3 + 2 * i, "suggestion")).collect());
    style(&mut dropdown).box_style.position = Position::Absolute;
    let mut children = vec![dropdown];
    for k in 1..=cards {
        let id = k * 100;
        let items = (0..rows).map(|j| para(id + 1 + j * 2, "Example search result with a short summary and some related links")).collect();
        let mut block = element(id, Display::FlowRoot, items);
        style(&mut block).box_style.width = LengthOrAuto::px(576.);
        children.push(block);
    }
    let mut root = element(1, Display::Block, children);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    if timed { assert_eq!(tree.nodes.len(), 2000); }
    let (mut full, mut cached) = (Duration::ZERO, Duration::ZERO);
    let dirty = HashSet::from([Id(4)]);
    for step in 0..edits {
        kids(&mut kids(&mut kids(&mut root)[0])[0])[0] = Node::text(4, &format!("query {step}"));
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        let mut fresh = || {
            let start = Instant::now();
            let out = compute_layout(&root, viewport, &mut FixedTextMeasurer);
            full += start.elapsed();
            out
        };
        let mut reuse = || {
            let start = Instant::now();
            let out = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
            cached += start.elapsed();
            out
        };
        let (reference, pair) = if step % 2 == 0 { (fresh(), reuse()) } else {
            let pair = reuse();
            (fresh(), pair)
        };
        (tree, cache) = pair;
        assert!((1..=cards).all(|k| cache.reused(Id(k * 100))));
        assert!(!cache.reused(Id(3)));
        assert!((1..48).all(|i| cache.reused(Id(3 + 2 * i))));
        assert_eq!(cache.hits(), cards as usize + 47);
        equal(&tree, &reference);
    }
    if timed {
        eprintln!("edits={edits} full_layout_us={} cached_layout_us={} speedup={:.3}x",
            full.as_micros(), cached.as_micros(), full.as_secs_f64() / cached.as_secs_f64());
    }
}

fn px(v: f32) -> LengthOrAuto {
    LengthOrAuto::px(v)
}

/// `flex: 1; min-width: 0`: a row flex container sizes the item without its contents.
fn grow(node: &mut Node) {
    let limits = style(node).box_style.limits_mut();
    limits.flex_grow = 1.0;
    limits.flex_basis = LengthOrAuto::Length(LengthPercentage::Percent(0.0));
    limits.min_width = px(0.0);
}

fn query_container(node: &mut Node, name: &str) {
    let fx = style(node).box_style.fx_mut();
    fx.container_type = ContainerType::InlineSize;
    fx.container_names = vec![name.into()];
}

/// A comment thread with ids `id..id + 12`: an avatar beside a growing body that ends in a
/// row of buttons, its vertical margins collapsing with its neighbours'.
fn thread(id: u32, text: &str) -> Node {
    let mut avatar = element(id + 1, Display::Block, vec![]);
    let s = &mut style(&mut avatar).box_style;
    (s.width, s.height) = (px(40.0), px(40.0));
    s.limits_mut().flex_shrink = 0.0;
    let mut said = para(id + 5, text);
    let s = &mut style(&mut said).box_style;
    (s.margin.top, s.margin.bottom) = (px(2.0), px(2.0));
    let mut buttons = element(id + 7, Display::Flex, vec![para(id + 8, "10"), para(id + 10, "Reply")]);
    style(&mut buttons).box_style.limits_mut().column_gap = LengthPercentage::Px(8.0);
    let mut body = element(id + 2, Display::Block, vec![para(id + 3, "@viewer"), said, buttons]);
    grow(&mut body);
    let mut node = element(id, Display::Flex, vec![avatar, body]);
    let s = &mut style(&mut node).box_style;
    (s.margin.top, s.margin.bottom) = (px(16.0), px(16.0));
    s.limits_mut().column_gap = LengthPercentage::Px(16.0);
    node
}

/// A recommendation: a fixed thumbnail beside a growing title, in a named `inline-size` container.
fn lockup(id: u32) -> Node {
    let mut thumb = element(id + 1, Display::Block, vec![]);
    let s = &mut style(&mut thumb).box_style;
    (s.width, s.height) = (px(60.0), px(34.0));
    s.limits_mut().flex_shrink = 0.0;
    let mut title = para(id + 2, "Recommended video with a title long enough to wrap");
    grow(&mut title);
    let mut node = element(id, Display::Flex, vec![thumb, title]);
    style(&mut node).box_style.margin.bottom = px(8.0);
    query_container(&mut node, "lockup");
    node
}

const SAID: [&str; 3] = ["great video", "the part at 3:12 explains it well and I watched it twice", "first"];

/// page > columns (row flex) > primary (`flex: 1`) > comments (`inline-size`) > list > threads,
/// beside a sidebar sized by its contents and a clipped aside of fixed width.
fn watch_page(threads: u32) -> Node {
    let mut fill = element(6, Display::Block, vec![]);
    style(&mut fill).box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
    let mut player = element(5, Display::Block, vec![fill]);
    style(&mut player).box_style.height = px(90.0);
    let list = element(8, Display::Block, (0..threads).map(|k| thread(1000 + 100 * k, SAID[k as usize % 3])).collect());
    let mut comments = element(7, Display::Block, vec![list]);
    query_container(&mut comments, "comments");
    let mut primary = element(4, Display::Block, vec![player, comments]);
    grow(&mut primary);
    let mut sidebar = element(20, Display::Block, (0..6).map(|k| lockup(30 + 10 * k)).collect());
    let s = &mut style(&mut sidebar).box_style;
    s.width = px(170.0);
    s.limits_mut().flex_shrink = 0.0;
    let notes = (0..3).map(|k| element(110 + 2 * k, Display::FlowRoot, vec![Node::text(111 + 2 * k, "aside note")])).collect();
    let mut aside = element(100, Display::Block, notes);
    let s = &mut style(&mut aside).box_style;
    (s.width, s.overflow_x, s.overflow_y) = (px(90.0), Overflow::Hidden, Overflow::Hidden);
    let mut columns = element(3, Display::Flex, vec![primary, sidebar, aside]);
    let s = &mut style(&mut columns).box_style;
    s.limits_mut().column_gap = LengthPercentage::Px(24.0);
    let pad = || LengthPercentage::Px(24.0);
    (s.padding.top, s.padding.right, s.padding.bottom, s.padding.left) = (pad(), pad(), pad(), pad());
    element(1, Display::Block, vec![element(2, Display::Block, vec![columns])])
}

fn columns(root: &mut Node) -> &mut Vec<Node> {
    kids(&mut kids(&mut kids(root)[0])[0])
}

fn list(root: &mut Node) -> &mut Vec<Node> {
    kids(&mut kids(&mut kids(&mut columns(root)[0])[1])[0])
}

#[test]
fn nested_flex_auto_height_stays_independent_of_the_outer_stretch() {
    let viewport = Size::new(340., 180.);
    let mut tall = element(2, Display::Block, vec![]);
    style(&mut tall).box_style.height = px(90.);
    let mut leaf = element(5, Display::Block, vec![]);
    style(&mut leaf).box_style.height = px(10.);
    let nested = element(4, Display::Flex, vec![leaf]);
    let column = element(3, Display::Block, vec![nested]);
    let mut row = element(1, Display::Flex, vec![tall, column]);
    let layout = |row: &Node| makepad_web_layout::compute_layout_cached_profiled(row, viewport, &mut FixedTextMeasurer, None, None);
    let (a, _, auto) = layout(&row);
    assert_eq!(a.find(Id(3)).unwrap().border_box.height, 90.);
    assert_eq!(a.find(Id(4)).unwrap().border_box.height, 10.);
    style(&mut kids(&mut kids(&mut row)[1])[0]).box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(50.));
    let (b, _, percent) = layout(&row);
    assert_eq!(b.find(Id(4)).unwrap().border_box.height, 45.);
    assert!(percent.laid_out > auto.laid_out);
    style(&mut kids(&mut kids(&mut row)[1])[0]).box_style.height = LengthOrAuto::Stretch(None);
    let (c, _, stretch) = layout(&row);
    assert_eq!(c.find(Id(4)).unwrap().border_box.height, 90.);
    assert!(stretch.laid_out > auto.laid_out);
}

#[test]
fn stretching_a_column_stops_at_an_indefinite_block() {
    let half = || LengthOrAuto::Length(LengthPercentage::Percent(50.));
    let mut tall = element(2, Display::Block, vec![]);
    style(&mut tall).box_style.height = px(120.);
    let mut content = element(6, Display::Block, vec![]);
    style(&mut content).box_style.height = px(10.);
    let mut inner = element(5, Display::Block, vec![content]);
    style(&mut inner).box_style.height = half();
    let wrapper = element(4, Display::Block, vec![inner]);
    let column = element(3, Display::Block, vec![wrapper]);
    let mut row = element(1, Display::Flex, vec![tall, column]);
    let layout = |row: &Node| makepad_web_layout::compute_layout_cached_profiled(
        row, Size::new(340., 180.), &mut FixedTextMeasurer, None, None);
    let (a, _, auto) = layout(&row);
    assert_eq!(a.find(Id(3)).unwrap().border_box.height, 120.);
    assert_eq!(a.find(Id(4)).unwrap().border_box.height, 10.);
    assert_eq!(a.find(Id(5)).unwrap().border_box.height, 10.);
    style(&mut kids(&mut kids(&mut row)[1])[0]).box_style.height = half();
    let (b, _, percent) = layout(&row);
    assert_eq!(b.find(Id(4)).unwrap().border_box.height, 60.);
    assert_eq!(b.find(Id(5)).unwrap().border_box.height, 30.);
    assert!(percent.laid_out > auto.laid_out);
}

#[test]
fn sticky_box_uses_new_constraints_and_reuses_clean_children() {
    let viewport = Size::new(340., 180.);
    let mut rail = element(3, Display::Block, vec![card(100), card(200)]);
    style(&mut rail).box_style.position = Position::Sticky;
    style(&mut rail).box_style.pos_mut().inset.top = px(10.);
    let mut root = element(1, Display::Block, vec![para(10, "before"), rail]);
    let (tree, cache, cold) = makepad_web_layout::compute_layout_cached_profiled(&root, viewport, &mut FixedTextMeasurer, None, None);
    assert!(!cache.contains(Id(1)) && !cache.contains(Id(3)));
    assert!(cache.contains(Id(100)) && cache.contains(Id(200)));
    style(&mut kids(&mut root)[0]).box_style.height = px(137.5);
    style(&mut kids(&mut root)[1]).box_style.pos_mut().inset.top = px(28.);
    let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(10), Id(3)]) };
    let mut profile = makepad_web_layout::LayoutProfile::default();
    let (mut now, cache, work) = makepad_web_layout::compute_layout_cached_profiled(&root, viewport, &mut FixedTextMeasurer, Some(prev), Some(&mut profile));
    assert!(cache.reused(Id(100)) && cache.reused(Id(200)));
    assert_eq!(work.reused_subtrees, 2);
    assert_eq!(work.copied, now.nodes.len() - 3);
    assert!(work.laid_out > 0 && work.laid_out < cold.laid_out);
    assert_eq!(work.in_flow_laid_out, work.laid_out);
    let mut fresh = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    for tree in [&mut now, &mut fresh] { tree.set_viewport_scroll(makepad_web_types::Point::new(0., 180.)); }
    equal(&now, &fresh);
}

#[test]
fn gutter_retries_reuse_the_matching_viewport_and_release_unneeded_bars() {
    let viewport = Size::new(410., 540.);
    let mut tall = element(3, Display::Block, vec![]);
    style(&mut tall).box_style.height = px(720.);
    let mut inner = element(5, Display::Block, vec![card(200)]);
    let bs = &mut style(&mut inner).box_style;
    (bs.height, bs.overflow_y) = (px(32.), Overflow::Auto);
    let mut root = element(1, Display::Block, vec![tall, card(100), inner]);
    let thin = |n: &mut Node| style(n).box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    thin(&mut root);
    thin(&mut kids(&mut root)[2]);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert_eq!(tree.viewport.width, 404.);
    for (height, nested, width, hit) in [(760., 32., 404., true), (15., 32., 410., false),
        (16., 275., 410., true), (760., 275., 404., false), (840., 32., 404., true)]
    {
        style(&mut kids(&mut root)[0]).box_style.height = px(height);
        style(&mut kids(&mut root)[2]).box_style.height = px(nested);
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(3), Id(5)]) };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(tree.viewport.width, width);
        assert_eq!(cache.reused(Id(100)), hit);
    }
}

#[test]
fn the_first_gutter_retry_reuses_only_boxes_with_matching_constraints() {
    let viewport = Size::new(410., 540.);
    let mut rail = element(3, Display::Block, vec![card(100)]);
    style(&mut rail).box_style.width = px(320.);
    let mut tall = element(4, Display::Block, vec![]);
    style(&mut tall).box_style.height = px(700.);
    let mut root = element(1, Display::Block, vec![rail, card(200), tall]);
    style(&mut root).box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    let (tree, cache, work) = makepad_web_layout::compute_layout_cached_profiled(
        &root, viewport, &mut FixedTextMeasurer, None, None);
    assert_eq!(tree.viewport.width, 404.);
    assert!(cache.reused(Id(100)));
    assert!(!cache.reused(Id(200)));
    assert!(work.copied > 0);
    equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
}

#[test]
fn horizontal_gutter_retries_reuse_boxes_with_unchanged_constraints() {
    let viewport = Size::new(410., 540.);
    let mut rail = element(3, Display::Block, vec![card(100)]);
    style(&mut rail).box_style.width = px(320.);
    let mut root = element(1, Display::Block, vec![rail, element(5, Display::Block, vec![])]);
    style(&mut root).box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert_eq!(tree.viewport, viewport);
    for (width, passes) in [(418., 2), (481., 2), (380., 1)] {
        style(&mut kids(&mut root)[1]).box_style.width = px(width);
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(5)]) };
        let (next, kept, work) = makepad_web_layout::compute_layout_cached_profiled(
            &root, viewport, &mut FixedTextMeasurer, Some(prev), None);
        equal(&next, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(next.viewport.height, if width > viewport.width { 534. } else { 540. });
        assert!(kept.reused(Id(100)));
        assert_eq!(work.reused_subtrees, passes, "width {width}");
        (tree, cache) = (next, kept);
    }
}

#[test]
fn horizontal_gutter_uses_fresh_edits_but_remeasures_viewport_based_columns() {
    let viewport = Size::new(410., 540.);
    let mut item = element(3, Display::Block, vec![]);
    let bs = &mut style(&mut item).box_style;
    bs.limits_mut().min_height = px(0.);
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::FlexBasis, Some("calc-size(stretch, size * 0.5)".into()));
    let mut column = element(2, Display::Flex, vec![item]);
    style(&mut column).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    let mut wide = element(4, Display::Block, vec![]);
    style(&mut wide).box_style.height = px(1.);
    let mut root = element(1, Display::Block, vec![column, wide, card(100)]);
    style(&mut root).box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    let (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert_eq!(tree.find(Id(2)).unwrap().border_box.height, 270.);
    style(&mut kids(&mut root)[1]).box_style.width = px(418.);
    style(&mut kids(&mut root)[2]).box_style.padding.top = LengthPercentage::Px(4.);
    let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(4), Id(100)]) };
    let (next, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
    equal(&next, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
    assert_eq!(next.find(Id(2)).unwrap().border_box.height, 267.);
    assert!(cache.reused(Id(100)));
}

#[test]
fn float_reach_stops_at_its_formatting_context() {
    let viewport = Size::new(700., 600.);
    for (display, position, escapes) in [
        (Display::Block, Position::Static, true),
        (Display::FlowRoot, Position::Static, false),
        (Display::Flex, Position::Static, false),
        (Display::Block, Position::Absolute, false),
    ] {
        let mut float = element(5, Display::Block, vec![]);
        let bs = &mut style(&mut float).box_style;
        (bs.float, bs.width, bs.height) = (Float::Left, px(100.), px(88.));
        let mut branch = element(3, display, vec![element(4, Display::Block, vec![float, card(200)])]);
        style(&mut branch).box_style.position = position;
        let mut root = element(1, Display::Block, vec![branch, card(100)]);
        let (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
        assert!(!cache.contains(Id(200)), "a float in the same context still reaches this card");
        style(&mut kids(&mut kids(&mut kids(&mut root)[0])[0])[0]).box_style.width = px(360.);
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(5)]) };
        let (next, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&next, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(cache.reused(Id(100)), !escapes, "{display:?} {position:?}");
    }
}

#[test]
fn positioned_containers_reuse_independent_contents_at_the_final_constraints() {
    let viewport = Size::new(700., 600.);
    for position in [Position::Absolute, Position::Fixed] {
        let mut layer = element(3, Display::Block, vec![card(100), card(200)]);
        let bs = &mut style(&mut layer).box_style;
        bs.position = position;
        bs.width = px(320.);
        bs.pos_mut().inset.left = px(14.);
        bs.pos_mut().inset.top = px(8.);
        let mut root = element(1, Display::Block, vec![layer]);
        let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
        assert!(!cache.contains(Id(1)) && !cache.contains(Id(3)));
        for step in 0..4 {
            let layer = &mut kids(&mut root)[0];
            let mut dirty = HashSet::from([Id(3)]);
            match step {
                0 => style(layer).box_style.pos_mut().inset.left = px(38.5),
                1 => {
                    kids(&mut kids(&mut kids(layer)[0])[0])[0] = Node::text(102, "edited title");
                    dirty.insert(Id(102));
                }
                2 => style(layer).box_style.width = px(246.),
                _ => style(layer).box_style.width = LengthOrAuto::Auto,
            }
            let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
            (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
            equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
            assert_eq!(cache.reused(Id(100)), step == 0);
            assert_eq!(cache.reused(Id(200)), step < 2);
        }
    }
}

#[test]
fn the_initial_scroll_target_survives_reuse_below_a_transform() {
    let block = |id, height| {
        let mut b = element(id, Display::Block, vec![]);
        style(&mut b).box_style.height = px(height);
        b
    };
    let mut target = block(5, 20.);
    style(&mut target).box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ScrollInitialTarget, Some("nearest".into()));
    let mut port = element(3, Display::Block, vec![block(4, 150.), target, block(6, 150.)]);
    let bs = &mut style(&mut port).box_style;
    bs.overflow_y = Overflow::Scroll;
    bs.height = px(100.);
    let mut layer = element(2, Display::Block, vec![port, card(100)]);
    style(&mut layer).box_style.fx_mut().translate = Some((LengthPercentage::Px(4.), LengthPercentage::Px(2.), 0.));
    let mut root = element(1, Display::Block, vec![layer]);
    let viewport = Size::new(700., 600.);
    let (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert_eq!(tree.find(Id(3)).unwrap().scroll_offset.y, 150.);
    style(&mut kids(&mut root)[0]).box_style.fx_mut().translate = Some((LengthPercentage::Px(8.), LengthPercentage::Px(4.), 0.));
    let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(2)]) };
    let (next, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
    assert!(cache.reused(Id(100)));
    assert_eq!(next.find(Id(3)).unwrap().scroll_offset.y, 150.);
    equal(&next, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
}

#[test]
fn shared_blocks_inside_a_positioned_box_recheck_their_float_context() {
    let viewport = Size::new(700., 600.);
    let mut before = para(4, "before");
    style(&mut before).box_style.margin.bottom = px(13.5);
    let mut text = para(6, "This line of text wraps at different points when the preceding float takes space.");
    style(&mut text).box_style.margin.top = px(9.);
    let mut layer = element(3, Display::Block, vec![before, text]);
    let bs = &mut style(&mut layer).box_style;
    bs.position = Position::Absolute;
    bs.width = px(230.);
    let mut root = element(1, Display::Block, vec![layer]);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert!(cache.contains(Id(6)));
    for step in 0..5 {
        let layer = &mut kids(&mut root)[0];
        let before = &mut kids(layer)[0];
        let dirty = match step {
            0 => {
                style(before).box_style.margin.bottom = px(28.3);
                HashSet::from([Id(4)])
            }
            1 => {
                style(before).box_style.float = Float::Left;
                style(before).box_style.width = px(131.);
                HashSet::from([Id(4)])
            }
            2 => {
                style(before).box_style.float = Float::None;
                HashSet::from([Id(4)])
            }
            3 => {
                style(layer).box_style.width = px(268.);
                HashSet::from([Id(3)])
            }
            _ => {
                style(layer).box_style.pos_mut().inset.left = px(23.7);
                HashSet::from([Id(3)])
            }
        };
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(cache.reused(Id(6)), matches!(step, 0 | 4), "step {step}");
    }
}

#[test]
fn positioned_visibility_after_layout_reaches_every_descendant() {
    let viewport = Size::new(700., 600.);
    let mut layer = element(3, Display::Block, vec![card(100)]);
    let bs = &mut style(&mut layer).box_style;
    bs.position = Position::Absolute;
    bs.width = px(320.);
    bs.pos_mut().inset.left = px(14.);
    bs.pos_mut().inset.top = px(8.);
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::PositionVisibility, Some("no-overflow".into()));
    let mut root = element(1, Display::Block, vec![layer]);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    for left in [500., 14.] {
        style(&mut kids(&mut root)[0]).box_style.pos_mut().inset.left = px(left);
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(3)]) };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(tree.find(Id(101)).unwrap().style.inherited.visibility == makepad_web_css::Visibility::Hidden, left == 500.);
    }
}

#[test]
fn shrink_to_fit_replays_fonts_measured_before_an_independent_child() {
    let viewport = Size::new(700., 600.);
    let mut link = element(1001, Display::Inline, vec![Node::text(1002, "caption")]);
    Arc::make_mut(&mut style(&mut link).inherited).font_size = 23.;
    let mut layer = element(3, Display::Block, vec![element(1000, Display::FlowRoot, vec![link])]);
    let bs = &mut style(&mut layer).box_style;
    bs.position = Position::Absolute;
    bs.pos_mut().inset.left = px(6.);
    bs.pos_mut().inset.top = px(10.);
    let mut root = element(1, Display::Block, vec![layer]);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    for left in [7., 8., 10.] {
        style(&mut kids(&mut root)[0]).box_style.pos_mut().inset.left = px(left);
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(3)]) };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert!(cache.reused(Id(1000)));
    }
}

#[test]
fn transformed_layers_keep_their_intrinsic_flex_probes_and_reuse_clean_boxes() {
    let viewport = Size::new(1050., 700.);
    let mut page = watch_page(12);
    style(&mut page).box_style.display = Display::Flex;
    style(&mut page).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    let mut layer = element(3000, Display::Block, vec![page]);
    let b = &mut style(&mut layer).box_style;
    b.position = Position::Absolute;
    b.width = px(900.);
    b.fx_mut().translate = Some((LengthPercentage::Px(4.), LengthPercentage::Px(2.), 0.));
    let mut root = element(0, Display::Block, vec![layer]);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert!(!cache.contains(Id(3000)));
    for step in 0..6 {
        let layer = &mut kids(&mut root)[0];
        let dirty = match step {
            0 => {
                style(layer).box_style.fx_mut().translate = Some((LengthPercentage::Px(9.), LengthPercentage::Percent(5.), 0.));
                let comments = &mut kids(&mut columns(&mut kids(layer)[0])[0])[1];
                style(&mut kids(comments)[0]).box_style.padding.top = LengthPercentage::Px(1.5);
                HashSet::from([Id(3000), Id(8)])
            }
            1 => {
                list(&mut kids(layer)[0]).insert(1, thread(4000, "another row"));
                HashSet::from([Id(8), Id(4000)])
            }
            2 => {
                let comments = &mut kids(&mut columns(&mut kids(layer)[0])[0])[1];
                style(&mut kids(comments)[0]).box_style.padding.top = LengthPercentage::Px(2.);
                HashSet::from([Id(8)])
            }
            3 => {
                style(&mut columns(&mut kids(layer)[0])[1]).box_style.width = px(240.);
                HashSet::from([Id(20)])
            }
            4 => {
                style(layer).box_style.width = LengthOrAuto::Auto;
                HashSet::from([Id(3000)])
            }
            _ => {
                let t = &mut list(&mut kids(layer)[0])[0];
                kids(&mut kids(&mut kids(t)[1])[1])[0] = Node::text(1006, &"longunbreakabletext".repeat(12));
                HashSet::from([Id(1006)])
            }
        };
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        if step <= 2 {
            // Adding padding changes the list's adjoining edge constraint.
            // A later increase preserves it.
            for id in [1000, 1200] {
                assert_eq!(cache.reused(Id(id)), step != 0, "row {id} at step {step}");
            }
            assert!(cache.reused(Id(20)) && cache.contains(Id(30)), "step {step}");
        }
    }
}

#[test]
fn reused_flex_items_get_the_current_stretch_target_overflow_and_line_direction() {
    let viewport = Size::new(410., 540.);
    for overflow in [Overflow::Visible, Overflow::Scroll] {
        let mut item = element(3, Display::Block, vec![para(5, "in flow")]);
        let bs = &mut style(&mut item).box_style;
        bs.width = px(132.);
        bs.limits_mut().flex_shrink = 0.;
        bs.border_width.bottom = 1.25;
        bs.padding.top = LengthPercentage::Px(4.5);
        bs.padding.bottom = LengthPercentage::Px(3.75);
        bs.overflow_x = overflow;
        bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
        let mut other = element(4, Display::Block, vec![]);
        let bs = &mut style(&mut other).box_style;
        (bs.width, bs.height) = (px(110.), px(61.5));
        let row = element(2, Display::Flex, vec![item, other]);
        let mut root = element(1, Display::Flex, vec![row]);
        style(&mut root).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
        let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
        for (width, height) in [(210., 123.25), (350., 90.), (310., 46.), (93., 152.5)] {
            let other = &mut kids(&mut kids(&mut root)[0])[1];
            let bs = &mut style(other).box_style;
            (bs.width, bs.height) = (px(width), px(height));
            let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(4)]) };
            (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
            equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
            let item = tree.find(Id(3)).unwrap();
            assert_eq!(item.border_box.height, height);
            assert_eq!(item.growing_flex_row(), width < 250.);
            assert!(cache.reused(Id(3)), "{overflow:?} {width}");
        }
    }
}

#[test]
fn column_flex_probes_can_reuse_descendants_without_pruning_items() {
    let viewport = Size::new(1050., 700.);
    let mut root = watch_page(12);
    style(&mut root).box_style.display = Display::Flex;
    style(&mut root).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    for step in 0..3 {
        let dirty = match step {
            0 => {
                list(&mut root).insert(1, thread(4000, "another row"));
                HashSet::from([Id(8), Id(4000)])
            }
            1 => {
                style(&mut columns(&mut root)[1]).box_style.width = px(240.);
                HashSet::from([Id(20)])
            }
            _ => {
                style(&mut root).box_style.width = px(800.);
                HashSet::from([Id(1)])
            }
        };
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert!(cache.contains(Id(2)) && !cache.reused(Id(2)), "recompute the changed item");
        if step == 0 {
            assert!(cache.reused(Id(1000)));
            assert!(cache.reused(Id(20)) && cache.contains(Id(30)));
        }
    }
}

#[test]
fn threads_are_reused_through_row_flex_items_and_query_containers() {
    let viewport = Size::new(900.0, 600.0);
    let mut root = watch_page(30);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
    let mut next = 9000;
    for step in 0..12 {
        let mut dirty = HashSet::new();
        let mut touched = HashSet::new();
        let threads = list(&mut root);
        match step {
            0..=2 => {
                let at = [0, threads.len() / 2, threads.len()][step];
                threads.insert(at, thread(next, "a new thread"));
                dirty.extend([Id(8), Id(next)]);
                touched.insert(next);
                next += 100;
            }
            3 => {
                let t = &mut threads[4];
                let id = t.id().0;
                kids(&mut kids(&mut kids(t)[1])[1])[0] = Node::text(id + 6, "edited to say a lot more than it did before");
                dirty.insert(Id(id + 6));
                touched.insert(id);
            }
            4 => {
                // A container query answered differently: one avatar shrinks.
                let t = &mut threads[7];
                let id = t.id().0;
                let s = &mut style(&mut kids(t)[0]).box_style;
                (s.width, s.height) = (px(24.0), px(24.0));
                dirty.insert(Id(id + 1));
                touched.insert(id);
            }
            5 => {
                threads.remove(9);
                dirty.insert(Id(8));
            }
            6 | 7 => {
                // The sidebar outgrows the primary column and shrinks back: the stretched
                // primary item is laid out once at its own height and again at the line's.
                style(&mut columns(&mut root)[1]).box_style.height = if step == 6 { px(4000.0) } else { LengthOrAuto::Auto };
                dirty.insert(Id(20));
            }
            8 => {
                let comments = &mut kids(&mut columns(&mut root)[0])[1];
                style(comments).box_style.fx_mut().container_names = vec!["thread-list".into()];
                dirty.insert(Id(7));
            }
            9 => {
                kids(&mut kids(&mut columns(&mut root)[2])[1])[0] = Node::text(113, "a longer aside note that wraps");
                dirty.insert(Id(113));
            }
            10 => {}
            _ => {
                style(&mut kids(&mut root)[0]).box_style.padding.left = LengthPercentage::Px(40.0);
                dirty.insert(Id(2));
            }
        }
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        // A box is copied as a hit of its own or inside one of the root, the columns or the
        // comments container. Narrower columns lay every thread out again.
        let copied = |id: u32, above: &[u32]| std::iter::once(id).chain(above.iter().copied()).any(|a| cache.reused(Id(a)));
        let wrong: Vec<u32> = list(&mut root).iter().map(|t| t.id().0)
            .filter(|&id| copied(id, &[7, 3, 1]) != (step < 11 && !touched.contains(&id))).collect();
        assert!(wrong.is_empty(), "step {step}: threads {wrong:?} copied otherwise than expected ({} hits)", cache.hits());
        // The aside has no automatic minimum width: its fixed-width notes are copied. The
        // sidebar's minimum reads its contents, so nothing inside it is a candidate.
        for note in [110, 112, 114] {
            assert_eq!(copied(note, &[3, 1]), !(step == 9 && note == 112), "step {step}, note {note}");
        }
        assert!((0..6).all(|k| !cache.contains(Id(30 + 10 * k))), "step {step}: a lockup of the sidebar was kept");
    }
}

#[test]
fn scroll_state_and_size_containers_are_reused_and_still_watched() {
    let viewport = Size::new(400.0, 300.0);
    let mut threads: Vec<Node> = (0..6).map(|k| thread(1000 + 100 * k, SAID[k as usize % 3])).collect();
    let s = &mut style(&mut threads[2]).box_style;
    s.fx_mut().scroll_state_container = true;
    (s.overflow_y, s.height) = (Overflow::Auto, px(30.0));
    let s = &mut style(&mut threads[4]).box_style;
    s.fx_mut().container_type = ContainerType::Size;
    s.height = px(44.0);
    let mut root = element(1, Display::Block, vec![element(8, Display::Block, threads)]);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert_eq!(tree.scroll_watch().containers, [Id(1200)]);
    for step in 0..3 {
        tree.set_scroll_offset(Id(1200), makepad_web_types::Point::new(0.0, 6.0));
        let t = &mut kids(&mut kids(&mut root)[0])[2 * step + 1];
        let id = t.id().0;
        kids(&mut kids(&mut kids(t)[1])[1])[0] = Node::text(id + 6, &"longer words ".repeat(step + 2));
        let dirty = HashSet::from([Id(id + 6)]);
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert!(cache.reused(Id(1200)) && cache.reused(Id(1400)) && !cache.reused(Id(id)), "step {step}");
        assert_eq!(tree.scroll_watch().containers, [Id(1200)], "step {step}: the reused scroll-state container is watched");
    }
}

#[test]
fn flex_item_probe_preserves_font_order_before_a_later_column_sibling() {
    let viewport = Size::new(360., 240.);
    let mut first = para(3, "early");
    let s = style(&mut first);
    s.box_style.width = px(120.);
    s.box_style.limits_mut().min_width = px(0.);
    Arc::make_mut(&mut s.inherited).font_size = 17.;
    let mut row = element(2, Display::Flex, vec![first]);
    style(&mut row).box_style.limits_mut().min_height = px(0.);
    let mut last = para(5, "late");
    Arc::make_mut(&mut style(&mut last).inherited).font_size = 23.;
    let mut root = element(1, Display::Flex, vec![row, last]);
    style(&mut root).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    let (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    // The column probes the first row before it measures the changed sibling.
    kids(&mut kids(&mut root)[1])[0] = Node::text(6, "late edit");
    let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(6)]) };
    let (patched, _) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
    let fresh = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    assert_eq!(patched.font_table, fresh.font_table);
    equal(&patched, &fresh);
}

#[test]
fn flex_item_replays_auto_column_growth_and_reordered_scroll_overflow() {
    let viewport = Size::new(340., 300.);
    let mut wide = element(3, Display::Block, vec![]);
    let bs = &mut style(&mut wide).box_style;
    (bs.width, bs.height) = (px(451.5), px(34.5));
    let mut item = element(2, Display::Block, vec![wide]);
    Arc::make_mut(&mut style(&mut item).inherited).direction = Direction::Rtl;
    let bs = &mut style(&mut item).box_style;
    bs.limits_mut().flex_grow = 1.;
    bs.limits_mut().min_height = px(0.);
    (bs.overflow_x, bs.overflow_y) = (Overflow::Scroll, Overflow::Scroll);
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    bs.border_width.top = 1.25;
    bs.padding.bottom = LengthPercentage::Px(4.5);
    let mut root = element(1, Display::Flex, vec![item, element(4, Display::Block, vec![])]);
    style(&mut root).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    style(&mut root).box_style.limits_mut().min_height = px(150.5);
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    // The column changes the auto-basis item's height after its intrinsic measurement.
    for (height, order) in [(43., 0), (78.25, -1), (12., -1), (62.5, 0)] {
        tree.set_scroll_offset(Id(2), makepad_web_types::Point::new(-8., 0.));
        let bs = &mut style(&mut kids(&mut root)[1]).box_style;
        bs.height = px(height);
        bs.pos_mut().order = order;
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(4)]) };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert_eq!(tree.find(Id(2)).unwrap().border_box.height, 150.5 - height);
        assert!(cache.reused(Id(2)), "height {height} order {order}");
    }
}

#[test]
fn flex_item_rechecks_its_role_and_collapsed_siblings() {
    let viewport = Size::new(340., 300.);
    let mut child = element(5, Display::Block, vec![]);
    let bs = &mut style(&mut child).box_style;
    bs.height = px(15.);
    bs.margin.bottom = px(70.);
    let mut item = element(3, Display::Block, vec![child]);
    style(&mut item).box_style.width = px(120.);
    let mut other = element(4, Display::Block, vec![]);
    style(&mut other).box_style.height = px(113.);
    let row = element(2, Display::Flex, vec![item, other]);
    let mut root = element(1, Display::Flex, vec![row]);
    style(&mut root).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    let (mut tree, mut cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
    assert!(cache.contains(Id(3)));
    for (display, collapse, dirty) in [
        (Display::Block, false, 2), (Display::Flex, false, 2),
        (Display::Flex, true, 4), (Display::Flex, false, 4),
    ] {
        let row = &mut kids(&mut root)[0];
        style(row).box_style.display = display;
        Arc::make_mut(&mut style(&mut kids(row)[1]).inherited).visibility =
            if collapse { makepad_web_css::Visibility::Collapse } else { makepad_web_css::Visibility::Visible };
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::from([Id(dirty)]) };
        (tree, cache) = compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, Some(prev));
        equal(&tree, &compute_layout(&root, viewport, &mut FixedTextMeasurer));
        assert!(!cache.reused(Id(3)), "{display:?} collapse {collapse}");
        if collapse { assert!(!cache.contains(Id(3))); }
    }
}

fn blocks_at(root: &Node, viewport: Size, prev: Option<PrevLayout<'_>>)
    -> (PaintableTree, makepad_web_layout::LayoutFragCache, makepad_web_layout::LayoutWork)
{
    let result = makepad_web_layout::compute_layout_reusing(
        root, viewport, &mut FixedTextMeasurer, prev, makepad_web_layout::Reuse::Blocks, None);
    equal(&result.0, &compute_layout(root, viewport, &mut FixedTextMeasurer));
    result
}

#[test]
fn resize_reuses_the_contents_of_a_fixed_width_flex_item_with_an_automatic_minimum() {
    let mut root = watch_page(8);
    let (mut tree, mut cache, _) = blocks_at(&root, Size::new(900., 540.), None);
    for (width, height, edit) in [(1050., 608., false), (714.75, 491., true), (920., 540., false)] {
        let mut dirty = HashSet::new();
        if edit {
            let first = &mut kids(&mut columns(&mut root)[1])[0];
            kids(&mut kids(first)[1])[0] = Node::text(33, "short");
            dirty.insert(Id(33));
        }
        let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
        let (next, kept, work) = blocks_at(&root, Size::new(width, height), Some(prev));
        assert_eq!(work.full_passes, 0);
        assert!(!kept.reused(Id(1000)), "the primary column rewraps");
        assert!(!kept.reused(Id(20)), "the item has a new containing width");
        assert_eq!(kept.reused(Id(30)), !edit);
        assert!((1..6).all(|k| kept.reused(Id(30 + 10 * k))));
        (tree, cache) = (next, kept);
    }
}

#[test]
fn resize_repositions_layers_and_anonymous_lines_across_viewport_gutters() {
    for (position, direction, gutter) in [
        (Position::Absolute, Direction::Ltr, "stable both-edges"),
        (Position::Fixed, Direction::Rtl, "auto"),
    ] {
        let text = element(3, Display::Block, vec![
            Node::text(5, "first anonymous line"), card(100), Node::text(6, "last anonymous line"),
        ]);
        let mut panel = element(2, Display::Block, vec![text]);
        let bs = &mut style(&mut panel).box_style;
        bs.position = position;
        bs.width = px(223.25);
        bs.pos_mut().inset.right = px(8.5);
        bs.pos_mut().inset.bottom = px(12.25);
        let mut filler = element(4, Display::Block, vec![]);
        style(&mut filler).box_style.height = px(450.);
        let mut root = element(1, Display::Block, vec![filler, panel]);
        let s = style(&mut root);
        Arc::make_mut(&mut s.inherited).direction = direction;
        let ext = s.box_style.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::ScrollbarWidth, Some("thin".into()));
        ext.set_extra(PropId::ScrollbarGutter, Some(gutter.into()));
        let (mut tree, mut cache, _) = blocks_at(&root, Size::new(512., 560.), None);
        for size in [Size::new(440.5, 335.), Size::new(532., 580.)] {
            let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::new() };
            let (next, kept, _) = blocks_at(&root, size, Some(prev));
            assert_ne!(tree.find(Id(3)).unwrap().border_box.x, next.find(Id(3)).unwrap().border_box.x);
            assert!(!kept.contains(Id(1)) && !kept.contains(Id(2)));
            assert!(kept.reused(Id(3)));
            (tree, cache) = (next, kept);
        }
    }
}

#[test]
fn resize_rechecks_indefinite_columns_and_orthogonal_flows_below_an_unchanged_width() {
    let mut item = element(3, Display::Block, vec![]);
    let bs = &mut style(&mut item).box_style;
    bs.limits_mut().min_height = px(0.);
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::FlexBasis, Some("calc-size(stretch, size * 0.5)".into()));
    let mut column = element(2, Display::Flex, vec![item]);
    style(&mut column).box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    let mut vertical = para(5, "vertical text");
    let inherited = Arc::make_mut(&mut style(&mut vertical).inherited);
    Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).set_extra(PropId::WritingMode, Some("vertical-rl".into()));
    let mut rail = element(4, Display::Block, vec![card(100), column, vertical]);
    style(&mut rail).box_style.width = px(320.);
    let root = element(1, Display::Block, vec![rail]);
    let (tree, cache, _) = blocks_at(&root, Size::new(410., 540.), None);
    let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &HashSet::new() };
    let (next, kept, _) = blocks_at(&root, Size::new(410., 320.), Some(prev));
    assert_eq!(tree.find(Id(2)).unwrap().border_box.height, 270.);
    assert_eq!(next.find(Id(2)).unwrap().border_box.height, 160.);
    assert!(!kept.contains(Id(2)) && !kept.contains(Id(5)));
    assert!(kept.reused(Id(100)));
}
