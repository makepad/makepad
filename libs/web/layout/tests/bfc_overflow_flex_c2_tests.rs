#![forbid(unsafe_code)]

//! Wave C2: scrollable overflow and clip margins, flex percentage bases, vertical line
//! geometry for atomic inlines, static positions and clamping, and vertical baselines.

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, compute_layout_profiled, LayoutInputNode, LayoutNodeId, LayoutProfile, LineItem,
    PaintNode, PaintableTree, TableSpan};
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

/// An element with a tag, an inline style and children, a text run, or an image with an inline
/// style and a natural size. Nodes are numbered in document order from 0, text runs included.
enum N {
    El(&'static str, String, Vec<N>),
    Text(&'static str),
    Img(&'static str, Size),
}

fn div(style: impl Into<String>, children: Vec<N>) -> N {
    N::El("div", style.into(), children)
}

fn span(style: impl Into<String>, children: Vec<N>) -> N {
    N::El("span", style.into(), children)
}

fn br() -> N {
    N::El("br", String::new(), vec![])
}

fn build(engine: &StyleEngine, vp: ViewportCtx, n: &N, parent: Option<&ComputedStyle>, next: &mut u32) -> LayoutInputNode {
    let id = *next;
    *next += 1;
    match n {
        N::Text(text) => LayoutInputNode::text(id, text),
        N::Img(decl, natural) => LayoutInputNode::Element {
            id: LayoutNodeId(id),
            tag: "img".to_string(),
            style: engine.compute_style(El("img"), parent, &parse_inline_style(decl), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                intrinsic_size: Some(*natural),
                content: Some(makepad_web_layout::PaintContent::Image(ImageHandle(7))),
                ..Default::default()
            },
            marker: None,
        },
        N::El(tag, decl, children) => {
            let style = engine.compute_style(El(tag), parent, &parse_inline_style(decl), vp);
            let children = children.iter().map(|c| build(engine, vp, c, Some(&style), next)).collect();
            LayoutInputNode::element(id, tag, style, children)
        }
    }
}

fn layout_in(root: &N, width: f32, height: f32) -> PaintableTree {
    let engine = StyleEngine::new();
    let vp = ViewportCtx { width, height, ..Default::default() };
    let input = build(&engine, vp, root, None, &mut 0);
    compute_layout(&input, Size::new(width, height), &mut FixedTextMeasurer)
}

/// Lays `root` out in the 400x300 viewport, counting each formatting context it lays out.
fn layout_counted(root: &N) -> (PaintableTree, LayoutProfile) {
    let engine = StyleEngine::new();
    let vp = ViewportCtx { width: 400.0, height: 300.0, ..Default::default() };
    let input = build(&engine, vp, root, None, &mut 0);
    let mut profile = LayoutProfile::default();
    let tree = compute_layout_profiled(&input, Size::new(400.0, 300.0), &mut FixedTextMeasurer, Some(&mut profile));
    (tree, profile)
}

fn layout(root: &N) -> PaintableTree {
    layout_in(root, 400.0, 300.0)
}

fn node(tree: &PaintableTree, id: u32) -> &PaintNode {
    tree.find(LayoutNodeId(id)).unwrap()
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

fn near(got: f32, want: f32, what: &str) {
    assert!((got - want).abs() < 0.01, "{what}: got {got}, want {want}");
}

fn near_rect(got: Rect, want: Rect, what: &str) {
    let close = [(got.x, want.x), (got.y, want.y), (got.width, want.width), (got.height, want.height)]
        .iter().all(|(a, b)| (a - b).abs() < 0.01);
    assert!(close, "{what}: got {got:?}, want {want:?}");
}

// C2.1: scrollable overflow.

#[test]
fn c2_scroll_clip_margin_propagates_only_reachable_ink() {
    let scene = |margin: u32, wide: bool| {
        let kids = if wide { vec![div("width:200px;height:201px", vec![])] } else { vec![] };
        layout(&div("", vec![div("width:100px;height:101px", vec![div(
            format!("width:100px;height:101px;overflow:clip;border:2px solid;overflow-clip-margin:{margin}px"),
            kids)])]))
    };
    // The clip edge is the padding box (2..102) grown by the margin; the 104px border
    // box always counts, and the margin alone adds no ink.
    for (margin, with_ink) in [(1, 104.), (2, 104.), (3, 105.)] {
        let mut tree = scene(margin, true);
        near(node(&tree, 1).scroll_size().width, with_ink, &format!("{margin}px clip margin, wide descendant"));
        assert_eq!(tree.set_scroll_offset(LayoutNodeId(2), Point::new(40., 40.)), Some(Point::ZERO),
            "{margin}px: an overflow:clip box is not programmatically scrollable");
        near(node(&scene(margin, false), 1).scroll_size().width, 104., &format!("{margin}px clip margin, no descendant"));
    }
}

#[test]
fn c2_scroll_relative_children_preserve_flow_alignment_bounds() {
    let scroller = "width:100px;height:100px;overflow:scroll;padding:10px 5px;line-height:0";
    let size = |direction: &str, child: N| {
        let tree = layout(&div(format!("direction:{direction}"), vec![div(scroller, vec![child])]));
        node(&tree, 1).scroll_size()
    };
    // 5 + 200 + 50 + 5: the alignment bounds keep the normal-flow box and its end margin.
    let x = size("ltr", div("position:relative;width:200px;height:0;margin-right:50px;left:-1000px", vec![]));
    near(x.width, 260., "ltr: a 200x0 child moved past the unreachable x edge");
    let x = size("ltr", div("display:inline-block;position:relative;width:200px;height:0;margin-right:50px;left:-1000px", vec![]));
    near(x.width, 260., "ltr: an inline-block moved past the unreachable x edge");
    // 10 + 200 + 50 + 10.
    let y = size("ltr", div("position:relative;width:0;height:200px;margin-bottom:50px;top:-1000px", vec![]));
    near(y.height, 270., "ltr: a 0x200 child moved past the unreachable y edge");
    let x = size("rtl", div("position:relative;direction:ltr;width:200px;height:0;margin-left:50px;right:-1000px", vec![]));
    near(x.width, 260., "rtl: the end margin is on the left");
    // The child's 100px end margin collapses with its own child's -50px one.
    let y = size("ltr", div("position:relative;width:0;margin-bottom:100px;top:-1000px",
        vec![div("height:200px;margin-bottom:-50px", vec![])]));
    near(y.height, 270., "ltr: the collapsed 100 + (-50) end margin");
    // A transformed child counts by its transformed box alone (csswg-drafts #12113): moved wholly
    // past the unreachable edge, it leaves only the 110px padding box.
    let x = size("ltr", div("position:relative;width:200px;height:0;margin-right:50px;left:-1000px;transform:translateY(1px)", vec![]));
    near(x.width, 110., "ltr: a transformed child moved past the unreachable x edge");
}

#[test]
fn c2_scroll_single_axis_clip_trims_transformed_descendants_before_an_ancestor_transform() {
    let tree = layout(&div("", vec![div("width:100px;height:100px;overflow:scroll", vec![
        div("transform:translateX(1px)", vec![div("height:50px;overflow-x:clip;overflow-y:visible", vec![
            div("width:50px;height:50px;transform:translate(80px,100px)", vec![])])])])]));
    // The 80..130 x 100..150 descendant is clipped to x 0..100 in the clipping box's own
    // coordinates; then the ancestor's 1px shift applies. y is not clipped.
    let size = node(&tree, 1).scroll_size();
    near(size.width, 101., "x: the clip edge, shifted by the ancestor");
    near(size.height, 150., "y: the unclipped axis keeps the descendant");
}

#[test]
fn c2_scroll_single_axis_clip_keeps_true_vertices_and_plain_overflow_through_an_ancestor_transform() {
    // Clipped at x = 20 in its clipper's coordinates, a 40px square turned 45deg about (40, 20)
    // keeps the triangle (11.72, 20), (20, 11.72), (20, 28.28). The ancestor's -45deg turn about
    // (5, 5) takes its far vertex to x 32.07; the clipper's own box reaches y 12.07. The corners of
    // the triangle's bounds would reach x 46.21 and y 30.86.
    let tree = layout(&div("", vec![div("width:10px;height:10px;overflow:scroll", vec![
        div("width:10px;height:10px;transform:rotate(-45deg)", vec![div("width:20px;height:10px;overflow-x:clip", vec![
            div("width:40px;height:40px;margin-left:20px;transform:rotate(45deg)", vec![])])])])]));
    let size = node(&tree, 1).scroll_size();
    near(size.width, 32.07, "x: the clipped square's far vertex, not its bounds' corner");
    near(size.height, 12.07, "y: the clipper's own box, not the bounds' corner");
    // Beside a transformed child that survives the x clip, a plain one keeps its overflow on the
    // visible y axis, and the clipper keeps its own box: both move with the ancestor's 1px shift.
    let tree = layout(&div("", vec![div("width:10px;height:10px;overflow:scroll", vec![
        div("width:10px;height:10px;transform:translateX(1px)", vec![div("width:20px;height:10px;overflow-x:clip", vec![
            div("width:5px;height:5px;transform:translateX(2px)", vec![]), div("width:5px;height:60px", vec![])])])])]));
    let size = node(&tree, 1).scroll_size();
    near(size.width, 21., "x: the clipper's box beyond its transformed parent");
    near(size.height, 65., "y: the plain sibling's overflow on the visible axis");
    // Directly in the scroller, the clipper covers the triangle, down to y 28.28, not the square's
    // bounds down to 48.28.
    let tree = layout(&div("", vec![div("width:10px;height:10px;overflow:scroll", vec![
        div("width:20px;height:10px;overflow-x:clip", vec![
            div("width:40px;height:40px;margin-left:20px;transform:rotate(45deg)", vec![])])])]));
    let size = node(&tree, 1).scroll_size();
    near(size.width, 20., "direct: x ends at the clip edge");
    near(size.height, 28.28, "direct: y ends at the clipped triangle's lowest vertex");
    // Clipped on both axes 10px beyond its 10x20 box, the window reaches y 30; the triangle's
    // true vertices still end at 28.28.
    let tree = layout(&div("", vec![div("width:10px;height:10px;overflow:scroll", vec![
        div("width:10px;height:20px;overflow:clip;overflow-clip-margin:10px", vec![
            div("width:40px;height:40px;margin-left:20px;transform:rotate(45deg)", vec![])])])]));
    let size = node(&tree, 1).scroll_size();
    near(size.width, 20., "both axes: x ends at the clip edge");
    near(size.height, 28.28, "both axes: y ends at the triangle's lowest vertex, not the window's edge");
    // The same clipper under an ancestor turned -45deg about (5, 5): the triangle's far vertex goes to
    // x 32.07 and the clipper's own box down to y 19.14; turning the clipped bounds would reach 24.99.
    let tree = layout(&div("", vec![div("width:10px;height:10px;overflow:scroll", vec![
        div("width:10px;height:10px;transform:rotate(-45deg)", vec![
            div("width:10px;height:20px;overflow:clip;overflow-clip-margin:10px", vec![
                div("width:40px;height:40px;margin-left:20px;transform:rotate(45deg)", vec![])])])])]));
    let size = node(&tree, 1).scroll_size();
    near(size.width, 32.07, "both axes, turned: x at the triangle's far vertex");
    near(size.height, 19.14, "both axes, turned: y at the clipper's own box, not the turned bounds");
    // Nested windows: the inner clip (30px beyond its box) leaves a square of the translated 100px
    // box that still fills the outer window (10px beyond), whose 20x20 survives.
    let tree = layout(&div("", vec![div("width:10px;height:10px;overflow:scroll", vec![
        div("width:10px;height:10px;overflow:clip;overflow-clip-margin:10px", vec![
            div("width:10px;height:10px;overflow:clip;overflow-clip-margin:30px", vec![
                div("width:100px;height:100px;transform:translate(-40px,-40px)", vec![])])])])]));
    let size = node(&tree, 1).scroll_size();
    near(size.width, 20., "nested clips: x to the outer window's edge");
    near(size.height, 20., "nested clips: y to the outer window's edge");
}

// C2.2: flex percentage bases.

#[test]
fn c2_flex_percentage_zero_basis_preserves_indefinite_main_size() {
    let item_width = |container: &str, flex: &str| {
        let tree = layout(&div("", vec![div(format!("display:flex;flex-direction:column;writing-mode:vertical-rl;{container}"),
            vec![div(format!("flex:{flex};min-width:0;min-height:0;font-size:14px;line-height:14px"), vec![N::Text("X")])])]));
        rect(&tree, 2).width
    };
    // The column's main axis is its auto block size: a 0% basis has nothing to resolve
    // against and falls back to the 14px line, while 0px is an absolute zero.
    for grow in ["0", "0.5", "1"] {
        near(item_width("", &format!("{grow} 1 0%")), 14., &format!("flex: {grow} 1 0%"));
        near(item_width("", &format!("{grow} 1 0px")), 0., &format!("flex: {grow} 1 0px"));
    }
    near(item_width("", "0"), 14., "flex: 0");
    near(item_width("width:100px", "0 0 25%"), 25., "a definite main size resolves 25%");
}

#[test]
fn c2_flex_percentage_gap_uses_the_corresponding_physical_basis() {
    let items = || vec![div("width:50px;height:50px;flex:none", vec![]), div("width:50px;height:50px;flex:none", vec![])];
    let scene = |container: String| layout(&div("", vec![div(container, items())]));
    // vertical-lr column: the main axis is x, the block size.
    let auto = scene("display:flex;flex-direction:column;writing-mode:vertical-lr;row-gap:20%".into());
    near(rect(&auto, 2).x - rect(&auto, 1).x, 0., "vertical auto: first item");
    near(rect(&auto, 3).x - rect(&auto, 1).x, 50., "vertical auto: 20% of an indefinite width is zero");
    near(node(&auto, 1).content_box.width, 100., "vertical auto: content width");
    let fixed = scene("display:flex;flex-direction:column;writing-mode:vertical-lr;row-gap:20%;width:150px".into());
    near(rect(&fixed, 3).x - rect(&fixed, 1).x, 80., "vertical 150px: a 30px gap");
    // horizontal column: the main axis is y.
    let auto = scene("display:flex;flex-direction:column;row-gap:20%".into());
    near(rect(&auto, 3).y - rect(&auto, 2).y, 50., "horizontal auto: 20% of an indefinite height is zero");
    let fixed = scene("display:flex;flex-direction:column;row-gap:20%;height:150px".into());
    near(rect(&fixed, 3).y - rect(&fixed, 2).y, 80., "horizontal 150px: a 30px gap");
}

#[test]
fn c2_flex_stretched_vertical_root_and_post_flex_widths_resolve_percentages() {
    let items = || vec![div("flex:0 0 25%", vec![]), div("display:flex;flex-direction:column;flex:1 1 auto",
        vec![div("width:50%;flex:none", vec![div("width:40px;height:10px", vec![])])])];
    let flex = "display:flex;flex-direction:column;writing-mode:vertical-lr;height:200px";
    // With a definite height the root stretches into the 400px initial containing block: a
    // definite width.
    let root = layout(&div(flex, items()));
    near(rect(&root, 0).width, 400., "root: the stretched width");
    near(rect(&root, 1).width, 100., "root: a 25% basis of the definite width");
    near(rect(&root, 2).width, 300., "root: the auto-basis item grows into the rest");
    near(rect(&root, 3).width, 150., "root: 50% of the item's definite post-flex width (Flexbox 9.8)");
    // Under a horizontal parent the same box is an orthogonal flow sized by its contents.
    let nested = layout(&div("", vec![div(flex, items())]));
    near(rect(&nested, 2).width, 0., "nested: a 25% basis of an indefinite width is the content");
    near(rect(&nested, 3).width, 40., "nested: the auto-basis item keeps its content width");
    near(rect(&nested, 4).width, 40., "nested: 50% of an indefinite post-flex width is the content");
}


#[test]
fn c2_flex_vertical_block_item_post_flex_width_is_definite_only_as_flexbox_9_8_says() {
    let scene = |container: &str| layout(&div("", vec![div(format!("display:flex;flex-direction:column;\
        writing-mode:vertical-lr;height:100px{container}"), vec![div("flex:none", vec![
            div("width:50%;height:10px", vec![]), div("width:40px;height:10px", vec![])])])]));
    // An orthogonal container sized by its contents has an indefinite main size, and the item's
    // content basis is not definite either: its post-flex width gives no percentage basis.
    let auto = scene("");
    near(rect(&auto, 2).width, 40., "indefinite: the item takes its content width");
    near(rect(&auto, 3).width, 0., "indefinite: 50% of the post-flex width behaves as auto");
    let fixed = scene(";width:200px");
    near(rect(&fixed, 2).width, 40., "definite: the item keeps its content width");
    near(rect(&fixed, 3).width, 20., "definite: 50% of the item's 40px post-flex width");
}

// C2.3: vertical line geometry for atomic inlines.

#[test]
fn c2_vertical_atomic_rectangles_keep_size_and_source_order() {
    let block = |color: &str| span(format!("display:inline-block;width:15px;height:45px;background:{color}"), vec![]);
    let item = |first: &str, second: &str| div("line-height:0;float:right", vec![block(first), br(), block(second)]);
    let scene = |flow: &str| layout(&div("", vec![div(
        format!("display:flex;flex-flow:{flow};writing-mode:vertical-rl;border:2px solid;height:90px"),
        vec![item("orange", "grey"), item("blue", "yellow")])]));
    // Ids: orange 3, grey 5, blue 7, yellow 9. Each item's first line is its right column.
    let at = |x: f32, y: f32| Rect::new(2. + x, 2. + y, 15., 45.);
    let row = scene("row");
    near_rect(node(&row, 1).content_box, Rect::new(2., 2., 30., 90.), "row: the 30x90 interior");
    for (id, want, what) in [(3, at(15., 0.), "orange"), (5, at(0., 0.), "grey"), (7, at(15., 45.), "blue"), (9, at(0., 45.), "yellow")] {
        near_rect(rect(&row, id), want, &format!("row: {what}"));
    }
    let reverse = scene("row-reverse");
    for (id, want, what) in [(3, at(15., 45.), "orange"), (5, at(0., 45.), "grey"), (7, at(15., 0.), "blue"), (9, at(0., 0.), "yellow")] {
        near_rect(rect(&reverse, id), want, &format!("row-reverse: {what}"));
    }
}

#[test]
fn c2_vertical_atomic_inline_does_not_rotate_its_subtree() {
    let tree = layout(&div("", vec![div("writing-mode:vertical-lr;height:40px;line-height:0", vec![
        div("display:inline-block;writing-mode:horizontal-tb;width:12px;height:20px", vec![div("width:3px;height:5px", vec![])]),
        div("display:inline-block;width:12px;height:20px", vec![]),
    ])]));
    let (first, nested, second) = (rect(&tree, 2), rect(&tree, 3), rect(&tree, 4));
    assert_eq!((first.width, first.height), (12., 20.), "the horizontal atom keeps its physical size");
    assert_eq!((second.width, second.height), (12., 20.), "the vertical atom keeps its physical size");
    near(second.y - first.y, 20., "the second atom advances by the first one's height");
    near(second.x, first.x, "both atoms sit in the same column");
    near_rect(nested, Rect::new(first.x, first.y, 3., 5.), "the nested child stays at its parent's origin");
}

#[test]
fn c2_vertical_atomic_margins_take_the_line_over_and_under_sides() {
    // Line-over is the right side in both modes, so margin-right is over and margin-left under,
    // whichever side is block-start.
    for mode in ["vertical-lr", "vertical-rl"] {
        for (margin, x) in [("margin-left:5px", 5.), ("margin-right:5px", 0.)] {
            let tree = layout(&div("", vec![div(format!("writing-mode:{mode};height:40px;line-height:0"), vec![
                span(format!("display:inline-block;width:12px;height:20px;{margin}"), vec![])])]));
            let what = format!("{mode}, {margin}");
            near(rect(&tree, 1).width, 17., &format!("{what}: the column holds the margin box"));
            near(offset(&tree, 2, 1).x, x, &format!("{what}: the atom keeps its physical side"));
        }
    }
}

#[test]
fn c2_vertical_soft_hyphen_inside_a_projected_run_ends_its_own_line() {
    // 6px per character in a 30px inline size: "xx aaa" does not fit, "aaa" and its hyphen do.
    let lines = |mode: &str| {
        let tree = layout(&div("", vec![div(format!("writing-mode:{mode};width:30px;height:30px;font-size:10px;\
            line-height:10px;hyphens:manual"), vec![N::Text("xx aaa\u{ad}bbb")])]));
        painted_lines(&tree)
    };
    let texts = |lines: &[(Rect, Vec<(Rect, String)>)]| lines.iter().map(|(_, runs)| line_text(runs)).collect::<Vec<_>>();
    let horizontal = texts(&lines("horizontal-tb"));
    assert_eq!(horizontal.len(), 3, "horizontal: three lines, {horizontal:?}");
    assert!(horizontal[1].starts_with("aaa") && horizontal[1].trim_end().len() > 3, "horizontal: a visible hyphen, {horizontal:?}");
    for mode in ["vertical-rl", "vertical-lr"] {
        let vertical = lines(mode);
        assert_eq!(texts(&vertical), horizontal, "{mode}: the same lines and hyphen");
        let (line, runs) = &vertical[1];
        let (last, _) = runs.last().unwrap();
        near(last.y - line.y, 18., &format!("{mode}: the hyphen follows the third letter of its own column"));
    }
}

#[test]
fn c2_vertical_atomic_percentages_use_the_line_box_bases() {
    // The parent's block size (its width) is indefinite: a 50% width behaves as auto.
    let tree = layout(&div("", vec![div("writing-mode:vertical-lr;height:100px", vec![
        span("display:inline-block;width:50%;height:20px", vec![div("width:30px;height:10px", vec![])])])]));
    near(rect(&tree, 2).width, 30., "a non-replaced atom: content width, not 50% of the viewport");
    // A replaced atom's percentage padding resolves against the line's inline size, the 200px height.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:200px", vec![
        N::Img("padding-left:10%;padding-top:5%", Size::new(30., 10.))])]));
    let img = rect(&tree, 2);
    near(img.width, 50., "a replaced atom: 30px plus 10% of the 200px inline size");
    near(img.height, 20., "a replaced atom: 10px plus 5% of the 200px inline size");
    // Measuring the shrink-to-fit height uses the 100px width too: a 2:1 image at 50% is 50x25 in
    // both passes, and the column is its 25px.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;width:100px", vec![N::Img("width:50%", Size::new(40., 20.))])]));
    near_rect(offset(&tree, 2, 1), Rect::new(50., 0., 50., 25.), "a 50% image against the definite width");
    near(rect(&tree, 1).height, 25., "the measured column holds the image");
    // With no definite width, a percentage width is auto: an inline-grid takes its 20px content.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:100px", vec![
        span("display:inline-grid;writing-mode:horizontal-tb;width:50%", vec![div("width:20px;height:10px", vec![])])])]));
    near(rect(&tree, 2).width, 20., "an inline-grid: content width, not 50% of the viewport");
    // A 10x5 image's border-box minimum of 40px holds its 20px padding (10% of the 200px inline
    // size): 20px of content, 10px tall at its ratio.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:200px", vec![
        N::Img("box-sizing:border-box;width:50%;min-width:40px;padding-left:10%", Size::new(10., 5.))])]));
    let img = rect(&tree, 2);
    near(img.width, 40., "a border-box minimum with percentage padding");
    near(img.height, 10., "its content height at the 2:1 ratio");
    // A column flex item's content height is measured at its 100px width as well: through a 100%
    // wrapper the 50% image is 50x25, so the item is 25px tall.
    let tree = layout(&div("", vec![div("display:flex;flex-direction:column", vec![div("writing-mode:vertical-rl;width:100px",
        vec![div("width:100%", vec![N::Img("width:50%", Size::new(40., 20.))])])])]));
    near(rect(&tree, 2).height, 25., "a column flex item's content height at its definite width");
}

#[test]
fn c2_vertical_negative_letter_spacing_keeps_interior_glyph_origins() {
    // 6px glyphs: each cluster, the space included, advances 6 + spacing; the line end restores or
    // trims the last spacing on the last cluster only, never on the separator inside the run.
    for (spacing, step) in [(-2., 4.), (2., 8.)] {
        let tree = layout(&div("", vec![div(format!("writing-mode:vertical-rl;height:100px;font-size:10px;\
            line-height:10px;letter-spacing:{spacing}px"), vec![N::Text("ab cd")])]));
        let lines = painted_lines(&tree);
        let runs = &lines[0].1;
        assert_eq!(line_text(runs), "ab cd", "{spacing}px: one column");
        for (i, (r, _)) in runs.iter().enumerate() {
            near(r.y - runs[0].0.y, step * i as f32, &format!("{spacing}px: cluster {i} keeps its origin"));
        }
        near(runs[4].0.height, 6., &format!("{spacing}px: the last cluster ends without spacing"));
    }
}

#[test]
fn c2_vertical_justified_runs_widen_only_their_separators() {
    // Three 12px words and two spaces (48px) fill a 60px column: each space widens by 6px. A
    // right-to-left line keeps its words in one reordered run, separators inside it.
    for text in ["ab cd ef gh", "\u{5d0}\u{5d1} \u{5d2}\u{5d3} \u{5d4}\u{5d5} \u{5d6}\u{5d7}"] {
        let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:60px;font-size:10px;line-height:10px;\
            text-align:justify", vec![N::Text(text)])]));
        let lines = painted_lines(&tree);
        let runs = &lines[0].1;
        assert_eq!(runs.iter().filter(|(_, t)| !t.trim().is_empty()).count(), 6, "{text:?}: three words in the first column");
        for (r, t) in runs {
            near(r.height, if t.trim().is_empty() { 12. } else { 6. }, &format!("{text:?}: {t:?} advance"));
        }
        let (top, bottom) = runs.iter().fold((f32::MAX, f32::MIN), |(a, b), (r, _)| (a.min(r.y), b.max(r.bottom())));
        near(bottom - top, 60., &format!("{text:?}: the column is filled"));
    }
    // A run's extra is its tab stop's alone, unjustified or before a preserved newline (a line the
    // breaker aligns as a last line): the space before the tab keeps its 6px.
    for (align, text) in [("", "a \tb"), ("text-align:justify", "a \tb\nc")] {
        let tree = layout(&div("", vec![div(format!("writing-mode:vertical-rl;height:100px;font-size:10px;\
            line-height:10px;white-space:pre;{align}"), vec![N::Text(text)])]));
        let runs = &painted_lines(&tree)[0].1;
        assert_eq!(line_text(runs), "a  b", "{text:?}: a, the space, the tab, b");
        near(runs[1].0.height, 6., &format!("{text:?}: the space keeps its natural advance"));
        near(runs[2].0.y - runs[1].0.y, 6., &format!("{text:?}: the tab starts after the space"));
        near(runs[3].0.y, runs[2].0.bottom(), &format!("{text:?}: b follows the tab stop"));
    }
    // Justification widens no separator before a line's last tab: "a \tb cc" broken before "dd" in
    // 80px keeps the space before the tab at 6px, and the one space after it takes all 8px.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:80px;font-size:10px;line-height:10px;\
        white-space:pre-wrap;text-align:justify", vec![N::Text("a \tb cc dd")])]));
    let runs = &painted_lines(&tree)[0].1;
    near(runs[1].0.height, 6., "justified: the space before the tab keeps its natural advance");
    near(runs[2].0.bottom() - runs[0].0.y, 48., "justified: the tab ends at its 48px stop");
    near(runs[4].0.height, 14., "justified: the separator after the tab takes the extra");
    // A `::first-line` text-transform lays the first line out from its own segments ("A  B"); the
    // space before the tab still keeps its 6px.
    let first_line = |css: &str, text: &str| {
        let engine = StyleEngine::new();
        let vp = ViewportCtx { width: 400.0, height: 300.0, ..Default::default() };
        let outer = engine.compute_style(El("div"), None, &parse_inline_style(""), vp);
        let mut style = engine.compute_style(El("div"), Some(&outer), &parse_inline_style(css), vp);
        let mut first = style.clone();
        std::sync::Arc::make_mut(&mut first.inherited).text_transform = makepad_web_css::TextTransform::Uppercase;
        style.box_style.ext.get_or_insert_with(Default::default).first_line = Some(std::sync::Arc::new(first));
        let input = LayoutInputNode::element(0, "div", outer, vec![LayoutInputNode::element(1, "div", style,
            vec![LayoutInputNode::text(2, text)])]);
        compute_layout(&input, Size::new(400.0, 300.0), &mut FixedTextMeasurer)
    };
    let tree = first_line("writing-mode:vertical-rl;height:100px;font-size:10px;line-height:10px;white-space:pre;\
        text-align:justify", "a \tb\nc");
    let runs = &painted_lines(&tree)[0].1;
    assert_eq!(line_text(runs), "A  B", "the first line's own text");
    near(runs[1].0.height, 6., "first-line: the space keeps its natural advance");
    near(runs[2].0.y - runs[1].0.y, 6., "first-line: the tab starts after the space");
    // An ellipsis cutting an earlier line of the text (dropping " y") leaves the tab its own: the
    // space before it keeps 6px, broken at a newline or wrapped, and under a `::first-line`.
    let clip = "writing-mode:vertical-rl;height:60px;font-size:10px;line-height:10px;overflow:hidden;\
        text-overflow:ellipsis";
    let (pre, wrap) = ("xxxxxxxxxx y\na \tb", "xxxxxxxxxxxx y\na \tb");
    for (ws, text, upper) in [("pre", pre, false), ("pre", pre, true), ("pre-wrap", wrap, false), ("break-spaces", wrap, false)] {
        let css = format!("{clip};white-space:{ws}");
        let tree = if upper { first_line(&css, text) } else { layout(&div("", vec![div(css, vec![N::Text(text)])])) };
        let lines = painted_lines(&tree);
        let label = format!("{ws} ellipsis, first-line {upper}");
        assert!(line_text(&lines[0].1).ends_with('\u{2026}'), "{label}: the first line is cut");
        let runs = &lines.iter().find(|(_, runs)| line_text(runs).starts_with('a')).expect(&label).1;
        assert_eq!(line_text(runs), "a  b", "{label}: a, the space, the tab, b");
        near(runs[1].0.height, 6., &format!("{label}: the space keeps its natural advance"));
        near(runs[2].0.y - runs[1].0.y, 6., &format!("{label}: the tab starts after the space"));
    }
    // A block ellipsis ends the clamped line after its tab, which keeps its stop, also where the
    // line's alignment moves the runs to make room for it, or justification adds to it.
    for align in ["", "center", "right", "justify"] {
        let tree = layout(&div("", vec![div(format!("writing-mode:vertical-rl;height:100px;font-size:10px;\
            line-height:10px;white-space:pre;line-clamp:1;text-align:{align}"), vec![N::Text("a \tb\nc")])]));
        let runs = &painted_lines(&tree)[0].1;
        assert_eq!(line_text(runs), "a  b\u{2026}", "line-clamp {align}: the line ends with the ellipsis");
        near(runs[1].0.height, 6., &format!("line-clamp {align}: the space keeps its natural advance"));
        near(runs[3].0.y - runs[0].0.y, 48., &format!("line-clamp {align}: b starts at the tab stop"));
    }
    // Justifying the clamped line expands only the separator after its last tab (the run "b "):
    // the ellipsis then ends the 100px column.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:100px;font-size:10px;line-height:10px;\
        white-space:pre;line-clamp:1;text-align:justify", vec![N::Text("a \tb \nc")])]));
    let runs = &painted_lines(&tree)[0].1;
    assert_eq!(line_text(runs), "a  b \u{2026}", "justified clamp: the line ends with the ellipsis");
    near(runs[1].0.height, 6., "justified clamp: the space before the tab keeps its natural advance");
    near(runs[3].0.y - runs[0].0.y, 48., "justified clamp: b starts at the tab stop");
    near(runs[4].0.height, 40., "justified clamp: the separator after b takes the 34px extra");
    near(runs[5].0.bottom() - runs[0].0.y, 100., "justified clamp: the ellipsis ends the column");
    // An inline ellipsis takes the elided run's node and place: the custom marker "a  " stands where
    // the tab run "a  " of the second text node was, with its width, and is no tab run.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:24px;font-size:10px;line-height:10px;\
        white-space:pre;tab-size:4;overflow:hidden;text-overflow:\"a  \"", vec![N::Text("x"), N::Text("a \tb")])]));
    let runs = &painted_lines(&tree)[0].1;
    assert_eq!(line_text(runs), "xa  ", "custom ellipsis: x, then the marker");
    for (r, t) in runs {
        near(r.height, 6., &format!("custom ellipsis: {t:?} keeps its advance"));
    }
}

#[test]
fn c2_vertical_nested_auto_inline_blocks_lay_each_level_out_once() {
    fn nest(depth: usize) -> N {
        if depth == 0 { N::Text("x") } else { span("display:inline-block", vec![nest(depth - 1)]) }
    }
    const DEPTH: usize = 12;
    let (tree, profile) = layout_counted(&div("", vec![div("writing-mode:vertical-rl;font-size:10px;line-height:10px",
        vec![nest(DEPTH)])]));
    // Ids: the container 1, the atoms 2..=13, the text 14. Every level is one 10x6 column.
    for id in 2..2 + DEPTH as u32 {
        near_rect(offset(&tree, id, 1), Rect::new(0., 0., 10., 6.), &format!("atom {id}"));
    }
    // Measuring a level sizes its atom on the inline axis alone, and only its line pass lays it out:
    // a laid-out count linear in the depth, where laying each subtree out per pass doubled it.
    assert!(profile.ifc_boxes as usize <= 2 * (DEPTH + 1), "{} inline layouts for {DEPTH} levels", profile.ifc_boxes);

    // Through a block at each level, the atom's height comes from its block's intrinsic sizes,
    // which size the next atom on the inline axis alone rather than lay its subtree out.
    fn wrapped(depth: usize) -> N {
        if depth == 0 { N::Text("x") } else { span("display:inline-block", vec![div("", vec![wrapped(depth - 1)])]) }
    }
    let (tree, profile) = layout_counted(&div("", vec![div("writing-mode:vertical-rl;font-size:10px;line-height:10px",
        vec![wrapped(DEPTH)])]));
    // Ids: the container 1, then an atom and its block per level (2..=25), the text 26.
    for id in 2..2 + 2 * DEPTH as u32 {
        near_rect(offset(&tree, id, 1), Rect::new(0., 0., 10., 6.), &format!("wrapped box {id}"));
    }
    assert!(profile.bfc_boxes as usize <= 3 * (DEPTH + 1), "{} block layouts for {DEPTH} wrapped levels", profile.bfc_boxes);

    // A percentage minimum, or a column shorter than the content, changes an atom's constraints
    // between the passes; measurement still lays no atom out, multicol ones included, so each
    // level is laid out once.
    fn chain(depth: usize, style: &'static str, leaf: &'static str) -> N {
        if depth == 0 { N::Text(leaf) } else { span(style, vec![chain(depth - 1, style, leaf)]) }
    }
    for (column, style, leaf) in [("", "display:inline-block;min-width:1%", "x"), ("height:20px", "display:inline-block", "x x x x x x"),
        ("", "display:inline-block;column-count:1", "x")] {
        let (_, profile) = layout_counted(&div("", vec![div(format!("writing-mode:vertical-rl;font-size:10px;\
            line-height:10px;{column}"), vec![chain(DEPTH, style, leaf)])]));
        let laid_out = profile.bfc_boxes.max(profile.ifc_boxes) as usize;
        assert!(laid_out <= 3 * (DEPTH + 1), "{laid_out} layouts for {DEPTH} levels of {style:?} {column:?}");
    }
}

// C2.4: static positions in vertical lines.

/// The physical rectangle of node `id` relative to node `cb`'s border box.
fn offset(tree: &PaintableTree, id: u32, cb: u32) -> Rect {
    let (r, o) = (rect(tree, id), rect(tree, cb));
    Rect::new(r.x - o.x, r.y - o.y, r.width, r.height)
}

#[test]
fn c2_static_vertical_inline_pen_and_next_block_column() {
    // "aa" advances 12px; one 10px column. Ids: container 1, text 2, abspos 3.
    let anchor = |mode: &str, indent: u32, abspos: N| {
        let tree = layout(&div("", vec![div(format!("position:relative;writing-mode:{mode};height:60px;width:40px;\
            font-size:10px;line-height:10px;text-indent:{indent}px"), vec![N::Text("aa"), abspos])]));
        offset(&tree, 3, 1)
    };
    let inline = || span("position:absolute;width:4px;height:4px", vec![]);
    let block = || div("position:absolute;width:4px;height:4px", vec![]);
    for (indent, pen) in [(0, 12.), (6, 18.)] {
        // vertical-lr: the line's block-start edge is its left side; the next column starts at x=10.
        near_rect(anchor("vertical-lr", indent, inline()), Rect::new(0., pen, 4., 4.), &format!("lr inline, indent {indent}"));
        near_rect(anchor("vertical-lr", indent, block()), Rect::new(10., 0., 4., 4.), &format!("lr block, indent {indent}"));
        // vertical-rl: both edges are measured from the container's right edge at x=40.
        near_rect(anchor("vertical-rl", indent, inline()), Rect::new(36., pen, 4., 4.), &format!("rl inline, indent {indent}"));
        near_rect(anchor("vertical-rl", indent, block()), Rect::new(26., 0., 4., 4.), &format!("rl block, indent {indent}"));
    }
}

#[test]
fn c2_static_vertical_inline_anchor_resolves_explicit_self_alignment() {
    // "aa" leaves the pen at y=12; the inline axis is y, so justify-self aligns the 4px box there.
    for (mode, x) in [("vertical-lr", 0.), ("vertical-rl", 36.)] {
        for (justify, y) in [("start", 12.), ("center", 10.), ("end", 8.)] {
            let tree = layout(&div("", vec![div(format!("position:relative;writing-mode:{mode};height:60px;width:40px;\
                font-size:10px;line-height:10px"), vec![N::Text("aa"),
                span(format!("position:absolute;width:4px;height:4px;justify-self:{justify}"), vec![])])]));
            near_rect(offset(&tree, 3, 1), Rect::new(x, y, 4., 4.), &format!("{mode}, justify-self:{justify}"));
        }
    }
}

#[test]
fn c2_static_relative_inline_owner_moves_anchor_once() {
    // vertical-lr: inset-block-start is left and inset-inline-start is top, so the owner moves by (2, 2).
    let scene = |shift: bool, nested: bool, abspos: &str| {
        let owner = format!("position:relative;{}", if shift { "inset-block-start:2px;inset-inline-start:2px" } else { "" });
        let abs = span(abspos.to_owned(), vec![]);
        let content = if nested { vec![span("", vec![N::Text("aa"), abs])] } else { vec![N::Text("aa"), abs] };
        let tree = layout(&div("", vec![div("position:relative;writing-mode:vertical-lr;height:60px;\
            font-size:10px;line-height:10px", vec![N::Text("xx"), span(owner, content)])]));
        // Ids: container 1, "xx" 2, owner 3, then the nested span 4 when present.
        let abs_id = if nested { 6 } else { 5 };
        (offset(&tree, 3, 1), offset(&tree, abs_id, 1))
    };
    for nested in [false, true] {
        let ((owner, abs), (moved_owner, moved_abs)) = (scene(false, nested, "position:absolute;width:4px;height:4px"),
            scene(true, nested, "position:absolute;width:4px;height:4px"));
        let what = if nested { "surrounding span" } else { "immediate owner" };
        near_rect(moved_owner, Rect::new(owner.x + 2., owner.y + 2., owner.width, owner.height), &format!("{what}: owner moves by (2, 2)"));
        near_rect(moved_abs, Rect::new(abs.x + 2., abs.y + 2., 4., 4.), &format!("{what}: the abspos moves by the same vector once"));
        // An explicit top inset positions y in the owner's containing block; x keeps following the anchor.
        let ((owner, abs), (moved_owner, moved_abs)) = (scene(false, nested, "position:absolute;width:4px;height:4px;top:7px"),
            scene(true, nested, "position:absolute;width:4px;height:4px;top:7px"));
        near(abs.y - owner.y, 7., &format!("{what}: top:7px"));
        near(moved_abs.y - moved_owner.y, 7., &format!("{what}: top:7px with the owner moved"));
        near(moved_abs.x - abs.x, 2., &format!("{what}: the auto block axis follows the static anchor"));
    }
}

#[test]
fn c2_static_fragmented_inline_cb_uses_first_and_last_edges() {
    // Ids: container 1, "xx" 2, positioned span 3, "aa" 4, br 5, "aaaaa" 6, br 7, "aaaa" 8, abspos 9.
    let cb = |direction: &str, before: &'static str| {
        let tree = layout(&div("", vec![div(format!("writing-mode:vertical-rl;direction:{direction};height:60px;\
            font-size:10px;line-height:10px"), vec![N::Text(before), span("position:relative", vec![
                N::Text("aa"), br(), N::Text("aaaaa"), br(), N::Text("aaaa"), div("position:absolute;inset:0", vec![]),
            ])])]));
        offset(&tree, 9, 1)
    };
    // The first fragment's inline-start edge (12) and the last one's inline-end edge (24); the
    // 30px middle fragment does not widen the interval. Three columns give a 30px block extent.
    near_rect(cb("ltr", "xx"), Rect::new(0., 12., 30., 12.), "ltr: first and last fragment edges");
    // rtl runs bottom to top: the edges mirror to 60 - 12 and 60 - 24. Right-to-left letters
    // precede the span, so "aa" follows them visually instead of joining one Latin run (UAX #9).
    near_rect(cb("rtl", "\u{5d0}\u{5d0}"), Rect::new(0., 36., 30., 12.), "rtl: mirrored logical edges");
}

// C2.5: clamping and ellipsis against the logical dimensions.

/// Every painted line box in tree order: its physical rectangle and its text runs, in order.
fn painted_lines(tree: &PaintableTree) -> Vec<(Rect, Vec<(Rect, String)>)> {
    tree.nodes.iter().flat_map(|n| &n.lines).map(|l| (l.rect, l.items.iter().filter_map(|i| match i {
        LineItem::Text(t) => Some((t.rect, t.text.clone())),
        _ => None,
    }).collect::<Vec<_>>())).filter(|(_, runs)| !runs.is_empty()).collect()
}

fn line_text(runs: &[(Rect, String)]) -> String {
    runs.iter().map(|(_, t)| t.as_str()).collect()
}

#[test]
fn c2_clamp_vertical_count_and_auto_commit_the_same_two_columns() {
    let flat = || vec![N::Text("A"), br(), N::Text("B"), br(), N::Text("C"), br(), N::Text("D")];
    let nested = || vec![N::Text("A"), div("", vec![N::Text("B"), br(), N::Text("C"), br(), N::Text("D")])];
    for mode in ["vertical-lr", "vertical-rl"] {
        for clamp in ["line-clamp:2", "line-clamp:auto;max-block-size:20px"] {
            for (shape, content) in [("flat", flat()), ("nested", nested())] {
                let what = format!("{mode}, {clamp}, {shape}");
                let tree = layout(&div("", vec![div(format!("writing-mode:{mode};{clamp};height:60px;\
                    font-size:10px;line-height:10px"), content)]));
                let lines = painted_lines(&tree);
                let texts: Vec<String> = lines.iter().map(|(_, runs)| line_text(runs)).collect();
                assert_eq!(texts, ["A", "B\u{2026}"], "{what}: the visible content, with no C or D painted");
                near(node(&tree, 1).content_box.width, 20., &format!("{what}: the visible block extent"));
                let step = if mode == "vertical-lr" { 10. } else { -10. };
                near(lines[1].0.x - lines[0].0.x, step, &format!("{what}: the second column follows the first"));
            }
        }
    }
}

#[test]
fn c2_clamp_vertical_walks_nested_wrappers_sibling_leaves_and_block_end_edges() {
    let leaf = |t: &'static str| div("", vec![N::Text(t)]);
    for mode in ["vertical-lr", "vertical-rl"] {
        let scene = |clamp: &str, content: Vec<N>| {
            let tree = layout(&div("", vec![div(format!("writing-mode:{mode};{clamp};height:60px;\
                font-size:10px;line-height:10px"), content)]));
            let texts: Vec<String> = painted_lines(&tree).iter().map(|(_, runs)| line_text(runs)).collect();
            (texts, node(&tree, 1).content_box.width)
        };
        for clamp in ["line-clamp:2", "line-clamp:auto;max-block-size:20px"] {
            let what = format!("{mode}, {clamp}");
            let (texts, width) = scene(clamp, vec![div("", vec![div("", vec![N::Text("A"), br(), N::Text("B"), br(), N::Text("C")])])]);
            assert_eq!(texts, ["A", "B\u{2026}"], "{what}: a leaf inside two wrappers");
            near(width, 20., &format!("{what}: two wrappers shrink to the kept columns"));
            let (texts, width) = scene(clamp, vec![leaf("A"), leaf("B"), leaf("C")]);
            assert_eq!(texts, ["A", "B\u{2026}"], "{what}: the last kept line ends at a sibling boundary");
            near(width, 20., &format!("{what}: sibling leaves"));
        }
        let auto = "line-clamp:auto;max-block-size:25px";
        // B ends at 20, but its box closes with 10px of block-end padding: 30 > 25.
        let (texts, width) = scene(auto, vec![div("padding-block-end:10px", vec![N::Text("A"), br(), N::Text("B")]), leaf("C")]);
        assert_eq!(texts, ["A\u{2026}"], "{mode}: a block-end edge closes the last kept line");
        near(width, 20., &format!("{mode}: the kept column and its block-end padding"));
        // A child whose first line cannot fit keeps nothing; the previous sibling takes the ellipsis.
        let (texts, _) = scene(auto, vec![leaf("A"), div("padding-block-start:20px", vec![N::Text("B")])]);
        assert_eq!(texts, ["A\u{2026}"], "{mode}: no line of the second child fits");
        let (texts, width) = scene(auto, vec![div("padding-block-start:30px", vec![N::Text("A")])]);
        assert!(texts.is_empty(), "{mode}: no line fits at all, {texts:?}");
        near(width, 0., &format!("{mode}: nothing is kept"));
    }
}

#[test]
fn c2_clamp_vertical_marker_and_inline_overflow_use_inline_extent() {
    // 6px per character in a 24px inline extent: three and four fit, five overflow.
    for (text, want) in [("xxx", "xxx"), ("xxxx", "xxxx"), ("xxxxx", "xxx\u{2026}")] {
        let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:24px;font-size:10px;line-height:10px;\
            overflow:hidden;text-overflow:ellipsis;white-space:nowrap", vec![N::Text(text)])]));
        let lines = painted_lines(&tree);
        assert_eq!(lines.len(), 1, "{text}: one column");
        assert_eq!(line_text(&lines[0].1), want, "{text}: the overflow ellipsis at the inline end");
    }
    // A string block ellipsis is laid out like the same text written as content.
    for marker in [" +", " e\u{301}"] {
        let clamped = layout(&div("", vec![div(format!("writing-mode:vertical-rl;height:60px;font-size:10px;\
            line-height:10px;line-clamp:1 \"{marker}\""), vec![N::Text("ab"), br(), N::Text("cd")])]));
        let literal = layout(&div("", vec![div("writing-mode:vertical-rl;height:60px;font-size:10px;line-height:10px",
            vec![N::Text(if marker == " +" { "ab +" } else { "ab e\u{301}" })])]));
        let (clamped, literal) = (painted_lines(&clamped), painted_lines(&literal));
        assert_eq!(clamped.len(), 1, "{marker:?}: one visible column");
        assert_eq!(clamped[0].1, literal[0].1, "{marker:?}: the marker's runs, advances and positions match the literal text");
        let last = marker.trim_start();
        assert_eq!(clamped[0].1.iter().filter(|(_, t)| t == last).count(), 1, "{marker:?}: exactly one marker, its grapheme intact");
    }
}

#[test]
fn c2_clamp_vertical_auto_keeps_a_fitting_box_whole_and_cuts_before_a_fixed_one() {
    let leaf = |t: &'static str| div("", vec![N::Text(t)]);
    for mode in ["vertical-lr", "vertical-rl"] {
        let scene_in = |width: &str, content: Vec<N>| {
            let tree = layout(&div("", vec![div(format!("writing-mode:{mode};line-clamp:auto;max-block-size:25px;\
                height:60px;font-size:10px;line-height:10px;{width}"), content)]));
            let texts: Vec<String> = painted_lines(&tree).iter().map(|(_, runs)| line_text(runs)).collect();
            (texts, node(&tree, 1).content_box.width)
        };
        let scene = |content: Vec<N>| scene_in("", content);
        let abc = || vec![N::Text("A"), br(), N::Text("B"), br(), N::Text("C")];
        // A 40px box cannot shrink below 40px, so even its first column cannot be kept at 10..20.
        let (texts, width) = scene(vec![leaf("A"), div("width:40px", vec![N::Text("B"), br(), N::Text("C")])]);
        assert_eq!(texts, ["A\u{2026}"], "{mode}: the clamp cuts before the fixed box");
        near(width, 10., &format!("{mode}: only the first leaf is kept"));
        // A 15px box fits whole, so its overflowing third column stays; the clamp falls after D.
        let (texts, width) = scene(vec![div("width:15px", vec![N::Text("A"), br(), N::Text("B"), br(), N::Text("C")]),
            leaf("D"), leaf("E")]);
        assert_eq!(texts, ["A", "B", "C", "D\u{2026}"], "{mode}: a fitting box is kept whole");
        near(width, 25., &format!("{mode}: the fitting box and the next leaf"));
        // In this auto-width clamp a 50% width has no basis and behaves as auto: the box takes its
        // three columns and can shrink, so two are kept.
        let (texts, width) = scene(vec![div("width:50%", abc())]);
        assert_eq!(texts, ["A", "B\u{2026}"], "{mode}: an unresolved percentage width is not fixed");
        near(width, 20., &format!("{mode}: the box shrinks to its kept columns"));
        // Against the 20px basis of a definite-width clamp, a 150% minimum is 30px: the box cannot
        // shrink to fit, so the clamp cuts before it.
        let (texts, _) = scene_in("width:20px", vec![div("min-width:150%", abc())]);
        assert!(texts.is_empty(), "{mode}: a resolved percentage minimum keeps the box whole: {texts:?}");
        // `stretch(40px)` needs no basis: layout makes the box 40px, so the clamp cuts before it.
        let (texts, _) = scene(vec![leaf("A"), div("width:stretch(40px)", vec![N::Text("B"), br(), N::Text("C")])]);
        assert_eq!(texts, ["A\u{2026}"], "{mode}: a resolved stretch() width is fixed");
    }
}

#[test]
fn c2_clamp_vertical_ellipsis_fits_logical_atom_margins_and_hidden_atom_anchors_keep_their_place() {
    // "ab" (0..12), a 10px atom (12..22) whose margin-bottom is its inline-end margin (to 32), then
    // "cd" (32..44): with the marker the line needs 50 of its 48px, so it ends after the margin.
    let tree = layout(&div("", vec![div("writing-mode:vertical-rl;height:48px;font-size:10px;line-height:10px;\
        line-clamp:1", vec![N::Text("ab"), span("display:inline-block;width:10px;height:10px;margin-bottom:10px", vec![]),
        N::Text("cd"), br(), N::Text("ef")])]));
    let lines = painted_lines(&tree);
    assert_eq!(lines.len(), 1, "one visible column");
    assert_eq!(line_text(&lines[0].1), "ab\u{2026}", "the marker replaces cd");
    near(lines[0].1.last().unwrap().0.y, 32., "the marker follows the atom's inline-end margin");
    near(rect(&tree, 3).y, 12., "the kept atom stays at its pen");
    // An atom the clamp hides (after "cd" in the second column, at y 12) hoists its absolutely
    // positioned child at the static position it has when shown, in physical coordinates.
    let scene = |clamp: &str| layout(&div("", vec![div(format!("writing-mode:vertical-rl;width:20px;height:60px;\
        font-size:10px;line-height:10px{clamp}"), vec![N::Text("ab"), br(), N::Text("cd"),
        span("display:inline-block;width:10px;height:10px", vec![div("position:absolute;width:4px;height:4px", vec![])])])]));
    let (shown, clamped) = (scene(""), scene(";line-clamp:1"));
    near_rect(rect(&shown, 5), Rect::new(0., 12., 10., 10.), "shown: the atom follows cd in the left column");
    near_rect(rect(&shown, 6), Rect::new(6., 12., 4., 4.), "shown: the anchor at the atom's block-start edge");
    near_rect(rect(&clamped, 6), rect(&shown, 6), "clamped: the hoisted anchor keeps the shown position");
}

// C2.6: clamp-aware vertical baselines.

#[test]
fn c2_baseline_clamped_flex_item_exports_first_and_last_visible_columns() {
    fn atoms(n: usize) -> Vec<N> {
        let mut out = Vec::new();
        for i in 0..n {
            if i > 0 { out.push(br()); }
            out.push(span("display:inline-block;width:1em;height:1em", vec![]));
        }
        out
    }
    let clamp = "display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:3;line-clamp:3 no-ellipsis;\
        border:solid 10px;font-size:40px;overflow:hidden";
    // Ids: target 1, sibling 2, clamped participant 4. Each column is 40px; the nested shapes put
    // the last visible column inside a child, so a hidden fourth or fifth one must not count.
    let cases: [(&str, fn() -> Vec<N>, [f32; 2], f32); 5] = [
        ("five lines", || atoms(5), [105., 25.], 140.),
        ("two lines", || atoms(2), [65., 25.], 100.),
        ("wrapping div", || vec![div("", atoms(5))], [105., 25.], 140.),
        ("nested div after the first line", || { let mut v = atoms(1); v.push(div("", atoms(4))); v }, [105., 25.], 140.),
        // The third div is hidden whole; the exported baselines stay on the visible columns.
        ("hidden sibling div", || vec![div("", atoms(2)), div("", atoms(1)), div("", atoms(2))], [105., 25.], 140.),
    ];
    for (name, content, want, width) in cases {
        for (i, align) in ["first baseline", "last baseline"].into_iter().enumerate() {
            let what = format!("{name}, {align}");
            let tree = layout(&div("", vec![div(format!("display:flex;inline-size:100px;position:relative;line-height:0;\
                padding:10px;writing-mode:vertical-rl;align-items:{align}"), vec![
                div("font-size:30px", vec![span("display:inline-block;width:1em;height:1em", vec![])]),
                div(clamp, content()),
            ])]));
            near(offset(&tree, 2, 1).x, want[i], &format!("{what}: the sibling meets the visible column's baseline"));
            let participant = offset(&tree, 4, 1);
            near(participant.x, 10., &format!("{what}: the clamped participant stays at the padding edge"));
            near(participant.width, width, &format!("{what}: only the visible columns are measured"));
        }
    }
}
