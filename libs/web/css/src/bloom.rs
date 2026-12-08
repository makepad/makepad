//! 64-bit Ancestor Bloom Filter for O(1) rejection of non-matching complex CSS selectors.
//!
//! Each element contributes 2 deterministic bit positions (FNV-1a + SplitMix64 avalanche)
//! per tag name (ASCII-lowercased), ID, and class token. A complex selector summarizes
//! the tag names, IDs, and classes that MUST appear on strict ancestors of any matching
//! subject element; matching then rejects non-matching candidates with a single bitwise
//! `(ancestors & required) == required` test.

use crate::selector::{Combinator, ComplexSelector, SelectorElement, SimpleSelector};

/// Compact 64-bit Bloom filter representing ancestor tag names, IDs, and classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AncestorBloom(u64);

impl AncestorBloom {
    /// Empty filter with no bits set.
    pub const EMPTY: Self = Self(0);

    /// Returns the raw 64-bit mask.
    #[inline(always)]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// True when no ancestor requirements are recorded.
    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// True when every bit required by `required` is set in `self`.
    /// False guarantees the selector CANNOT match; true requires full selector matching.
    #[inline(always)]
    pub const fn might_contain(self, required: Self) -> bool {
        (self.0 & required.0) == required.0
    }

    /// Records an element ID (exact case, matching CSS/HTML selector semantics).
    #[inline]
    pub fn insert_id(&mut self, id: &str) {
        self.0 |= hash_mask(b'#', id, false);
    }

    /// Records a single class token (exact case).
    #[inline]
    pub fn insert_class(&mut self, class: &str) {
        self.0 |= hash_mask(b'.', class, false);
    }

    /// Records an element local name (ASCII-lowercased for case-insensitive matching).
    #[inline]
    pub fn insert_tag(&mut self, tag: &str) {
        self.0 |= hash_mask(b'<', tag, true);
    }

    /// Returns a new filter extending `self` with `el`'s tag, ID, and classes.
    /// Used during top-down DOM walks to maintain ancestor filters in O(1) per node.
    #[inline]
    pub fn with_element<E: SelectorElement>(mut self, el: E) -> Self {
        self.insert_tag(el.local_name());
        if let Some(id) = el.id() {
            if !id.is_empty() {
                self.insert_id(id);
            }
        }
        if let Some(classes) = el.attr("class") {
            for cls in classes.split_ascii_whitespace() {
                self.insert_class(cls);
            }
        }
        self
    }

    /// Builds an ancestor filter by walking `el.parent_element()` up to the root,
    /// excluding `el` itself.
    pub fn from_ancestors<E: SelectorElement>(el: E) -> Self {
        let mut bloom = Self::EMPTY;
        let mut cur = el.parent_element();
        while let Some(anc) = cur {
            bloom = bloom.with_element(anc);
            cur = anc.parent_element();
        }
        bloom
    }

    /// Extracts the required ancestor filter for a complex selector.
    ///
    /// Soundness invariant (zero false negatives):
    /// In `ComplexSelector::compounds`, `compounds[0]` is the subject and each
    /// `compounds[i].combinator` steps leftwards to `compounds[i + 1]`. Because every
    /// matched compound lies on either `el`, a strict ancestor of `el`, or a sibling of
    /// one of those, stepping across `Child` or `Descendant` ALWAYS lands on a strict
    /// ancestor of `el`, whereas `NextSibling` / `SubsequentSibling` steps sideways onto
    /// a sibling (not an ancestor). Only unconditional top-level `Id`, `Class`, and `Type`
    /// simples on strict-ancestor compounds are recorded (never inside `:not`, `:is`,
    /// `:where`, `:has`, or `:host`).
    pub fn for_selector(sel: &ComplexSelector) -> Self {
        if sel.compounds.len() <= 1 || sel.slotted.is_some() {
            return Self::EMPTY;
        }
        let mut bloom = Self::EMPTY;
        for i in 0..sel.compounds.len() - 1 {
            if !matches!(sel.compounds[i].combinator, Combinator::Child | Combinator::Descendant) {
                continue;
            }
            for simple in &sel.compounds[i + 1].simples {
                match simple {
                    SimpleSelector::Id(id) => bloom.insert_id(id),
                    SimpleSelector::Class(cls) => bloom.insert_class(cls),
                    SimpleSelector::Type(_, tag) => bloom.insert_tag(tag),
                    _ => {}
                }
            }
        }
        bloom
    }
}

/// Computes a 2-bit mask in `[0, 64)` from domain-separated FNV-1a + SplitMix64 mixing.
#[inline]
fn hash_mask(domain: u8, s: &str, ascii_lower: bool) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(domain);
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    for &b in s.as_bytes() {
        let byte = if ascii_lower { b.to_ascii_lowercase() } else { b };
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    (1u64 << (h & 63)) | (1u64 << ((h >> 6) & 63))
}
