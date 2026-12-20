#![forbid(unsafe_code)]
//! Wave E2: Arabic joining across inline boundaries. Contextual width queries, edge and
//! isolation barriers, intrinsic sizing under `overflow-wrap`, the logical shaping text that
//! reaches paint beside the visual source text, and lines projected into physical columns.

use makepad_web_css::{
    CalcNode, ComputedStyle, Direction, Display, LengthOrAuto, LengthPercentage, LineClamp, Overflow, OverflowWrap, PropId,
    TextOverflow, VerticalAlign, WhiteSpace, WritingMode,
};
use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId, LineItem, MarkerInput, PaintableTree, TextFragment};
use makepad_web_types::{BorderStyle, Color, FixedTextMeasurer, FontMetrics, FontSpec, Size, TextMeasurer};
use std::collections::HashMap;
use std::sync::Arc;

const ZWJ: char = '\u{200D}';

#[path = "wave_e2/pass5.rs"]
mod pass5;
#[path = "wave_e2/pass6.rs"]
mod pass6;
#[path = "wave_e2/pass8.rs"]
mod pass8;
#[path = "wave_e2/pass9.rs"]
mod pass9;
#[path = "wave_e2/pass10.rs"]
mod pass10;

/// Advances by joining form at 10px: an Arabic letter is 10 isolated, 8 final, 4 initial
/// and 5 medial; a lam joined to an alef (across transparent scalars only) is a 7 isolated or 3 final
/// ligature and the alef adds nothing; joiners and marks take none; anything else 6.
/// Every query is recorded, with its width, the way the runtime's measurement cache keys it.
#[derive(Default)]
struct Shaper {
    queries: Vec<String>,
    cache: HashMap<(String, String), f32>,
}

impl TextMeasurer for Shaper {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        FixedTextMeasurer.font_metrics(font)
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        let mut width = 0.0;
        let alef = |c: char| matches!(c, '\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0627}');
        let mut ligated = false;
        TextFragment::visit_arabic_joins(text, |i, c, before, after| {
            width += match c {
                '\u{200C}' | ZWJ | '\u{064B}'..='\u{065F}' => 0.0,
                _ if alef(c) && std::mem::take(&mut ligated) => 0.0,
                '\u{0644}' if after && text[i + 2..].chars().find(|&c| !TextFragment::joins_transparently(c)).is_some_and(alef) => {
                    ligated = true;
                    [7.0, 3.0][usize::from(before)]
                }
                '\u{0620}'..='\u{064A}' => [10.0, 4.0, 8.0, 5.0][usize::from(before) * 2 + usize::from(after)],
                _ => 6.0,
            };
        });
        let width = width * font.size_px / 10.0;
        self.queries.push(text.to_owned());
        self.cache.insert((format!("{font:?}"), text.to_owned()), width);
        width
    }
}

/// Answers only from a recorded cache: a query the fresh layout never made panics.
struct Replay(HashMap<(String, String), f32>);

impl TextMeasurer for Replay {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        FixedTextMeasurer.font_metrics(font)
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        *self.0.get(&(format!("{font:?}"), text.to_owned())).unwrap_or_else(|| panic!("unrecorded query {text:?}"))
    }
}

fn style(display: Display) -> ComputedStyle {
    let mut s = ComputedStyle::default();
    s.box_style.display = display;
    Arc::make_mut(&mut s.inherited).font_size = 10.0;
    s
}

fn block(width: f32) -> ComputedStyle {
    let mut s = style(Display::Block);
    s.box_style.width = LengthOrAuto::px(width);
    s
}

fn extra(s: &mut ComputedStyle, prop: PropId, value: &str) {
    s.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value.into()));
}

fn inherit(s: &mut ComputedStyle, prop: PropId, value: &str) {
    let ext = Arc::make_mut(&mut s.inherited).ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(prop, Some(value.into()));
}

fn layout(root: &Node, measurer: &mut dyn TextMeasurer) -> PaintableTree {
    compute_layout(root, Size::new(800.0, 600.0), measurer)
}

type Run = (String, Option<String>, f32);

fn run(t: &TextFragment) -> Run {
    (t.text.clone(), t.shaping_text.as_deref().map(str::to_owned), t.rect.width)
}

/// The text runs of each line of the root block, in paint (visual) order.
fn lines(tree: &PaintableTree) -> Vec<Vec<Run>> {
    tree.nodes[0].lines.iter().map(|l| l.items.iter().filter_map(|i| match i {
        LineItem::Text(t) => Some(run(t)),
        _ => None,
    }).collect()).collect()
}

/// Every text run of the tree, by the text node it comes from.
fn by_node(tree: &PaintableTree) -> HashMap<u32, Run> {
    tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) => t.node.map(|id| (id.0, run(t))),
        _ => None,
    }).collect()
}

fn r(text: &str, shaping: Option<&str>, width: f32) -> Run {
    (text.to_owned(), shaping.map(str::to_owned), width)
}

#[test]
fn joining_queries_survive_spans_soft_wraps_and_cache_replay() {
    let beh = "\u{0628}";
    let root = Node::element(1, "p", block(400.0), vec![
        Node::text(2, beh),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, beh)]),
        Node::text(5, &format!("{beh} {beh}")),
    ]);
    let mut shaper = Shaper::default();
    let tree = layout(&root, &mut shaper);
    for query in [beh, "\u{0628}\u{200D}", "\u{200D}\u{0628}\u{200D}", "\u{200D}\u{0628}"] {
        assert!(shaper.queries.iter().any(|q| q == query), "query {query:?} in {:?}", shaper.queries);
    }
    // Right to left: the isolated beh, the space, then final, medial, initial.
    assert_eq!(lines(&tree), [vec![r(beh, None, 10.0), r(" ", None, 6.0), r(beh, Some("\u{200D}\u{0628}"), 8.0),
        r(beh, Some("\u{200D}\u{0628}\u{200D}"), 5.0), r(beh, Some("\u{0628}\u{200D}"), 4.0)]],
        "source text keeps the authored scalars; the shaping text carries the joins");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "a cache replay equals the fresh layout");

    // `line-break: anywhere` wraps every letter, and each keeps its joined form.
    let mut narrow = block(6.0);
    inherit(&mut narrow, PropId::LineBreak, "anywhere");
    let root = Node::element(1, "p", narrow, vec![Node::text(2, "\u{0628}\u{0628}\u{0628}")]);
    let mut shaper = Shaper::default();
    let tree = layout(&root, &mut shaper);
    assert_eq!(lines(&tree), [[r(beh, Some("\u{0628}\u{200D}"), 4.0)], [r(beh, Some("\u{200D}\u{0628}\u{200D}"), 5.0)],
        [r(beh, Some("\u{200D}\u{0628}"), 8.0)]], "a soft wrap keeps the outside joins");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "replay across soft wraps");
}

/// The shaping text of the three ains of `ع<span>ع</span>ع`: whether the first joins
/// the span's and whether the span's joins the last.
fn ain_joins(span: ComputedStyle) -> (bool, bool) {
    let ain = "\u{0639}";
    let root = Node::element(1, "p", block(400.0), vec![
        Node::text(2, ain),
        Node::element(3, "span", span, vec![Node::text(4, ain)]),
        Node::text(5, ain),
    ]);
    let runs = by_node(&layout(&root, &mut Shaper::default()));
    let shaping = |id| runs[&id].1.clone().unwrap_or_default();
    let (first, middle, last) = (shaping(2), shaping(4), shaping(5));
    let left = first.ends_with(ZWJ);
    let right = last.starts_with(ZWJ);
    assert_eq!((middle.starts_with(ZWJ), middle.ends_with(ZWJ)), (left, right), "both sides of each edge agree");
    (left, right)
}

#[test]
fn joining_respects_each_used_edge_and_bidi_isolation() {
    let span = || style(Display::Inline);
    let with = |f: &dyn Fn(&mut ComputedStyle)| { let mut s = span(); f(&mut s); s };
    let cases: [(&str, ComputedStyle, (bool, bool)); 14] = [
        ("plain", span(), (true, true)),
        ("colour", with(&|s| Arc::make_mut(&mut s.inherited).color = Color::rgb(255, 0, 0)), (true, true)),
        ("font size", with(&|s| Arc::make_mut(&mut s.inherited).font_size = 20.0), (true, true)),
        ("zero edges", with(&|s| { s.box_style.margin.left = LengthOrAuto::px(0.0); s.box_style.padding.right = LengthPercentage::Px(0.0); }), (true, true)),
        ("margin-left", with(&|s| s.box_style.margin.left = LengthOrAuto::px(3.0)), (false, true)),
        ("margin-right", with(&|s| s.box_style.margin.right = LengthOrAuto::px(3.0)), (true, false)),
        ("negative margin", with(&|s| s.box_style.margin.left = LengthOrAuto::px(-3.0)), (false, true)),
        ("padding-right", with(&|s| s.box_style.padding.right = LengthPercentage::Px(2.0)), (true, false)),
        ("border-left", with(&|s| { s.box_style.border_width.left = 1.0; s.box_style.paint_mut().border_style[3] = BorderStyle::Solid; }), (false, true)),
        ("rtl margin-left ends the box", with(&|s| { Arc::make_mut(&mut s.inherited).direction = Direction::Rtl; s.box_style.margin.left = LengthOrAuto::px(3.0); }), (true, false)),
        ("percentage padding at the used width", with(&|s| s.box_style.padding.left = LengthPercentage::Percent(10.0)), (false, true)),
        ("bdi", with(&|s| extra(s, PropId::UnicodeBidi, "isolate")), (false, false)),
        ("dir=auto", with(&|s| extra(s, PropId::UnicodeBidi, "plaintext")), (false, false)),
        ("baseline shift", with(&|s| s.box_style.misc_mut().vertical_align = VerticalAlign::Super), (false, false)),
    ];
    for (name, s, expected) in cases {
        assert_eq!(ain_joins(s), expected, "{name}");
    }

    // Opposite margins that cancel in the pen still separate the two boxes.
    let ain = "\u{0639}";
    let mut right = style(Display::Inline);
    right.box_style.margin.right = LengthOrAuto::px(5.0);
    let mut left = style(Display::Inline);
    left.box_style.margin.left = LengthOrAuto::px(-5.0);
    let root = Node::element(1, "p", block(400.0), vec![Node::text(2, ain),
        Node::element(3, "span", right, vec![Node::text(4, ain)]), Node::element(5, "span", left, vec![Node::text(6, ain)])]);
    let runs = by_node(&layout(&root, &mut Shaper::default()));
    assert_eq!((runs[&2].1.as_deref(), runs[&4].1.as_deref(), runs[&6].1.as_deref()),
        (Some("\u{0639}\u{200D}"), Some("\u{200D}\u{0639}"), None), "cancelling margins");

    // An atomic inline and a hard break separate the letters on either side.
    let mut atomic = style(Display::InlineBlock);
    atomic.box_style.width = LengthOrAuto::px(1.0);
    let root = Node::element(1, "p", block(400.0), vec![Node::text(2, ain), Node::element(3, "i", atomic, vec![]), Node::text(4, ain)]);
    let runs = by_node(&layout(&root, &mut Shaper::default()));
    assert_eq!((runs[&2].1.clone(), runs[&4].2), (None, 10.0), "atomic inline");
    let mut pre = block(400.0);
    Arc::make_mut(&mut pre.inherited).white_space = WhiteSpace::Pre;
    let tree = layout(&Node::element(1, "p", pre, vec![Node::text(2, "\u{0639}\n\u{0639}")]), &mut Shaper::default());
    assert_eq!(lines(&tree), [[r(ain, None, 10.0)], [r(ain, None, 10.0)]], "hard break");

    // A joiner alone in a leading span still gives the next letter its final form.
    let root = Node::element(1, "p", block(400.0), vec![
        Node::element(2, "span", style(Display::Inline), vec![Node::text(3, "\u{200D}")]), Node::text(4, ain)]);
    let runs = by_node(&layout(&root, &mut Shaper::default()));
    assert_eq!((runs[&4].1.as_deref(), runs[&4].2), (Some("\u{200D}\u{0639}"), 8.0), "leading separate-span ZWJ");

    // A scalar-counting measurer keeps its documented widths; paint still gets the joins.
    let root = Node::element(1, "p", block(400.0), vec![Node::text(2, ain),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, ain)]), Node::text(5, ain)]);
    let runs = by_node(&layout(&root, &mut FixedTextMeasurer));
    assert_eq!([2, 4, 5].map(|id| runs[&id].2), [6.0; 3], "fixed measurer widths");
    assert_eq!(runs[&4].1.as_deref(), Some("\u{200D}\u{0639}\u{200D}"), "fixed measurer shaping text");
}

/// `عائلة` is 4 + 8 + 4 + 5 + 8 = 29 joined, against 50 isolated.
const FAMILY: &str = "\u{0639}\u{0627}\u{0626}\u{0644}\u{0629}";

fn family(wrap: OverflowWrap, width: LengthOrAuto) -> PaintableTree {
    let mut s = style(Display::Block);
    s.box_style.width = width;
    Arc::make_mut(&mut s.inherited).overflow_wrap = wrap;
    layout(&Node::element(1, "p", s, vec![Node::text(2, FAMILY)]), &mut Shaper::default())
}

#[test]
fn arabic_anywhere_uses_contextual_min_content_and_break_word_keeps_max_content() {
    let content = |wrap, width| family(wrap, width).nodes[0].content_box.width;
    assert_eq!((content(OverflowWrap::Anywhere, LengthOrAuto::MinContent), content(OverflowWrap::Anywhere, LengthOrAuto::MaxContent)),
        (8.0, 29.0), "anywhere: the widest contextual grapheme, and the joined word");
    assert_eq!((content(OverflowWrap::BreakWord, LengthOrAuto::MinContent), content(OverflowWrap::BreakWord, LengthOrAuto::MaxContent)),
        (29.0, 29.0), "break-word adds no min-content break");
    for wrap in [OverflowWrap::Anywhere, OverflowWrap::BreakWord] {
        let tree = family(wrap, LengthOrAuto::px(13.0));
        assert_eq!(lines(&tree), [
            [r("\u{0627}\u{0639}", Some("\u{0639}\u{0627}"), 12.0)],
            [r("\u{0644}\u{0626}", Some("\u{0626}\u{0644}\u{200D}"), 9.0)],
            [r("\u{0629}", Some("\u{200D}\u{0629}"), 8.0)],
        ], "{wrap:?}: contextual prefixes decide the split");
    }
}

/// Every run with shaping text holds exactly its logical scalars, reversed by cluster.
fn assert_visual_matches_logical(tree: &PaintableTree) {
    for n in &tree.nodes {
        for t in n.lines.iter().flat_map(|l| &l.items).filter_map(|i| match i { LineItem::Text(t) => Some(t), _ => None }) {
            let Some(shaping) = &t.shaping_text else { continue };
            let logical: String = shaping.trim_matches(ZWJ).chars().rev().collect();
            assert_eq!(logical.chars().filter(|&c| c != '\u{064E}').collect::<String>(),
                t.text.chars().filter(|&c| c != '\u{064E}').collect::<String>(), "{t:?}");
        }
    }
}

#[test]
fn rtl_fragments_keep_marks_source_owners_and_ligature_continuations() {
    // Two identical neighbours, a mark and a nonpalindromic tail, across two owners.
    let mut rtl = block(400.0);
    Arc::make_mut(&mut rtl.inherited).direction = Direction::Rtl;
    let root = Node::element(1, "p", rtl.clone(), vec![Node::text(2, "\u{0628}\u{064E}"),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, "\u{0628}\u{062A}")])]);
    let mut shaper = Shaper::default();
    let tree = layout(&root, &mut shaper);
    let text: Vec<_> = tree.nodes[0].lines[0].items.iter().filter_map(|i| match i { LineItem::Text(t) => Some(t), _ => None }).collect();
    assert_eq!(text.iter().map(|t| run(t)).collect::<Vec<_>>(), [
        r("\u{062A}\u{0628}", Some("\u{200D}\u{0628}\u{062A}"), 13.0),
        r("\u{0628}\u{064E}", Some("\u{0628}\u{064E}\u{200D}"), 4.0),
    ], "paint order is visual; copy text is the source scalars; the mark stays with its base");
    assert!(text[0].rect.right() <= text[1].rect.x + 0.01, "the span's run sits left of the block's");
    assert_eq!((text[0].owner, text[1].owner), (tree.index_of(LayoutNodeId(3)).unwrap(), 0), "each run keeps its owner");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "relayout from the cache");

    // A left-to-right override places each base on its own, in IFC visual order.
    let mut bdo = style(Display::Inline);
    extra(&mut bdo, PropId::UnicodeBidi, "bidi-override");
    let root = Node::element(1, "p", block(400.0), vec![Node::element(2, "bdo", bdo, vec![Node::text(3, "\u{0628}\u{062A}")])]);
    let tree = layout(&root, &mut Shaper::default());
    assert_eq!(lines(&tree), [[r("\u{0628}", Some("\u{0628}\u{200D}"), 4.0), r("\u{062A}", Some("\u{200D}\u{062A}"), 8.0)]], "override");

    // A soft hyphen keeps the join across the break; the hyphen is its own run.
    let root = Node::element(1, "p", block(15.0), vec![Node::text(2, "\u{0628}\u{0628}\u{00AD}\u{0628}\u{0628}")]);
    let tree = layout(&root, &mut Shaper::default());
    let arabic = |line: &Vec<Run>| line.iter().find(|r| r.0.starts_with('\u{0628}')).cloned().unwrap();
    let got = lines(&tree);
    assert_eq!((arabic(&got[0]), arabic(&got[1])), (r("\u{0628}\u{0628}", Some("\u{0628}\u{0628}\u{200D}"), 9.0),
        r("\u{0628}\u{0628}", Some("\u{200D}\u{0628}\u{0628}"), 13.0)), "SHY");
    assert!(got[0].iter().any(|r| r.1.is_none() && r.2 == 6.0), "the generated hyphen has no shaping text: {got:?}");

    // A generated ellipsis never inherits a removed letter's joins.
    let mut clip = rtl.clone();
    clip.box_style.width = LengthOrAuto::px(20.0);
    Arc::make_mut(&mut clip.inherited).white_space = WhiteSpace::NoWrap;
    clip.box_style.overflow_x = Overflow::Hidden;
    clip.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    let tree = layout(&Node::element(1, "p", clip, vec![Node::text(2, "\u{0639}\u{062A} \u{0628}\u{062A}")]), &mut Shaper::default());
    let got = lines(&tree);
    assert!(got[0].contains(&r("\u{062A}\u{0639}", Some("\u{0639}\u{062A}"), 12.0)), "the whole first word survives: {got:?}");
    assert!(got[0].iter().any(|r| r.0 == "\u{2026}" && r.1.is_none()), "the ellipsis has its own text: {got:?}");
    assert_visual_matches_logical(&tree);

    // Multicol slicing moves lines whole, with their shaping units.
    let mut cols = block(100.0);
    cols.box_style.height = LengthOrAuto::px(12.0);
    extra(&mut cols, PropId::ColumnCount, "2");
    extra(&mut cols, PropId::ColumnFill, "auto");
    cols.box_style.limits_mut().column_gap = LengthPercentage::Px(0.0);
    cols.box_style.limits_mut().column_gap_normal = false;
    let word = "\u{0639}\u{062A}\u{0639}\u{062A}\u{0639}\u{062A}";
    let tree = layout(&Node::element(1, "div", cols, vec![Node::text(2, &format!("{word} {word}"))]), &mut Shaper::default());
    let shaped: Vec<_> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) if t.shaping_text.is_some() => Some((t.shaping_text.as_deref().unwrap().to_owned(), t.rect.x)),
        _ => None,
    }).collect();
    assert_eq!(shaped.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), [word, word], "one unit per column: {shaped:?}");
    assert!((shaped[0].1 - shaped[1].1).abs() >= 50.0, "the two lines sit in different columns: {shaped:?}");
    assert_visual_matches_logical(&tree);

    // Lam-alef: the intra-node word and the same word across owners make the same single
    // ligature query. Across owners the alef's run, visually first, draws the pair once;
    // the lam's run keeps its source text and half the pair's advance, and inks nothing.
    let (ain, lam, alef, zwnj) = ("\u{0639}", "\u{0644}", "\u{0627}", "\u{200C}");
    let ain_lam_alef = |span: ComputedStyle, texts: [&str; 3], shaper: &mut Shaper| {
        let root = Node::element(1, "p", rtl.clone(), vec![Node::text(2, texts[0]),
            Node::element(3, "span", span, vec![Node::text(4, texts[1])]), Node::text(5, texts[2])]);
        let tree = layout(&root, shaper);
        assert_eq!(layout(&root, &mut Replay(shaper.cache.clone())), tree, "relayout from the cache: {texts:?}");
        tree
    };
    let whole = layout(&Node::element(1, "p", rtl.clone(), vec![Node::text(2, "\u{0639}\u{0644}\u{0627}")]), &mut Shaper::default());
    assert_eq!(lines(&whole), [[r("\u{0627}\u{0644}\u{0639}", Some("\u{0639}\u{0644}\u{0627}"), 7.0)]], "intra-node");
    let mut shaper = Shaper::default();
    let tree = ain_lam_alef(style(Display::Inline), [ain, lam, alef], &mut shaper);
    assert_eq!(lines(&tree), [[r(alef, Some("\u{200D}\u{0644}\u{0627}"), 1.5), r(lam, Some(""), 1.5),
        r(ain, Some("\u{0639}\u{200D}"), 4.0)]], "cross-node: one ligature, an empty continuation");
    assert!(shaper.queries.iter().any(|q| q == "\u{200D}\u{0644}\u{0627}"), "one query measures the pair");
    let nodes = by_node(&tree);
    assert_eq!((nodes[&4].0.as_str(), nodes[&5].0.as_str()), (lam, alef), "both sources stay addressable");
    // The alef owned by the span, the lam by the block: the group holds only the pair, so the
    // block's ain stays its own run and draws itself.
    let tree = layout(&Node::element(1, "p", rtl.clone(), vec![Node::text(2, "\u{0639}\u{0644}"),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, alef)])]), &mut Shaper::default());
    assert_eq!(lines(&tree), [[r(alef, Some("\u{200D}\u{0644}\u{0627}"), 1.5), r(lam, Some(""), 1.5),
        r(ain, Some("\u{0639}\u{200D}"), 4.0)]], "span alef");
    // A ZWNJ, another face and a soft wrap between them each keep two glyphs.
    let tree = ain_lam_alef(style(Display::Inline), [ain, &format!("{lam}{zwnj}"), alef], &mut Shaper::default());
    let got = lines(&tree);
    assert!(got[0].contains(&r(alef, None, 10.0)) && !got[0].iter().any(|r| r.1.as_deref() == Some("")), "ZWNJ: {got:?}");
    let mut face = style(Display::Inline);
    Arc::make_mut(&mut face.inherited).font_family = makepad_web_types::FontSpec::families_from_strs(&["Other"]);
    let tree = ain_lam_alef(face, [ain, lam, alef], &mut Shaper::default());
    assert_eq!(lines(&tree), [[r(alef, Some("\u{200D}\u{0627}"), 8.0), r(lam, Some("\u{200D}\u{0644}\u{200D}"), 5.0),
        r(ain, Some("\u{0639}\u{200D}"), 4.0)]], "different faces");
    // A box that paints as a group, even around the lam's own owner, keeps two glyphs.
    let mut faded = style(Display::Inline);
    faded.box_style.fx_mut().opacity = 0.5;
    let tree = layout(&Node::element(1, "p", rtl.clone(), vec![Node::text(2, ain), Node::element(3, "span", faded,
        vec![Node::element(4, "b", style(Display::Inline), vec![Node::text(5, lam)])]), Node::text(6, alef)]), &mut Shaper::default());
    assert_eq!(lines(&tree), [[r(alef, Some("\u{200D}\u{0627}"), 8.0), r(lam, Some("\u{200D}\u{0644}\u{200D}"), 5.0),
        r(ain, Some("\u{0639}\u{200D}"), 4.0)]], "opacity around the lam");
    let mut narrow = rtl.clone();
    narrow.box_style.width = LengthOrAuto::px(6.0);
    inherit(&mut narrow, PropId::LineBreak, "anywhere");
    let tree = layout(&Node::element(1, "p", narrow, vec![Node::text(2, ain),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, lam)]), Node::text(5, alef)]), &mut Shaper::default());
    assert_eq!(lines(&tree), [[r(ain, Some("\u{0639}\u{200D}"), 4.0)], [r(lam, Some("\u{200D}\u{0644}\u{200D}"), 5.0)],
        [r(alef, Some("\u{200D}\u{0627}"), 8.0)]], "a line boundary between them");
}

/// A projected run as its column holds it: text, mode, offsets from its line box's corner,
/// physical size, natural advance, and baseline offset.
type Unit = (String, Option<WritingMode>, [f32; 5], f32);

/// The runs of every line of the tree, line by line, in node and paint order.
fn units(tree: &PaintableTree) -> Vec<Vec<Unit>> {
    tree.nodes.iter().flat_map(|n| &n.lines).map(|l| l.items.iter().filter_map(|i| match i {
        LineItem::Text(t) => Some((t.text.clone(), t.projected_mode, [t.rect.x - l.rect.x, t.rect.y - l.rect.y, t.rect.width,
            t.rect.height, t.natural_horizontal_advance], t.baseline_from_over)),
        _ => None,
    }).collect()).filter(|l: &Vec<Unit>| !l.is_empty()).collect()
}

/// Where each projected run's em box starts across its line, from the line-over edge (physically
/// right, left in sideways-lr), plus the ascent, is the baseline layout saved: wherever the
/// fragment and its line box have moved together.
fn assert_baselines_hold(tree: &PaintableTree, ascent: f32) {
    for (l, t) in tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| l.items.iter().map(move |i| (l, i)))
        .filter_map(|(l, i)| if let LineItem::Text(t) = i { t.projected_mode.map(|_| (l, t)) } else { None }) {
        let across = if t.projected_mode == Some(WritingMode::SidewaysLr) { t.rect.x - l.rect.x } else { l.rect.right() - t.rect.right() };
        assert!((across + ascent - t.baseline_from_over).abs() < 0.01, "{:?} at {:?} in {:?}", t.text, t.rect, l.rect);
    }
}

/// A `w` × `h` box in writing mode `mode`, or a two-column multicol with no gap.
fn vertical(mode: &str, orient: &str, h: f32, w: f32, cols: bool) -> ComputedStyle {
    let mut s = block(w);
    s.box_style.height = LengthOrAuto::px(h);
    inherit(&mut s, PropId::WritingMode, mode);
    inherit(&mut s, PropId::TextOrientation, orient);
    if cols {
        extra(&mut s, PropId::ColumnCount, "2");
        extra(&mut s, PropId::ColumnFill, "auto");
        (s.box_style.limits_mut().column_gap, s.box_style.limits_mut().column_gap_normal) = (LengthPercentage::Px(0.0), false);
    }
    s
}

#[test]
fn physical_projection_survives_column_slicing_and_fragment_translation() {
    let content = || vec![Node::text(2, "ab\u{4E2D}"), Node::element(3, "span", style(Display::Inline), vec![Node::text(4, "x")]),
        Node::text(5, "c \u{0639}\u{062A}\u{0628} e\u{0301}")];
    for (mode, wm) in [("vertical-rl", WritingMode::VerticalRl), ("vertical-lr", WritingMode::VerticalLr),
        ("sideways-rl", WritingMode::SidewaysRl), ("sideways-lr", WritingMode::SidewaysLr)] {
        for orient in ["mixed", "upright"] {
            // The BFC breaks two 50px lines; a multicol twice as tall slices the same two lines into its two columns.
            let bfc = layout(&Node::element(1, "div", vertical(mode, orient, 50.0, 24.0, false), content()), &mut Shaper::default());
            let cols = layout(&Node::element(1, "div", vertical(mode, orient, 100.0, 12.0, true), content()), &mut Shaper::default());
            let lines = units(&bfc);
            assert_eq!(lines, units(&cols), "{mode} {orient}: BFC and multicol project alike");
            let texts: Vec<&str> = lines.iter().flatten().map(|u| u.0.trim_end()).filter(|t| !t.is_empty()).collect();
            let upright = orient == "upright" && matches!(wm, WritingMode::VerticalRl | WritingMode::VerticalLr);
            let expect = ["a", "b", "\u{4E2D}", "x", "c", "\u{0628}", "\u{062A}", "\u{0639}", "e\u{0301}"];
            assert_eq!(texts, expect, "{mode} {orient}: one unit per cluster of every script, a mark on its base");
            for u in lines.iter().flatten() {
                assert_eq!(u.1, Some(wm), "{mode}: every run of a projected line knows its column");
                let latin = u.0.chars().all(|c| c.is_ascii_alphabetic() || c == '\u{4E2D}' || c == '\u{0301}');
                assert!(!latin || (u.2[2], u.2[3], u.2[4]) == (10.0, u.0.chars().count() as f32 * 6.0, u.2[3]),
                    "{mode}: the cell is em box × used advance, and nothing stretched the natural advance: {u:?}");
            }
            // Each cluster of the Arabic word, which opens the second column, keeps its joins in
            // its own cell: final beh 8, medial teh 5, initial ain 4, down the column (up in sideways-lr).
            let cells: Vec<&TextFragment> = bfc.nodes[0].lines[1].items.iter().filter_map(|i| match i {
                LineItem::Text(t) if t.text.chars().all(|c| ('\u{0600}'..='\u{06FF}').contains(&c)) => Some(t),
                _ => None,
            }).collect();
            let joined = [("\u{0628}", "\u{200D}\u{0628}", 8.0), ("\u{062A}", "\u{200D}\u{062A}\u{200D}", 5.0), ("\u{0639}", "\u{0639}\u{200D}", 4.0)];
            assert_eq!(cells.len(), 3, "{mode} {orient}: {cells:?}");
            for (t, (text, shaping, advance)) in cells.iter().zip(joined) {
                assert_eq!((t.text.as_str(), t.shaping_text.as_deref()), (text, (!upright).then_some(shaping)), "{mode} {orient}: the cluster's own joins");
                assert!(upright || t.rect.height == advance, "{mode}: {text:?} takes its joined advance: {:?}", t.rect);
            }
            assert!(cells.windows(2).all(|w| if wm == WritingMode::SidewaysLr { w[1].rect.bottom() == w[0].rect.y } else { w[1].rect.y == w[0].rect.bottom() }),
                "{mode} {orient}: the cells follow each other along the column");
            // The inline axis runs down, or up in sideways-lr, in visual order.
            let ys: Vec<f32> = lines[0].iter().map(|u| u.2[1]).collect();
            assert!(ys.len() >= 3 && ys.windows(2).all(|w| (w[0] < w[1]) == (wm != WritingMode::SidewaysLr)), "{mode}: order {ys:?}");
            let tops: Vec<f32> = cols.nodes.iter().flat_map(|n| &n.lines).filter(|l| !l.items.is_empty()).map(|l| l.rect.y).collect();
            // Columns follow the inline axis too: the first one is at the bottom in sideways-lr.
            let first_low = wm == WritingMode::SidewaysLr;
            assert!(tops.len() == 2 && (tops[0] >= 50.0) == first_low && (tops[1] >= 50.0) != first_low, "{mode}: one line per column: {tops:?}");
            assert_baselines_hold(&cols, 8.0);
            // Translate and clone the output the way runtime relayout splices a subtree in.
            let mut moved = cols.clone();
            let d = (13.5, -7.25);
            for l in moved.nodes.iter_mut().flat_map(|n| &mut n.lines) {
                (l.rect.x, l.rect.y, l.baseline) = (l.rect.x + d.0, l.rect.y + d.1, l.baseline + d.1);
                for i in &mut l.items {
                    if let LineItem::Text(t) = i { (t.rect.x, t.rect.y) = (t.rect.x + d.0, t.rect.y + d.1); }
                }
            }
            assert_eq!(units(&moved), lines, "{mode}: mode, offsets, natural advance and baseline move with the fragment");
            assert_baselines_hold(&moved, 8.0);
        }
    }

    // A tab's residual goes to the tab's unit alone; the run before it keeps its natural advance.
    let mut pre = vertical("vertical-rl", "upright", 100.0, 12.0, false);
    Arc::make_mut(&mut pre.inherited).white_space = WhiteSpace::Pre;
    let tree = layout(&Node::element(1, "div", pre.clone(), vec![Node::text(2, "a\tb")]), &mut FixedTextMeasurer);
    let got: Vec<(String, f32, f32, f32)> = units(&tree).into_iter().flatten().map(|u| (u.0, u.2[1], u.2[3], u.2[4])).collect();
    // The line buffer holds a tab as one space.
    assert_eq!(got, [("a".into(), 0.0, 6.0, 6.0), (" ".into(), 6.0, 42.0, 6.0), ("b".into(), 48.0, 6.0, 6.0)], "tab stop at 8 spaces");
    extra(&mut pre, PropId::ColumnCount, "2");
    pre.box_style.height = LengthOrAuto::px(200.0);
    let cols = layout(&Node::element(1, "div", pre, vec![Node::text(2, "a\tb")]), &mut FixedTextMeasurer);
    assert_eq!(units(&cols).into_iter().flatten().map(|u| (u.0, u.2[1], u.2[3], u.2[4])).collect::<Vec<_>>(), got, "multicol keeps the residual");

    // Horizontal lines are never projected: a horizontal root, and a horizontal child of a vertical root.
    let flat = layout(&Node::element(1, "div", block(100.0), content()), &mut FixedTextMeasurer);
    assert!(units(&flat).iter().flatten().all(|u| u.1.is_none()));
    let mut inner = block(40.0);
    inherit(&mut inner, PropId::WritingMode, "horizontal-tb");
    let root = Node::element(1, "div", vertical("vertical-rl", "mixed", 100.0, 60.0, false),
        vec![Node::element(2, "div", inner, vec![Node::text(3, "abc")])]);
    let tree = layout(&root, &mut FixedTextMeasurer);
    let child = tree.index_of(LayoutNodeId(2)).unwrap();
    assert!(!tree.nodes[child].lines.is_empty());
    assert!(tree.nodes[child].lines.iter().flat_map(|l| &l.items).all(|i| matches!(i, LineItem::Text(t) if t.projected_mode.is_none())));
}

/// `مكتبة`: meem, kaf, teh and beh join on and the teh marbuta ends it, 4 + 5 + 5 + 5 + 8 = 27.
const LIBRARY: &str = "\u{0645}\u{0643}\u{062A}\u{0628}\u{0629}";

#[test]
fn units_cut_by_an_ellipsis_or_a_clamp_hand_paint_their_logical_survivors() {
    for rtl in [false, true] {
        for clamp in [false, true] {
            let mut s = block(20.0);
            if rtl {
                Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
            }
            if clamp {
                s.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(1), ellipsis: Some("\u{2026}".into()) });
                // A block ellipsis on a bidi line cuts at soft wrap opportunities: anywhere, inside the word.
                inherit(&mut s, PropId::LineBreak, "anywhere");
            } else {
                Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap;
                s.box_style.overflow_x = Overflow::Hidden;
                s.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
            }
            let tree = layout(&Node::element(1, "p", s, vec![Node::text(2, &format!("{LIBRARY} {LIBRARY}"))]), &mut Shaper::default());
            let got = lines(&tree);
            let arabic: Vec<&Run> = got[0].iter().filter(|r| r.0.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c))).collect();
            let case = format!("rtl {rtl}, clamp {clamp}: {got:?}");
            assert_eq!(arabic.len(), 1, "{case}");
            let kept: String = arabic[0].0.chars().rev().collect();
            assert!(!kept.is_empty() && kept.len() < LIBRARY.len(), "the cut falls inside the word: {case}");
            // `text-overflow` cuts the word's visually last part: its logical end in a right-to-left
            // paragraph, its logical start in a left-to-right one. A block ellipsis drops the line's
            // logical tail in either. The cut keeps the join it had.
            let shaping = if rtl || clamp {
                assert!(LIBRARY.starts_with(&kept), "{case}");
                format!("{kept}{ZWJ}")
            } else {
                assert!(LIBRARY.ends_with(&kept), "{case}");
                format!("{ZWJ}{kept}")
            };
            assert_eq!(arabic[0].1.as_deref(), Some(shaping.as_str()), "paint gets the logical survivor: {case}");
        }
    }

    // A list marker keeps its authored, logical text: paint shapes it as it is.
    let marker_text = format!("{LIBRARY} ");
    let mut li = Node::element(1, "li", style(Display::ListItem), vec![Node::text(2, "x")]);
    if let Node::Element { marker, .. } = &mut li {
        *marker = Some(Box::new(MarkerInput { text: marker_text.clone().into(), style: None, from_content: true }));
    }
    let tree = layout(&li, &mut Shaper::default());
    let m = tree.nodes[0].marker().expect("the marker");
    assert_eq!((m.text.as_str(), m.shaping_text.as_deref().unwrap_or(&m.text)), (marker_text.as_str(), marker_text.as_str()), "marker");
}

#[test]
fn anywhere_splits_words_joined_at_an_edge_and_draws_a_split_lam_alef_once() {
    let anywhere = |width: LengthOrAuto, nodes: Vec<Node>| {
        let mut s = style(Display::Block);
        s.box_style.width = width;
        Arc::make_mut(&mut s.inherited).overflow_wrap = OverflowWrap::Anywhere;
        layout(&Node::element(1, "p", s, nodes), &mut Shaper::default())
    };
    // `ب<span>اد</span>`: the span's word joins only at its edge, and still breaks per grapheme in
    // context: a final alef 8 and an isolated dal 10, not 18 together.
    let mut span = style(Display::Inline);
    Arc::make_mut(&mut span.inherited).overflow_wrap = OverflowWrap::Anywhere;
    let edge = vec![Node::text(2, "\u{0628}"), Node::element(3, "span", span, vec![Node::text(4, "\u{0627}\u{062F}")])];
    assert_eq!(anywhere(LengthOrAuto::MinContent, edge).nodes[0].content_box.width, 10.0, "the widest grapheme in context");

    // `لا`: alone, the lam is 4 initial and the alef 8 final; on one line, one ligature of 7.
    let lam_alef = || vec![Node::text(2, "\u{0644}\u{0627}")];
    assert_eq!(anywhere(LengthOrAuto::MinContent, lam_alef()).nodes[0].content_box.width, 8.0, "min-content: the alef alone");
    for width in [LengthOrAuto::px(7.0), LengthOrAuto::MaxContent] {
        assert_eq!(lines(&anywhere(width.clone(), lam_alef())), [[r("\u{0627}\u{0644}", Some("\u{0644}\u{0627}"), 7.0)]],
            "{width:?}: the ligature fits its own advance");
    }
    assert_eq!(lines(&anywhere(LengthOrAuto::px(6.0), lam_alef())),
        [[r("\u{0644}", Some("\u{0644}\u{200D}"), 4.0)], [r("\u{0627}", Some("\u{200D}\u{0627}"), 8.0)]], "split across lines, each keeps its form");
}

/// The text fragments of the first line of the tree's root block.
fn first_line(tree: &PaintableTree) -> Vec<&TextFragment> {
    tree.nodes[0].lines[0].items.iter().filter_map(|i| match i { LineItem::Text(t) => Some(t), _ => None }).collect()
}

#[test]
fn a_split_lam_alef_draws_once_over_both_hit_boxes_unless_paint_differs() {
    let (ain, lam, alef) = ("\u{0639}", "\u{0644}", "\u{0627}");
    let mut rtl = block(400.0);
    Arc::make_mut(&mut rtl.inherited).direction = Direction::Rtl;
    let content = |span: ComputedStyle| vec![Node::text(2, ain), Node::element(3, "span", span, vec![Node::text(4, lam)]), Node::text(5, alef)];
    let tree = layout(&Node::element(1, "p", rtl.clone(), content(style(Display::Inline))), &mut Shaper::default());
    let text = first_line(&tree);
    assert_eq!((text[0].text.as_str(), text[1].text.as_str(), text[1].shaping_text.as_deref()), (alef, lam, Some("")));
    assert_eq!((text[0].shaping_offset, text[0].shaping_advance, text[1].shaping_advance), (0.0, 3.0, 0.0), "the alef's run draws the pair over both");
    assert_eq!((text[0].rect.width, text[1].rect.width, text[1].rect.x), (1.5, 1.5, text[0].rect.right()), "each keeps half as its hit box");

    // Paint that differs between the two halves keeps two glyphs.
    let two = [r(alef, Some("\u{200D}\u{0627}"), 8.0), r(lam, Some("\u{200D}\u{0644}\u{200D}"), 5.0), r(ain, Some("\u{0639}\u{200D}"), 4.0)];
    let mut fill = style(Display::Inline);
    inherit(&mut fill, PropId::WebkitTextFillColor, "rgb(255, 0, 0)");
    let mut clipped = style(Display::Inline);
    extra(&mut clipped, PropId::ClipPath, "inset(1px)");
    let mut text_clip = style(Display::Inline);
    text_clip.box_style.ext.get_or_insert_with(Default::default).bg_clips_css = Some(vec!["text"]);
    for (name, span) in [("-webkit-text-fill-color", fill), ("clip-path", clipped), ("background-clip: text", text_clip)] {
        assert_eq!(lines(&layout(&Node::element(1, "p", rtl.clone(), content(span)), &mut Shaper::default())), [two.clone()], "{name}");
    }

    // A left-to-right override: the lam comes first and draws, the alef continues.
    let mut bdo = style(Display::Inline);
    extra(&mut bdo, PropId::UnicodeBidi, "bidi-override");
    let tree = layout(&Node::element(1, "p", block(400.0), vec![Node::element(2, "bdo", bdo, vec![Node::text(3, lam),
        Node::element(4, "span", style(Display::Inline), vec![Node::text(5, alef)])])]), &mut Shaper::default());
    assert_eq!(lines(&tree), [[r(lam, Some("\u{0644}\u{0627}"), 3.5), r(alef, Some(""), 3.5)]], "override");
    assert_eq!(first_line(&tree)[0].shaping_advance, 7.0);

    // In a column the halves' cells stack, and the cell first along the column draws: the
    // alef's at the top in sideways-rl, at the bottom in sideways-lr.
    for (mode, lr) in [("sideways-rl", false), ("sideways-lr", true)] {
        let tree = layout(&Node::element(1, "div", vertical(mode, "mixed", 100.0, 24.0, false), content(style(Display::Inline))), &mut Shaper::default());
        let text = first_line(&tree);
        assert_eq!((text[0].text.as_str(), text[0].shaping_text.as_deref(), text[1].shaping_text.as_deref()),
            (alef, Some("\u{200D}\u{0644}\u{0627}"), Some("")), "{mode}");
        let (a, l) = (text[0].rect, text[1].rect);
        assert_eq!((a.height, l.height, text[0].shaping_offset, text[0].shaping_advance), (1.5, 1.5, 0.0, 3.0), "{mode}");
        assert!(if lr { l.bottom() == a.y } else { l.y == a.bottom() }, "{mode}: {a:?} {l:?}");
    }
}

#[test]
fn a_percentage_edge_rejoins_once_its_basis_is_known() {
    // `calc(10px - 10%)` padding on the span's opening edge: 10px at a zero basis breaks the join,
    // nothing at a 100px basis.
    let ain = "\u{0639}";
    for (width, joined) in [(0.0, false), (100.0, true)] {
        let mut span = style(Display::Inline);
        span.box_style.padding.left = LengthPercentage::Calc(Arc::new(CalcNode::Value { px: 10.0, percent: -10.0 }));
        let root = Node::element(1, "p", block(width), vec![Node::text(2, ain), Node::element(3, "span", span, vec![Node::text(4, ain)]), Node::text(5, ain)]);
        let runs = by_node(&layout(&root, &mut Shaper::default()));
        assert_eq!(runs[&4].1.as_deref().is_some_and(|s| s.starts_with(ZWJ)), joined, "at {width}px: {runs:?}");
    }
}

#[test]
fn a_non_square_atom_advances_a_column_by_its_height_in_the_bfc_and_in_multicol() {
    // A 10px wide, 40px tall inline-block takes 40px of a 60px column: "cd" no longer fits after it.
    let mut atom = style(Display::InlineBlock);
    (atom.box_style.width, atom.box_style.height) = (LengthOrAuto::px(10.0), LengthOrAuto::px(40.0));
    let content = || vec![Node::text(2, "ab"), Node::element(3, "i", atom.clone(), vec![]), Node::text(4, "cd")];
    let bfc = layout(&Node::element(1, "div", vertical("vertical-rl", "mixed", 60.0, 24.0, false), content()), &mut Shaper::default());
    let cols = layout(&Node::element(1, "div", vertical("vertical-rl", "mixed", 120.0, 12.0, true), content()), &mut Shaper::default());
    let texts: Vec<Vec<String>> = units(&bfc).into_iter().map(|l| l.into_iter().map(|u| u.0).collect()).collect();
    assert_eq!(texts, [["a", "b"], ["c", "d"]], "the atom's physical height decides the wrap");
    assert_eq!(units(&bfc), units(&cols), "multicol breaks and places the text the same way");
    // The atom follows "ab" down its line, upright at its own size.
    let placed = |tree: &PaintableTree| {
        let atom = tree.index_of(LayoutNodeId(3)).unwrap();
        let line = tree.nodes.iter().flat_map(|n| &n.lines)
            .find(|l| l.items.iter().any(|i| matches!(i, LineItem::Atomic { node } if *node == atom))).expect("the atom's line");
        let b = tree.nodes[atom].border_box;
        (b.y - line.rect.y, b.width, b.height)
    };
    assert_eq!((placed(&bfc), placed(&cols)), ((12.0, 10.0, 40.0), (12.0, 10.0, 40.0)));
}

#[test]
fn marks_and_format_controls_stay_transparent_and_isolates_break_joins() {
    let joined = |text: &str| {
        let mut first = None;
        TextFragment::visit_arabic_joins(text, |_, _, _, after| { first.get_or_insert(after); });
        first.unwrap()
    };
    // Unicode 17 joining types: Mn, Me and Cf are T (transparent) unless listed; the isolates
    // U+2066..U+2069 are U, as is ZWNJ.
    for (name, between, joins) in [("U+0901 (Mn)", '\u{0901}', true), ("ALM U+061C", '\u{061C}', true), ("soft hyphen", '\u{00AD}', true),
        ("U+FEFF (Cf)", '\u{FEFF}', true), ("ZWSP", '\u{200B}', true), ("LRM", '\u{200E}', true), ("RLM", '\u{200F}', true),
        ("LRE U+202A", '\u{202A}', true), ("RLE U+202B", '\u{202B}', true), ("RLO U+202E", '\u{202E}', true),
        ("word joiner", '\u{2060}', true), ("U+2064", '\u{2064}', true), ("LRI U+2066", '\u{2066}', false),
        ("PDI U+2069", '\u{2069}', false), ("ZWNJ", '\u{200C}', false)] {
        assert_eq!(joined(&format!("\u{0628}{between}\u{0628}")), joins, "{name}");
    }
}

#[test]
fn a_long_word_under_anywhere_costs_linear_queries() {
    let cost = |letters: usize| {
        let mut s = block(60.0);
        Arc::make_mut(&mut s.inherited).overflow_wrap = OverflowWrap::Anywhere;
        let mut shaper = Shaper::default();
        let tree = layout(&Node::element(1, "p", s, vec![Node::text(2, &"\u{0628}".repeat(letters))]), &mut shaper);
        let (queries, bytes) = (shaper.queries.len(), shaper.queries.iter().map(String::len).sum::<usize>());
        eprintln!("wave-e2 long word: {letters} letters, {} lines, {queries} width queries, {bytes} query bytes", tree.nodes[0].lines.len());
        (queries, bytes)
    };
    let ((q1, b1), (q2, b2)) = (cost(200), cost(400));
    assert!(q2 * 10 <= q1 * 21 && b2 * 10 <= b1 * 21, "twice the word costs about twice the work: {q1} → {q2} queries, {b1} → {b2} bytes");
}
