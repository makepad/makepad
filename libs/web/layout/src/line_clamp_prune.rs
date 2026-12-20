#![forbid(unsafe_code)]
//! Line-clamp pruning: hiding the content after a clamp point while keeping the
//! out-of-flow boxes whose containing blocks precede it, and the subtree scans the
//! clamp walks use to find that point (CSS Overflow 4 §5).

use crate::bfc::effective_clamp;
use crate::input::LayoutNodeId;
use crate::paintable::{AbsPending, Collapse, Frag, FragItem, FragLine, PaintContent};
use makepad_web_css::{BoxSizing, Display, Float, LengthOrAuto, LengthPercentage, Position};
use makepad_web_types::{Point, Size};

/// True for a child whose lines participate in its horizontal parent's block formatting context.
/// A vertical child is an orthogonal flow there, an independent formatting context.
pub(crate) fn continues(f: &Frag<'_>) -> bool {
    continues_flow(f) && !f.style.inherited.writing_mode().is_vertical()
}

/// True for a child that continues its parent's block formatting context in its own writing
/// mode; the caller checks that the two modes match.
pub(crate) fn continues_flow(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    bs.float == Float::None
        && !f.style.is_out_of_flow()
        && matches!(bs.display, Display::Block | Display::ListItem)
        && !bs.ext.as_ref().and_then(|e| e.display_css).is_some_and(|s| s.contains("flow-root"))
        && !f.is_fieldset
        && !bs.is_scroll_container()
        && !bs.is_size_container()
        && effective_clamp(bs).is_none()
}

pub(crate) fn collect_inline_ids(f: &Frag<'_>, out: &mut Vec<LayoutNodeId>) {
    if f.content == PaintContent::Inline {
        if let Some(id) = f.id {
            out.push(id);
        }
    }
    for c in &f.children {
        collect_inline_ids(c, out);
    }
}

pub(crate) fn shift_abs(p: &mut AbsPending<'_>, at: Point) {
    p.static_pos = Point::new(p.static_pos.x + at.x, p.static_pos.y + at.y);
    if let Some(sa) = &mut p.static_align {
        sa.rect.x += at.x;
        sa.rect.y += at.y;
        sa.align_in_cb = false;
    }
}

/// Hides a fragment after the clamp point and returns any out-of-flow descendants
/// whose containing block lies strictly outside `f` (CSS Overflow 4 §5).
pub(crate) fn hide_frag_hoist<'a>(f: &mut Frag<'a>) -> Vec<AbsPending<'a>> {
    let mut hidden_inlines = Vec::new();
    collect_inline_ids(f, &mut hidden_inlines);
    let mut escaped = std::mem::take(&mut f.abs);
    for mut child in std::mem::take(&mut f.children) {
        let at = child.pos;
        for mut p in hide_frag_hoist(&mut child) {
            shift_abs(&mut p, at);
            escaped.push(p);
        }
    }
    let positioned = f.style.box_style.position != Position::Static
        && f.content != PaintContent::Inline
        && !f.is_ib_rel_wrapper;
    let captures_fixed = f.style.box_style.establishes_abs_cb()
        && f.content != PaintContent::Inline;
    escaped.retain(|p| {
        if p.b.style.box_style.position == Position::Fixed {
            !captures_fixed
        } else if positioned || captures_fixed {
            false
        } else {
            !p.b.inline_cb.is_some_and(|id| hidden_inlines.contains(&id))
        }
    });
    let op = f.style.box_style.fx.opacity;
    for p in &mut escaped {
        if op < 1.0 { p.inherited_opacity *= op; }
        if p.stacking_parent_order == Some(f.order) { p.stacking_parent_order = None; }
    }
    f.lines.clear();
    // A hidden box exports no baseline: its parent's search must reach only surviving content.
    (f.vertical_baselines, f.first_baseline, f.last_baseline) = (None, None, None);
    if let Some(grid) = &mut f.grid_abspos { grid.block_baselines = [None, None]; }
    f.marker = None;
    f.collapsed_edges.clear();
    f.size = Size::ZERO;
    f.flow_height = 0.0;
    f.padding = Default::default();
    f.border = Default::default();
    f.margin = Default::default();
    escaped
}

pub(crate) fn hide_child_into<'a>(child: &mut Frag<'a>, parent_abs: &mut Vec<AbsPending<'a>>) {
    let at = child.pos;
    for mut p in hide_frag_hoist(child) {
        shift_abs(&mut p, at);
        parent_abs.push(p);
    }
}

pub(crate) fn hide_ifc_overflow<'a>(
    lines: &[FragLine],
    children: &mut [Frag<'a>],
    abs: &mut Vec<AbsPending<'a>>,
    cut_y: Option<f32>,
) {
    let mut used = vec![false; children.len()];
    for line in lines {
        for item in &line.items {
            match item {
                FragItem::Atomic { child } | FragItem::InlineBox { child, .. } => {
                    if *child < used.len() {
                        used[*child] = true;
                    }
                }
                FragItem::Text(t) => {
                    if let Some(o) = t.owner {
                        if o < used.len() {
                            used[o] = true;
                        }
                    }
                }
            }
        }
    }
    for p in abs.iter_mut() {
        let mut cur = p.inline_owner;
        while let Some(ci) = cur {
            if !used[ci] {
                let op = children[ci].style.box_style.fx.opacity;
                if op < 1.0 { p.inherited_opacity *= op; }
                if p.stacking_parent_order == Some(children[ci].order) { p.stacking_parent_order = None; }
            } else if p.stacking_parent_order.is_none()
                && makepad_web_css::forms_stacking_context(&children[ci].style, true, false)
            {
                p.stacking_parent_order = Some(children[ci].order);
            }
            cur = children[ci].inline_parent;
        }
    }
    let mut hidden_inlines = Vec::new();
    for (idx, child) in children.iter_mut().enumerate() {
        if child.style.is_out_of_flow() {
            continue;
        }
        let hide = if child.style.box_style.float != Float::None {
            cut_y.is_none_or(|y| child.pos.y >= y - 0.01)
        } else {
            !used[idx]
        };
        if hide {
            if child.content == PaintContent::Inline {
                if let Some(id) = child.id {
                    hidden_inlines.push(id);
                }
            }
            hide_child_into(child, abs);
        }
    }
    if !hidden_inlines.is_empty() {
        abs.retain(|p| !p.b.inline_cb.is_some_and(|id| hidden_inlines.contains(&id)));
    }
}

pub(crate) fn child_tail(c: &Frag<'_>, tail_bp: f32, tail_mb: Collapse) -> (f32, Collapse, Collapse) {
    let outer_mb = tail_mb.join(Collapse::of(c.margin.bottom));
    if c.padding.bottom == 0.0 && c.border.bottom == 0.0 {
        (tail_bp, outer_mb, outer_mb)
    } else {
        (tail_bp + outer_mb.value() + c.padding.bottom + c.border.bottom, Collapse::default(), outer_mb)
    }
}

pub(crate) fn min_box_height(c: &Frag<'_>) -> f32 {
    if c.definite_height {
        return c.size.height;
    }
    let bs = &c.style.box_style;
    match bs.limits.min_height {
        LengthOrAuto::Length(LengthPercentage::Px(v)) => {
            let extra = if bs.limits.box_sizing == BoxSizing::BorderBox {
                0.0
            } else {
                c.padding.vertical() + c.border.vertical()
            };
            (v + extra).max(c.padding.vertical() + c.border.vertical())
        }
        _ => c.padding.vertical() + c.border.vertical(),
    }
}

pub(crate) fn has_content_after(lines: &[FragLine], children: &[Frag<'_>], rem: &mut usize) -> bool {
    if !lines.is_empty() {
        if *rem == 0 {
            return true;
        }
        if lines.len() > *rem {
            *rem = 0;
            return true;
        }
        *rem -= lines.len();
        return false;
    }
    for c in children {
        if c.style.is_out_of_flow() {
            continue;
        }
        if *rem == 0 {
            if !continues(c)
                || c.size.height > 0.0
                || !c.lines.is_empty()
                || has_content_after(&c.lines, &c.children, rem)
            {
                return true;
            }
            continue;
        }
        if continues(c) && has_content_after(&c.lines, &c.children, rem) {
            return true;
        }
    }
    false
}

/// Counts tokens identically to `AutoCut` for a continuing subtree that fits as a whole.
/// Returns `(max_token, last_inflow_line_token_if_ends_with_line)`.
pub(crate) fn scan_fitting_subtree(
    lines: &[FragLine],
    children: &[Frag<'_>],
    next_tok: &mut usize,
) -> (Option<usize>, Option<usize>) {
    if !lines.is_empty() {
        let mut last = None;
        for _ in lines {
            let t = *next_tok;
            *next_tok += 1;
            last = Some(t);
        }
        return (last, last);
    }
    let mut max_tok = None;
    let mut tail_line = None;
    for c in children {
        if c.style.is_out_of_flow() || c.style.box_style.float != Float::None {
            continue;
        }
        let t = *next_tok;
        *next_tok += 1;
        max_tok = Some(t);
        if !continues(c) {
            tail_line = None;
            continue;
        }
        let (sub_max, sub_line) = scan_fitting_subtree(&c.lines, &c.children, next_tok);
        if let Some(m) = sub_max {
            max_tok = Some(m);
        }
        tail_line = sub_line;
    }
    (max_tok, tail_line)
}
