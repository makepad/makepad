#![forbid(unsafe_code)]
//! A block's first formatted line may be the first line of a block inside it
//! (CSS Pseudo-Elements 4 §2.1): its `::first-line` style goes down to that block.

use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use makepad_web_css::ComputedStyle;
use std::sync::Arc;

fn block_container(b: &BoxNode<'_>) -> bool {
    matches!(b.kind, BoxKind::Block | BoxKind::TableCell { .. } | BoxKind::TableCaption | BoxKind::Fieldset)
}

/// Top down over the whole tree, so a style travels any number of levels. Linear in the boxes.
pub(crate) fn descend(b: &mut BoxNode<'_>) {
    let mut stack = vec![b];
    while let Some(b) = stack.pop() {
        pass_on(b);
        stack.extend(&mut b.children);
        for item in &mut b.inline {
            if let InlineItem::Float(child) | InlineItem::Atomic(child) | InlineItem::OutOfFlow(child) = item {
                stack.push(child);
            }
        }
    }
}

fn pass_on(b: &mut BoxNode<'_>) {
    if b.inline_content || !block_container(b) || !b.first_formatted_line {
        return;
    }
    let Some(line) = b.style.box_style.ext.as_ref().and_then(|e| e.first_line.clone()) else { return };
    // The first in-flow child with anything in it holds the line; a flex, grid or table one has none.
    let Some(child) = b.children.iter_mut()
        .find(|c| !c.is_out_of_flow() && !c.is_float() && (c.inline_content || !c.children.is_empty())) else { return };
    if !block_container(child) || child.style.box_style.ext.as_ref().is_some_and(|e| e.first_line.is_some()) {
        return;
    }
    // What the pseudo-element does not declare is the inner block's own, not the outer one's.
    let inherited = line.inherited.rebased(&b.style.inherited, &child.style.inherited);
    let line = ComputedStyle { inherited: Arc::new(inherited), ..(*line).clone() };
    Arc::make_mut(&mut child.style).box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(line));
}
