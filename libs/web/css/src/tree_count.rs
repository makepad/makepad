#![forbid(unsafe_code)]
//! CSS Values 5 tree-counting functions in an element's selector tree.
use crate::SelectorElement;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeCountCtx {
    pub sibling_index: u32,
    pub sibling_count: u32,
}

impl TreeCountCtx {
    pub fn for_element<E: SelectorElement>(el: E) -> Self {
        let before = std::iter::successors(el.prev_element_sibling(), |e| e.prev_element_sibling()).count();
        let after = std::iter::successors(el.next_element_sibling(), |e| e.next_element_sibling()).count();
        Self { sibling_index: (before + 1) as u32, sibling_count: (before + 1 + after) as u32 }
    }
}

pub fn resolve_tree_count_fn(name: &str, ctx: TreeCountCtx) -> Option<f64> {
    if name.eq_ignore_ascii_case("sibling-index") {
        Some(f64::from(ctx.sibling_index))
    } else if name.eq_ignore_ascii_case("sibling-count") {
        Some(f64::from(ctx.sibling_count))
    } else {
        None
    }
}
