#![forbid(unsafe_code)]

//! Intrinsic min-content and max-content sizing for inline formatting contexts
//! (CSS Sizing 3 §5 / CSS Text 3 §5, §8.2).

use crate::bfc::{box_edges, Ctx, EPS};
use crate::box_tree::{BoxNode, InlineItem};
use crate::inline_segs::{
    segments, tab_advance, SegKind, SPLIT_OVERFLOW_MIN, SPLIT_TAB,
};
use crate::line_break::next_grapheme_end;
use crate::text_transform::{ends_with_spacing_cluster, trailing_letter_spacing};

fn depth_of(parents: &[usize], mut idx: usize) -> usize {
    let mut d = 0;
    while idx > 0 {
        idx = parents[idx];
        d += 1;
    }
    d
}

fn lca_of(parents: &[usize], mut a: usize, mut b: usize) -> usize {
    let (mut da, mut db) = (depth_of(parents, a), depth_of(parents, b));
    while da > db {
        a = parents[a];
        da -= 1;
    }
    while db > da {
        b = parents[b];
        db -= 1;
    }
    while a != b {
        a = parents[a];
        b = parents[b];
    }
    a
}

/// Min-content and max-content widths of inline content.
pub(crate) fn intrinsic_inline(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    intrinsic_inline_with_height(ctx, b, None)
}

pub(crate) fn intrinsic_inline_with_height(ctx: &mut Ctx, b: &BoxNode<'_>, cb_h: Option<f32>) -> (f32, f32) {
    let segs = segments(ctx, b);
    let indent_flags = b.style.inherited.ext.as_deref().map_or(0, |e| e.text_indent_flags);
    let hanging = indent_flags & 1 != 0;
    let each_line = indent_flags & 2 != 0;
    let raw_indent = b.style.inherited.text_indent.resolve(0.0);
    let first_indent = if b.first_formatted_line ^ hanging { raw_indent } else { 0.0 };
    let after_break_indent = if each_line ^ hanging { raw_indent } else { 0.0 };

    // Precompute inline box parent/font tree and per-segment LCA letter-spacing
    // adjustments (for both Text<->Text across inline boundaries and Text<->Atomic).
    let mut box_parent: Vec<usize> = vec![0];
    let mut box_font: Vec<usize> = vec![0];
    let mut scan: Vec<usize> = vec![0];
    let mut seg_owner: Vec<usize> = Vec::with_capacity(segs.segs.len());
    for seg in &segs.segs {
        let cur = *scan.last().unwrap();
        match seg.kind {
            SegKind::Open => {
                let idx = box_parent.len();
                box_parent.push(cur);
                box_font.push(seg.font);
                scan.push(idx);
                seg_owner.push(idx);
            }
            SegKind::Close => {
                if scan.len() > 1 {
                    scan.pop();
                }
                seg_owner.push(cur);
            }
            _ => seg_owner.push(cur),
        }
    }
    let mut seg_ls_adj = vec![0.0f32; segs.segs.len()];
    let mut prev_vis: Option<(usize, bool)> = None; // (seg_idx, is_atomic)
    for (idx, seg) in segs.segs.iter().enumerate() {
        match seg.kind {
            SegKind::Break => prev_vis = None,
            SegKind::Word | SegKind::Space if seg.start < seg.end => {
                if let Some((pi, prev_atomic)) = prev_vis {
                    let prev_seg = &segs.segs[pi];
                    let lca = lca_of(&box_parent, seg_owner[pi], seg_owner[idx]);
                    let lca_ls = segs.fonts[box_font[lca]].font.letter_spacing;
                    if prev_atomic {
                        if lca_ls.abs() > EPS {
                            seg_ls_adj[pi] += lca_ls;
                        }
                    } else if prev_seg.split != SPLIT_TAB
                        && seg_owner[pi] != seg_owner[idx]
                        && ends_with_spacing_cluster(&segs.buf[prev_seg.start..prev_seg.end])
                    {
                        let lca_ls = crate::text_transform::boundary_tracking(lca_ls,
                            &segs.buf[prev_seg.start..prev_seg.end], &segs.buf[seg.start..seg.end]);
                        let own_ls = segs.fonts[prev_seg.font].font.letter_spacing;
                        if (lca_ls - own_ls).abs() > EPS {
                            seg_ls_adj[pi] += lca_ls - own_ls;
                        }
                    }
                }
                prev_vis = Some((idx, false));
            }
            SegKind::Atomic => {
                if let Some((pi, prev_atomic)) = prev_vis {
                    if !prev_atomic {
                        let prev_seg = &segs.segs[pi];
                        if prev_seg.split != SPLIT_TAB
                            && ends_with_spacing_cluster(&segs.buf[prev_seg.start..prev_seg.end])
                        {
                            let lca = lca_of(&box_parent, seg_owner[pi], seg_owner[idx]);
                            let lca_ls = segs.fonts[box_font[lca]].font.letter_spacing;
                            let own_ls = segs.fonts[prev_seg.font].font.letter_spacing;
                            if (lca_ls - own_ls).abs() > EPS {
                                seg_ls_adj[pi] += lca_ls - own_ls;
                            }
                        }
                    }
                }
                prev_vis = Some((idx, true));
            }
            _ => {}
        }
    }

    let allow_hyphenation = crate::text_hang::hyphenate_limit_lines(&b.style) != Some(0);
    let (mut min, mut max) = (0.0f32, 0.0f32);
    let (mut chunk, mut chunk_space, mut chunk_ls) = (0.0f32, 0.0f32, 0.0f32);
    let (mut line, mut line_space, mut line_ls) = (0.0f32, 0.0f32, 0.0f32);
    let mut indent_pending = first_indent;
    let mut float_left = false;
    let mut float_right = false;
    let mut float_line = 0.0f32;
    let mut has_inline_on_line = false;
    let mut open_end: Vec<f32> = Vec::new();
    let mut pending_break = false;
    let mut pending_hyphen = None;
    // The last word and its width on the unbroken line: it may hold the lam of a pair the next
    // word's alef completes.
    let mut joinable: Option<(usize, f32)> = None;

    for (idx, seg) in segs.segs.iter().enumerate() {
        if seg.kind == SegKind::Bidi {
            continue;
        }
        // Max-content keeps the line whole, so a lam-alef that a hyphenation or overflow-only
        // opportunity splits draws one ligature there, as line breaking measures it; min-content
        // breaks there and keeps the pieces' own widths.
        if seg.kind == SegKind::Word {
            let mut own = seg.width;
            if let Some((p, w)) = joinable {
                let lam = (segs.segs[p].start, segs.segs[p].end, segs.segs[p].font, w);
                if let Some((lam_w, alef_w)) = crate::ifc_wrap::join_split_pair(ctx.measurer, &segs, lam, (seg.start, seg.end, seg.font, seg.width)) {
                    line += lam_w - w + alef_w - seg.width;
                    own = alef_w;
                }
            }
            joinable = Some((idx, own));
        } else if !matches!(seg.kind, SegKind::Open | SegKind::Close | SegKind::OutOfFlow) {
            joinable = None;
        }
        if pending_break && seg.kind != SegKind::Close {
            min = min.max(chunk + pending_hyphen.take().unwrap_or(-chunk_space - chunk_ls));
            (chunk, chunk_space, chunk_ls) = (0.0, 0.0, 0.0);
            pending_break = false;
        }
        if seg.kind == SegKind::Break {
            min = min.max(chunk - chunk_space - chunk_ls);
            max = max.max(line - line_space - line_ls + float_line);
            (chunk, chunk_space, chunk_ls, line, line_space, line_ls) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
            (indent_pending, float_left, float_right, float_line, has_inline_on_line) =
                (after_break_indent, false, false, 0.0, false);
            pending_break = false;
            continue;
        }
        if seg.break_before {
            min = min.max(chunk - chunk_space - chunk_ls);
            (chunk, chunk_space, chunk_ls) = (0.0, 0.0, 0.0);
        }
        if seg.autospace_before != 0.0 {
            line += seg.autospace_before;
            if chunk != 0.0 { chunk += seg.autospace_before; }
        }
        // `overflow-wrap: anywhere` / `word-break: break-word` split at every
        // extended grapheme cluster for min-content sizing (CSS Text 3 §5.5).
        if seg.kind == SegKind::Word && seg.split == SPLIT_OVERFLOW_MIN {
            if indent_pending != 0.0 {
                chunk += indent_pending;
                line += indent_pending;
                indent_pending = 0.0;
            }
            has_inline_on_line = true;
            let text = &segs.buf[seg.start..seg.end];
            let font = &segs.fonts[seg.font].font;
            let mut pos = 0;
            while pos < text.len() {
                let next = next_grapheme_end(text, pos);
                let slice = &text[pos..next];
                let cw = if seg.trimmed { seg.width } else { ctx.measurer.measure_width(font, slice) };
                let cls = trailing_letter_spacing(font, slice);
                chunk += cw;
                chunk_space = 0.0;
                chunk_ls = cls;
                pos = next;
                if pos < text.len() {
                    min = min.max(chunk - chunk_ls);
                    (chunk, chunk_ls) = (0.0, 0.0);
                }
            }
            chunk += seg_ls_adj[idx];
            line += seg.width + seg_ls_adj[idx];
            line_space = 0.0;
            line_ls = trailing_letter_spacing(font, text) + seg_ls_adj[idx];
            chunk_ls += seg_ls_adj[idx];
            if seg.break_after || seg.overflow_min_break_after {
                min = min.max(chunk - chunk_ls);
                (chunk, chunk_ls) = (0.0, 0.0);
            }
            continue;
        }
        let (lo, hi) = match (seg.kind, &b.inline[seg.item]) {
            (SegKind::Space, _) if seg.split == SPLIT_TAB && seg.tab_stop > 0.0 => {
                if indent_pending != 0.0 {
                    chunk += indent_pending;
                    line += indent_pending;
                    indent_pending = 0.0;
                }
                has_inline_on_line = true;
                let half_ch = ctx.measurer.measure_width(&segs.fonts[0].font, "0") / 2.0;
                // Each intrinsic line starts its own tab grid. A preserved tab
                // after a soft break can be wider than on the unbroken line.
                let origin = crate::ruby::tab_origin(b);
                (tab_advance(origin + chunk, seg.tab_stop, half_ch), tab_advance(origin + line, seg.tab_stop, half_ch))
            }
            (SegKind::Word | SegKind::Space, _) => {
                if indent_pending != 0.0 && (seg.kind == SegKind::Word || seg.preserved) {
                    chunk += indent_pending;
                    line += indent_pending;
                    indent_pending = 0.0;
                }
                if seg.kind == SegKind::Word || seg.preserved {
                    has_inline_on_line = true;
                }
                (seg.width, seg.width)
            }
            (SegKind::Open, InlineItem::Open { style, .. }) => {
                let e = box_edges(style, 0.0);
                let ws = style.inherited.writing_space();
                let [margin, border, padding] = [e.margin, e.border, e.padding].map(|s| crate::ifc::inline_align::line_sides(ws, s));
                let left = margin.left + border.left + padding.left;
                let right = margin.right + border.right + padding.right;
                let (w, closing) = if style.inherited.direction == makepad_web_css::Direction::Ltr {
                    (left, right)
                } else {
                    (right, left)
                };
                open_end.push(closing);
                if w != 0.0 {
                    if indent_pending != 0.0 {
                        chunk += indent_pending;
                        line += indent_pending;
                        indent_pending = 0.0;
                    }
                    has_inline_on_line = true;
                }
                (w, w)
            }
            (SegKind::Close, _) => {
                let w = open_end.pop().unwrap_or(0.0);
                (w, w)
            }
            (SegKind::Float, InlineItem::Float(child)) => {
                let (lo, hi) = crate::sizing::outer_intrinsic_widths_with_height(ctx, child, cb_h, None);
                min = min.max(lo);
                let clr = child.style.box_style.clear;
                let clears_prev = match clr {
                    makepad_web_css::Clear::None => false,
                    makepad_web_css::Clear::Left => float_left,
                    makepad_web_css::Clear::Right => float_right,
                    makepad_web_css::Clear::Both => float_left || float_right,
                };
                if clears_prev {
                    if !has_inline_on_line {
                        max = max.max(float_line).max(hi);
                        if clr == makepad_web_css::Clear::Both {
                            float_left = false;
                            float_right = false;
                        }
                    } else {
                        max = max.max(line - line_space - line_ls + float_line);
                        float_line = hi;
                        float_left = false;
                        float_right = false;
                    }
                } else {
                    float_line += hi;
                }
                match child.style.box_style.float {
                    makepad_web_css::Float::Left => float_left = true,
                    makepad_web_css::Float::Right => float_right = true,
                    makepad_web_css::Float::None => {}
                }
                continue;
            }
            (SegKind::Atomic, InlineItem::Atomic(child)) => {
                if indent_pending != 0.0 {
                    chunk += indent_pending;
                    line += indent_pending;
                    indent_pending = 0.0;
                }
                has_inline_on_line = true;
                if matches!(child.kind, crate::box_tree::BoxKind::RubyColumn(_)) {
                    crate::ruby::set_tab_origin(child, crate::ruby::tab_origin(b) + line);
                    let width = crate::bfc::intrinsic_content_widths(ctx, child).1;
                    let (left, right) = crate::ruby::overhang(ctx, child, &segs, idx, width);
                    (width - left - right, width - left - right)
                } else {
                    crate::sizing::outer_intrinsic_widths_with_height(ctx, child, cb_h, None)
                }
            }
            _ => continue,
        };
        let adj = seg_ls_adj[idx];
        chunk += lo + adj;
        line += hi + adj;
        if seg.kind == SegKind::Space && (!seg.preserved || seg.hang_uncond || seg.hang_cond) {
            chunk_space += lo + adj;
            if !seg.preserved || seg.hang_uncond {
                line_space += hi + adj;
            } else {
                line_space = 0.0;
                line_ls = trailing_letter_spacing(&segs.fonts[seg.font].font, &segs.buf[seg.start..seg.end]) + adj;
            }
        } else if !matches!(seg.kind, SegKind::Open | SegKind::Close) {
            (chunk_space, line_space) = (0.0, 0.0);
            let ls = if matches!(seg.kind, SegKind::Word | SegKind::Space) && seg.split != SPLIT_TAB {
                trailing_letter_spacing(&segs.fonts[seg.font].font, &segs.buf[seg.start..seg.end]) + adj
            } else if seg.kind == SegKind::Atomic {
                adj
            } else {
                0.0
            };
            (chunk_ls, line_ls) = (ls, ls);
        }
        if seg.hyphen_end != 0 && allow_hyphenation {
            let hyphen = &segs.buf[seg.hyphen_start..seg.hyphen_end];
            let font = &segs.fonts[seg.font].font;
            let hw = ctx.measurer.measure_width(font, hyphen);
            let hls = trailing_letter_spacing(font, hyphen);
            pending_hyphen = Some(hw - hls);
            pending_break = true;
        }
        if seg.break_after || seg.overflow_min_break_after {
            pending_break = true;
        }
    }
    let lo = min.max(chunk - chunk_space - chunk_ls).max(0.0);
    (lo, max.max(line - line_space - line_ls + float_line).max(lo))
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{ComputedStyle, TabSize, WhiteSpace, WordBreak, MAX_TAB_STOP};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn cjk_words_and_preserved_spaces_wrap_at_their_own_breaks() {
        let lines = |text, ws, wb| {
            let mut style = ComputedStyle::default();
            let inh = Arc::make_mut(&mut style.inherited);
            inh.white_space = ws;
            inh.word_break = wb;
            inh.font_size = 10.0;
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
            let tree = compute_layout(&root, Size::new(12.0, 100.0), &mut FixedTextMeasurer);
            tree.nodes[0].lines.iter().map(|line| {
                line.items.iter().filter_map(|item| match item {
                    LineItem::Text(t) => Some(t.text.as_str()),
                    _ => None,
                }).collect::<String>()
            }).collect::<Vec<_>>()
        };
        assert_eq!(lines("漢字文", WhiteSpace::Normal, WordBreak::Normal), ["漢字", "文"]);
        assert_eq!(lines("漢字文 四", WhiteSpace::Normal, WordBreak::KeepAll), ["漢字文", "四"]);
        assert_eq!(lines("漢字(文", WhiteSpace::Normal, WordBreak::Normal), ["漢字", "(文"], "no break after opening punctuation");
        assert_eq!(lines("漢字文、四", WhiteSpace::Normal, WordBreak::Normal), ["漢字", "文、", "四"], "none before closing punctuation");
        assert_eq!(lines("ab\u{2010}c d", WhiteSpace::Normal, WordBreak::Normal), ["ab\u{2010}", "c", "d"], "a break after a hyphen (BA)");
        assert_eq!(lines("ab\u{2011}c", WhiteSpace::Normal, WordBreak::Normal), ["ab\u{2011}c"], "none at a non-breaking hyphen (GL)");
        assert_eq!(lines("a\tb", WhiteSpace::BreakSpaces, WordBreak::Normal), ["a ", "b"],
            "a tab is one character: the line may break after it, never inside it");
        assert_eq!(lines("a   b", WhiteSpace::PreWrap, WordBreak::Normal), ["a   ", "b"]);
    }

    #[test]
    fn tab_size_sets_the_stop() {
        let after_tab = |tab_size, letter_spacing| {
            let mut style = ComputedStyle::default();
            let inh = Arc::make_mut(&mut style.inherited);
            (inh.white_space, inh.font_size, inh.tab_size, inh.letter_spacing) = (WhiteSpace::Pre, 10.0, tab_size, letter_spacing);
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "a\t"), LayoutInputNode::text(3, "b")]);
            let tree = compute_layout(&root, Size::new(400.0, 100.0), &mut FixedTextMeasurer);
            tree.nodes[0].lines[0].items.iter().find_map(|item| match item {
                LineItem::Text(t) if t.text == "b" => Some(t.rect.x),
                _ => None,
            }).expect("b starts at the tab stop")
        };
        assert_eq!(after_tab(TabSize::default(), 0.0), 48.0, "the initial stop is 8 spaces");
        assert_eq!(after_tab(TabSize::Spaces(4.0), 0.0), 24.0);
        assert_eq!(after_tab(TabSize::Px(13.0), 0.0), 13.0, "a length stop is exact");
        assert_eq!(after_tab(TabSize::Px(8.0), 0.0), 16.0, "a stop under half a ch away is skipped");
        assert_eq!(after_tab(TabSize::Px(0.0), 0.0), 6.0);
        assert_eq!(after_tab(TabSize::Spaces(0.0), 0.0), 6.0, "a zero stop gives the tab no width");
        assert_eq!(after_tab(TabSize::Spaces(2.0), 1.0), 14.0, "a spaced `a`, then one spaced space to the stop");
        assert_eq!(after_tab(TabSize::Spaces(2.5), 0.0), 15.0, "a fractional count is not rounded to whole spaces");
        assert_eq!(after_tab(TabSize::Px(1.0), 0.0), 9.0, "a stop under half a ch wide: the first one half a ch away");
        assert_eq!(after_tab(TabSize::Px(f32::MIN_POSITIVE), 0.0), 9.0);
    }

    #[test]
    fn a_tab_is_one_segment_whatever_its_stop() {
        let build = |tab_size, text: &str| {
            let mut style = ComputedStyle::default();
            let inh = Arc::make_mut(&mut style.inherited);
            (inh.white_space, inh.font_size, inh.tab_size) = (WhiteSpace::Pre, 10.0, tab_size);
            let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
            let tree = compute_layout(&root, Size::new(400.0, 100.0), &mut FixedTextMeasurer);
            tree.nodes[0].lines.iter().map(|line| {
                let text: String = line.items.iter().filter_map(|item| match item {
                    LineItem::Text(t) => Some(t.text.as_str()),
                    _ => None,
                }).collect();
                let right = line.items.iter().filter_map(|item| match item {
                    LineItem::Text(t) => Some(t.rect.right()),
                    _ => None,
                }).fold(0.0, f32::max);
                (text, right)
            }).collect::<Vec<_>>()
        };
        for huge in [1e30, f32::MAX] {
            let lines = build(TabSize::Spaces(huge), "a\tb\n\t\tc");
            assert_eq!(lines[0], ("a b".to_string(), MAX_TAB_STOP + 6.0), "tab-size {huge}: one space of text, clamped");
            assert_eq!(lines[1], ("  c".to_string(), 2.0 * MAX_TAB_STOP + 6.0), "each tab reaches the next stop");
        }
        let lines = build(TabSize::Spaces(4.0), "ab\tc\nd\te");
        assert_eq!((lines[0].1, lines[1].1), (30.0, 30.0), "stops count from the start of each line");
    }
}
