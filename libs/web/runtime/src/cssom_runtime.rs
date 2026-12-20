#![forbid(unsafe_code)]
//! Runtime CSSOM & layout-bridge helpers:
//! - Tree-counting `sibling-index()` / `sibling-count()` substitution in keyframes
//! - Sticky scrollport axis resolution & unshifted `scrollIntoView` / `focus()` scrolling
//! - Used auto-margin calculation for `getComputedStyle`
//! - `::backdrop` pseudo-element computed style (UA defaults + author/slotted rules)
//! - Canonical transform matrix / inline declaration formatting

use crate::cssom_js::{element_style, format_css_px, top_rules};
use crate::js_host::WebHost;
use crate::scroll::ScrollMove;
use crate::scroll_snap::{Intent, Snapping};
use crate::selector_query::parse_query_selector;
use crate::tree_build::layout_id;
use makepad_web_css::{
    parse_declaration_list, parse_inline_style, tokenize, ComputedStyle, Declaration,
    Display, Float, LengthOrAuto, LogicalProp, Overflow, Position, PropId, PseudoElement, StyleEngine, Token, TreeCountCtx,
};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{PaintNode, PaintableTree};
use makepad_web_types::{Point, Rect, Size};

// ----- Tree-counting sibling-index() / sibling-count() in keyframes -----

fn tree_count(token: &Token, ctx: TreeCountCtx) -> Option<f64> {
    let Token::Function(name) = token else { return None };
    makepad_web_css::resolve_tree_count_fn(name, ctx)
}

fn replace_tree_counting_tokens(tokens: &[Token], ctx: TreeCountCtx) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if let Some(value) = tree_count(&tokens[i], ctx) {
            // Only whitespace and a closing parenthesis (possibly implicit at EOF)
            // can follow. An invalid outer function may still contain valid calls.
            let mut end = i + 1;
            while tokens.get(end) == Some(&Token::Whitespace) { end += 1; }
            if matches!(tokens.get(end), None | Some(Token::RightParen)) {
                out.push(Token::Number { value: value as f32, is_integer: true, has_sign: false });
                i = end + 1;
                continue;
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

/// Resolves `sibling-index()` and `sibling-count()` inside keyframe declarations
/// against `node`'s current sibling position in `dom`.
pub(crate) fn resolve_tree_counting_decls(
    dom: &Dom,
    node: NodeId,
    decls: &[Declaration],
) -> Option<Vec<Declaration>> {
    if !decls.iter().flat_map(|d| &d.value).any(|t| tree_count(t, TreeCountCtx::default()).is_some()) {
        return None;
    }
    let mut ctx = TreeCountCtx::for_element(crate::dom_adapter::DomElement::new(dom, node));
    if dom.element_data(node).is_none() {
        // A non-element has no position and does not count towards its siblings' total.
        ctx.sibling_index = 1;
        ctx.sibling_count = (ctx.sibling_count - 1).max(1);
    }
    Some(decls.iter().map(|d| Declaration {
        raw: None,
        name: d.name.clone(),
        value: replace_tree_counting_tokens(&d.value, ctx),
        important: d.important,
    }).collect())
}

#[test]
fn tree_counting_keyframes_ignore_text_and_preserve_invalid_calls() {
    let (dom, doc) = makepad_web_dom::HtmlParser::parse_document("<div><b></b>text<i id=t></i><!--x--><s></s></div>");
    let node = dom.get_element_by_id(doc, "t").unwrap();
    let decls = parse_inline_style("width: SIBLING-index( ) sibling-count() sibling-index(sibling-count()) !important");
    let resolved = resolve_tree_counting_decls(&dom, node, &decls).unwrap();
    let value = |d: &Declaration| makepad_web_css::tokenizer::serialize(&d.value);
    assert_eq!(value(&resolved[0]), "2 3 sibling-index(3)");
    assert!(resolved[0].important && resolved[0].raw.is_none());
    let text = dom.prev_sibling(node).unwrap();
    assert_eq!(value(&resolve_tree_counting_decls(&dom, text, &decls).unwrap()[0]), "1 3 sibling-index(3)");
    assert_eq!(value(&resolve_tree_counting_decls(&dom, doc, &decls).unwrap()[0]), "1 1 sibling-index(1)");
    assert!(resolve_tree_counting_decls(&dom, node, &parse_inline_style("width: random(1px, 2px)")).is_none());
}

// ----- Sticky per-axis scrollport CB & unshifted scroll-into-view -----

/// Resolves the scrollport dimensions for a `position: sticky` element on each
/// axis independently (CSS Position 3 §3.7: `overflow: clip` is not a scroll
/// container on its clipped axis).
pub(crate) fn sticky_scroll_cb(tree: &PaintableTree, idx: usize, viewport: Size) -> Size {
    let mut w = None;
    let mut h = None;
    let mut cur = tree.nodes[idx].parent;
    while let Some(p) = cur {
        if p == 0 {
            break;
        }
        let pn = &tree.nodes[p];
        let bs = &pn.style.box_style;
        if w.is_none() && matches!(bs.overflow_x, Overflow::Hidden | Overflow::Scroll | Overflow::Auto) {
            w = Some(pn.content_box.width);
        }
        if h.is_none() && matches!(bs.overflow_y, Overflow::Hidden | Overflow::Scroll | Overflow::Auto) {
            h = Some(pn.content_box.height);
        }
        if w.is_some() && h.is_some() {
            break;
        }
        cur = pn.parent;
    }
    Size::new(w.unwrap_or(viewport.width), h.unwrap_or(viewport.height))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum ScrollAlign {
    #[default]
    Start,
    End,
    Center,
    Nearest,
}

impl ScrollAlign {
    pub(crate) fn delta(self, start: f32, end: f32, port_start: f32, port_end: f32, reverse: bool) -> f32 {
        let (before, after) = (start - port_start, end - port_end);
        match self {
            Self::Start => if reverse { after } else { before },
            Self::End => if reverse { before } else { after },
            Self::Center => (before + after) / 2.,
            Self::Nearest if before < 0. && after < 0. => before.max(after),
            Self::Nearest if before > 0. && after > 0. => before.min(after),
            Self::Nearest => 0.,
        }
    }
}

/// Logical block/inline alignments mapped into physical order and direction for a scrollport.
pub(crate) fn physical_scroll_align(block: ScrollAlign, inline: ScrollAlign, ws: makepad_web_css::WritingSpace)
    -> [(ScrollAlign, bool); 2] {
    let b = (block, ws.mode.is_block_rtl());
    let i = (inline, ws.mode.is_inline_reversed(ws.dir));
    if ws.inline_is_y() { [b, i] } else { [i, b] }
}

/// How a box is brought into view.
#[derive(Clone, Copy)]
struct IntoView {
    block: ScrollAlign,
    inline: ScrollAlign,
    nearest_only: bool,
    center_if_offscreen: bool,
    /// The box goes where its own `scroll-snap-align` puts it, when it has one.
    snap_aligned: bool,
}

/// Shows `node` as the target of a fragment, or of `scrollIntoView()` without alignments: at
/// the start of the block axis unless its `scroll-snap-align` says otherwise (CSS Scroll Snap
/// 1 §5.2).
pub(crate) fn show_target(h: &mut WebHost, node: NodeId, behavior: Option<bool>) {
    h.ensure_layout_for_js();
    h.show_contents_around(node);
    bring_into_view(h, node, behavior, IntoView { block: ScrollAlign::Start, inline: ScrollAlign::Nearest,
        nearest_only: false, center_if_offscreen: false, snap_aligned: true });
    crate::interaction::carousel_active::pin_shown(h, node);
}

/// Brings the field `node` back in sight when the user types in it. Goes by where it was last
/// laid out: O(depth) and no layout for a key.
pub(crate) fn show_typed_field(h: &mut WebHost, node: NodeId) {
    bring_into_view(h, node, Some(false), IntoView { block: ScrollAlign::Nearest, inline: ScrollAlign::Nearest,
        nearest_only: false, center_if_offscreen: false, snap_aligned: false });
}

/// Scrolls `node` into view inside enclosing scroll containers and the viewport, then the
/// viewports and scroll containers of the documents that embed its document.
/// Per CSS Position 3 §3.7, sticky elements scroll using their unshifted position.
/// When `center_if_offscreen` is true (used by `focus()`), an already-visible
/// target does not scroll, one partly in sight comes in all the way, and an
/// offscreen target centers in the scrollport.
pub(crate) fn scroll_node_into_view(
    h: &mut WebHost,
    node: NodeId,
    block: ScrollAlign,
    inline: ScrollAlign,
    nearest_only: bool,
    behavior: Option<bool>,
    center_if_offscreen: bool,
) {
    h.ensure_layout_for_js();
    h.show_contents_around(node);
    bring_into_view(h, node, behavior, IntoView { block, inline, nearest_only, center_if_offscreen, snap_aligned: false });
    if !center_if_offscreen && !nearest_only { crate::interaction::carousel_active::pin_shown(h, node); }
}

fn bring_into_view(h: &mut WebHost, node: NodeId, behavior: Option<bool>, mut how: IntoView) {
    // The box shown so far, in the viewport of the frame holding the last target.
    let (mut target, mut shown) = (node, None::<Rect>);
    loop {
        let frame = h.frames.frame_of_doc(h.owner_document(target));
        let visible = h.in_document(frame, |h| {
            let drawn = crate::svg_geometry::placed(h, target);
            let tree = &mut h.paint_tree;
            let index = drawn.as_ref().map(|d| d.svg).or_else(|| tree.index_of(layout_id(target)))?;
            let bounds = shown.map(|r| offset_into(tree.nodes[index].content_box, r)).or_else(|| drawn?.area());
            let (moves, visible) = scroll_in_tree(tree, &h.page.scroll_state.snapping, index, bounds, how);
            let cross_origin = tree.cross_origin_to_parent;
            let now = h.clock.now();
            for movement in moves {
                let smooth = h.smooth_scroll(movement.port(), behavior);
                h.finish_scroll(movement, smooth, now);
            }
            // Scrolling never crosses into a document of another origin.
            Some(visible).filter(|_| !cross_origin)
        });
        let (Some(iframe), Some(Some(visible))) = (frame, visible) else { return };
        if how.nearest_only { return; }
        how.snap_aligned = false;
        (target, shown) = (iframe, Some(visible));
    }
}

fn offset_into(content: Rect, r: Rect) -> Rect {
    Rect::new(content.x + r.x, content.y + r.y, r.width, r.height)
}

/// Scrolls one document's scroll containers and viewport to show the box of `target` (or
/// `area`, a part of it standing for an embedded document's target). Returns the moves made
/// and where the box now is in that document's viewport. Each scroll container comes to rest on
/// its snap positions, which the ones around it then show.
fn scroll_in_tree(tree: &mut PaintableTree, snapping: &Snapping, target: usize, area: Option<Rect>, mut how: IntoView) -> (Vec<ScrollMove>, Rect) {
    if how.snap_aligned {
        let style = &tree.nodes[target].style.box_style;
        let mut aligns = style.ext.as_ref().and_then(|e| e.extra(PropId::ScrollSnapAlign)).unwrap_or("none").split_whitespace();
        let named = |align: Option<&str>| match align {
            Some("start") => Some(ScrollAlign::Start),
            Some("center") => Some(ScrollAlign::Center),
            Some("end") => Some(ScrollAlign::End),
            _ => None,
        };
        let block = aligns.next();
        (how.block, how.inline) = (named(block).unwrap_or(how.block), named(aligns.next().or(block)).unwrap_or(how.inline));
    }
    // CSSOM View "scroll an element into view": the target's box grown by `scroll-margin`,
    // against each scrollport shrunk by its `scroll-padding`.
    let margin = if area.is_some() { [0.0; 4] } else {
        scroll_insets(&tree.nodes[target].style, Size::ZERO,
            [PropId::ScrollMarginTop, PropId::ScrollMarginRight, PropId::ScrollMarginBottom, PropId::ScrollMarginLeft])
    };
    let bounds = area.unwrap_or(tree.nodes[target].border_box);
    let axis_delta = |align: ScrollAlign, s: f32, e: f32, ps: f32, pe: f32, rtl: bool| {
        // Something partly in sight comes in all the way, by the shortest way.
        let align = match how.center_if_offscreen {
            true if e <= ps || s >= pe => ScrollAlign::Center,
            true => ScrollAlign::Nearest,
            false => align,
        };
        align.delta(s, e, ps, pe, rtl)
    };
    let delta = |r: Rect, port: Rect, ws| {
        let [(x, rx), (y, ry)] = physical_scroll_align(how.block, how.inline, ws);
        let [top, right, bottom, left] = margin;
        let r = Rect::new(r.x - left, r.y - top, r.width + left + right, r.height + top + bottom);
        Point::new(
            axis_delta(x, r.x, r.right(), port.x, port.right(), rx),
            axis_delta(y, r.y, r.bottom(), port.y, port.bottom(), ry),
        )
    };
    // Far down a page positions carry the noise of an `f32`, which an offset should not. A
    // step taken in the middle of a smooth scroll has a fraction of its own.
    let exact = |v: f32| Some((v * 64.0).round() / 64.0).filter(|unit| (unit - v).abs() < 0.001).unwrap_or(v);
    let mut moves = Vec::new();
    let mut include_viewport = true;
    let mut current = target;
    // What the containers passed so far show of it, as a part of the box `from`.
    let (mut from, mut bounds) = (target, bounds);
    while let Some(parent) = tree.nodes[current].parent {
        if tree.is_viewport_fixed(current) {
            include_viewport = false;
            break;
        }
        current = parent;
        let pn = &tree.nodes[parent];
        let style = &pn.style.box_style;
        if parent == 0 || !style.is_scroll_container() {
            continue;
        }
        let Some(port_id) = pn.id else { continue };
        let old = pn.scroll_offset;
        let mut port = pn.padding_box;
        port.x += old.x;
        port.y += old.y;
        let rect = crate::observers_js::mapped_rect_ex(tree, from, bounds, Some(parent), from == target);
        // A target held by a stuck sticky box is already placed; scrolling cannot move it
        // out of the padding.
        let stuck = std::iter::successors(Some(target), |&i| tree.nodes[i].parent)
            .take_while(|&i| i != parent)
            .any(|i| tree.sticky_offset(i) != Point::ZERO);
        let [top, right, bottom, left] = if stuck { [0.0; 4] } else {
            scroll_insets(&pn.style, Size::new(port.width, port.height),
                [PropId::ScrollPaddingTop, PropId::ScrollPaddingRight, PropId::ScrollPaddingBottom, PropId::ScrollPaddingLeft])
        };
        let inner = Rect::new(port.x + left, port.y + top, port.width - left - right, port.height - top - bottom);
        let d = delta(rect, inner, pn.style.inherited.writing_space());
        let scrolls = |v| matches!(v, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        let offset = Point::new(
            if scrolls(style.overflow_x) { exact(old.x + d.x) } else { old.x },
            if scrolls(style.overflow_y) { exact(old.y + d.y) } else { old.y },
        );
        moves.extend(ScrollMove::apply_snapped(tree, snapping, Some(port_id), None, offset, Intent::End));
        if how.nearest_only {
            include_viewport = false;
            break;
        }
        let (at, port) = (tree.nodes[parent].scroll_offset, tree.nodes[parent].padding_box);
        let shown = Rect::new(rect.x - at.x, rect.y - at.y, rect.width, rect.height);
        let (x, y) = (shown.x.max(port.x), shown.y.max(port.y));
        let cut = Rect::new(x, y, shown.right().min(port.right()) - x, shown.bottom().min(port.bottom()) - y);
        if cut != shown && cut.width > 0.0 && cut.height > 0.0 { (from, bounds) = (parent, cut); }
    }
    if include_viewport {
        let rect = crate::observers_js::mapped_rect_ex(tree, from, bounds, None, from == target);
        let root = &tree.nodes[0].style;
        let [top, right, bottom, left] = scroll_insets(root, tree.viewport,
            [PropId::ScrollPaddingTop, PropId::ScrollPaddingRight, PropId::ScrollPaddingBottom, PropId::ScrollPaddingLeft]);
        let port = Rect::new(left, top, tree.viewport.width - left - right, tree.viewport.height - top - bottom);
        let d = delta(rect, port, root.inherited.writing_space());
        let old = tree.viewport_scroll;
        moves.extend(ScrollMove::apply_snapped(tree, snapping, None, None, Point::new(exact(old.x + d.x), exact(old.y + d.y)), Intent::End));
    }
    let visible = crate::observers_js::mapped_rect_ex(tree, from, bounds, None, from == target);
    (moves, visible)
}

/// The `[top, right, bottom, left]` of a `scroll-margin` / `scroll-padding` in px,
/// percentages against `port`.
pub(crate) fn scroll_insets(style: &ComputedStyle, port: Size, ids: [PropId; 4]) -> [f32; 4] {
    let Some(ext) = style.box_style.ext.as_ref() else { return [0.0; 4] };
    std::array::from_fn(|side| {
        let Some(value) = ext.extra(ids[side]) else { return 0.0 };
        let value = value.trim();
        let number = |s: &str| s.parse::<f32>().ok().filter(|v| v.is_finite()).unwrap_or(0.0);
        match value.strip_suffix('%') {
            Some(p) => number(p) / 100.0 * if side % 2 == 0 { port.height } else { port.width },
            None => number(value.strip_suffix("px").unwrap_or(value)),
        }
    })
}

// ----- Used auto margins for getComputedStyle -----

/// The physical side, clockwise from the top, of the margin longhand `key`.
fn margin_side(style: &ComputedStyle, key: &str) -> Option<usize> {
    let side = key.strip_prefix("margin-")?;
    if let Some(i) = makepad_web_css::writing_mode::side_index(side) { return Some(i); }
    let LogicalProp::Edge(_, edge) = LogicalProp::from_name(key)? else { return None };
    Some(style.inherited.used_writing_space().physical_side(edge))
}

/// Computes the used pixel value for an `auto` margin on a laid-out block or
/// absolutely/fixed positioned box (CSSOM §4.4 / CSS 2.2 §10.3.3 / CSS Position 3).
pub(crate) fn used_auto_margin(
    style: &ComputedStyle,
    l: &PaintNode,
    parent: Option<&PaintNode>,
    viewport: Size,
    key: &str,
) -> Option<String> {
    let side = margin_side(style, key)?;
    let bs = &style.box_style;
    if !matches!(bs.margin.side(side), LengthOrAuto::Auto) {
        return None;
    }
    if matches!(bs.display, Display::Inline | Display::Contents) {
        return None;
    }
    if matches!(bs.position, Position::Absolute | Position::Fixed) {
        let cb = if bs.position == Position::Fixed && parent.is_none_or(|p| p.parent.is_none()) {
            Rect::new(0.0, 0.0, viewport.width, viewport.height)
        } else {
            parent?.padding_box
        };
        let v = match side {
            0 | 2 => match (&bs.pos.inset.top, &bs.pos.inset.bottom) {
                (LengthOrAuto::Length(t), LengthOrAuto::Length(b)) => {
                    let top = cb.y + t.resolve(cb.height);
                    let bottom = cb.bottom() - b.resolve(cb.height);
                    if side == 0 { l.border_box.y - top } else { bottom - l.border_box.bottom() }
                }
                _ => 0.0,
            },
            _ => match (&bs.pos.inset.left, &bs.pos.inset.right) {
                (LengthOrAuto::Length(lt), LengthOrAuto::Length(rt)) => {
                    let left = cb.x + lt.resolve(cb.width);
                    let right = cb.right() - rt.resolve(cb.width);
                    if side == 3 { l.border_box.x - left } else { right - l.border_box.right() }
                }
                _ => 0.0,
            },
        };
        return Some(format_css_px(v));
    }
    let parent = parent?;
    if parent.grid_tracks().is_some()
        || matches!(parent.style.box_style.display, Display::Flex | Display::InlineFlex)
    {
        return None;
    }
    if bs.float != Float::None
        || matches!(
            bs.display,
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::TableCell
        )
    {
        return Some("0px".into());
    }
    let (b, room) = (l.border_box, parent.content_box);
    let v = match side {
        // Along the block axis of its container it is zero.
        _ if (side % 2 == 0) != parent.style.inherited.writing_mode().is_vertical() => 0.0,
        0 => b.y - room.y,
        1 => room.right() - b.right(),
        2 => room.bottom() - b.bottom(),
        _ => b.x - room.x,
    };
    Some(format_css_px(v))
}

// ----- Transform serialization helpers -----

/// Rounds numbers inside CSSOM `matrix(...)` / `matrix3d(...)` to 6 decimal
/// places, matching CSSOM float serialization across browsers.
pub(crate) fn format_transform_matrix(raw: &str) -> String {
    let prefix = if raw.starts_with("matrix(") {
        "matrix("
    } else if raw.starts_with("matrix3d(") {
        "matrix3d("
    } else {
        return raw.to_owned();
    };
    let Some(inner) = raw.strip_prefix(prefix).and_then(|s| s.strip_suffix(')')) else {
        return raw.to_owned();
    };
    let mut parts = Vec::new();
    for item in inner.split(',') {
        let Ok(n) = item.trim().parse::<f64>() else {
            return raw.to_owned();
        };
        let rounded = (n * 1e6).round() / 1e6;
        let clean = if rounded.abs() < 1e-6 { 0.0 } else { rounded };
        let s = if (clean - clean.round()).abs() < 1e-6 {
            format!("{}", clean.round() as i64)
        } else {
            let f = format!("{clean:.6}");
            f.trim_end_matches('0').trim_end_matches('.').to_owned()
        };
        parts.push(s);
    }
    format!("{prefix}{})", parts.join(", "))
}

/// Restores canonical mixed-case `translateX`/`translateY`/`translateZ` names
/// on `el.style.transform` specified serialization (CSS Transforms 2).
pub(crate) fn canonicalize_transform_decl(raw: &str) -> String {
    if !raw.contains("translate") {
        return raw.to_owned();
    }
    raw.replace("translatex(", "translateX(")
        .replace("translatey(", "translateY(")
        .replace("translatez(", "translateZ(")
}

// ----- offsetParent extra CB check (preserve-3d / perspective) -----

pub(crate) fn has_preserve_3d_or_perspective(dom: &Dom, n: NodeId) -> bool {
    let Some(st) = dom.get_attr(n, "style") else {
        return false;
    };
    let sl = st.to_ascii_lowercase();
    if !(sl.contains("preserve-3d") || sl.contains("perspective")) {
        return false;
    }
    for d in parse_inline_style(st) {
        let v = makepad_web_css::tokenizer::serialize(&d.value);
        let t = v.trim();
        if d.name.eq_ignore_ascii_case("transform-style") && t.eq_ignore_ascii_case("preserve-3d") {
            return true;
        }
        if d.name.eq_ignore_ascii_case("perspective") && !t.eq_ignore_ascii_case("none") && !t.is_empty() {
            return true;
        }
    }
    false
}

// ----- ::backdrop pseudo-element computed style -----

fn collect_backdrop_rules(css: &str, h: &WebHost, scope: NodeId, n: NodeId, slotted_only: bool, out: &mut Vec<Declaration>) {
    if !css.to_ascii_lowercase().contains("::backdrop") {
        return;
    }
    for rule in top_rules(css) {
        let Some(body) = rule.body else { continue };
        for sel in rule.prelude.split(',') {
            let s = sel.trim();
            let lower = s.to_ascii_lowercase();
            let Some(pos) = lower.rfind("::backdrop") else { continue };
            if !s[pos + "::backdrop".len()..].trim().is_empty() {
                continue;
            }
            let base_sel = s[..pos].trim();
            let matched = if slotted_only {
                let bl = base_sel.to_ascii_lowercase();
                if let Some(inner) = bl.strip_prefix("::slotted(").and_then(|r| r.strip_suffix(')')) {
                    let orig_inner = &base_sel["::slotted(".len()..base_sel.len() - 1];
                    let _ = inner;
                    parse_query_selector(orig_inner).is_ok_and(|q| q.matches_node(h, None, scope, None, n))
                } else {
                    false
                }
            } else if base_sel.is_empty() || base_sel == "*" {
                true
            } else {
                parse_query_selector(base_sel).is_ok_and(|q| q.matches_node(h, None, scope, None, n))
            };
            if matched {
                out.extend(parse_declaration_list(&tokenize(&body)));
                break;
            }
        }
    }
}

/// Computes `getComputedStyle(n, "::backdrop")` (CSS Position 4 §5.2):
/// inherits from its originating element, applies UA `position: fixed; inset: 0;`,
/// and cascades matching author `::backdrop` and `::slotted(...)::backdrop` rules.
pub(crate) fn backdrop_computed_style(h: &WebHost, n: NodeId) -> Option<ComputedStyle> {
    let element = element_style(h, n)?;
    let mut ua = ComputedStyle {
        inherited: element.inherited.clone(),
        box_style: Default::default(),
        custom_properties: element.custom_properties.clone(),
    };
    ua.box_style.position = Position::Fixed;
    ua.box_style.pos_mut().inset.top = LengthOrAuto::px(0.0);
    ua.box_style.pos_mut().inset.right = LengthOrAuto::px(0.0);
    ua.box_style.pos_mut().inset.bottom = LengthOrAuto::px(0.0);
    ua.box_style.pos_mut().inset.left = LengthOrAuto::px(0.0);

    let dom = &h.page.dom;
    let scope = dom.subtree_root(n);
    let mut decls = Vec::new();
    for node in dom.descendants(scope) {
        if dom.element_data(node).is_some_and(|e| e.is_html("style")) && !h.shadow.disabled_sheets.contains(&node) {
            let css = crate::scripts::child_text_content(dom, node);
            collect_backdrop_rules(&css, h, scope, n, false, &mut decls);
        }
    }
    if dom.shadow_host(scope).is_some() {
        if let Some(adopted) = h.shadow.shadow_adopted.get(&scope) {
            for &(_, id) in adopted {
                if let Some(sh) = h.shadow.active_sheet(id) {
                    collect_backdrop_rules(&sh.raw_css, h, scope, n, false, &mut decls);
                }
            }
        }
    } else {
        for &(_, id) in &h.shadow.document_adopted {
            if let Some(sh) = h.shadow.active_sheet(id) {
                collect_backdrop_rules(&sh.raw_css, h, scope, n, false, &mut decls);
            }
        }
    }
    let own_rules = decls.len();
    // Check `::slotted(...)::backdrop` in the shadow root of `n`'s parent if `n` is slotted.
    if let Some(parent) = dom.parent(n) {
        if let Some(sr) = dom.shadow_root(parent) {
            for node in dom.descendants(sr) {
                if dom.element_data(node).is_some_and(|e| e.is_html("style")) && !h.shadow.disabled_sheets.contains(&node) {
                    let css = crate::scripts::child_text_content(dom, node);
                    collect_backdrop_rules(&css, h, scope, n, true, &mut decls);
                }
            }
            if let Some(adopted) = h.shadow.shadow_adopted.get(&sr) {
                for &(_, id) in adopted {
                    if let Some(sh) = h.shadow.active_sheet(id) {
                        collect_backdrop_rules(&sh.raw_css, h, scope, n, true, &mut decls);
                    }
                }
            }
        }
    }
    if own_rules == decls.len() {
        // The tree's own rules: its engine cascades them like any pseudo-element, with
        // `attr()` and the faces of `@font-face`; the UA rule then sets what they leave.
        // The engine also answers the rules under `@container`, which `decls` leaves out.
        let generated = crate::cssom_js::pseudo_style(h, n, PseudoElement::Backdrop, &element);
        if let Some(mut style) = generated {
            let sets = |names: &[&str]| decls.iter().any(|d| names.iter().any(|p| d.name.eq_ignore_ascii_case(p)));
            if !sets(&["position"]) { style.box_style.position = Position::Fixed; }
            let inset = &mut style.box_style.pos_mut().inset;
            for (side, names) in [
                (&mut inset.top, ["top", "inset-block-start", "inset-block"]),
                (&mut inset.bottom, ["bottom", "inset-block-end", "inset-block"]),
                (&mut inset.left, ["left", "inset-inline-start", "inset-inline"]),
                (&mut inset.right, ["right", "inset-inline-end", "inset-inline"]),
            ] {
                if !sets(&names) && !sets(&["inset"]) { *side = LengthOrAuto::px(0.0); }
            }
            return Some(style);
        }
    }
    if decls.is_empty() {
        return Some(ua);
    }
    let engine = if dom.shadow_host(scope).is_some() {
        h.shadow.shadow_engines.get(&scope)
    } else {
        Some(&h.engine)
    };
    let fallback;
    let eng = match engine {
        Some(e) => e,
        None => {
            fallback = StyleEngine::new();
            &fallback
        }
    };
    let (style, _) = eng.compute_keyframe_style(&ua, Some(&element), &decls, h.media_ctx());
    Some(style)
}

/// Resolves the relative `url("...")` and `src("...")` strings of a computed value that names
/// URLs against `base` (CSS Values 4 §4.5.1: a computed `<url>` is absolute). Request
/// modifiers after the string stay as they are; empty and fragment-only (`#id`) URLs, and
/// absolute ones, are left unchanged; strings outside a URL function are copied untouched.
pub(crate) fn resolve_computed_urls(key: &str, raw: &str, base: &makepad_web_net::Url) -> String {
    const URL_PROPS: [&str; 10] = ["background-image", "mask-image", "list-style-image", "border-image-source", "filter",
        "clip-path", "content", "cursor", "mask-border-source", "shape-outside"];
    let lower = raw.to_ascii_lowercase();
    if !URL_PROPS.contains(&key) || !(lower.contains("url(") || lower.contains("src(")) {
        return raw.to_owned();
    }
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 0x80;
    let (mut out, mut i) = (String::with_capacity(raw.len() + 32), 0);
    while let Some(c) = raw[i..].chars().next() {
        if c == '"' || c == '\'' {
            let (_, end) = css_string_at(raw, i);
            out.push_str(&raw[i..end]);
            i = end;
            continue;
        }
        let function = matches!(lower.get(i..i + 4), Some("url(" | "src(")) && (i == 0 || !ident(raw.as_bytes()[i - 1]));
        let quote = i + 4 + raw.get(i + 4..).map_or(0, |r| r.len() - r.trim_start().len());
        if function && matches!(raw.as_bytes().get(quote), Some(b'"' | b'\'')) {
            let (value, end) = css_string_at(raw, quote);
            let url = value.trim();
            let has_scheme = url.find(':').is_some_and(|c| {
                c > 0 && url[..c].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            });
            let resolved = (!url.is_empty() && !url.starts_with('#') && !has_scheme)
                .then(|| makepad_web_net::Url::parse_with_base(url, base).ok()).flatten();
            match resolved {
                Some(abs) => {
                    out.push_str(&raw[i..quote]);
                    out.push('"');
                    out.push_str(&abs.to_string().replace('\\', "\\\\").replace('"', "\\\""));
                    out.push('"');
                }
                None => out.push_str(&raw[i..end]),
            }
            i = end;
            continue;
        }
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// The value of the CSS string whose opening quote is at byte `q` of `raw`, and the byte
/// index past its closing quote (the end of `raw` for an unclosed string).
fn css_string_at(raw: &str, q: usize) -> (String, usize) {
    let quote = raw.as_bytes()[q] as char;
    let mut value = String::new();
    let mut chars = raw[q + 1..].char_indices().peekable();
    while let Some((j, c)) = chars.next() {
        match c {
            '\\' => {
                let mut hex = String::new();
                while let Some(&(_, h)) = chars.peek().filter(|(_, h)| h.is_ascii_hexdigit() && hex.len() < 6) {
                    hex.push(h);
                    chars.next();
                }
                if hex.is_empty() {
                    if let Some((_, e)) = chars.next() { if e != '\n' { value.push(e); } }
                } else {
                    if chars.peek().is_some_and(|(_, w)| w.is_ascii_whitespace()) { chars.next(); }
                    value.push(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).filter(|&c| c != '\0').unwrap_or('\u{FFFD}'));
                }
            }
            c if c == quote => return (value, q + 1 + j + 1),
            c => value.push(c),
        }
    }
    (value, raw.len())
}

/// Computed value for `flood-opacity` (not inherited, initial `1`).
pub(crate) fn computed_flood_opacity(dom: &Dom, n: NodeId) -> String {
    let raw = dom
        .get_attr(n, "style")
        .and_then(|st| {
            parse_inline_style(st)
                .into_iter()
                .rev()
                .find(|d| d.name.eq_ignore_ascii_case("flood-opacity"))
                .map(|d| makepad_web_css::tokenizer::serialize(&d.value))
        })
        .or_else(|| dom.get_attr(n, "flood-opacity").map(str::to_owned));
    let Some(raw) = raw else { return "1".into() };
    let t = raw.trim();
    if t.eq_ignore_ascii_case("initial") || t.eq_ignore_ascii_case("unset") {
        return "1".into();
    }
    if t.eq_ignore_ascii_case("inherit") {
        return dom.parent(n).map_or_else(|| "1".into(), |p| computed_flood_opacity(dom, p));
    }
    let val = if let Some(pct) = t.strip_suffix('%') {
        pct.trim().parse::<f64>().ok().map(|v| v / 100.0)
    } else {
        t.parse::<f64>().ok()
    };
    let Some(v) = val.filter(|v| v.is_finite()) else { return "1".into() };
    let clamped = v.clamp(0.0, 1.0);
    if (clamped - clamped.round()).abs() < 1e-6 {
        format!("{}", clamped.round() as i64)
    } else {
        let s = format!("{clamped:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}
