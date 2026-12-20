#![forbid(unsafe_code)]
//! Incremental layouts of a [`LayoutTree`] against full ones: after every edit the tree's
//! output equals a fresh layout of the same document, bit for bit, its parent-relative
//! fragments sum back to the same positions, and the engine input it kept and patched equals
//! a fresh projection.

use super::*;
use crate::{compute_layout, LayoutNodeId, LineItem, MarkerInput};
use makepad_web_css::{Clear, ContainerType, Direction, Display, FlexDirection, Float, LengthOrAuto, LengthPercentage, Overflow, Position, PropId, Visibility};
use makepad_web_css::{TrackBreadth, TrackEntry, TrackSize};
use makepad_web_types::{FixedTextMeasurer, LayoutBoxId};

fn style(display: Display) -> ComputedStyle {
    let mut s = ComputedStyle::default();
    s.box_style.display = display;
    s
}

fn px(v: f32) -> LengthOrAuto {
    LengthOrAuto::px(v)
}

fn extra(s: &mut ComputedStyle, id: PropId, value: &str) {
    s.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.into()));
}

fn writing(s: &mut ComputedStyle, mode: &str, direction: Direction) {
    let inherited = Arc::make_mut(&mut s.inherited);
    inherited.direction = direction;
    Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).set_extra(PropId::WritingMode, Some(mode.into()));
}

struct Doc {
    tree: LayoutTree,
    root: LayoutBoxId,
    scrolled: bool,
}

impl Doc {
    fn new(width: f32, height: f32) -> Self {
        let mut tree = LayoutTree::new(Size::new(width, height));
        let root = tree.set_root(NewBox::element(DomNodeKey(1), "html", Arc::new(style(Display::Block)))).unwrap();
        Self { tree, root, scrolled: false }
    }

    fn add(&mut self, parent: LayoutBoxId, key: u32, s: ComputedStyle) -> LayoutBoxId {
        self.tree.insert(parent, None, NewBox::element(DomNodeKey(key), "div", Arc::new(s))).unwrap()
    }

    fn text(&mut self, parent: LayoutBoxId, key: u32, text: &str) -> LayoutBoxId {
        self.tree.insert(parent, None, NewBox::text(Some(DomNodeKey(key)), text)).unwrap()
    }

    fn edit(&mut self, id: LayoutBoxId, change: impl FnOnce(&mut ComputedStyle)) -> StyleDiff {
        let mut s = (**self.tree.get(id).unwrap().style().unwrap()).clone();
        change(&mut s);
        self.tree.set_style(id, Arc::new(s)).unwrap()
    }

    /// Lays out and checks the result against full layouts of the same document.
    fn check(&mut self, what: &str) -> LayoutPass {
        let pass = self.tree.layout(&mut FixedTextMeasurer);
        assert!(self.tree.input == self.tree.project(), "{what}: the kept input differs from a fresh projection");
        let mut fresh = rebuild(&self.tree);
        let full = fresh.layout(&mut FixedTextMeasurer);
        assert!(!full.incremental && full.full_layouts >= 1 && full.boxes_projected == fresh.memory().input_nodes, "{what}: {full:?}");
        assert_same(&self.tree, &fresh, what);
        if !self.scrolled {
            let input = self.tree.project().unwrap();
            let legacy = compute_layout(&input, self.tree.viewport(), &mut FixedTextMeasurer);
            assert!(self.tree.paint_view().unwrap().paintable() == &legacy, "{what}: differs from compute_layout");
        }
        pass
    }
}

/// A fresh tree holding the same boxes, inputs and scroll offsets.
fn rebuild(tree: &LayoutTree) -> LayoutTree {
    let mut fresh = LayoutTree::new(tree.viewport());
    let spec = |id: LayoutBoxId| {
        let b = tree.get(id).unwrap();
        let mut rare = b.rare().cloned().unwrap_or_default();
        (rare.continuations, rare.anonymous, rare.observed) = (Vec::new(), Vec::new(), None);
        let scroll = rare.scroll.take();
        (NewBox { kind: b.kind, dom: b.dom_key(), label: b.label.clone(), style: b.style.clone(), rare }, scroll)
    };
    let root = tree.root().unwrap();
    let (new, _) = spec(root);
    let mut stack = vec![(root, fresh.set_root(new).unwrap())];
    let mut scrolls = Vec::new();
    while let Some((old, new)) = stack.pop() {
        for child in tree.children(old) {
            let (spec, scroll) = spec(child);
            let id = fresh.insert(new, None, spec).unwrap();
            if let Some(offset) = scroll { scrolls.push((id, offset)) }
            stack.push((child, id));
        }
    }
    fresh.layout(&mut FixedTextMeasurer);
    for (id, offset) in scrolls {
        fresh.set_scroll_offset(id, offset);
    }
    let vp = tree.scroll_range(LayoutTree::VIEWPORT).map_or(Point::ZERO, |r| r.offset);
    fresh.set_scroll_offset(LayoutTree::VIEWPORT, vp);
    (fresh.full, fresh.input) = (true, None);
    fresh
}

fn bits(r: Rect) -> [u32; 4] {
    [r.x, r.y, r.width, r.height].map(f32::to_bits)
}

/// Same fragments, geometry, lines, scroll state and box identities (up to generated ids).
fn assert_same(a: &LayoutTree, b: &LayoutTree, what: &str) {
    let (va, vb) = (a.paint_view().unwrap(), b.paint_view().unwrap());
    let (ta, tb) = (va.paintable(), vb.paintable());
    assert_eq!(ta.nodes.len(), tb.nodes.len(), "{what}: fragment count");
    for (i, (x, y)) in ta.nodes.iter().zip(&tb.nodes).enumerate() {
        let at = format!("{what}: fragment {i} {:?} {:?}", va.dom_key(i), va.kind(i));
        assert_eq!((va.dom_key(i), va.kind(i)), (vb.dom_key(i), vb.kind(i)), "{at}");
        for (p, q) in [(x.border_box, y.border_box), (x.padding_box, y.padding_box), (x.content_box, y.content_box), (x.overflow_rect, y.overflow_rect)] {
            assert_eq!(bits(p), bits(q), "{at}");
        }
        assert_eq!(bits(va.fragment_rect(i).unwrap()), bits(x.border_box), "{at}: parent-relative sum");
        assert_eq!(bits(vb.fragment_rect(i).unwrap()), bits(y.border_box), "{at}: parent-relative sum, fresh");
        assert_eq!(x.lines.len(), y.lines.len(), "{at}");
        for (u, v) in x.lines.iter().zip(y.lines.iter()) {
            assert_eq!((bits(u.rect), u.baseline.to_bits(), u.items.len()), (bits(v.rect), v.baseline.to_bits(), v.items.len()), "{at}");
            for pair in u.items.iter().zip(&v.items) {
                match pair {
                    (LineItem::Text(p), LineItem::Text(q)) => assert_eq!((bits(p.rect), &p.text), (bits(q.rect), &q.text), "{at}"),
                    (LineItem::InlineBox { rect: p, .. }, LineItem::InlineBox { rect: q, .. }) => assert_eq!(bits(*p), bits(*q), "{at}"),
                    (LineItem::Atomic { .. }, LineItem::Atomic { .. }) => {}
                    _ => panic!("{at}: line items differ"),
                }
            }
        }
        assert_eq!(x.marker().map(|m| (bits(m.rect), m.text.clone())), y.marker().map(|m| (bits(m.rect), m.text.clone())), "{at}");
        assert_eq!(x.column_boxes().iter().map(|r| bits(*r)).collect::<Vec<_>>(), y.column_boxes().iter().map(|r| bits(*r)).collect::<Vec<_>>(), "{at}");
        assert_eq!(x.scroll_offset, y.scroll_offset, "{at}");
    }
    assert_eq!([ta.content_size.width, ta.content_size.height].map(f32::to_bits), [tb.content_size.width, tb.content_size.height].map(f32::to_bits), "{what}");
    assert_eq!(a.scroll_range(LayoutTree::VIEWPORT), b.scroll_range(LayoutTree::VIEWPORT), "{what}: viewport scroll");
}

#[test]
fn margin_collapse_stays_exact_through_edits() {
    let mut d = Doc::new(320.0, 240.0);
    let mut s = style(Display::Block);
    s.box_style.margin.top = px(8.0);
    let body = d.add(d.root, 2, s);
    let mut s = style(Display::Block);
    s.box_style.margin.top = px(20.0);
    let section = d.add(body, 3, s);
    let mut s = style(Display::Block);
    s.box_style.margin.top = px(30.0);
    let first = d.add(section, 4, s);
    d.text(first, 5, "hello world");
    let mut margins = style(Display::Block);
    (margins.box_style.margin.top, margins.box_style.margin.bottom) = (px(15.0), px(17.0));
    d.add(section, 6, margins.clone());
    let mut s7 = style(Display::Block);
    s7.box_style.margin.bottom = px(12.5);
    let last = d.add(section, 7, s7);
    let words = d.text(last, 8, "tail");
    let mut s = style(Display::Block);
    s.box_style.margin.top = px(25.0);
    let footer = d.add(body, 9, s);
    d.text(footer, 10, "footer");
    d.check("initial");
    d.edit(first, |s| s.box_style.margin.top = px(5.0));
    d.check("child margin collapses through its parent");
    let empty = d.tree.insert(section, Some(first), NewBox::element(DomNodeKey(11), "div", Arc::new(margins))).unwrap();
    d.check("empty block collapses through");
    d.edit(section, |s| s.box_style.padding.top = LengthPercentage::Px(1.0));
    d.check("padding separates the margins");
    d.tree.remove(empty).unwrap();
    d.check("empty block removed");
    d.tree.set_text(words, "a much longer tail that wraps onto several lines of text").unwrap();
    d.check("text wraps");
    d.edit(last, |s| s.box_style.margin.bottom = px(40.0));
    d.check("bottom margin collapses with the footer's");
}

#[test]
fn floats_clearance_and_formatting_roots_stay_exact() {
    let mut d = Doc::new(300.0, 400.0);
    let body = d.add(d.root, 2, style(Display::Block));
    let mut f = style(Display::Block);
    f.box_style.float = Float::Left;
    (f.box_style.width, f.box_style.height) = (px(80.0), px(50.0));
    let float = d.add(body, 3, f.clone());
    let p = d.add(body, 4, style(Display::Block));
    d.text(p, 5, "words flow around the float and wrap below it after a while");
    let root = d.add(body, 6, style(Display::FlowRoot));
    d.text(root, 7, "a formatting root narrows beside floats");
    let mut c = style(Display::Block);
    c.box_style.clear = Clear::Both;
    c.box_style.height = px(10.0);
    let cleared = d.add(body, 8, c);
    d.check("initial");
    d.edit(float, |s| s.box_style.width = px(120.0));
    d.check("float widens");
    d.edit(float, |s| s.box_style.height = px(150.0));
    d.check("float grows past its siblings");
    f.box_style.float = Float::Right;
    d.tree.insert(body, Some(root), NewBox::element(DomNodeKey(9), "div", Arc::new(f))).unwrap();
    d.check("right float inserted");
    d.edit(cleared, |s| s.box_style.clear = Clear::None);
    d.check("clearance removed");
    d.tree.remove(float).unwrap();
    d.check("first float removed");
}

#[test]
fn flex_and_grid_intrinsic_sizes_stay_exact() {
    let mut d = Doc::new(400.0, 300.0);
    let body = d.add(d.root, 2, style(Display::Block));
    let flex = d.add(body, 3, style(Display::Flex));
    let mut grow = style(Display::Block);
    grow.box_style.limits_mut().flex_grow = 1.0;
    let a = d.add(flex, 4, grow);
    d.text(a, 5, "a");
    let b = d.add(flex, 6, style(Display::Block));
    let b_text = d.text(b, 7, "bb bb");
    let mut fixed = style(Display::Block);
    fixed.box_style.width = px(50.0);
    let c = d.add(flex, 8, fixed);
    let mut g = style(Display::Grid);
    g.box_style.grid_mut().grid_template_columns = vec![
        TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(100.0)))),
        TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.0))),
    ];
    let grid = d.add(body, 9, g);
    for k in 0..3 {
        let cell = d.add(grid, 10 + 2 * k, style(Display::Block));
        d.text(cell, 11 + 2 * k, "cell content");
    }
    d.check("initial");
    d.tree.set_text(b_text, "a longer flex item that takes more room").unwrap();
    d.check("flex item content grows");
    d.edit(c, |s| s.box_style.width = px(120.0));
    d.check("fixed item widens");
    let extra_item = d.tree.insert(flex, Some(a), NewBox::element(DomNodeKey(30), "div", Arc::new(style(Display::Block)))).unwrap();
    d.text(extra_item, 31, "new");
    d.check("flex item inserted");
    let cell = d.add(grid, 40, style(Display::Block));
    d.text(cell, 41, "a fourth cell starts a row");
    d.check("grid row added");
    d.edit(grid, |s| s.box_style.grid_mut().grid_template_columns[0] =
        TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(60.0)))));
    d.check("grid track narrows");
}

#[test]
fn writing_modes_rtl_and_negative_scroll_ranges_stay_exact() {
    let mut d = Doc::new(300.0, 300.0);
    let body = d.add(d.root, 2, style(Display::Block));
    let mut port = |key: u32, mode: &str, dir: Direction| {
        let mut s = style(Display::Block);
        writing(&mut s, mode, dir);
        (s.box_style.width, s.box_style.height) = (px(100.0), px(80.0));
        (s.box_style.overflow_x, s.box_style.overflow_y) = (Overflow::Auto, Overflow::Auto);
        d.add(body, key, s)
    };
    let rtl = port(3, "horizontal-tb", Direction::Rtl);
    let vrl = port(4, "vertical-rl", Direction::Ltr);
    let vlr = port(5, "vertical-lr", Direction::Rtl);
    let mut wide = style(Display::Block);
    (wide.box_style.width, wide.box_style.height) = (px(260.0), px(30.0));
    let fill = d.add(rtl, 6, wide.clone());
    d.add(vrl, 7, wide.clone());
    d.add(vlr, 8, wide);
    let t = d.add(vrl, 9, style(Display::Block));
    let words = d.text(t, 10, "vertical text");
    d.check("initial");
    let range = d.tree.scroll_range(rtl).unwrap();
    assert!(range.min.x < 0.0 && range.max.x == 0.0, "RTL scrolls left: {range:?}");
    let range = d.tree.scroll_range(vrl).unwrap();
    assert!(range.min.x < 0.0, "vertical-rl scrolls left: {range:?}");
    d.edit(fill, |s| s.box_style.width = px(400.0));
    d.tree.set_text(words, "vertical text that grows over several columns of the box").unwrap();
    d.check("overflow grows");
    let before = d.tree.scroll_range(rtl).unwrap();
    d.scrolled = true;
    let at = d.tree.set_scroll_offset(rtl, Point::new(-1.0e6, 0.0)).unwrap();
    assert_eq!(at.offset.x, before.min.x, "clamped to the negative minimum");
    d.tree.set_scroll_offset(vrl, Point::new(-25.0, 0.0)).unwrap();
    d.edit(fill, |s| s.box_style.width = px(150.0));
    d.check("scroll offsets clamp to the new range");
    assert_eq!(d.tree.scroll_range(rtl).unwrap().offset.x, d.tree.scroll_range(rtl).unwrap().min.x);
}

#[test]
fn percentage_heights_follow_their_containing_block() {
    let mut d = Doc::new(300.0, 300.0);
    let mut s = style(Display::Block);
    s.box_style.height = px(200.0);
    let parent = d.add(d.root, 2, s);
    let mut half = style(Display::Block);
    half.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(50.0));
    let child = d.add(parent, 3, half.clone());
    let mut auto = style(Display::Block);
    auto.box_style.height = LengthOrAuto::Auto;
    let indefinite = d.add(d.root, 4, auto);
    d.add(indefinite, 5, half);
    d.check("initial");
    assert_eq!(d.tree.box_rect(child).unwrap().height, 100.0);
    d.edit(parent, |s| s.box_style.height = px(120.0));
    d.check("definite parent shrinks");
    assert_eq!(d.tree.box_rect(child).unwrap().height, 60.0);
    d.edit(parent, |s| s.box_style.height = LengthOrAuto::Auto);
    d.check("parent becomes indefinite");
}

#[test]
fn overlays_static_positions_and_anchors_stay_exact() {
    let mut d = Doc::new(400.0, 400.0);
    let mut cb = style(Display::Block);
    cb.box_style.position = Position::Relative;
    let body = d.add(d.root, 2, cb);
    let lead = d.add(body, 3, style(Display::Block));
    d.text(lead, 4, "lead");
    let mut auto = style(Display::Block);
    auto.box_style.position = Position::Absolute;
    auto.box_style.width = px(40.0);
    let overlay = d.add(body, 5, auto.clone());
    d.text(overlay, 6, "menu");
    let mut anchor = style(Display::Block);
    (anchor.box_style.width, anchor.box_style.height) = (px(50.0), px(20.0));
    extra(&mut anchor, PropId::AnchorName, "--a");
    let anchor = d.add(body, 7, anchor);
    let mut tip = auto;
    extra(&mut tip, PropId::PositionAnchor, "--a");
    extra(&mut tip, PropId::PositionArea, "bottom center");
    let tip = d.add(body, 8, tip);
    d.text(tip, 9, "tip");
    d.check("initial");
    let static_y = d.tree.box_rect(overlay).unwrap().y;
    let pushed = d.tree.insert(body, Some(lead), NewBox::element(DomNodeKey(10), "div", Arc::new({
        let mut s = style(Display::Block);
        s.box_style.height = px(33.0);
        s
    }))).unwrap();
    d.check("in-flow content moves the static position");
    assert_eq!(d.tree.box_rect(overlay).unwrap().y, static_y + 33.0);
    d.edit(anchor, |s| s.box_style.height = px(64.0));
    d.check("anchor grows");
    d.edit(overlay, |s| s.box_style.pos_mut().inset.left = px(12.0));
    d.check("overlay inset set");
    d.tree.remove(pushed).unwrap();
    d.check("in-flow content removed");
}

#[test]
fn counters_markers_multicol_and_fonts_stay_exact() {
    let mut d = Doc::new(300.0, 300.0);
    let list = d.add(d.root, 2, style(Display::Block));
    let item = |n: usize| MarkerInput { text: format!("{n}."), style: None, from_content: false };
    let mut items = Vec::new();
    for k in 0..4u32 {
        let id = d.tree.insert(list, None, NewBox::element(DomNodeKey(10 + 2 * k), "li", Arc::new(style(Display::ListItem)))
            .with_marker(item(k as usize + 1))).unwrap();
        d.text(id, 11 + 2 * k, "entry");
        items.push(id);
    }
    let mut cols = style(Display::Block);
    extra(&mut cols, PropId::ColumnCount, "2");
    extra(&mut cols, PropId::ColumnFill, "auto");
    (cols.box_style.width, cols.box_style.height) = (px(200.0), px(60.0));
    let multicol = d.add(d.root, 3, cols);
    let tall = d.add(multicol, 4, style(Display::Block));
    let inner = d.add(tall, 5, {
        let mut s = style(Display::Block);
        s.box_style.height = px(100.0);
        s
    });
    d.check("initial");
    assert!(d.tree.fragment_rects(tall).len() > 1, "a box broken across columns keeps its continuations");
    let first = d.tree.insert(list, Some(items[0]), NewBox::element(DomNodeKey(40), "li", Arc::new(style(Display::ListItem))).with_marker(item(1))).unwrap();
    d.text(first, 41, "new first");
    for (k, id) in items.iter().enumerate() {
        d.tree.set_marker(*id, Some(item(k + 2))).unwrap();
    }
    d.check("item inserted, counters renumbered");
    d.edit(inner, |s| s.box_style.height = px(110.0));
    d.check("fragmented box grows");
    d.tree.mark_font_gen_changed(7);
    assert!(!d.check("font generation moved").incremental);
}

#[test]
fn sticky_clamps_match_the_full_evaluator() {
    let mut d = Doc::new(200.0, 150.0);
    let body = d.add(d.root, 2, style(Display::Block));
    let sticky = |top: f32, height: f32| {
        let mut s = style(Display::Block);
        s.box_style.position = Position::Sticky;
        s.box_style.pos_mut().inset.top = px(top);
        s.box_style.height = px(height);
        s
    };
    let block = |height: f32| {
        let mut s = style(Display::Block);
        s.box_style.height = px(height);
        s
    };
    d.add(body, 3, block(40.0));
    let section = d.add(body, 4, block(500.0));
    let outer = d.add(section, 5, sticky(10.0, 120.0));
    let inner = d.add(outer, 6, sticky(5.0, 20.0));
    d.add(body, 7, block(900.0));
    let mut port = block(100.0);
    (port.box_style.overflow_x, port.box_style.overflow_y) = (Overflow::Auto, Overflow::Auto);
    let port = d.add(body, 8, port);
    let nested = d.add(port, 9, sticky(0.0, 30.0));
    d.add(port, 10, block(400.0));
    let shared = d.add(section, 11, sticky(50.0, 10.0));
    let mut rtl = style(Display::Block);
    writing(&mut rtl, "horizontal-tb", Direction::Rtl);
    let rtl = d.add(body, 12, rtl);
    let mut side = sticky(0.0, 10.0);
    side.box_style.pos_mut().inset.top = LengthOrAuto::Auto;
    side.box_style.pos_mut().inset.right = px(4.0);
    side.box_style.width = px(30.0);
    let side = d.add(rtl, 13, side);
    d.scrolled = true;
    d.check("initial");
    let carried = |tree: &LayoutTree, id: LayoutBoxId| -> Point {
        // The displacement of a box's sticky ancestors, outermost first.
        let mut chain = Vec::new();
        let mut at = tree.sticky(id).unwrap().sticky_parent;
        while let Some(p) = at {
            chain.push(p);
            at = tree.sticky(p).unwrap().sticky_parent;
        }
        let mut sum = Point::ZERO;
        for p in chain.into_iter().rev() {
            let s = tree.sticky(p).unwrap();
            let ports = s.scrollports.map(|port| port.and_then(|p| tree.scrollport_rect(p)).unwrap_or_default());
            let o = s.offset_at(ports, sum);
            sum = Point::new(sum.x + o.x, sum.y + o.y);
        }
        sum
    };
    for step in 0..3 {
        for y in [0.0, 30.0, 95.0, 400.0, 2000.0] {
            d.tree.set_scroll_offset(LayoutTree::VIEWPORT, Point::new(0.0, y));
            d.tree.set_scroll_offset(port, Point::new(0.0, y * 0.5));
            let view = d.tree.paint_view().unwrap();
            for id in [outer, inner, nested, shared, side] {
                let s = d.tree.sticky(id).unwrap();
                let legacy = view.paintable().sticky_offset(view.index_of(id).unwrap());
                let ports = s.scrollports.map(|port| port.and_then(|p| d.tree.scrollport_rect(p)).unwrap_or_default());
                assert_eq!(s.offset_at(ports, carried(&d.tree, id)), legacy, "step {step}, scroll {y}, {:?}: {s:?}", d.tree.get(id).unwrap().dom_key());
            }
        }
        let s = d.tree.sticky(inner).unwrap();
        assert_eq!((s.sticky_parent, s.held), (Some(outer), None), "a sticky box inside its sticky parent composes");
        assert!(d.tree.sticky(shared).unwrap().sticky_parent.is_none());
        assert_eq!(d.tree.sticky(nested).unwrap().scrollports[1], Some(port));
        assert_eq!(d.tree.sticky(side).unwrap().scrollports, [Some(LayoutTree::VIEWPORT), None]);
        d.edit(outer, |s| s.box_style.height = px(80.0 + 40.0 * step as f32));
        d.check("sticky parent resized");
    }
}

#[test]
fn tables_and_inline_formatting_stay_exact() {
    let mut d = Doc::new(360.0, 400.0);
    let body = d.add(d.root, 2, style(Display::Block));
    let table = d.add(body, 3, style(Display::Table));
    let mut rows = Vec::new();
    let mut cells = Vec::new();
    for r in 0..3u32 {
        let row = d.add(table, 10 + 10 * r, style(Display::TableRow));
        for c in 0..3u32 {
            let cell = d.add(row, 11 + 10 * r + 2 * c, style(Display::TableCell));
            cells.push(d.text(cell, 12 + 10 * r + 2 * c, "cell"));
        }
        rows.push(row);
    }
    let para = d.add(body, 50, style(Display::Block));
    d.text(para, 51, "inline text with ");
    let span = d.add(para, 52, style(Display::Inline));
    let span_text = d.text(span, 53, "a styled span");
    d.text(para, 54, " and ");
    let mut ib = style(Display::InlineBlock);
    ib.box_style.width = px(70.0);
    let atom = d.add(para, 55, ib);
    d.text(atom, 56, "an atom that wraps");
    d.text(para, 57, " after it.");
    d.check("initial");
    d.tree.set_text(cells[4], "a much wider cell that pushes its column").unwrap();
    d.check("a cell widens its column");
    let row = d.tree.insert(table, Some(rows[1]), NewBox::element(DomNodeKey(80), "tr", Arc::new(style(Display::TableRow)))).unwrap();
    let wide = d.tree.insert(row, None, NewBox::element(DomNodeKey(81), "td", Arc::new(style(Display::TableCell)))
        .with_table_span(TableSpan { cols: 2, rows: 1 })).unwrap();
    d.text(wide, 82, "spans two columns");
    d.check("a row with a spanning cell inserted");
    d.tree.set_table_span(wide, TableSpan { cols: 3, rows: 1 }).unwrap();
    d.check("the span widens");
    d.tree.remove(rows[2]).unwrap();
    d.check("last row removed");
    d.tree.set_text(span_text, "a span whose text runs over the end of the line").unwrap();
    d.check("inline text rewraps");
    d.edit(atom, |s| s.box_style.width = px(140.0));
    d.check("the inline-block widens");
    let mut ib = style(Display::InlineBlock);
    ib.box_style.height = px(30.0);
    d.tree.insert(para, Some(atom), NewBox::element(DomNodeKey(90), "span", Arc::new(ib))).unwrap();
    d.check("an inline-block inserted mid-line");
    d.edit(span, |s| s.box_style.display = Display::Block);
    d.check("the span becomes a block");
}

#[test]
fn moving_siblings_report_one_move_and_leave_descendants_untouched() {
    let mut d = Doc::new(300.0, 300.0);
    let list = d.add(d.root, 2, style(Display::Block));
    let mut cards = Vec::new();
    for k in 0..200u32 {
        let mut s = style(Display::FlowRoot);
        s.box_style.padding.top = LengthPercentage::Px(1.5);
        let card = d.add(list, 100 + 10 * k, s);
        let title = d.add(card, 101 + 10 * k, style(Display::Block));
        d.text(title, 102 + 10 * k, "title");
        let body = d.add(card, 103 + 10 * k, style(Display::Block));
        d.text(body, 104 + 10 * k, "body text");
        cards.push(card);
    }
    d.check("initial");
    d.tree.take_damage();
    d.edit(cards[0], |s| s.box_style.padding.top = LengthPercentage::Px(9.25));
    let pass = d.check("first card grows");
    assert!(pass.incremental && pass.reused_subtrees >= 199, "{pass:?}");
    let damage = d.tree.take_damage();
    let moved: Vec<_> = damage.iter().filter(|x| x.kind == DamageKind::Moved && cards.contains(&x.id)).map(|x| x.id).collect();
    assert_eq!(moved, cards[1..], "each later card moves once");
    for x in &damage {
        if x.kind == DamageKind::Moved && x.id != cards[0] && d.tree.parent(x.id) == Some(list) {
            let (old, new) = (x.old.unwrap(), x.new.unwrap());
            assert_eq!((old.width, old.height, new.y - old.y), (new.width, new.height, 7.75));
        }
    }
    let changed: Vec<_> = damage.iter().filter(|x| x.kind == DamageKind::Changed).map(|x| x.id).collect();
    assert!(changed.contains(&cards[0]) && changed.contains(&list), "{changed:?}");
    assert!(damage.iter().all(|x| x.id == cards[0] || x.id == list || x.id == d.root || cards.contains(&x.id) || d.tree.parent(x.id) == Some(cards[0])),
        "no descendant of a moved card reports damage: {damage:?}");
    assert_eq!(pass.damaged, 199 + 5, "the later cards, the first card and its children, the list and the root: {pass:?}");
    // Stored offsets stay exact, so a few children of moved cards rewrite theirs with the
    // engine's rounding at the new place, without reporting damage.
    assert!(pass.geometry_writes <= pass.damaged + 8, "{pass:?}");
}

#[test]
fn a_half_million_pixel_document_keeps_exact_positions_through_edits() {
    // 2000 rows of a height f32 cannot hold exactly reach past 500,000 px, where one f32 step
    // is 1/32 px. Edits near the top shift every row below.
    const ROWS: u32 = 2000;
    let mut d = Doc::new(800.0, 600.0);
    let list = d.add(d.root, 2, style(Display::Block));
    let row = |h: f32| {
        let mut s = style(Display::FlowRoot);
        s.box_style.height = px(h);
        s
    };
    let rows: Vec<_> = (0..ROWS).map(|k| d.add(list, 10 + k, row(250.3))).collect();
    d.check("initial");
    let tops = |tree: &LayoutTree| rows.iter().map(|r| tree.box_rect(*r).unwrap().y).collect::<Vec<_>>();
    let initial = tops(&d.tree);
    assert!(*initial.last().unwrap() > 500_000.0);
    let mut naive = initial.clone();
    let mut heights = vec![250.3f32; ROWS as usize];
    for (k, h) in [311.7f32, 199.9, 1234.56, 77.7, 402.1, 250.9, 13.3, 999.99].into_iter().enumerate() {
        for h in [h, 250.3] {
            let at = 2 + k;
            let dy = h - heights[at];
            heights[at] = h;
            for y in &mut naive[at + 1..] {
                *y += dy;
            }
            d.edit(rows[at], |s| s.box_style.height = px(h));
            assert!(d.tree.layout(&mut FixedTextMeasurer).incremental);
        }
    }
    d.check("after height edits");
    let inserted = d.tree.insert(list, Some(rows[1]), NewBox::element(DomNodeKey(9), "div", Arc::new(row(17.1)))).unwrap();
    d.check("row inserted");
    d.tree.remove(inserted).unwrap();
    d.check("row removed");
    let fin = tops(&d.tree);
    assert_eq!(fin.iter().map(|y| y.to_bits()).collect::<Vec<_>>(), initial.iter().map(|y| y.to_bits()).collect::<Vec<_>>(),
        "edits that cancel out leave every row exactly where a full layout puts it");
    let drift = naive.iter().zip(&fin).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(drift > 0.0, "shifting rows by f32 deltas drifts ({drift} px), the case this guards");
}

#[test]
fn resize_observations_follow_size_changes() {
    let mut d = Doc::new(300.0, 300.0);
    let mut s = style(Display::Block);
    s.box_style.width = px(100.0);
    let watched = d.add(d.root, 2, s);
    d.text(watched, 3, "watched");
    let other = d.add(d.root, 4, style(Display::Block));
    d.tree.set_observe_resize(watched, true).unwrap();
    d.check("initial");
    assert_eq!(d.tree.take_resized(), [watched], "first observation");
    assert_eq!(d.tree.resize_boxes(watched).unwrap().border_box.width, 100.0);
    d.edit(other, |s| s.box_style.height = px(30.0));
    d.check("sibling grows");
    assert!(d.tree.take_resized().is_empty(), "moving is not resizing");
    d.edit(watched, |s| s.box_style.width = px(140.0));
    d.check("watched widens");
    assert_eq!(d.tree.take_resized(), [watched]);
    d.edit(watched, |s| s.box_style.display = Display::None);
    d.check("watched hidden");
    assert_eq!(d.tree.take_resized(), [watched], "disappearing reports zero sizes");
    assert!(d.tree.box_rect(watched).is_none());
}

#[test]
fn randomized_edits_match_full_layouts() {
    let mut d = Doc::new(357.3, 560.0);
    let body = d.add(d.root, 2, style(Display::Block));
    let mut cards = Vec::new();
    for k in 0..24u32 {
        let base = 100 + 20 * k;
        let mut s = style(if k % 3 == 0 { Display::FlowRoot } else { Display::Block });
        s.box_style.margin.bottom = px(1.7);
        s.box_style.padding.left = LengthPercentage::Px(4.3);
        if k % 5 == 0 { Arc::make_mut(&mut s.inherited).direction = Direction::Rtl }
        if k % 7 == 0 { s.box_style.float = Float::Left; s.box_style.width = px(60.0) }
        let card = d.add(body, base, s);
        let title = d.add(card, base + 1, style(Display::Block));
        d.text(title, base + 2, "A long heading with words");
        let flex = d.add(card, base + 3, style(Display::Flex));
        let left = d.add(flex, base + 4, style(Display::Block));
        d.text(left, base + 5, "left");
        let right = d.add(flex, base + 6, style(Display::Block));
        d.text(right, base + 7, "right side");
        cards.push(card);
    }
    d.check("initial");
    let mut seed = 0x2545_f491u32;
    let mut rand = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut next_key = 2000;
    for step in 0..40 {
        let card = cards[rand() as usize % cards.len()];
        match rand() % 5 {
            0 => { d.edit(card, |s| s.box_style.margin.bottom = px((rand() % 40) as f32 * 0.7)); }
            1 => {
                let words = d.tree.children(card).next().and_then(|t| d.tree.children(t).next()).unwrap();
                d.tree.set_text(words, ["short", "a much longer heading that wraps", "mid size words"][rand() as usize % 3]).unwrap();
            }
            2 => {
                let fresh = d.tree.insert(body, Some(card), NewBox::element(DomNodeKey(next_key), "div", Arc::new(style(Display::Block)))).unwrap();
                d.text(fresh, next_key + 1, "inserted");
                next_key += 2;
            }
            3 => {
                let target = cards[rand() as usize % cards.len()];
                if target != card { d.tree.reparent(card, body, Some(target)).unwrap() }
            }
            _ => { d.edit(card, |s| s.box_style.padding.left = LengthPercentage::Px((rand() % 9) as f32 * 1.1)); }
        }
        d.check(&format!("step {step}"));
    }
}

fn card_list(d: &mut Doc, display: Display, count: u32) -> (LayoutBoxId, Vec<LayoutBoxId>) {
    let list = d.add(d.root, 2, style(Display::Block));
    let mut cards = Vec::new();
    for k in 0..count {
        let mut s = style(display);
        s.box_style.padding.top = LengthPercentage::Px(1.5);
        let card = d.add(list, 100 + 10 * k, s);
        let title = d.add(card, 101 + 10 * k, style(Display::Block));
        d.text(title, 102 + 10 * k, "title");
        let body = d.add(card, 103 + 10 * k, style(Display::Block));
        d.text(body, 104 + 10 * k, "body text");
        cards.push(card);
    }
    (list, cards)
}

#[test]
fn growing_one_card_of_200_lays_out_only_its_path() {
    for display in [Display::FlowRoot, Display::Block] {
        let mut d = Doc::new(300.0, 300.0);
        let (list, cards) = card_list(&mut d, display, 200);
        let full = d.check("initial");
        assert_eq!((full.full_layouts, full.boxes_laid_out, full.boxes_projected), (1, 602, 1002), "{display:?}: {full:?}");
        d.edit(cards[0], |s| s.box_style.padding.top = LengthPercentage::Px(9.25));
        let pass = d.check("first card grows");
        // The root, the list, the card and its two blocks; 199 cards move unchanged.
        assert!(pass.incremental && pass.full_layouts == 0 && pass.boxes_laid_out <= 5 && pass.reused_subtrees >= 199, "{display:?}: {pass:?}");
        assert_eq!(pass.boxes_projected, 1, "{display:?}: only the card's own input is rebuilt");
        let last = d.tree.children(cards[199]).nth(1).and_then(|b| d.tree.children(b).next()).unwrap();
        d.tree.set_text(last, "a longer body text that wraps onto several lines of the card").unwrap();
        let pass = d.check("last card's text grows");
        assert!(pass.boxes_laid_out <= 5 && pass.boxes_projected == 1 && pass.reused_subtrees >= 199, "{display:?}: {pass:?}");
        let fresh = d.tree.insert(list, Some(cards[100]), NewBox::element(DomNodeKey(5000), "div", Arc::new(style(display)))).unwrap();
        d.text(fresh, 5001, "inserted");
        let pass = d.check("card inserted mid-list");
        assert!(pass.boxes_laid_out <= 3 && pass.boxes_projected == 3 && pass.reused_subtrees >= 200, "{display:?}: {pass:?}");
        d.tree.remove(cards[50]).unwrap();
        let pass = d.check("card removed");
        assert!(pass.boxes_laid_out <= 2 && pass.boxes_projected == 1 && pass.reused_subtrees >= 199, "{display:?}: {pass:?}");
        d.tree.set_viewport(Size::new(280.0, 300.0));
        let pass = d.check("narrower viewport");
        assert_eq!((pass.full_layouts, pass.boxes_laid_out, pass.boxes_projected), (1, 600, 0), "{display:?}: {pass:?}");
        assert_eq!(d.tree.memory().input_nodes, d.tree.memory().live_boxes, "the kept input holds each box once");
    }
}

#[test]
fn out_of_flow_edits_lay_out_no_in_flow_sibling() {
    let mut d = Doc::new(400.0, 400.0);
    let mut cb = style(Display::Block);
    cb.box_style.position = Position::Relative;
    let body = d.add(d.root, 2, cb);
    for k in 0..50u32 {
        let mut s = style(if k % 2 == 0 { Display::Block } else { Display::FlowRoot });
        s.box_style.margin.bottom = px(3.3);
        let card = d.add(body, 100 + 2 * k, s);
        d.text(card, 101 + 2 * k, "card text that wraps");
    }
    let overlay = |position: Position| {
        let mut o = style(Display::Block);
        o.box_style.position = position;
        (o.box_style.width, o.box_style.height) = (px(120.0), px(40.0));
        (o.box_style.pos_mut().inset.top, o.box_style.pos_mut().inset.left) = (px(10.0), px(20.0));
        o
    };
    let abs = d.add(body, 9, overlay(Position::Absolute));
    d.text(abs, 10, "menu");
    let fixed = d.add(body, 11, overlay(Position::Fixed));
    d.text(fixed, 12, "toast");
    let mut auto = style(Display::Block);
    auto.box_style.position = Position::Absolute;
    let auto = d.add(body, 13, auto);
    d.text(auto, 14, "static place");
    d.check("initial");
    for (what, id) in [("absolute", abs), ("fixed", fixed), ("statically placed", auto)] {
        d.edit(id, |s| s.box_style.height = px(80.0));
        let pass = d.check(&format!("{what} box grows"));
        // The root and the containing block lay out again and place the three
        // overlays; every in-flow child is copied.
        assert!(pass.in_flow_boxes_laid_out <= 2 && pass.boxes_laid_out <= 5 && pass.reused_subtrees >= 50, "{what}: {pass:?}");
        d.edit(id, |s| s.box_style.pos_mut().inset.left = px(30.0));
        let pass = d.check(&format!("{what} box moves"));
        assert!(pass.in_flow_boxes_laid_out <= 2 && pass.boxes_laid_out <= 5, "{what}: {pass:?}");
    }
    let first = d.tree.children(body).next().unwrap();
    d.edit(first, |s| s.box_style.height = px(77.0));
    d.check("in-flow content moves the static place");

    // Anchored boxes read other boxes' places: those lay out wider, and stay exact.
    let mut d = Doc::new(400.0, 400.0);
    let body = d.add(d.root, 2, style(Display::Block));
    for k in 0..10u32 {
        let card = d.add(body, 100 + 2 * k, style(Display::Block));
        d.text(card, 101 + 2 * k, "card");
    }
    let mut anchor = style(Display::Block);
    (anchor.box_style.width, anchor.box_style.height) = (px(50.0), px(20.0));
    extra(&mut anchor, PropId::AnchorName, "--a");
    let anchor = d.add(body, 3, anchor);
    let mut tip = style(Display::Block);
    tip.box_style.position = Position::Absolute;
    extra(&mut tip, PropId::PositionAnchor, "--a");
    extra(&mut tip, PropId::PositionArea, "bottom center");
    let tip = d.add(body, 4, tip);
    d.text(tip, 5, "tip");
    d.check("initial anchors");
    d.edit(anchor, |s| s.box_style.height = px(64.0));
    d.check("the anchor of a tip grows");
    d.edit(tip, |s| s.box_style.width = px(90.0));
    d.check("an anchored tip widens");
    let first = d.tree.children(body).next().unwrap();
    d.edit(first, |s| s.box_style.height = px(33.0));
    d.check("in-flow content moves the anchor");
}

#[test]
fn reused_blocks_keep_collapsed_margins_and_follow_their_horizontal_origin() {
    let mut d = Doc::new(320.0, 600.0);
    let mut s = style(Display::Block);
    s.box_style.width = px(211.3);
    s.box_style.padding.left = LengthPercentage::Px(13.37);
    let column = d.add(d.root, 2, s);
    let mut blocks = Vec::new();
    for k in 0..12u32 {
        let base = 100 + 10 * k;
        let mut s = style(Display::Block);
        (s.box_style.margin.top, s.box_style.margin.bottom) = (px(7.1 * (k % 4) as f32), px(if k % 3 == 0 { -4.6 } else { 9.9 }));
        Arc::make_mut(&mut s.inherited).text_align = makepad_web_css::TextAlign::Center;
        let block = d.add(column, base, s);
        let mut inner = style(Display::Block);
        inner.box_style.margin.top = px(11.3);
        let inner = d.add(block, base + 1, inner);
        d.text(inner, base + 2, "centered words that wrap");
        let mut empty = style(Display::Block);
        (empty.box_style.margin.top, empty.box_style.margin.bottom) = (px(5.5), px(12.25));
        d.add(column, base + 3, empty);
        blocks.push(block);
    }
    d.check("initial");
    d.edit(blocks[3], |s| s.box_style.margin.top = px(30.7));
    let pass = d.check("a margin collapsing through its first child grows");
    assert!(pass.reused_subtrees >= 20 && pass.boxes_laid_out <= 5, "{pass:?}");
    d.edit(blocks[5], |s| s.box_style.padding.top = LengthPercentage::Px(2.0));
    d.check("padding stops a margin collapsing through");
    d.edit(column, |s| s.box_style.padding.left = LengthPercentage::Px(17.91));
    let pass = d.check("the column's content moves right at the same width");
    // The full line width is independent of the horizontal origin until
    // a float or exclusion shares the formatting context.
    assert!(pass.boxes_laid_out <= 2 && pass.reused_subtrees >= 2 * 12, "{pass:?}");
    let mut f = style(Display::Block);
    f.box_style.float = Float::Left;
    (f.box_style.width, f.box_style.height) = (px(40.0), px(500.0));
    d.tree.insert(column, Some(blocks[2]), NewBox::element(DomNodeKey(9), "div", Arc::new(f))).unwrap();
    d.check("a float narrows the blocks after it");
    d.edit(blocks[8], |s| s.box_style.margin.bottom = px(1.5));
    d.check("an edit below the float");
}

#[test]
fn randomized_documents_match_full_layouts() {
    for seed in [0x9e37_79b9u32, 0x85eb_ca6b, 0xc2b2_ae35] {
        let mut d = Doc::new(341.7, 520.0);
        let body = d.add(d.root, 2, style(Display::Block));
        let mut cards = Vec::new();
        for k in 0..18u32 {
            let base = 100 + 20 * k;
            let display = [Display::Block, Display::FlowRoot, Display::Block, Display::Flex, Display::Block, Display::Grid][k as usize % 6];
            let mut s = style(display);
            (s.box_style.margin.top, s.box_style.margin.bottom) = (px(2.3 * (k % 3) as f32), px(if k % 4 == 0 { -1.9 } else { 4.4 }));
            if k % 5 == 2 { Arc::make_mut(&mut s.inherited).direction = Direction::Rtl }
            if k == 9 { s.box_style.float = Float::Right; s.box_style.width = px(70.0) }
            if k == 13 { s.box_style.position = Position::Absolute; s.box_style.pos_mut().inset.top = px(12.0) }
            let card = d.add(body, base, s);
            let title = d.add(card, base + 1, style(Display::Block));
            d.text(title, base + 2, "A heading of a few words");
            let inner = d.add(card, base + 3, style(if k % 2 == 0 { Display::Block } else { Display::InlineBlock }));
            d.text(inner, base + 4, "body");
            if k % 3 == 1 { d.add(card, base + 5, style(Display::Block)); }
            cards.push(card);
        }
        d.check("initial");
        let mut state = seed;
        let mut rand = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut next_key = 5000;
        for step in 0..30 {
            let card = cards[rand() as usize % cards.len()];
            let first = d.tree.children(card).next();
            match rand() % 8 {
                0 => { d.edit(card, |s| s.box_style.margin.top = px((rand() % 30) as f32 * 0.9 - 6.0)); }
                1 => {
                    let Some(words) = first.and_then(|t| d.tree.children(t).next()) else { continue };
                    d.tree.set_text(words, ["x", "a heading that now wraps over two lines", "mid words"][rand() as usize % 3]).unwrap();
                }
                2 => {
                    let fresh = d.tree.insert(body, Some(card), NewBox::element(DomNodeKey(next_key), "div", Arc::new(style(Display::Block)))).unwrap();
                    d.text(fresh, next_key + 1, "inserted");
                    next_key += 2;
                }
                3 => {
                    let target = cards[rand() as usize % cards.len()];
                    if target != card { d.tree.reparent(card, body, Some(target)).unwrap() }
                }
                4 => { d.edit(body, |s| s.box_style.padding.left = LengthPercentage::Px((rand() % 7) as f32 * 1.3)); }
                5 => {
                    let Some(first) = first else { continue };
                    d.edit(first, |s| s.box_style.display = if s.box_style.display == Display::None { Display::Block } else { Display::None });
                }
                6 => {
                    let Some(first) = first else { continue };
                    let target = cards[rand() as usize % cards.len()];
                    if target != card { d.tree.reparent(first, target, None).unwrap() }
                }
                _ => { d.edit(card, |s| s.box_style.padding.top = LengthPercentage::Px((rand() % 5) as f32 * 2.1)); }
            }
            d.check(&format!("seed {seed:x}, step {step}"));
        }
    }
}

/// A watch page: a row of a growing primary column, whose comments (a named `inline-size`
/// container) list threads of an avatar beside a growing body, and a sidebar sized by its
/// contents.
struct Watch {
    columns: LayoutBoxId,
    primary: LayoutBoxId,
    comments: LayoutBoxId,
    list: LayoutBoxId,
    sidebar: LayoutBoxId,
    threads: Vec<LayoutBoxId>,
}

const SAID: [&str; 3] = ["great video", "the part at 3:12 explains it well and I watched it twice", "first"];

/// `flex: 1; min-width: 0`.
fn grow(s: &mut ComputedStyle) {
    let limits = s.box_style.limits_mut();
    (limits.flex_grow, limits.flex_basis, limits.min_width) = (1.0, LengthOrAuto::Length(LengthPercentage::Percent(0.0)), px(0.0));
}

/// A thread with keys `key..key + 12`, before `before` in the list.
fn thread(d: &mut Doc, list: LayoutBoxId, before: Option<LayoutBoxId>, key: u32, text: &str) -> LayoutBoxId {
    let mut s = style(Display::Flex);
    (s.box_style.margin.top, s.box_style.margin.bottom) = (px(16.0), px(16.0));
    s.box_style.limits_mut().column_gap = LengthPercentage::Px(16.0);
    let thread = d.tree.insert(list, before, NewBox::element(DomNodeKey(key), "div", Arc::new(s))).unwrap();
    let mut avatar = style(Display::Block);
    (avatar.box_style.width, avatar.box_style.height) = (px(40.0), px(40.0));
    avatar.box_style.limits_mut().flex_shrink = 0.0;
    d.add(thread, key + 1, avatar);
    let mut body = style(Display::Block);
    grow(&mut body);
    let body = d.add(thread, key + 2, body);
    let header = d.add(body, key + 3, style(Display::Block));
    d.text(header, key + 4, "@viewer");
    let said = d.add(body, key + 5, style(Display::Block));
    d.text(said, key + 6, text);
    let mut row = style(Display::Flex);
    row.box_style.limits_mut().column_gap = LengthPercentage::Px(8.0);
    let row = d.add(body, key + 7, row);
    for (k, label) in [(8, "10"), (10, "Reply")] {
        let button = d.add(row, key + k, style(Display::Block));
        d.text(button, key + k + 1, label);
    }
    thread
}

fn watch_page(d: &mut Doc, threads: u32) -> Watch {
    let page = d.add(d.root, 2, style(Display::Block));
    let mut s = style(Display::Flex);
    s.box_style.limits_mut().column_gap = LengthPercentage::Px(24.0);
    (s.box_style.padding.left, s.box_style.padding.right) = (LengthPercentage::Px(24.0), LengthPercentage::Px(24.0));
    let columns = d.add(page, 3, s);
    let mut s = style(Display::Block);
    grow(&mut s);
    let primary = d.add(columns, 4, s);
    let mut s = style(Display::Block);
    s.box_style.height = px(90.0);
    let player = d.add(primary, 5, s);
    // A percentage height makes the stretched primary column lay out again at its final height.
    let mut s = style(Display::Block);
    s.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
    d.add(player, 6, s);
    let mut s = style(Display::Block);
    s.box_style.fx_mut().container_type = ContainerType::InlineSize;
    s.box_style.fx_mut().container_names = vec!["comments".into()];
    let comments = d.add(primary, 7, s);
    let list = d.add(comments, 8, style(Display::Block));
    let threads = (0..threads).map(|k| thread(d, list, None, 1000 + 100 * k, SAID[k as usize % 3])).collect();
    let mut s = style(Display::Block);
    s.box_style.width = px(150.0);
    s.box_style.limits_mut().flex_shrink = 0.0;
    let sidebar = d.add(columns, 20, s);
    for k in 0..4 {
        let item = d.add(sidebar, 30 + 2 * k, style(Display::Block));
        d.text(item, 31 + 2 * k, "recommended video");
    }
    Watch { columns, primary, comments, list, sidebar, threads }
}

#[test]
fn threads_under_row_flex_items_lay_out_only_their_path() {
    let mut d = Doc::new(900.0, 600.0);
    let w = watch_page(&mut d, 60);
    let full = d.check("initial");
    assert!(full.boxes_laid_out >= 60 * 8, "{full:?}");
    // The path, the new thread and the sidebar, the stretched column's part twice; the other
    // threads are copied.
    thread(&mut d, w.list, Some(w.threads[0]), 9000, "a new thread");
    let pass = d.check("thread inserted first");
    assert!(pass.boxes_laid_out <= 64 && pass.reused_subtrees >= 60, "{pass:?}");
    thread(&mut d, w.list, Some(w.threads[30]), 9100, "another new thread");
    let pass = d.check("thread inserted mid-list");
    assert!(pass.boxes_laid_out <= 64 && pass.reused_subtrees >= 61, "{pass:?}");
    thread(&mut d, w.list, None, 9200, "a last thread");
    let pass = d.check("thread appended");
    assert!(pass.boxes_laid_out <= 64 && pass.reused_subtrees >= 62, "{pass:?}");
    let said = d.tree.children(w.threads[12]).nth(1).and_then(|b| d.tree.children(b).nth(1)).and_then(|p| d.tree.children(p).next()).unwrap();
    d.tree.set_text(said, "an edited comment that is a good deal longer than it was").unwrap();
    let pass = d.check("a comment grows");
    assert!(pass.boxes_laid_out <= 64 && pass.reused_subtrees >= 62, "{pass:?}");
    d.tree.remove(w.threads[40]).unwrap();
    let pass = d.check("thread removed");
    assert!(pass.boxes_laid_out <= 40 && pass.reused_subtrees >= 62, "{pass:?}");
    // The sidebar outgrows the column, which stretches: the list of threads keeps its
    // constraints and is copied whole, as it is under a renamed comments container.
    d.edit(w.sidebar, |s| s.box_style.height = px(9000.0));
    let pass = d.check("the sidebar outgrows the primary column");
    assert!(pass.boxes_laid_out <= 40 && pass.reused_subtrees >= 1, "{pass:?}");
    d.edit(w.comments, |s| s.box_style.fx_mut().container_names = vec!["thread-list".into()]);
    let pass = d.check("the comments container is renamed");
    assert!(pass.boxes_laid_out <= 40 && pass.reused_subtrees >= 1, "{pass:?}");
    // The automatic minimum needs the full boxes for measurement. Placement
    // can still copy the comments when the resulting width is unchanged.
    d.edit(w.primary, |s| s.box_style.limits_mut().min_width = LengthOrAuto::Auto);
    let pass = d.check("the primary column's minimum follows its contents");
    let cache = &d.tree.out.as_ref().unwrap().cache;
    assert!(!cache.reused(LayoutNodeId(4)) && cache.reused(LayoutNodeId(7)), "{pass:?}");
    assert!(pass.boxes_laid_out <= 40 && pass.full_layouts == 0, "{pass:?}");
    d.edit(w.columns, |s| s.box_style.padding.left = LengthPercentage::Px(40.0));
    d.check("narrower columns");
    assert!(!d.tree.out.as_ref().unwrap().cache.reused(LayoutNodeId(7)));
    let mut wide = style(Display::Block);
    wide.box_style.width = px(980.0);
    d.add(w.primary, 9300, wide);
    d.check("new content raises the automatic minimum");
    assert_eq!(d.tree.resize_boxes(w.comments).unwrap().border_box.width, 980.0);
}

#[test]
fn randomized_watch_pages_match_full_layouts() {
    for seed in [0x68e3_1da4u32, 0xb529_7a4d] {
        let mut d = Doc::new(820.0, 600.0);
        let mut w = watch_page(&mut d, 16);
        d.check("initial");
        let mut state = seed;
        let mut rand = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut next_key = 9000;
        for step in 0..40 {
            let t = w.threads[rand() as usize % w.threads.len()];
            let [avatar, body] = d.tree.children(t).take(2).collect::<Vec<_>>()[..] else { panic!() };
            let said = d.tree.children(body).nth(1).unwrap();
            match rand() % 12 {
                0 => {
                    let words = d.tree.children(said).next().unwrap();
                    d.tree.set_text(words, SAID[rand() as usize % 3]).unwrap();
                }
                1 => {
                    w.threads.push(thread(&mut d, w.list, Some(t), next_key, "inserted"));
                    next_key += 100;
                }
                2 if w.threads.len() > 4 => {
                    d.tree.remove(t).unwrap();
                    w.threads.retain(|&x| x != t);
                }
                3 => {
                    let target = w.threads[rand() as usize % w.threads.len()];
                    if target != t { d.tree.reparent(t, w.list, Some(target)).unwrap() }
                }
                4 => { d.edit(avatar, |s| s.box_style.width = px([24.0, 40.0, 56.0][rand() as usize % 3])); }
                5 => { d.edit(w.sidebar, |s| s.box_style.height = if s.box_style.height == LengthOrAuto::Auto { px(5000.0) } else { LengthOrAuto::Auto }); }
                6 => {
                    d.edit(w.comments, |s| {
                        let fx = s.box_style.fx_mut();
                        fx.container_type = if fx.container_type == ContainerType::InlineSize { ContainerType::Normal } else { ContainerType::InlineSize };
                        fx.container_names = if fx.container_names.is_empty() { vec!["comments".into()] } else { Vec::new() };
                    });
                }
                7 => { d.edit(w.columns, |s| s.box_style.padding.left = LengthPercentage::Px((rand() % 5) as f32 * 6.1)); }
                8 => {
                    d.edit(t, |s| s.box_style.flex_direction = if s.box_style.flex_direction.is_row() { FlexDirection::Column } else { FlexDirection::Row });
                }
                9 => {
                    d.edit(body, |s| {
                        let inherited = Arc::make_mut(&mut s.inherited);
                        inherited.visibility = if inherited.visibility == Visibility::Collapse { Visibility::Visible } else { Visibility::Collapse };
                    });
                }
                10 => {
                    d.edit(w.primary, |s| {
                        let limits = s.box_style.limits_mut();
                        limits.min_width = if limits.min_width == LengthOrAuto::Auto { px(0.0) } else { LengthOrAuto::Auto };
                    });
                }
                _ => { d.edit(said, |s| s.box_style.misc_mut().line_clamp = if s.box_style.misc.line_clamp.is_some() { None } else { Some(1) }); }
            }
            d.check(&format!("seed {seed:x}, step {step}"));
        }
    }
}
