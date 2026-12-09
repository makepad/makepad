#![forbid(unsafe_code)]
//! Wave E2 pass 6: split ligatures that stop painting alike, effect groups by logical owner,
//! nested and bidi-split masks, hoisted boxes inside inline effects, and hit testing that
//! follows the painted groups.

use super::*;
use makepad_web_css::{ClipPath, Edges, LengthPercentage, Position};
use makepad_web_paint::{hit_test, hit_test_indexed};

fn text_runs(list: &DisplayList) -> Vec<(String, Color, Point, f32, bool)> {
    runs(list).into_iter().filter_map(|(_, item)| match item {
        DisplayItem::TextRun { text, color, pos, max_width, decoration, .. } => Some((text, color, pos, max_width, decoration.underline)),
        _ => None,
    }).collect()
}

/// `tree` with the text item `text` changed by `patch`, as a paint-only style change leaves it.
fn patched(mut tree: PaintableTree, text: &str, patch: impl Fn(&mut TextFragment)) -> PaintableTree {
    let t = tree.nodes.iter_mut().flat_map(|n| n.lines.iter_mut()).flat_map(|l| l.items.iter_mut())
        .find_map(|i| match i { LineItem::Text(t) if t.text == text => Some(t), _ => None }).expect(text);
    patch(t);
    tree
}

#[test]
fn a_split_ligature_whose_runs_stop_painting_alike_inks_each_run_in_its_own_paint() {
    let content = || vec![Node::text(2, "\u{0639}"), Node::element(3, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(4, "\u{0644}")]),
        Node::text(5, "\u{0627}")];
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 100.0, 20.0), content()));
    let (alef, lam) = (fragment(&tree, "\u{0627}").clone(), fragment(&tree, "\u{0644}").clone());
    assert_eq!((lam.shaping_text.as_deref(), alef.shaping_advance), (Some(""), alef.rect.width + lam.rect.width), "one glyph over both runs");
    // The span turns red without relayout: the lam inks itself in red, joined on both sides,
    // and the alef inks only itself, joined before, in black.
    let red = patched(tree.clone(), "\u{0644}", |t| t.color = RED);
    for list in lists(&red) {
        let lams: Vec<_> = text_runs(&list).into_iter().filter(|r| r.0.contains('\u{0644}') || r.0.contains('\u{0627}')).collect();
        assert_eq!(lams, [
            ("\u{200D}\u{0627}".to_string(), Color::BLACK, Point::new(alef.rect.x, alef.rect.y), alef.rect.width, false),
            ("\u{200D}\u{0644}\u{200D}".to_string(), RED, Point::new(lam.rect.x, lam.rect.y), lam.rect.width, false),
        ], "each run in its own cell and colour");
    }
    let fb = raster(&lists(&red)[0]);
    let (cx, cy) = ((lam.rect.x + lam.rect.width / 2.0) as u32, (lam.rect.y + lam.rect.height / 2.0) as u32);
    assert!((cx - 2..=cx + 2).flat_map(|x| (cy - 4..=cy + 4).map(move |y| (x, y))).any(|(x, y)| {
        let c = fb.pixel(x, y);
        c.r > 150 && c.g < 90 && c.b < 90
    }), "the lam's cell has red ink");
    // An underline on the lam's run alone splits the pair the same way.
    let underlined = patched(tree, "\u{0644}", |t| t.decoration = TextDecoration { underline: true, color: RED, ..t.decoration });
    for list in lists(&underlined) {
        let lams: Vec<_> = text_runs(&list).into_iter().filter(|r| r.0.contains('\u{0644}') || r.0.contains('\u{0627}')).map(|r| (r.0, r.4)).collect();
        assert_eq!(lams, [("\u{200D}\u{0627}".to_string(), false), ("\u{200D}\u{0644}\u{200D}".to_string(), true)], "only the lam is underlined");
    }
}

/// The items each top-level opacity group draws: `bg` for a blue fill, else the text.
fn opacity_items(list: &DisplayList) -> Vec<Vec<String>> {
    let (mut out, mut depth): (Vec<Vec<String>>, usize) = (Vec::new(), 0);
    for item in &list.items {
        match item {
            DisplayItem::PushOpacity(_) => { depth += 1; if depth == 1 { out.push(Vec::new()); } }
            DisplayItem::PopOpacity => depth -= 1,
            DisplayItem::FillRect { color, .. } if depth > 0 && *color == BLUE => out.last_mut().unwrap().push("bg".into()),
            DisplayItem::TextRun { text, .. } if depth > 0 => out.last_mut().unwrap().push(text.trim().to_owned()),
            _ => {}
        }
    }
    out
}

#[test]
fn a_wrapped_padded_span_composites_its_background_and_text_in_one_group() {
    let mut span = faded();
    span.box_style.background_color = BLUE;
    (span.box_style.padding.left, span.box_style.padding.right) = (LengthPercentage::Px(1.0), LengthPercentage::Px(1.0));
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 60.0, 40.0),
        vec![Node::element(2, "span", span, vec![Node::text(3, "XX XX")])]));
    let lines = tree.nodes.iter().map(|n| n.lines.len()).max().unwrap();
    assert_eq!(lines, 2, "the span wraps");
    for list in lists(&tree) {
        let groups = opacity_items(&list);
        assert_eq!(groups.len(), 1, "one group for the span's backgrounds and text on both lines: {groups:?}");
        let mut items = groups[0].clone();
        items.sort();
        assert_eq!(items, ["XX", "XX", "bg", "bg"], "both fragments' backgrounds and text in it");
    }
}

fn fade(angle_deg: f32) -> BackgroundImage {
    let stop = |color| GradientStopSpec { color, pos: None, hint: None };
    BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg }, repeating: false, stops: vec![stop(Color::BLACK), stop(Color::TRANSPARENT)] })
}

fn masked() -> ComputedStyle {
    let mut s = style(Display::Inline, 20.0, &[]);
    s.box_style.mask = Some(Arc::new(MaskStyle { images: vec![fade(90.0)], ..Default::default() }));
    s
}

/// The texts each mask's content draws, mask by mask, in list order.
fn masked_texts(list: &DisplayList) -> Vec<Vec<String>> {
    let (mut out, mut open): (Vec<Vec<String>>, Vec<(usize, bool)>) = (Vec::new(), Vec::new());
    for item in &list.items {
        match item {
            DisplayItem::PushMask { .. } => { open.push((out.len(), true)); out.push(Vec::new()); }
            DisplayItem::MaskSource { .. } => open.last_mut().unwrap().1 = false,
            DisplayItem::PopMask => { open.pop(); }
            DisplayItem::TextRun { text, .. } => if let Some(&(i, true)) = open.last() { out[i].push(text.clone()) },
            _ => {}
        }
    }
    out
}

#[test]
fn masks_position_over_all_their_fragments_and_clip_only_their_own_members() {
    // A masked box holding a masked box over two lines: each mask's tile on each line is that
    // box's slice of one strip, the inner's as well as the outer's.
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 40.0, 40.0),
        vec![Node::element(2, "span", masked(), vec![Node::element(3, "b", masked(), vec![Node::text(4, "XX XX")])])]));
    let inner = tree.index_of(LayoutNodeId(3)).unwrap();
    let frags: Vec<Rect> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::InlineBox { node, rect } if *node == inner => Some(*rect),
        _ => None,
    }).collect();
    assert_eq!(frags.len(), 2, "one fragment per line: {frags:?}");
    let total = frags[0].width + frags[1].width;
    let (o1, o2) = (Rect::new(frags[0].x, frags[0].y, total, frags[0].height), Rect::new(frags[1].x - frags[0].width, frags[1].y, total, frags[1].height));
    for list in lists(&tree) {
        let tiles: Vec<Rect> = list.items.iter().filter_map(|i| match i { DisplayItem::FillGradient { tile, .. } => Some(*tile), _ => None }).collect();
        assert_eq!(tiles, [o1, o1, o2, o2], "the nested mask stitches its own two fragments");
    }
    // Bidi splits one masked box into two fragments on a line, around an outside letter: each
    // fragment's mask draws only its own text.
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 100.0, 20.0),
        vec![Node::text(2, "\u{05D0}"), Node::element(3, "span", masked(), vec![Node::text(4, "\u{05D1} c")])]));
    let [full, windowed] = lists(&tree);
    assert_eq!(masked_texts(&full), masked_texts(&windowed), "both walks mask alike");
    let mut texts = masked_texts(&full);
    texts.sort();
    assert_eq!(texts, [vec![" c".to_string()], vec!["\u{05D1}".to_string()]], "one mask per fragment, its own text only");
}

fn sticky() -> ComputedStyle {
    let mut s = style(Display::Inline, 20.0, &[]);
    s.box_style.position = Position::Sticky;
    s
}

#[test]
fn hoisted_boxes_inside_an_inline_effect_paint_inside_its_group_in_both_walks() {
    let row = || sized(style(Display::Block, 20.0, &[]), 100.0, 20.0);
    let content = |inner: ComputedStyle| vec![
        Node::element(2, "span", faded(), vec![Node::text(3, "A"), Node::element(4, "b", inner, vec![Node::text(5, "B")]), Node::text(6, "C")]),
        Node::text(7, "D")];
    // A sticky box paints after its group's flow, inside the group.
    let tree = layout(Node::element(1, "div", row(), content(sticky())));
    for list in lists(&tree) {
        assert_eq!(nesting(&list), "(ACB)D", "the sticky box stays under the outer opacity");
    }
    // An absolutely positioned box reparented to the span's stacking context: both walks paint
    // it in the group, after the group's flow. Layout does not yet hand an out-of-flow box to an
    // inline stacking context, so the test sets the reparenting by hand, as layout would.
    let mut abs = style(Display::Inline, 20.0, &[]);
    abs.box_style.position = Position::Absolute;
    let mut relative = row();
    relative.box_style.position = Position::Relative;
    let mut tree = layout(Node::element(1, "div", relative, content(abs)));
    let (span, b) = (tree.index_of(LayoutNodeId(2)).unwrap(), tree.index_of(LayoutNodeId(4)).unwrap());
    tree.nodes[b].stacking_parent = Some(span);
    for list in lists(&tree) {
        assert_eq!(nesting(&list), "(ACB)D", "the positioned box is in the group");
    }
}

fn inset(right: LengthPercentage) -> ClipPath {
    let zero = || LengthPercentage::Px(0.0);
    ClipPath::Inset { edges: Edges { top: zero(), right, bottom: zero(), left: zero() }, radii: std::array::from_fn(|_| zero()) }
}

#[test]
fn hit_testing_follows_the_painted_groups_and_their_clips() {
    let text_at = |tree: &PaintableTree, x: f32, y: f32| {
        let p = Point::new(x, y);
        let (full, indexed) = (hit_test(tree, p).and_then(|h| h.text_node), hit_test_indexed(tree, &PaintIndex::build(tree), p).and_then(|h| h.text_node));
        assert_eq!(full, indexed, "both hit tests agree at {p:?}");
        full
    };
    // A clipped box inside a faded one: its text is hit only inside its clip.
    let mut clipped = style(Display::Inline, 20.0, &[]);
    clipped.box_style.clip_path = inset(LengthPercentage::Percent(50.0));
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 100.0, 20.0),
        vec![Node::element(2, "span", faded(), vec![Node::element(3, "b", clipped, vec![Node::text(4, "XX")])]), Node::text(5, "Z")]));
    assert_eq!(text_at(&tree, 10.0, 10.0), Some(LayoutNodeId(4)), "inside the clip");
    assert_eq!(text_at(&tree, 30.0, 10.0), None, "the clipped half of the text is not hit");
    assert_eq!(text_at(&tree, 50.0, 10.0), Some(LayoutNodeId(5)), "the sibling after both boxes");
    // Down a column the clipped box and the text after it share their x: the text is still outside it.
    let mut clipped = style(Display::Inline, 20.0, &[]);
    clipped.box_style.clip_path = inset(LengthPercentage::Px(0.0));
    let tree = layout(Node::element(1, "div", column("vertical-rl", "mixed", 20.0, 100.0),
        vec![Node::element(2, "span", clipped, vec![Node::text(3, "p")]), Node::element(4, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(5, "Z")])]));
    assert_eq!(text_at(&tree, 10.0, 10.0), Some(LayoutNodeId(3)), "the clipped box's own text");
    assert_eq!(text_at(&tree, 10.0, 30.0), Some(LayoutNodeId(5)), "the sibling below it in the column");
}
