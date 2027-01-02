#![forbid(unsafe_code)]
//! Inline ellipsis placement for `text-overflow` (CSS Overflow 4 §4.1) and
//! `block-ellipsis` on clamped lines (CSS Overflow 4 §5.2).

use crate::bfc::Ctx;
use crate::inline_segs::FontInfo;
use crate::line_break::grapheme_indices;
use crate::paintable::{Frag, FragItem, FragText};
use makepad_web_css::{ComputedStyle, Overflow, TextOverflow};
use makepad_web_types::Rect;

#[path = "line_ellipsis_block.rs"]
mod block_ell;
pub(crate) use block_ell::{block_ellipsize, block_ellipsize_tabbed, pull_ellipsis_beside_floats};

#[derive(Clone, PartialEq)]
enum EdgeOverflow<'a> {
    Clip,
    Ellipsis,
    String(std::borrow::Cow<'a, str>),
}

impl EdgeOverflow<'_> {
    fn marker(&self, rtl: bool) -> Option<std::borrow::Cow<'static, str>> {
        match self {
            Self::Clip => None,
            Self::Ellipsis => Some("…".into()),
            Self::String(s) => {
                let collapsed = crate::text_transform::collapse_ellipsis_string(s);
                Some(crate::bidi::reorder_string(&collapsed, u8::from(rtl)).into())
            }
        }
    }
}

/// Physical left and right edges. A single CSS value applies to the inline end.
fn resolve_text_overflow_edges(style: &ComputedStyle, ltr: bool) -> (EdgeOverflow<'_>, EdgeOverflow<'_>) {
    let bs = &style.box_style;
    if let Some(pair) = bs.ext.as_deref().and_then(|ext| ext.extra(makepad_web_css::PropId::TextOverflow)) {
        use makepad_web_css::tokenizer::{tokenize, Token};
        let tokens = tokenize(pair);
        let mut edges = tokens.into_iter().filter_map(|token| match token {
            Token::String(s) => Some(EdgeOverflow::String(String::from(s).into())),
            Token::Ident(s) if s == "ellipsis" => Some(EdgeOverflow::Ellipsis),
            Token::Ident(s) if s == "clip" => Some(EdgeOverflow::Clip),
            _ => None,
        });
        if let (Some(left), Some(right)) = (edges.next(), edges.next()) { return (left, right); }
    }
    let end = match bs.misc.text_overflow {
        TextOverflow::Clip => EdgeOverflow::Clip,
        TextOverflow::Ellipsis => bs.ext.as_deref().and_then(|e| e.text_overflow_str.as_deref())
            .map_or(EdgeOverflow::Ellipsis, |s| EdgeOverflow::String(s.into())),
    };
    if !ltr { (end, EdgeOverflow::Clip) } else { (EdgeOverflow::Clip, end) }
}

pub(crate) fn clips_inline_axis(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    let overflow = if style.inherited.writing_mode().is_vertical() { bs.overflow_y } else { bs.overflow_x };
    bs.misc.text_overflow == TextOverflow::Ellipsis && overflow != Overflow::Visible
}

/// The advance marker `visual` draws at in a line of `block`. Paint shapes a marker's cursive
/// runs back in logical order ([`crate::paintable::marker_logical`]), so `"لا"` shown as `"ال"`
/// draws one lam-alef glyph: that is the width the line reserves and the marker fragment takes.
/// Upright in a column, each cluster stands alone in a cell of its own width, joined to nothing,
/// as projection measures it.
fn marker_width(ctx: &mut Ctx, font: &FontInfo, block: &ComputedStyle, visual: &str) -> f32 {
    if crate::inline_segs::stands_upright(block.inherited.writing_mode(), block) {
        grapheme_indices(visual).map(|(_, g)| ctx.measurer.measure_width(&font.font, g)).sum()
    } else if visual.chars().any(crate::inline_segs::shapes_cursively) {
        ctx.measurer.measure_width(&font.font, &crate::paintable::marker_logical(visual))
    } else {
        ctx.measurer.measure_width(&font.font, visual)
    }
}

/// Keep the longest fitting visual prefix or suffix, measured in the run's font.
/// CSS Overflow protects the first grapheme at the opposite edge of the line.
fn trim_text(ctx: &mut Ctx, t: &mut FragText, room: f32, from_left: bool, keep_first: bool) {
    let mut boundaries: Vec<_> = grapheme_indices(&t.text).map(|(start, _)| start).collect();
    boundaries.push(t.text.len());
    let count = boundaries.len() - 1;
    let range = |n: usize| {
        if from_left { boundaries[count - n]..t.text.len() } else { 0..boundaries[n] }
    };
    let mut lo = usize::from(keep_first && count != 0);
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &t.text[range(mid)]) <= room {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let keep = range(lo);
    let width = ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &t.text[keep.clone()]);
    if from_left {
        t.rect.x = t.rect.right() - width;
        t.text.drain(..keep.start);
    } else {
        t.text.truncate(keep.end);
    }
    t.rect.width = width;
}

/// Fragment order is visual after bidi resolution. Walk from the protected
/// edge, reserving room for the marker at the other edge of the line.
#[allow(clippy::too_many_arguments)]
fn ellipsize(
    ctx: &mut Ctx,
    items: &mut Vec<FragItem>,
    baseline: f32,
    (left, avail): (f32, f32),
    font: &FontInfo,
    color: makepad_web_types::Color,
    block: &ComputedStyle,
    children: &[Frag<'_>],
    ellipsis: &str,
    from_left: bool,
) -> f32 {
    let width = marker_width(ctx, font, block, ellipsis);
    let limit = if from_left { left + width } else { left + avail - width };
    let mut edge = if from_left { left + avail } else { left };
    let mut had_content = false;
    let mut target_node = None;
    let mut target_owner = None;
    let mut keep_count = 0;
    let count = items.len();
    for step in 0..count {
        let idx = if from_left { count - step - 1 } else { step };
        let item = &mut items[idx];
        let outside = if from_left { item_left(item, children) < limit } else { item_right(item, children) > limit };
        if outside {
            match item {
                FragItem::Text(t) => {
                    target_node = t.node;
                    target_owner = t.owner;
                    let room = if from_left { t.rect.right() - limit } else { limit - t.rect.x };
                    trim_text(ctx, t, room, from_left, !had_content);
                    if t.text.is_empty() { break; }
                }
                FragItem::Atomic { child } if had_content => { target_node = children[*child].id; target_owner = Some(*child); break; },
                // Inline boxes enclose runs; their marker can precede text on
                // either side of the cut. Clip their paint rectangles below.
                FragItem::InlineBox { .. } => continue,
                FragItem::Atomic { .. } => {}
            }
        }
        let x = if from_left { item_left(item, children) } else { item_right(item, children) };
        edge = if from_left { edge.min(x) } else { edge.max(x) };
        keep_count = step + 1;
        had_content |= !matches!(item, FragItem::InlineBox { .. });
        if outside { break; }
    }
    let mut idx = 0;
    items.retain_mut(|item| {
        let kept = if from_left { idx >= count - keep_count } else { idx < keep_count };
        idx += 1;
        if let FragItem::InlineBox { rect, .. } = item {
            if from_left {
                let right = rect.right();
                rect.x = rect.x.max(edge);
                rect.width = (right - rect.x).max(0.0);
            } else {
                rect.width = (rect.right().min(edge) - rect.x).max(0.0);
            }
            return rect.width > 0.0 || kept;
        }
        kept
    });
    let x = if from_left { edge - width } else { edge };
    items.push(FragItem::Text(FragText {
        node: target_node,
        // Visibility and text shadows belong to the block's generated marker.
        // Use the elided inline for hit testing when it paints the same way.
        owner: target_owner.filter(|&o| {
            let paint = &children[o].style.inherited;
            paint.visibility == block.inherited.visibility && paint.text_shadow == block.inherited.text_shadow
        }),
        rect: Rect::new(x, baseline - font.ascent, width, font.ascent + font.descent),
        text: ellipsis.into(),
        font_id: font.font_id,
        color,
        decoration: Default::default(),
        logical_idx: u32::MAX,
        rtl_visual: false,
        combined: false,
        trimmed: false,
    }));
    edge
}

/// Applies `text-overflow` ellipsis to a finished line (LTR right-clip or RTL left-clip),
/// bidi-reordering custom ellipsis strings and clamping closed inline boxes without altering
/// their layout geometry (`ib.rect`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_line_ellipsis(
    ctx: &mut Ctx,
    style: &ComputedStyle,
    ltr: bool,
    ellipsize_overflow: bool,
    color: makepad_web_types::Color,
    scroll_x: f32,
    (left, avail, offset, non_hung_pen, end_ls): (f32, f32, f32, f32, f32),
    baseline: f32,
    font: &FontInfo,
    items: &mut Vec<FragItem>,
    children: &[Frag<'_>],
    boxes: &mut [crate::ifc::InlineBox],
    closed: &mut Vec<(usize, usize)>,
) {
    // Record the original geometry before removing paint items or shifting
    // their indices. Ellipsizing must preserve layout and scrollable overflow.
    for (index, slot) in closed.drain(..) {
        if let Some(FragItem::InlineBox { rect, .. }) = items.get(slot) {
            let ib = &mut boxes[index];
            ib.rect = Some(crate::ifc_wrap::union_opt(ib.rect, *rect));
        }
    }
    if !ellipsize_overflow { return; }
    apply_overflow_edges(ctx, items, children, font, style, color,
        resolve_text_overflow_edges(style, ltr), !ltr, left, avail, scroll_x, offset, non_hung_pen - end_ls, baseline);
}

// The viewport moves in line coordinates as the box scrolls. Preserve the
// inline-start marker first when both ends overflow and space is limited.
#[allow(clippy::too_many_arguments)]
fn apply_overflow_edges(
    ctx: &mut Ctx, items: &mut Vec<FragItem>, children: &[Frag<'_>], font: &FontInfo,
    style: &ComputedStyle, color: makepad_web_types::Color, (left_edge, right_edge): (EdgeOverflow<'_>, EdgeOverflow<'_>),
    rtl: bool, line_left: f32, avail: f32, scroll_x: f32, ink_left: f32, ink_right: f32, baseline: f32,
) {
    let left = line_left + scroll_x;
    let right = left + avail;
    let left_needed = ink_left < left - crate::bfc::EPS && left_edge != EdgeOverflow::Clip;
    let right_needed = ink_right > right + crate::bfc::EPS && right_edge != EdgeOverflow::Clip;
    if !left_needed && !right_needed { return; }
    let mut first_marker = None;
    for from_left in [!rtl, rtl] {
        let needed = if from_left { left_needed } else { right_needed };
        if !needed { continue; }
        let edge = if from_left { &left_edge } else { &right_edge };
        let Some(marker) = edge.marker(rtl) else { continue };
        if let Some(FragItem::Text(first)) = &first_marker {
            let width = marker_width(ctx, font, style, &marker);
            if (from_left && left + width > first.rect.x) || (!from_left && right - width < first.rect.right()) {
                break;
            }
        }
        ellipsize(ctx, items, baseline, (left, avail), font, color, style, children, &marker, from_left);
        if left_needed && right_needed && first_marker.is_none() {
            first_marker = items.pop();
        }
    }
    if let Some(marker) = first_marker { items.push(marker); }
}

fn item_left(item: &FragItem, children: &[Frag<'_>]) -> f32 {
    match item {
        FragItem::Text(t) => t.rect.x,
        FragItem::InlineBox { rect, .. } => rect.x,
        FragItem::Atomic { child } => children[*child].pos.x - children[*child].margin.left,
    }
}

fn item_right(item: &FragItem, children: &[Frag<'_>]) -> f32 {
    match item {
        FragItem::Text(t) => t.rect.right(),
        FragItem::InlineBox { rect, .. } => rect.right(),
        FragItem::Atomic { child } => {
            let f = &children[*child];
            f.pos.x + f.size.width + f.margin.right
        }
    }
}
