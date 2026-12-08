//! `block-ellipsis` placement on clamped lines (CSS Overflow 4 §5.2): soft-wrap
//! displacement, trailing whitespace trimming, line re-alignment, and pulling an
//! ellipsis-only line back beside floats.
#![forbid(unsafe_code)]

use super::{ellipsize, item_left, item_right, resolve_text_overflow_edges};
use crate::bfc::Ctx;
use crate::inline_segs::font_info;
use crate::line_break::{break_class_opts, grapheme_indices, is_other_space_separator};
use crate::paintable::{Frag, FragItem, FragLine, FragText};
use makepad_web_css::{ComputedStyle, Direction, Overflow, TextAlign, TextOverflow, WhiteSpace, WordBreak};
use makepad_web_types::Rect;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineAlign {
    Left,
    Right,
    Center,
    Justify,
}

fn line_align(style: &ComputedStyle) -> LineAlign {
    let ltr = style.inherited.direction == Direction::Ltr;
    match style.inherited.text_align {
        TextAlign::Left => LineAlign::Left,
        TextAlign::Right => LineAlign::Right,
        TextAlign::Center => LineAlign::Center,
        TextAlign::Justify => LineAlign::Justify,
        TextAlign::Start => if ltr { LineAlign::Left } else { LineAlign::Right },
        TextAlign::End => if ltr { LineAlign::Right } else { LineAlign::Left },
    }
}

fn ws_of(owner: Option<usize>, children: &[Frag<'_>], style: &ComputedStyle) -> WhiteSpace {
    owner.map_or(style.inherited.white_space, |o| children[o].style.inherited.white_space)
}

fn owner_style<'a>(owner: Option<usize>, children: &'a [Frag<'_>], style: &'a ComputedStyle) -> &'a ComputedStyle {
    owner.map_or(style, |o| &children[o].style)
}

fn collapses_ws(ws: WhiteSpace) -> bool {
    matches!(ws, WhiteSpace::Normal | WhiteSpace::NoWrap | WhiteSpace::PreLine)
}

fn allows_wrap(ws: WhiteSpace) -> bool {
    matches!(ws, WhiteSpace::Normal | WhiteSpace::PreWrap | WhiteSpace::PreLine | WhiteSpace::BreakSpaces)
}

fn is_break_ws(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\u{1680}')
}

fn shift_line_items(items: &mut [FragItem], children: &mut [Frag<'_>], dx: f32) {
    if dx == 0.0 {
        return;
    }
    for item in items.iter_mut() {
        match item {
            FragItem::Text(t) => t.rect.x += dx,
            FragItem::InlineBox { rect, .. } => rect.x += dx,
            FragItem::Atomic { child } => children[*child].pos.x += dx,
        }
    }
}

fn is_wrap_ws(ch: char) -> bool {
    is_break_ws(ch) || (is_other_space_separator(ch) && !break_class_opts(ch, true).is_no_atomic())
}

/// Byte offsets of prefixes that can precede a block ellipsis. Hanging or
/// collapsible spaces disappear at the break; preserved break-spaces stay.
fn block_wrap_offsets<'a>(text: &'a str, style: &'a ComputedStyle) -> impl Iterator<Item = usize> + 'a {
    let ws = style.inherited.white_space;
    let wb = style.inherited.word_break;
    let mode = crate::text_hang::property(style, makepad_web_css::PropId::LineBreak);
    // The DOM language does not reach layout yet, so the CJK-only rules stay off.
    let opportunities: Vec<usize> = crate::line_break::break_opportunities_for_lang(text, mode, wb, None).collect();
    let mut previous_space = false;
    grapheme_indices(text).filter_map(move |(start, unit)| {
        let ch = unit.chars().next().unwrap();
        let wraps = !previous_space && opportunities.binary_search(&start).is_ok();
        let space = is_wrap_ws(ch);
        let starts_space = space && !previous_space;
        previous_space = space;
        if mode == Some("anywhere") && start > 0 {
            Some(start)
        } else if space && ws == WhiteSpace::BreakSpaces {
            Some(start + unit.len())
        } else if starts_space || (!space && wraps) {
            Some(start)
        } else {
            None
        }
    })
}

fn is_trimmable_ws(ch: char, ws: WhiteSpace) -> bool {
    if collapses_ws(ws) || ws == WhiteSpace::PreWrap {
        is_break_ws(ch) || is_other_space_separator(ch)
    } else if ws != WhiteSpace::Pre && ws != WhiteSpace::BreakSpaces {
        is_other_space_separator(ch)
    } else {
        false
    }
}

fn trim_trailing_collapsible(
    ctx: &mut Ctx,
    items: &mut Vec<FragItem>,
    children: &[Frag<'_>],
    style: &ComputedStyle,
) -> bool {
    let mut trimmed_any = false;
    while let Some(last) = items.last_mut() {
        match last {
            FragItem::Text(t) => {
                let ws = ws_of(t.owner, children, style);
                let trimmed = t.text.trim_end_matches(|c| is_trimmable_ws(c, ws));
                if trimmed.len() == t.text.len() {
                    break;
                }
                trimmed_any = true;
                if trimmed.is_empty() {
                    items.pop();
                    continue;
                }
                let new_len = trimmed.len();
                t.text.truncate(new_len);
                t.rect.width = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &t.text);
                break;
            }
            _ => break,
        }
    }
    trimmed_any
}

fn clamp_inline_boxes(items: &mut Vec<FragItem>, children: &mut [Frag<'_>], end_x: f32, cut_right: bool) {
    // Drop inline box fragments that sit entirely at/after `end_x` with no kept items after them.
    while matches!(items.last(), Some(FragItem::InlineBox { rect, .. }) if rect.x >= end_x - 0.01) {
        items.pop();
    }
    for item in items.iter_mut() {
        if let FragItem::InlineBox { child, rect } = item {
            if rect.right() > end_x + 0.01 {
                rect.width = (end_x - rect.x).max(0.0);
                if cut_right {
                    let c = &mut children[*child];
                    c.border.right = 0.0;
                    Arc::make_mut(&mut c.style).box_style.border_width.right = 0.0;
                }
            }
        }
    }
}

/// Places a `block-ellipsis` on a clamped line per CSS Overflow 4 §5.2:
/// displaces content at soft wrap opportunities (or the entire line if none fits),
/// trims trailing collapsible whitespace, and re-applies line alignment.
pub(crate) fn block_ellipsize(
    ctx: &mut Ctx,
    style: &ComputedStyle,
    line: &mut FragLine,
    children: &mut [Frag<'_>],
    dropped_lines: &[FragLine],
    ellipsis: &str,
) {
    // Inline boxes continuing onto truncated lines have no closing right border.
    for dl in dropped_lines {
        for item in &dl.items {
            if let FragItem::InlineBox { child, .. } = item {
                let c = &mut children[*child];
                c.border.right = 0.0;
                Arc::make_mut(&mut c.style).box_style.border_width.right = 0.0;
            }
        }
    }

    let ltr = style.inherited.direction == Direction::Ltr;
    let collapsed_ellipsis = crate::text_transform::collapse_ellipsis_string(ellipsis);
    let reordered_ellipsis = crate::bidi::reorder_string(&collapsed_ellipsis, if ltr { 0 } else { 1 });
    let ellipsis = reordered_ellipsis.as_str();
    let font = font_info(ctx, style);
    let ew = ctx.measurer.measure_width(&font.font, ellipsis);
    // A block ellipsis participates in end punctuation hanging like other text.
    let hang = crate::text_hang::Hang::from_style(style);
    let tail = collapsed_ellipsis.chars().next_back();
    let hang_width = tail.filter(|&ch| hang.accepts(ch, false, true, true))
        .map_or(0.0, |ch| ctx.measurer.measure_width(&font.font, ch.encode_utf8(&mut [0; 4])));

    // If `text-overflow: ellipsis` already replaced overflowing text on this line,
    // pop its synthetic ellipsis and remember that the original line overflowed.
    let mut pre_overflowed = false;
    if matches!(line.items.last(), Some(FragItem::Text(t)) if t.logical_idx == u32::MAX)
    {
        line.items.pop();
        pre_overflowed = true;
    }

    let align = line_align(style);
    if matches!(align, LineAlign::Right | LineAlign::Center) {
        if let Some(min_x) = line.items.iter().map(|it| item_left(it, children)).reduce(f32::min) {
            let shift = (min_x - line.rect.x).max(0.0);
            shift_line_items(&mut line.items, children, -shift);
        }
    } else if align == LineAlign::Justify {
        // Undo prior justification stretch before measuring where the ellipsis fits.
        let mut dx = 0.0f32;
        for item in &mut line.items {
            match item {
                FragItem::Text(t) => {
                    t.rect.x += dx;
                    if t.text.ends_with(' ') {
                        let nat = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &t.text);
                        if t.rect.width > nat + 0.01 {
                            dx -= t.rect.width - nat;
                            t.rect.width = nat;
                        }
                    }
                }
                FragItem::InlineBox { rect, .. } => rect.x += dx,
                FragItem::Atomic { child } => children[*child].pos.x += dx,
            }
        }
    }

    let trimmed = trim_trailing_collapsible(ctx, &mut line.items, children, style);
    let mut content_end = line.rect.x;
    if trimmed {
        for item in &line.items {
            if !matches!(item, FragItem::InlineBox { .. }) {
                content_end = content_end.max(item_right(item, children));
            }
        }
        clamp_inline_boxes(&mut line.items, children, content_end, false);
    }
    for item in &line.items {
        content_end = content_end.max(item_right(item, children));
    }

    let limit = (line.rect.x + line.avail - ew + hang_width).max(line.rect.x);
    let has_rtl_visual = line.items.iter().any(|it| matches!(it, FragItem::Text(t) if t.rtl_visual));
    let end_x = if content_end <= limit + 0.01 && !pre_overflowed {
        content_end
    } else if has_rtl_visual && (content_end > limit + 0.01 || pre_overflowed) {
        // Bidi-reversed line: displace logical tail so visually-left RTL tail is dropped,
        // keeping the logical prefix that fits in `line.avail - ew + hang_width`.
        let budget = (line.avail - ew + hang_width).max(0.0);
        let mut order: Vec<usize> = line
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| match it {
                FragItem::Text(_) | FragItem::Atomic { .. } => Some(i),
                FragItem::InlineBox { .. } => None,
            })
            .collect();
        order.sort_by_key(|&i| match &line.items[i] {
            FragItem::Text(t) => t.logical_idx,
            _ => i as u32,
        });
        let mut used = 0.0f32;
        let mut kept_set = vec![false; line.items.len()];
        let mut kept_owners: Vec<usize> = Vec::new();
        for &idx in &order {
            match &mut line.items[idx] {
                FragItem::Text(t) => {
                    let ws = ws_of(t.owner, children, style);
                    let logical = if t.rtl_visual {
                        crate::bidi::reverse_and_mirror_rtl(&t.text)
                    } else {
                        t.text.clone()
                    };
                    let trimmed = logical.trim_end_matches(|c| is_trimmable_ws(c, ws));
                    let w_full = t.rect.width;
                    let w_trim = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), trimmed);
                    if used + w_full <= budget + 0.01 {
                        used += w_full;
                        kept_set[idx] = true;
                        if let Some(o) = t.owner { kept_owners.push(o); }
                    } else if used + w_trim <= budget + 0.01 {
                        t.text = if t.rtl_visual {
                            crate::bidi::reverse_and_mirror_rtl(trimmed)
                        } else {
                            trimmed.to_owned()
                        };
                        t.rect.width = w_trim;
                        kept_set[idx] = true;
                        if let Some(o) = t.owner { kept_owners.push(o); }
                        break;
                    } else if allows_wrap(ws) {
                        let mut cut = 0usize;
                        for b in block_wrap_offsets(&logical, owner_style(t.owner, children, style)) {
                            if b > 0 {
                                let prefix = logical[..b].trim_end_matches(|c| is_trimmable_ws(c, ws));
                                let w = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), prefix);
                                if used + w <= budget + 0.01 {
                                    cut = b;
                                }
                            }
                        }
                        if cut > 0 {
                            let sub = logical[..cut].trim_end_matches(|c| is_trimmable_ws(c, ws));
                            let w = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), sub);
                            t.text = if t.rtl_visual {
                                crate::bidi::reverse_and_mirror_rtl(sub)
                            } else {
                                sub.to_owned()
                            };
                            t.rect.width = w;
                            kept_set[idx] = true;
                            if let Some(o) = t.owner { kept_owners.push(o); }
                        }
                        break;
                    } else {
                        break;
                    }
                }
                FragItem::Atomic { child } => {
                    let f = &children[*child];
                    let w = f.size.width + f.margin.horizontal();
                    if used + w <= budget + 0.01 {
                        used += w;
                        kept_set[idx] = true;
                    } else {
                        break;
                    }
                }
                FragItem::InlineBox { .. } => {}
            }
        }
        let mut idx = 0usize;
        line.items.retain(|it| {
            let keep = match it {
                FragItem::InlineBox { child, .. } => kept_owners.contains(child),
                _ => kept_set[idx],
            };
            idx += 1;
            keep
        });
        let mut pen = line.rect.x;
        for it in &mut line.items {
            match it {
                FragItem::Text(t) => {
                    t.rect.x = pen;
                    pen += t.rect.width;
                }
                FragItem::Atomic { child } => {
                    let f = &mut children[*child];
                    f.pos.x = pen + f.margin.left;
                    pen += f.size.width + f.margin.horizontal();
                }
                FragItem::InlineBox { .. } => {}
            }
        }
        pen
    } else {
        // Find the rightmost soft wrap opportunity that leaves room for the ellipsis.
        let mut best: Option<(usize, Option<(usize, Option<String>)>, f32)> = None;
        let mut prev_end = line.rect.x;
        let container_wraps = allows_wrap(style.inherited.white_space);
        for (i, item) in line.items.iter().enumerate() {
            match item {
                FragItem::Text(t) => {
                    let ws = ws_of(t.owner, children, style);
                    let owner = owner_style(t.owner, children, style);
                    if allows_wrap(ws) {
                        for b in block_wrap_offsets(&t.text, owner) {
                            if b == 0 {
                                if i > 0 && prev_end <= limit + 0.01 {
                                    best = Some((i, None, prev_end));
                                }
                            } else {
                                let prefix = t.text[..b].trim_end_matches(|c| is_trimmable_ws(c, ws));
                                let w = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), prefix);
                                if t.rect.x + w <= limit + 0.01 {
                                    best = Some((i + 1, Some((b, None)), t.rect.x + w));
                                }
                            }
                        }
                        for &(hi_idx, hb, hch) in &line.soft_hyphens {
                            if hi_idx == i && hb > 0 && hb <= t.text.len() {
                                let marker = crate::text_hang::hyphenate_character(owner).unwrap_or_else(|| hch.to_string());
                                let mut cand = String::with_capacity(hb + marker.len());
                                cand.push_str(&t.text[..hb]);
                                cand.push_str(&marker);
                                let w = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &cand);
                                if t.rect.x + w <= limit + 0.01
                                    && best.as_ref().is_none_or(|(_, _, bx)| t.rect.x + w >= bx - 0.01)
                                {
                                    best = Some((i + 1, Some((hb, Some(marker))), t.rect.x + w));
                                }
                            }
                        }
                        if t.text.ends_with(is_wrap_ws) || owner.inherited.word_break == WordBreak::BreakAll {
                            let trimmed = t.text.trim_end_matches(|c| is_trimmable_ws(c, ws));
                            let w = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), trimmed);
                            if t.rect.x + w <= limit + 0.01 {
                                best = Some((i + 1, Some((trimmed.len(), None)), t.rect.x + w));
                            }
                        }
                    }
                    prev_end = prev_end.max(t.rect.right());
                }
                FragItem::Atomic { child } => {
                    let f = &children[*child];
                    let left_e = f.pos.x - f.margin.left;
                    let right_e = f.pos.x + f.size.width + f.margin.right;
                    if container_wraps {
                        if i > 0 && left_e <= limit + 0.01 {
                            best = Some((i, None, prev_end));
                        }
                        if right_e <= limit + 0.01 {
                            best = Some((i + 1, None, right_e));
                        }
                    }
                    prev_end = prev_end.max(right_e);
                }
                FragItem::InlineBox { .. } => {}
            }
        }
        if let Some((keep, cut_bytes, _)) = best {
            line.items.truncate(keep);
            if let Some((b, hch)) = cut_bytes {
                if let Some(FragItem::Text(t)) = line.items.last_mut() {
                    t.text.truncate(b);
                    if let Some(hc) = hch {
                        t.text.push_str(&hc);
                    }
                    if t.text.is_empty() {
                        line.items.pop();
                    } else {
                        t.rect.width = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &t.text);
                    }
                }
            }
            trim_trailing_collapsible(ctx, &mut line.items, children, style);
            let mut x = line.rect.x;
            for item in &line.items {
                if !matches!(item, FragItem::InlineBox { .. }) {
                    x = x.max(item_right(item, children));
                }
            }
            clamp_inline_boxes(&mut line.items, children, x, true);
            // Recompute line height & baseline when tall displaced items (e.g. large spans) were removed.
            let (mut up, mut down) = (font.above, font.below);
            let old_base = line.baseline;
            for item in &line.items {
                match item {
                    FragItem::Text(t) => {
                        let fi = t.owner.map_or(&font, |_| &font);
                        let m = ctx.measurer.font_metrics(ctx.fonts.get(t.font_id));
                        let st = t.owner.map_or(style, |o| &children[o].style);
                        let lh = st.inherited.line_height_px(m.line_height);
                        let half = (lh - (m.ascent + m.descent)) / 2.0;
                        let shift = (t.rect.y + m.ascent) - old_base;
                        let _ = fi;
                        up = up.max(m.ascent + half - shift);
                        down = down.max(m.descent + half + shift);
                    }
                    FragItem::Atomic { child } => {
                        let f = &children[*child];
                        let top = f.pos.y - f.margin.top;
                        let bot = f.pos.y + f.size.height + f.margin.bottom;
                        up = up.max(old_base - top);
                        down = down.max(bot - old_base);
                    }
                    FragItem::InlineBox { .. } => {}
                }
            }
            let new_h = up + down;
            let new_base = line.rect.y + up;
            let dy = new_base - old_base;
            if dy.abs() > 0.01 || (new_h - line.rect.height).abs() > 0.01 {
                for item in &mut line.items {
                    match item {
                        FragItem::Text(t) => t.rect.y += dy,
                        FragItem::InlineBox { rect, .. } => rect.y += dy,
                        FragItem::Atomic { child } => children[*child].pos.y += dy,
                    }
                }
                line.baseline = new_base;
                line.rect.height = new_h;
            }
            x
        } else {
            // No soft wrap opportunity fits: displace entire line; line becomes a strut.
            line.items.clear();
            line.rect.height = font.above + font.below;
            line.baseline = line.rect.y + font.above;
            line.rect.x
        }
    };

    let raw_width = end_x + ew - line.rect.x;
    let hang_at_end = tail.is_some_and(|ch| hang.accepts(ch, false, true, raw_width > line.avail));
    let allowed_hang = if !hang_at_end { 0.0 } else if tail.is_some_and(|ch| hang.accepts(ch, false, true, false)) {
        hang_width
    } else { hang_width.min((raw_width - line.avail).max(0.0)) };
    let total_w = (raw_width - allowed_hang).max(0.0);
    let ell_x = if !ltr {
        shift_line_items(&mut line.items, children, ew - allowed_hang);
        line.rect.x - allowed_hang
    } else {
        end_x
    };
    line.items.push(FragItem::Text(FragText {
        node: None,
        owner: None,
        rect: Rect::new(ell_x, line.baseline - font.ascent, ew, font.ascent + font.descent),
        text: ellipsis.into(),
        font_id: font.font_id,
        color: style.inherited.color,
        decoration: Default::default(),
        logical_idx: u32::MAX,
        rtl_visual: false,
    }));

    // CSS Overflow 4 §5.2: if the clamped line (including the block ellipsis) still
    // overflows and `text-overflow: ellipsis` applies, apply inline ellipsizing on top.
    if style.box_style.text_overflow == TextOverflow::Ellipsis
        && style.box_style.overflow_x != Overflow::Visible
        && total_w > line.avail + 0.01
    {
        let edges = resolve_text_overflow_edges(style);
        let edge = if ltr { edges.1 } else { edges.0 };
        let Some(to_str) = edge.marker(!ltr) else { return };
        if ltr {
            let ex = ellipsize(
                ctx,
                &mut line.items,
                line.baseline,
                (line.rect.x, line.avail),
                &font,
                style.inherited.color,
                children,
                &to_str,
                !ltr,
            );
            clamp_inline_boxes(&mut line.items, children, ex, true);
        } else {
            let free = line.avail - total_w;
            shift_line_items(&mut line.items, children, free);
            ellipsize(
                ctx,
                &mut line.items,
                line.baseline,
                (line.rect.x, line.avail),
                &font,
                style.inherited.color,
                children,
                &to_str,
                !ltr,
            );
        }
        line.rect.width = line.avail.max(total_w);
        return;
    }
    let free = line.avail - total_w;
    match align {
        LineAlign::Right if free > 0.0 => shift_line_items(&mut line.items, children, free),
        LineAlign::Center if free > 0.0 => shift_line_items(&mut line.items, children, free / 2.0),
        LineAlign::Justify if free > 0.0 => {
            let gaps = line
                .items
                .iter()
                .take(line.items.len().saturating_sub(1))
                .filter(|it| matches!(it, FragItem::Text(t) if t.text.ends_with(' ')))
                .count();
            if gaps > 0 {
                let extra = free / gaps as f32;
                let mut dx = 0.0f32;
                let last = line.items.len() - 1;
                for (idx, item) in line.items.iter_mut().enumerate() {
                    match item {
                        FragItem::Text(t) => {
                            t.rect.x += dx;
                            if idx < last && t.text.ends_with(' ') {
                                t.rect.width += extra;
                                dx += extra;
                            }
                        }
                        FragItem::InlineBox { rect, .. } => rect.x += dx,
                        FragItem::Atomic { child } => children[*child].pos.x += dx,
                    }
                }
            }
        }
        _ => {}
    }
    line.rect.width = line.avail.max(total_w);
}

/// CSS Overflow 4 §5.2: if clamping displaced the entire line so only the block-ellipsis
/// remains, and the original line had cleared down past floats, pull the ellipsis back
/// up beside those floats if it fits in the available band at `prev_end`.
pub(crate) fn pull_ellipsis_beside_floats(line: &mut FragLine, children: &[Frag<'_>], prev_end: f32, content_w: f32) {
    if line.rect.y <= prev_end + 0.01 || line.items.len() != 1 { return; }
    let FragItem::Text(t) = &mut line.items[0] else { return };
    if t.node.is_some() || t.owner.is_some() { return; }
    let (ew, lh) = (t.rect.width, line.rect.height);
    let (mut band_l, mut band_r, mut had_float) = (0.0f32, content_w, false);
    for c in children {
        let fl = c.style.box_style.float;
        if fl == makepad_web_css::Float::None || c.style.is_out_of_flow() { continue; }
        let (ft, fb) = (c.pos.y - c.margin.top, c.pos.y + c.size.height + c.margin.bottom);
        if ft < prev_end + lh - 0.01 && fb > prev_end + 0.01 {
            had_float = true;
            match fl {
                makepad_web_css::Float::Left => band_l = band_l.max(c.pos.x + c.size.width + c.margin.right),
                makepad_web_css::Float::Right => band_r = band_r.min(c.pos.x - c.margin.left),
                makepad_web_css::Float::None => {}
            }
        }
    }
    if !had_float || band_r - band_l + 0.01 < ew { return; }
    let (dy, dx) = (prev_end - line.rect.y, band_l - t.rect.x);
    (line.rect.x, line.rect.y, line.avail) = (band_l, prev_end, (band_r - band_l).max(0.0));
    line.rect.width = line.avail.max(ew);
    line.baseline += dy;
    (t.rect.x, t.rect.y) = (t.rect.x + dx, t.rect.y + dy);
}
