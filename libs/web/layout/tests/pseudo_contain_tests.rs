#![forbid(unsafe_code)]
//! `::first-line` reaching an inner block, `::first-letter` after a preserved newline,
//! `inside` markers, and top-layer boxes under skipped contents.

use makepad_web_css::{ComputedStyle, Display, PropId, Visibility, WhiteSpace};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem, MarkerInput, PaintableTree};
use makepad_web_types::{Color, FixedTextMeasurer, Size};
use std::sync::Arc;

fn style(display: Display) -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.display = display;
    style
}

fn node(id: u32, style: ComputedStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", style, children)
}

fn text(id: u32, text: &str) -> LayoutInputNode {
    LayoutInputNode::text(id, text)
}

fn layout(children: Vec<LayoutInputNode>) -> PaintableTree {
    let root = node(0, style(Display::Block), children);
    compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer)
}

/// The text runs of every line, with their colours.
fn runs(tree: &PaintableTree) -> Vec<(String, Color)> {
    tree.nodes.iter().flat_map(|n| n.lines.iter().flat_map(|l| &l.items))
        .filter_map(|item| match item { LineItem::Text(t) => Some((t.text.to_string(), t.color)), _ => None })
        .collect()
}

#[test]
fn first_line_reaches_the_first_line_of_an_inner_block() {
    let red = Color::rgb(255, 0, 0);
    let mut line = style(Display::Inline);
    Arc::make_mut(&mut line.inherited).color = red;
    let mut outer = style(Display::Block);
    outer.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(line));
    let empty = node(2, style(Display::Block), vec![]);
    let inner = node(3, style(Display::Block), vec![text(4, "first")]);
    let later = node(5, style(Display::Block), vec![text(6, "second")]);
    let runs = runs(&layout(vec![node(1, outer, vec![empty, inner, later])]));
    let colour = |word| runs.iter().find(|r| r.0 == word).unwrap().1;
    assert_eq!(colour("first"), red);
    assert_ne!(colour("second"), red);
}

#[test]
fn an_inside_marker_is_the_first_inline_content() {
    let item = |id: u32, position: &str| {
        let mut s = style(Display::ListItem);
        let mut ext = s.inherited.ext.as_deref().cloned().unwrap_or_default();
        ext.set_extra(PropId::ListStylePosition, Some(position.into()));
        Arc::make_mut(&mut s.inherited).ext = Some(Arc::new(ext));
        let mut item = node(id, s, vec![text(id + 1, "item")]);
        if let LayoutInputNode::Element { marker, .. } = &mut item {
            *marker = Some(Box::new(MarkerInput { text: "1.".into(), style: None, from_content: false }));
        }
        item
    };
    let inside = layout(vec![item(1, "inside")]);
    assert_eq!(runs(&inside).iter().map(|r| r.0.as_str()).collect::<String>(), "1. item");
    assert!(inside.find(LayoutNodeId(1)).unwrap().marker().is_none());
    let outside = layout(vec![item(1, "outside")]);
    assert_eq!(runs(&outside).iter().map(|r| r.0.as_str()).collect::<String>(), "item");
    assert!(outside.find(LayoutNodeId(1)).unwrap().marker().is_some());

    let mut hebrew = item(1, "inside");
    if let LayoutInputNode::Element { marker, children, .. } = &mut hebrew {
        *marker = Some(Box::new(MarkerInput { text: "א. ".into(), style: None, from_content: true }));
        children[0] = text(2, "ב");
    }
    assert_eq!(runs(&layout(vec![hebrew])).iter().map(|r| r.0.as_str()).collect::<String>(), "א. ב");

    let mut rtl = item(1, "outside");
    if let LayoutInputNode::Element { marker, style, .. } = &mut rtl {
        let style = Arc::make_mut(style);
        Arc::make_mut(&mut style.inherited).direction = makepad_web_css::Direction::Rtl;
        *marker = Some(Box::new(MarkerInput { text: "12. ".into(), style: None, from_content: true }));
    }
    let outside = layout(vec![rtl]);
    assert_eq!(outside.find(LayoutNodeId(1)).unwrap().marker().unwrap().text, " .12");
}

#[test]
fn inline_list_items_share_a_line_and_only_flow_roots_keep_an_outside_marker() {
    let item = |id, display| {
        let mut s = style(Display::ListItem);
        s.box_style.ext.get_or_insert_with(Default::default).display_css = Some(display);
        let mut item = node(id, s, vec![text(id + 1, "item")]);
        if let LayoutInputNode::Element { marker, .. } = &mut item {
            *marker = Some(Box::new(MarkerInput { text: "•".into(), style: None, from_content: false }));
        }
        item
    };
    let tree = layout(vec![text(1, "x"), item(2, "inline list-item"), item(4, "inline flow-root list-item")]);
    let [line] = &*tree.nodes[0].lines else { panic!("expected a single line") };
    let line_text: String = line.items.iter().filter_map(|item| match item {
        LineItem::Text(run) => Some(run.text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(line_text, "x• item");
    let atom = tree.find(LayoutNodeId(4)).unwrap();
    assert!(atom.marker().is_some());
    assert!(atom.border_box.width < tree.nodes[0].border_box.width);
}

#[test]
fn a_top_layer_box_under_skipped_contents_is_hidden() {
    let extra = |s: &mut ComputedStyle, id, value: &str| {
        s.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.into()));
    };
    let visibility = |content_visibility: &[&str]| {
        let mut parent = style(Display::Block);
        for value in content_visibility {
            extra(&mut parent, PropId::ContentVisibility, value);
        }
        let mut top = style(Display::Block);
        extra(&mut top, PropId::Overlay, "auto");
        let tree = layout(vec![node(1, parent, vec![node(2, top, vec![])])]);
        tree.find(LayoutNodeId(2)).unwrap().style.inherited.visibility
    };
    assert_eq!(visibility(&[]), Visibility::Visible);
    assert_eq!(visibility(&["hidden"]), Visibility::Hidden);
    // `auto` skipped for being off screen: the top layer makes it relevant.
    assert_eq!(visibility(&["auto", "hidden"]), Visibility::Visible);
}

#[test]
fn a_preserved_newline_before_the_letter_leaves_no_first_letter() {
    let red = Color::rgb(255, 0, 0);
    let letter_colour = |content: &str| {
        let mut letter = style(Display::Inline);
        Arc::make_mut(&mut letter.inherited).color = red;
        let mut block = style(Display::Block);
        Arc::make_mut(&mut block.inherited).white_space = WhiteSpace::Pre;
        block.box_style.first_letter = Some(Arc::new(letter));
        runs(&layout(vec![node(1, block, vec![text(2, content)])])).iter().any(|r| r.1 == red)
    };
    assert!(letter_colour("  word"));
    assert!(!letter_colour("\n  word"));
}

#[test]
fn a_declared_colour_keeps_off_the_first_line_colour_and_its_opacity_applies() {
    let red = Color::rgb(255, 0, 0);
    let mut line = style(Display::Inline);
    Arc::make_mut(&mut line.inherited).color = red;
    let mut outer = style(Display::Block);
    outer.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(line.clone()));
    let block_colour = outer.inherited.color;
    // A span declaring the block's own colour, and a span inheriting from it.
    let mut declared = style(Display::Inline);
    declared.box_style.inherits_color = false;
    let span = node(3, declared, vec![node(4, style(Display::Inline), vec![text(5, "kept")])]);
    let painted = runs(&layout(vec![node(1, outer.clone(), vec![text(2, "plain "), span])]));
    let colour = |word: &str| painted.iter().find(|r| r.0.trim() == word).unwrap().1;
    assert_eq!(colour("plain"), red);
    assert_eq!(colour("kept"), block_colour);

    line.box_style.fx_mut().opacity = 0.0;
    outer.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(line));
    let faded = runs(&layout(vec![node(1, outer, vec![text(2, "gone")])]));
    assert_eq!(faded[0].1.a, 0);
}
