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
use crate::selector_query::parse_query_selector;
use crate::tree_build::layout_id;
use makepad_web_css::tokenizer::block_end;
use makepad_web_css::{
    parse_declaration_list, parse_inline_style, tokenize, ComputedStyle, Declaration,
    Display, Float, LengthOrAuto, Overflow, Position, PseudoElement, StyleEngine, Token,
};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{PaintNode, PaintableTree};
use makepad_web_types::{Point, Rect, Size};

// ----- Tree-counting sibling-index() / sibling-count() in keyframes -----

fn sibling_index_and_count(dom: &Dom, node: NodeId) -> (usize, usize) {
    let Some(parent) = dom.parent(node) else {
        return (1, 1);
    };
    let mut idx = 1usize;
    let mut count = 0usize;
    for child in dom.children(parent) {
        if dom.element_data(child).is_some() {
            count += 1;
            if child == node {
                idx = count;
            }
        }
    }
    (idx, count.max(1))
}

fn is_tree_counting_fn(tok: &Token) -> Option<bool> {
    match tok {
        Token::Function(name) if name.eq_ignore_ascii_case("sibling-index") => Some(true),
        Token::Function(name) if name.eq_ignore_ascii_case("sibling-count") => Some(false),
        _ => None,
    }
}

fn replace_tree_counting_tokens(tokens: &[Token], sib_idx: usize, sib_cnt: usize) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if let Some(is_index) = is_tree_counting_fn(&tokens[i]) {
            let end = block_end(tokens, i);
            let inner = &tokens[i + 1..end.min(tokens.len())];
            if inner.iter().all(|t| matches!(t, Token::Whitespace)) {
                let n = if is_index { sib_idx } else { sib_cnt } as f32;
                out.push(Token::Number { value: n, is_integer: true, has_sign: false });
                i = (end + 1).min(tokens.len());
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
    let has_fn = decls
        .iter()
        .any(|d| d.value.iter().any(|t| is_tree_counting_fn(t).is_some()));
    if !has_fn {
        return None;
    }
    let (sib_idx, sib_cnt) = sibling_index_and_count(dom, node);
    Some(
        decls
            .iter()
            .map(|d| Declaration {
            raw: None,
                name: d.name.clone(),
                value: replace_tree_counting_tokens(&d.value, sib_idx, sib_cnt),
                important: d.important,
            })
            .collect(),
    )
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
            w = Some(pn.padding_box.width);
        }
        if h.is_none() && matches!(bs.overflow_y, Overflow::Hidden | Overflow::Scroll | Overflow::Auto) {
            h = Some(pn.padding_box.height);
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

/// Scrolls `node` into view inside enclosing scroll containers and the viewport.
/// Per CSS Position 3 §3.7, sticky elements scroll using their unshifted position.
/// When `center_if_offscreen` is true (used by `focus()`), an already-visible
/// target does not scroll, and an offscreen target centers in the scrollport.
pub(crate) fn scroll_node_into_view(
    h: &mut WebHost,
    node: NodeId,
    block: ScrollAlign,
    inline: ScrollAlign,
    nearest_only: bool,
    smooth: bool,
    center_if_offscreen: bool,
) {
    let id = layout_id(node);
    h.ensure_layout_for_js();
    let tree = &mut h.paint_tree;
    let Some(target) = tree.index_of(id) else { return };
    let bounds = tree.nodes[target].border_box;
    let axis_delta = |align: ScrollAlign, s: f32, e: f32, ps: f32, pe: f32, rtl: bool| {
        if center_if_offscreen {
            let (before, after) = (s - ps, e - pe);
            if before >= 0. && after <= 0. {
                0.
            } else {
                (before + after) / 2.
            }
        } else {
            align.delta(s, e, ps, pe, rtl)
        }
    };
    let delta = |r: Rect, port: Rect, ws| {
        let [(x, rx), (y, ry)] = physical_scroll_align(block, inline, ws);
        Point::new(
            axis_delta(x, r.x, r.right(), port.x, port.right(), rx),
            axis_delta(y, r.y, r.bottom(), port.y, port.bottom(), ry),
        )
    };
    let mut moves = Vec::new();
    let mut include_viewport = true;
    let mut current = target;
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
        let rect = crate::observers_js::mapped_rect_ex(tree, target, bounds, Some(parent), true);
        let d = delta(rect, port, pn.style.inherited.writing_space());
        let scrolls = |v| matches!(v, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        let offset = Point::new(
            old.x + if scrolls(style.overflow_x) { d.x } else { 0. },
            old.y + if scrolls(style.overflow_y) { d.y } else { 0. },
        );
        moves.extend(ScrollMove::apply(tree, Some(port_id), offset));
        if nearest_only {
            include_viewport = false;
            break;
        }
    }
    if include_viewport {
        let rect = crate::observers_js::mapped_rect_ex(tree, target, bounds, None, true);
        let port = Rect::new(0., 0., tree.viewport.width, tree.viewport.height);
        let d = delta(rect, port, tree.nodes[0].style.inherited.writing_space());
        let old = tree.viewport_scroll;
        moves.extend(ScrollMove::apply(tree, None, Point::new(old.x + d.x, old.y + d.y)));
    }
    let now = h.clock.now();
    for movement in moves {
        h.finish_scroll(movement, smooth, now);
    }
}

// ----- Used auto margins for getComputedStyle -----

/// Computes the used pixel value for an `auto` margin on a laid-out block or
/// absolutely/fixed positioned box (CSSOM §4.4 / CSS 2.2 §10.3.3 / CSS Position 3).
pub(crate) fn used_auto_margin(
    style: &ComputedStyle,
    l: &PaintNode,
    parent: Option<&PaintNode>,
    viewport: Size,
    key: &str,
) -> Option<String> {
    let side = match key {
        "margin-top" => 0,
        "margin-right" => 1,
        "margin-bottom" => 2,
        "margin-left" => 3,
        _ => return None,
    };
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
            0 | 2 => match (&bs.inset.top, &bs.inset.bottom) {
                (LengthOrAuto::Length(t), LengthOrAuto::Length(b)) => {
                    let top = cb.y + t.resolve(cb.height);
                    let bottom = cb.bottom() - b.resolve(cb.height);
                    if side == 0 { l.border_box.y - top } else { bottom - l.border_box.bottom() }
                }
                _ => 0.0,
            },
            _ => match (&bs.inset.left, &bs.inset.right) {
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
    if parent.grid_tracks.is_some()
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
    let v = match side {
        0 | 2 => 0.0,
        3 => l.border_box.x - parent.content_box.x,
        _ => parent.content_box.right() - l.border_box.right(),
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
    ua.box_style.inset.top = LengthOrAuto::px(0.0);
    ua.box_style.inset.right = LengthOrAuto::px(0.0);
    ua.box_style.inset.bottom = LengthOrAuto::px(0.0);
    ua.box_style.inset.left = LengthOrAuto::px(0.0);

    let dom = &h.page.dom;
    let scope = dom.subtree_root(n);
    let mut decls = Vec::new();
    for node in dom.descendants(scope) {
        if dom.element_data(node).is_some_and(|e| e.is_html("style")) {
            let css = crate::scripts::child_text_content(dom, node);
            collect_backdrop_rules(&css, h, scope, n, false, &mut decls);
        }
    }
    if dom.shadow_host(scope).is_some() {
        if let Some(adopted) = h.shadow.shadow_adopted.get(&scope) {
            for &(_, id) in adopted {
                if let Some(sh) = h.shadow.sheets.get(&id) {
                    collect_backdrop_rules(&sh.raw_css, h, scope, n, false, &mut decls);
                }
            }
        }
    } else {
        for &(_, id) in &h.shadow.document_adopted {
            if let Some(sh) = h.shadow.sheets.get(&id) {
                collect_backdrop_rules(&sh.raw_css, h, scope, n, false, &mut decls);
            }
        }
    }
    let own_rules = decls.len();
    // Check `::slotted(...)::backdrop` in the shadow root of `n`'s parent if `n` is slotted.
    if let Some(parent) = dom.parent(n) {
        if let Some(sr) = dom.shadow_root(parent) {
            for node in dom.descendants(sr) {
                if dom.element_data(node).is_some_and(|e| e.is_html("style")) {
                    let css = crate::scripts::child_text_content(dom, node);
                    collect_backdrop_rules(&css, h, scope, n, true, &mut decls);
                }
            }
            if let Some(adopted) = h.shadow.shadow_adopted.get(&sr) {
                for &(_, id) in adopted {
                    if let Some(sh) = h.shadow.sheets.get(&id) {
                        collect_backdrop_rules(&sh.raw_css, h, scope, n, true, &mut decls);
                    }
                }
            }
        }
    }
    if decls.is_empty() {
        return Some(ua);
    }
    if own_rules == decls.len() {
        // The tree's own rules: its engine cascades them like any pseudo-element, with
        // `attr()` and the faces of `@font-face`; the UA rule then sets what they leave.
        let generated = crate::cssom_js::with_engine(h, n, |e| {
            e.compute_pseudo_style(crate::dom_adapter::DomElement::new(dom, n).with_top_layer(h.media.top_layer_set()), PseudoElement::Backdrop, &element, h.media_ctx())
        });
        if let Some(mut style) = generated {
            let sets = |names: &[&str]| decls.iter().any(|d| names.iter().any(|p| d.name.eq_ignore_ascii_case(p)));
            if !sets(&["position"]) { style.box_style.position = Position::Fixed; }
            let inset = &mut style.box_style.inset;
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
