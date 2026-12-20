#![forbid(unsafe_code)]
//! CSS Values 5 tree-counting functions in an element's selector tree.
use crate::{SelectorElement, Token};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeCountCtx {
    /// Opaque selector-tree identity. A style query can then read attributes
    /// on the selected ancestor, even when it is not the immediate parent.
    pub element_key: Option<u64>,
    pub sibling_index: u32,
    pub sibling_count: u32,
}

impl TreeCountCtx {
    pub fn for_element<E: SelectorElement>(el: E) -> Self {
        let before = std::iter::successors(el.prev_element_sibling(), |e| e.prev_element_sibling()).count();
        let after = std::iter::successors(el.next_element_sibling(), |e| e.next_element_sibling()).count();
        Self { element_key: el.nth_cache_keys().map(|k| k.0),
            sibling_index: (before + 1) as u32, sibling_count: (before + 1 + after) as u32 }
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

pub(crate) fn needs_element_fn(name: &str) -> bool {
    name.eq_ignore_ascii_case("random") || name.eq_ignore_ascii_case("random-item")
        || resolve_tree_count_fn(name, TreeCountCtx::default()).is_some()
}

/// CSS Values 5 §8.1 and §10 require an element for tree-counting and random functions.
/// They invalidate media features and descriptors and prevent sharing across elements.
pub fn needs_element(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(name) if needs_element_fn(name)))
}
