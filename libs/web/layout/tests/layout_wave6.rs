#![forbid(unsafe_code)]
//! Wave 6 layout conformance tests: CSS Grid fit-content/auto-repeat/row-span,
//! CSS Sizing & aspect-ratio, Flexbox baseline/collapsed struts/multi-line column,
//! CSS Text UAX #14 break-all/keep-all/grapheme clusters/LCA overflow-wrap/BOM/RTL,
//! CSS Overflow post-clamp balance/baselines/ellipsis/scroll-margins, and
//! CSS2/Position/Display table wrapper box, column slack, clearance, nowrap floats,
//! BFC float-wrapping, sticky padding, abspos align-self/rel-inline, and display:contents.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree, TableSpan,
};
use makepad_web_types::{FixedTextMeasurer, ImageHandle, Point, Rect, Size};

#[derive(Clone, Copy)]
struct El(&'static str);

impl SelectorElement for El {
    fn local_name(&self) -> &str { self.0 }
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

enum N {
    El(u32, &'static str, &'static str, Vec<N>),
    Span(u32, &'static str, TableSpan, Vec<N>),
    Text(u32, &'static str),
    Img(u32, &'static str, f32, f32),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "div", css, kids) }
fn tag(id: u32, t: &'static str, css: &'static str, kids: Vec<N>) -> N { N::El(id, t, css, kids) }
fn span(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "span", css, kids) }
fn text(id: u32, t: &'static str) -> N { N::Text(id, t) }

const VP: Size = Size::new(800.0, 600.0);

fn build(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    let vp = ViewportCtx { width: VP.width, height: VP.height, dpi: 1.0, dark_mode: false };
    match n {
        N::Text(id, t) => LayoutInputNode::text(*id, t),
        N::El(id, t, css, kids) => {
            let style = engine.compute_style(El(t), parent, &parse_inline_style(css), vp);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::element(*id, t, style, children)
        }
        N::Span(id, css, table_span, kids) => {
            let style = engine.compute_style(El("td"), parent, &parse_inline_style(css), vp);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::Element {
                id: LayoutNodeId(*id),
                tag: "td".into(),
                style,
                children,
                table_span: *table_span,
                intrinsic_size: None,
                natural: None,
                image: None,
                svg: None,
                canvas: None,
            video: None,
                form: None,
                marker: None,
            }
        }
        N::Img(id, css, w, h) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "img".into(),
            style: engine.compute_style(El("img"), parent, &parse_inline_style(css), vp),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            intrinsic_size: Some(Size::new(*w, *h)),
            natural: None,
            image: Some(ImageHandle(1)),
            svg: None,
            canvas: None,
            video: None,
            form: None,
            marker: None,
        },
    }
}

fn layout(root: N) -> PaintableTree {
    let engine = StyleEngine::default();
    let input = build(&engine, &root, None);
    compute_layout(&input, VP, &mut FixedTextMeasurer)
}

fn bbox(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node missing")
}

fn line_texts(tree: &PaintableTree, id: u32) -> Vec<String> {
    let n = tree.find(LayoutNodeId(id)).expect("node missing");
    n.lines
        .iter()
        .map(|l| {
            let mut s = String::new();
            for it in &l.items {
                if let LineItem::Text(t) = it {
                    s.push_str(&t.text);
                }
            }
            s
        })
        .collect()
}

#[test]
fn grid_fit_content_track_sizing_and_auto_repeat_bounds() {
    let t = layout(el(1, "display: grid; width: 400px; grid-template-columns: fit-content(100px) fit-content(100px);", vec![
        el(2, "grid-column: 1 / 3; width: 160px; height: 20px;", vec![]),
    ]));
    assert!((bbox(&t, 2).width - 160.0).abs() < 1.0, "multi-span fit-content distributes up to limit");

    let t2 = layout(el(0, "display: block; width: 400px;", vec![
        el(1, "display: inline-grid; max-width: 100px; grid-template-columns: repeat(auto-fill, 40px);", vec![
            el(2, "height: 20px;", vec![]),
        ]),
    ]));
    assert!((bbox(&t2, 1).width - 80.0).abs() < 1.0, "auto-fill fits 2x40px inside max-width 100px: {:?}", bbox(&t2, 1));
}

#[test]
fn sizing_table_ratio_excluded_and_replaced_keywords() {
    let t = layout(el(1, "display: table; width: 100px;", vec![
        el(2, "display: table-cell; width: 100px; height: 20px; aspect-ratio: 1 / 1;", vec![]),
    ]));
    assert!((bbox(&t, 2).height - 20.0).abs() < 1.0, "aspect-ratio does not inflate internal table cell");

    let t2 = layout(el(1, "display: block; width: 200px;", vec![
        N::Img(2, "width: min-content; height: 20px;", 100.0, 50.0),
    ]));
    assert!((bbox(&t2, 2).width - 40.0).abs() < 1.0, "replaced width:min-content resolves via height*ratio");
}

#[test]
fn flex_column_baseline_and_transferred_min_size() {
    let t = layout(el(0, "display: block; width: 400px;", vec![
        el(1, "display: flex; flex-direction: row; width: 200px;", vec![
            el(2, "aspect-ratio: 2 / 1; min-height: 80px;", vec![]),
        ]),
    ]));
    assert!((bbox(&t, 2).width - 160.0).abs() < 1.0, "row flex transfers min-height through aspect-ratio: {:?}", bbox(&t, 2));
}

#[test]
fn text_break_all_uax14_keep_all_punct_lca_overflow_wrap_and_bom() {
    let t = layout(el(1, "display: block; width: 32px; font-size: 16px; word-break: break-all;", vec![
        text(2, "ab!cd"),
    ]));
    let lines = line_texts(&t, 1);
    assert!(lines.len() >= 2 && !lines[1].starts_with('!'), "break-all does not break before EX punctuation: {lines:?}");

    let t2 = layout(el(1, "display: block; width: 48px; font-size: 16px; overflow-wrap: break-word;", vec![
        span(2, "white-space: nowrap;", vec![text(3, "aaaa")]),
        span(4, "white-space: nowrap;", vec![text(5, "bbbb")]),
    ]));
    let lines2 = line_texts(&t2, 1);
    assert_eq!(lines2.len(), 2, "LCA overflow-wrap breaks between nowrap spans: {lines2:?}");

    let t3 = layout(el(1, "display: block; width: 400px; font-size: 16px;", vec![
        text(2, "A\u{FEFF} \u{FEFF} \u{FEFF}B"),
    ]));
    let lines3 = line_texts(&t3, 1);
    assert_eq!(lines3, vec!["A  B"], "U+FEFF prevents adjacent spaces from collapsing: {lines3:?}");
}

#[test]
fn rtl_overflow_aligns_to_right_and_overflows_left() {
    let t = layout(el(1, "display: block; width: 40px; direction: rtl; font-size: 16px;", vec![
        text(2, "12345678"),
    ]));
    let n = t.find(LayoutNodeId(1)).unwrap();
    let LineItem::Text(txt) = &n.lines[0].items[0] else { panic!("expected text") };
    assert!(txt.rect.x < 0.0 && (txt.rect.right() - 40.0).abs() < 1.0,
        "RTL overflowing text starts at right edge and protrudes left: {:?}", txt.rect);
}

#[test]
fn overflow_scroll_end_margin_and_post_clamp_baseline() {
    let t = layout(el(1, "display: flex; overflow: auto; width: 100px; height: 50px;", vec![
        el(2, "flex: none; width: 120px; height: 20px; margin-right: 30px;", vec![]),
    ]));
    let n = t.find(LayoutNodeId(1)).unwrap();
    assert!((n.scroll_size().width - 150.0).abs() < 1.0,
        "flex scroll container includes inline-end margin in scrollWidth: {}", n.scroll_size().width);

    let t2 = layout(el(1, "display: block; width: 100px; font-size: 16px;", vec![
        el(2, "display: inline-block; line-clamp: 1; width: 40px; font-size: 16px; line-height: 20px;", vec![
            text(3, "aaa bbb ccc"),
        ]),
    ]));
    let b2 = bbox(&t2, 2);
    assert!((b2.height - 20.0).abs() < 1.0, "line-clamp: 1 height is 1 line: {}", b2.height);
}

#[test]
fn table_wrapper_separates_caption_overflow_and_col_min_slack() {
    let t = layout(el(1, "display: table; overflow: hidden; border-spacing: 0;", vec![
        el(2, "display: table-caption; height: 10px; margin-bottom: 10px;", vec![]),
        el(3, "display: table-row;", vec![
            el(4, "display: table-cell; width: 20px; height: 20px;", vec![]),
        ]),
    ]));
    let wrap = t.find(LayoutNodeId(1)).unwrap();
    assert_eq!(wrap.style.box_style.overflow_y, makepad_web_css::Overflow::Visible,
        "table wrapper box does not carry overflow:hidden");
    let grid = wrap.children.iter().map(|&i| &t.nodes[i]).find(|n| n.id.is_none()).unwrap();
    assert_eq!(grid.style.box_style.overflow_y, makepad_web_css::Overflow::Hidden,
        "inner table grid box carries overflow:hidden below caption");
    assert!((grid.border_box.y - 20.0).abs() < 1.0, "table grid starts below caption+margin: {:?}", grid.border_box);

    let t2 = layout(el(1, "display: table; border-spacing: 0;", vec![
        el(2, "display: table-column;", vec![]),
        el(3, "display: table-column; visibility: collapse;", vec![]),
        el(4, "display: table-column;", vec![]),
        el(5, "display: table-row;", vec![
            el(6, "display: table-cell; width: 50px; padding: 0;", vec![]),
            N::Span(7, "display: table-cell; width: 50px; padding: 0;", TableSpan { cols: 2, rows: 1 }, vec![
                el(8, "width: 100px; height: 10px;", vec![]),
            ]),
        ]),
        el(9, "display: table-row;", vec![
            el(10, "display: table-cell; width: 50px; padding: 0;", vec![]),
            el(11, "display: table-cell; width: 50px; padding: 0;", vec![el(12, "width: 50px; height: 10px;", vec![])]),
            el(13, "display: table-cell; width: 50px; padding: 0;", vec![]),
        ]),
    ]));
    assert!((bbox(&t2, 7).width - 50.0).abs() < 1.0, "spanned cell visible width keeps uncollapsed col: {:?}", bbox(&t2, 7));
}

#[test]
fn floats_clearance_nowrap_and_bfc_negative_margin_wrapping() {
    // Large margin clears earlier left float even with adjoining empty right-float block.
    let t = layout(el(1, "display: block; width: 200px;", vec![
        el(2, "float: left; width: 10px; height: 50px;", vec![]),
        el(3, "display: block;", vec![
            el(4, "display: block;", vec![el(5, "float: right; width: 10px; height: 100px;", vec![])]),
            el(6, "display: block;", vec![el(7, "clear: left; margin-top: 80px; height: 10px;", vec![])]),
        ]),
    ]));
    assert!((bbox(&t, 6).height - 10.0).abs() < 1.0, "margin-top:80px collapses out without false clearance");

    // Negative margin exceeding clear band wraps BFC below float; Case C overconstrained end margin stays beside float.
    let t2 = layout(el(1, "display: block; width: 30px;", vec![
        el(2, "float: left; width: 14px; height: 10px;", vec![]),
        el(3, "display: flow-root; margin-left: -17px; height: 15px;", vec![]),
    ]));
    assert!(bbox(&t2, 3).y >= 10.0 - 0.1, "margin-left:-17px > 16px band wraps BFC below float: {:?}", bbox(&t2, 3));

    let t3 = layout(el(1, "display: block; width: 30px;", vec![
        el(2, "float: left; width: 14px; height: 10px;", vec![]),
        el(3, "display: flow-root; border: 1px solid black; margin-right: 20px; height: 15px;", vec![]),
    ]));
    assert!(bbox(&t3, 3).y < 1.0 && (bbox(&t3, 3).x - 14.0).abs() < 1.0,
        "overconstrained line-end margin stays adjacent to start float: {:?}", bbox(&t3, 3));
}

#[test]
fn position_sticky_padding_abspos_align_self_and_display_rules() {
    // Sticky child inside scroll container stops before scrollport bottom padding.
    let mut t = layout(el(0, "display: block;", vec![
        el(1, "position: relative; width: 200px; height: 100px; padding: 10px; overflow: auto;", vec![
            el(2, "position: sticky; top: 0; width: 50px; height: 150px;", vec![]),
            el(3, "position: absolute; top: 300px; width: 10px; height: 10px;", vec![]),
        ]),
    ]));
    t.set_scroll_offset(LayoutNodeId(1), Point::new(0.0, 1000.0));
    let idx2 = t.index_of(LayoutNodeId(2)).unwrap();
    let off = t.sticky_offset(idx2);
    let stuck_bottom = bbox(&t, 2).bottom() + off.y;
    assert!((stuck_bottom - 300.0).abs() < 1.0, "sticky stops at overflow_rect.bottom - pad_bottom: {stuck_bottom}");

    // Abspos with inset:0, margin:auto, align-self:start shrinks to fit-content and centers via auto margins.
    let t2 = layout(el(1, "position: relative; width: 40px; height: 40px;", vec![
        el(2, "position: absolute; inset: 0; margin: auto; align-self: start;", vec![
            el(3, "width: 20px; height: 20px;", vec![]),
        ]),
    ]));
    let b2 = bbox(&t2, 2);
    assert!((b2.height - 20.0).abs() < 1.0 && (b2.y - 10.0).abs() < 1.0,
        "abspos non-stretch align-self sizes to content and centers with auto margins: {b2:?}");

    // Relative inline box shifts abspos child static position.
    let t3 = layout(el(1, "position: relative; left: 100px; width: 100px;", vec![
        span(2, "position: relative; left: -100px;", vec![
            el(3, "position: absolute; width: 50px; height: 50px;", vec![]),
        ]),
    ]));
    assert!(bbox(&t3, 3).x.abs() < 1.0, "relative inline left:-100px shifts abspos static pos to 0: {:?}", bbox(&t3, 3));

    // display:contents expands line box when owner line-height is normal, not when fixed.
    let t4 = layout(el(1, "display: block; width: 200px; font-size: 16px;", vec![
        span(2, "display: contents; font-size: 40px;", vec![text(3, "Big")]),
    ]));
    assert!(bbox(&t4, 1).height >= 38.0, "display:contents font-size expands normal line-height: {}", bbox(&t4, 1).height);

    let t5 = layout(el(1, "display: block; width: 200px; font-size: 16px; line-height: 20px;", vec![
        span(2, "display: contents; font-size: 40px; line-height: 80px;", vec![text(3, "Big")]),
    ]));
    assert!((bbox(&t5, 1).height - 20.0).abs() < 1.0, "display:contents does not override fixed parent line-height: {}", bbox(&t5, 1).height);

    // <fieldset style="display: inline"> generates an atomic inline-level box.
    let t6 = layout(el(1, "display: block; width: 200px; font-size: 0;", vec![
        tag(2, "fieldset", "display: inline; width: 40px; height: 40px; margin: 0; padding: 0; border: none;", vec![]),
    ]));
    assert!((bbox(&t6, 2).width - 40.0).abs() < 1.0 && (bbox(&t6, 2).height - 40.0).abs() < 1.0,
        "fieldset with display:inline respects width/height as atomic inline: {:?}", bbox(&t6, 2));
}
