#![forbid(unsafe_code)]

//! CSS 2.1 §9.2.3 / CSS Display 3 run-in box fixup.
//!
//! A non-blockified element with `display: run-in` that contains no in-flow
//! block-level box (and no inner run-in box) becomes the first inline-level
//! child of its following in-flow sibling block box, skipping intervening
//! floats, out-of-flow boxes and collapsible whitespace. Otherwise it formats
//! as a block box.

use crate::box_tree::{
    flatten_inline, is_blank, is_table_internal, BoxKind, BoxNode, Built, TreeBuilder,
};
use makepad_web_css::{Clear, ComputedStyle, Display};
use std::sync::Arc;

/// Wraps consecutive table-internal children of an inline (or inline run-in)
/// box in an anonymous `inline-table` (CSS 2.1 §17.2.1 rule 3).
pub(crate) fn wrap_inline_table_internals<'a>(
    builder: &mut TreeBuilder,
    parent_style: &Arc<ComputedStyle>,
    kids: Vec<Built<'a>>,
) -> Vec<Built<'a>> {
    if !kids.iter().any(is_table_internal) {
        return kids;
    }
    let mut wrapped = Vec::new();
    let mut trun = Vec::new();
    let flush_t = |b: &mut TreeBuilder, trun: &mut Vec<Built<'a>>, wrapped: &mut Vec<Built<'a>>| {
        if trun.is_empty() {
            return;
        }
        let mut ts = parent_style.anonymous_block();
        ts.box_style.display = Display::InlineTable;
        let mut anon = BoxNode::new(BoxKind::Table, Arc::new(ts), None, b.order(), true);
        b.finish_children(&mut anon, std::mem::take(trun));
        wrapped.push(Built::Box(anon));
    };
    let mut iter = kids.into_iter().peekable();
    while let Some(k) = iter.next() {
        if is_table_internal(&k) {
            trun.push(k);
        } else if is_blank(&k) && !trun.is_empty() {
            let mut blanks = vec![k];
            while iter.peek().is_some_and(is_blank) {
                blanks.push(iter.next().unwrap());
            }
            if iter.peek().is_some_and(is_table_internal) {
                trun.extend(blanks);
            } else {
                flush_t(builder, &mut trun, &mut wrapped);
                wrapped.extend(blanks);
            }
        } else {
            flush_t(builder, &mut trun, &mut wrapped);
            wrapped.push(k);
        }
    }
    flush_t(builder, &mut trun, &mut wrapped);
    wrapped
}

/// True when `style` has a computed outer display of `run-in`.
pub(crate) fn is_run_in_style(style: &ComputedStyle) -> bool {
    style
        .box_style
        .ext
        .as_deref()
        .and_then(|e| e.display_css)
        .is_some_and(|s| s == "run-in")
}

/// True when a candidate run-in's children contain no in-flow block-level box
/// and no descendant run-in box that would prevent it from running in.
/// Table-internal children are permitted because they generate an anonymous
/// `inline-table` once the run-in becomes inline.
pub(crate) fn can_run_in(kids: &[Built<'_>]) -> bool {
    kids.iter().all(|k| match k {
        Built::RunIn { .. } | Built::RunInReplaced(_) => false,
        Built::Inline { children, .. } => can_run_in(children),
        Built::Box(x) => {
            if x.is_out_of_flow() || x.is_float() || x.inline_level || is_table_internal(k) {
                true
            } else {
                false
            }
        }
        Built::Text { .. } | Built::Break(_) => true,
    })
}

fn is_skippable_between(b: &Built<'_>) -> bool {
    match b {
        Built::Box(x) => x.is_out_of_flow() || x.is_float(),
        Built::Text { .. } => is_blank(b),
        _ => false,
    }
}

fn is_run_in_target(b: &Built<'_>) -> bool {
    matches!(
        b,
        Built::Box(x)
            if !x.inline_level
                && !x.is_out_of_flow()
                && !x.is_float()
                && matches!(x.kind, BoxKind::Block)
                && !is_run_in_style(&x.style)
    )
}

fn combine_clear(a: Clear, b: Clear) -> Clear {
    match (a, b) {
        (Clear::None, x) | (x, Clear::None) => x,
        (Clear::Left, Clear::Left) => Clear::Left,
        (Clear::Right, Clear::Right) => Clear::Right,
        _ => Clear::Both,
    }
}

fn prepend_inline_to_block<'a>(
    builder: &mut TreeBuilder,
    target: &mut BoxNode<'a>,
    item: Built<'a>,
    run_in_clear: Clear,
) {
    if run_in_clear != Clear::None {
        let style = Arc::make_mut(&mut target.style);
        style.box_style.clear = combine_clear(run_in_clear, style.box_style.clear);
    }
    if target.inline_content || (target.children.is_empty() && target.inline.is_empty()) {
        let mut prefix = Vec::new();
        flatten_inline(vec![item], &mut prefix);
        prefix.append(&mut target.inline);
        target.inline = prefix;
        target.inline_content = true;
        return;
    }
    if let Some(first) = target.children.first_mut() {
        if first.id.is_none() && first.inline_content {
            let mut prefix = Vec::new();
            flatten_inline(vec![item], &mut prefix);
            prefix.append(&mut first.inline);
            first.inline = prefix;
            return;
        }
    }
    let each_line = target
        .style
        .inherited
        .ext
        .as_deref()
        .is_some_and(|e| e.text_indent_flags & 2 != 0);
    if !each_line {
        for c in &mut target.children {
            if !c.is_out_of_flow() && !c.is_float() {
                c.first_formatted_line = false;
            }
        }
    }
    let anon = builder.anonymous_block(target, vec![item]);
    target.children.insert(0, anon);
}

/// Resolves any `Built::RunIn` / `Built::RunInReplaced` children of a block
/// container, either merging them into a following sibling block box or
/// materializing them as ordinary block boxes.
pub(crate) fn resolve_run_ins<'a>(
    builder: &mut TreeBuilder,
    mut kids: Vec<Built<'a>>,
) -> Vec<Built<'a>> {
    if !kids
        .iter()
        .any(|k| matches!(k, Built::RunIn { .. } | Built::RunInReplaced(_)))
    {
        return kids;
    }
    let len = kids.len();
    let mut slots: Vec<Option<Built<'a>>> = kids.drain(..).map(Some).collect();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while i < len {
        let Some(item) = slots[i].take() else {
            i += 1;
            continue;
        };
        if !matches!(item, Built::RunIn { .. } | Built::RunInReplaced(_)) {
            out.push(item);
            i += 1;
            continue;
        }
        // Look ahead past floats, out-of-flow boxes and collapsible whitespace.
        let mut j = i + 1;
        while j < len {
            if let Some(next) = slots[j].as_ref() {
                if is_skippable_between(next) {
                    j += 1;
                    continue;
                }
            }
            break;
        }
        let target_ok = j < len && slots[j].as_ref().is_some_and(is_run_in_target);
        if target_ok {
            // Drop collapsible whitespace between the run-in and its target block,
            // leaving floats and out-of-flow boxes in place before the block.
            for slot in &mut slots[i + 1..j] {
                if matches!(slot.as_ref(), Some(Built::Text { .. })) {
                    *slot = None;
                }
            }
            let (inline_item, run_in_clear) = match item {
                Built::RunInReplaced(mut r) => {
                    let clr = r.style.box_style.clear;
                    r.inline_level = true;
                    (Built::Box(r), clr)
                }
                Built::RunIn { style, id, order, children, .. } => {
                    let clr = style.box_style.clear;
                    let wrapped = wrap_inline_table_internals(builder, &style, children);
                    (Built::Inline { style, id, order, children: wrapped }, clr)
                }
                _ => unreachable!(),
            };
            if let Some(Built::Box(target)) = slots[j].as_mut() {
                prepend_inline_to_block(builder, target, inline_item, run_in_clear);
            }
        } else {
            // Cannot run in: materialize as a block box.
            match item {
                Built::RunInReplaced(r) => out.push(Built::Box(r)),
                Built::RunIn { style, id, order, marker, inline_cb, children } => {
                    let mut b = BoxNode::new(BoxKind::Block, style, id, order, false);
                    b.marker = marker;
                    b.inline_cb = inline_cb;
                    builder.finish_children(&mut b, children);
                    out.push(Built::Box(b));
                }
                _ => unreachable!(),
            }
        }
        i += 1;
    }
    out
}

/// Strips horizontal border, padding and margin on the broken side(s) of an
/// inline box split around a block-level child (CSS 2.1 §9.2.1.1).
pub(crate) fn split_inline_style(
    style: &Arc<ComputedStyle>,
    keep_start: bool,
    keep_end: bool,
) -> Arc<ComputedStyle> {
    if keep_start && keep_end {
        return style.clone();
    }
    let rtl = style.inherited.direction == makepad_web_css::Direction::Rtl;
    let keep_left = if rtl { keep_end } else { keep_start };
    let keep_right = if rtl { keep_start } else { keep_end };
    let mut s = (**style).clone();
    if !keep_left {
        s.box_style.border_width.left = 0.0;
        s.box_style.border_style[3] = makepad_web_types::BorderStyle::None;
        s.box_style.padding.left = makepad_web_css::LengthPercentage::ZERO;
        s.box_style.margin.left = makepad_web_css::LengthOrAuto::px(0.0);
    }
    if !keep_right {
        s.box_style.border_width.right = 0.0;
        s.box_style.border_style[1] = makepad_web_types::BorderStyle::None;
        s.box_style.padding.right = makepad_web_css::LengthPercentage::ZERO;
        s.box_style.margin.right = makepad_web_css::LengthOrAuto::px(0.0);
    }
    Arc::new(s)
}

pub(crate) fn has_inline_edge(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    let zero = makepad_web_css::LengthPercentage::ZERO;
    bs.padding.left != zero
        || bs.padding.right != zero
        || bs.border_width.left != 0.0
        || bs.border_width.right != 0.0
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem};
    use makepad_web_css::{ComputedStyle, Display, WhiteSpace};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn run_in_merges_across_whitespace_into_following_block() {
        for (whitespace, merges) in [(WhiteSpace::Normal, true), (WhiteSpace::PreLine, false)] {
            let mut root = ComputedStyle::default().anonymous_block();
            Arc::make_mut(&mut root.inherited).white_space = whitespace;
            let mut heading = root.clone();
            heading.box_style.ext.get_or_insert_with(Default::default).display_css = Some("run-in");
            heading.box_style.display = Display::Block;
            let heading = LayoutInputNode::element(1, "h3", heading, vec![LayoutInputNode::text(2, "Head")]);
            let target = LayoutInputNode::element(4, "p", root.clone(), vec![LayoutInputNode::text(5, "Body")]);
            let input = LayoutInputNode::element(0, "div", root, vec![heading, LayoutInputNode::text(3, "\n"), target]);
            let tree = compute_layout(&input, Size::new(300., 200.), &mut FixedTextMeasurer);
            let block = tree.find(LayoutNodeId(4)).unwrap();
            let text: String = block.lines[0].items.iter().filter_map(|i| match i {
                LineItem::Text(t) => Some(t.text.as_str()), _ => None,
            }).collect();
            assert_eq!(text, if merges { "HeadBody" } else { "Body" });
        }
    }
}
