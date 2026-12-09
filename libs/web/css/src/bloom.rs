#![forbid(unsafe_code)]
//! 1,024-bit Ancestor Bloom Filter for O(1) rejection of non-matching complex CSS selectors.
//!
//! Each tag name (ASCII-lowercased), ID and class token hashes (FNV-1a + SplitMix64 avalanche)
//! to a non-zero 24-bit key whose low two 10-bit fields are its two bit positions. A complex
//! selector summarizes the tag names, IDs and classes that MUST appear on strict ancestors of
//! any matching subject element. A 25-level page with about 100 ancestor keys sets about 200 of
//! the 1,024 bits, so a single-key probe falsely passes about 3% of the time (a 64-bit filter
//! is saturated there).
//!
//! A rule keeps up to four of its keys, the most selective first (IDs, then classes, then
//! types), packed in 12 bytes (`pack_selector_hashes`); `might_contain_hashes` tests them.

use crate::selector::{Combinator, ComplexSelector, SelectorElement, SimpleSelector};

const WORDS: usize = 16;

/// Compact 1,024-bit Bloom filter representing ancestor tag names, IDs, and classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AncestorBloom([u64; WORDS]);

impl AncestorBloom {
    /// Empty filter with no bits set.
    pub const EMPTY: Self = Self([0; WORDS]);

    /// Returns the raw 1,024-bit mask as sixteen words.
    #[inline(always)]
    pub const fn bits(self) -> [u64; WORDS] {
        self.0
    }

    /// True when no ancestor requirements are recorded.
    #[inline]
    pub const fn is_empty(self) -> bool {
        let mut i = 0;
        while i < WORDS {
            if self.0[i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    /// True when every bit required by `required` is set in `self`.
    /// False guarantees the selector CANNOT match; true requires full selector matching.
    #[inline]
    pub const fn might_contain(self, required: Self) -> bool {
        let mut i = 0;
        while i < WORDS {
            if (self.0[i] & required.0[i]) != required.0[i] {
                return false;
            }
            i += 1;
        }
        true
    }

    /// Records an element ID (exact case, matching CSS/HTML selector semantics).
    #[inline]
    pub fn insert_id(&mut self, id: &str) {
        self.insert_hash(hash24(b'#', id, false));
    }

    /// Records a single class token (exact case).
    #[inline]
    pub fn insert_class(&mut self, class: &str) {
        self.insert_hash(hash24(b'.', class, false));
    }

    /// Records an element local name (ASCII-lowercased for case-insensitive matching).
    #[inline]
    pub fn insert_tag(&mut self, tag: &str) {
        self.insert_hash(hash24(b'<', tag, true));
    }

    /// Sets the two bit positions of a 24-bit key.
    #[inline]
    fn insert_hash(&mut self, h: u32) {
        let (b0, b1) = (h & 0x3ff, (h >> 10) & 0x3ff);
        self.0[(b0 >> 6) as usize] |= 1u64 << (b0 & 63);
        self.0[(b1 >> 6) as usize] |= 1u64 << (b1 & 63);
    }

    /// Both bit positions of a 24-bit key are set.
    #[inline]
    const fn has_hash(&self, h: u32) -> bool {
        let (b0, b1) = (h & 0x3ff, (h >> 10) & 0x3ff);
        (self.0[(b0 >> 6) as usize] >> (b0 & 63)) & 1 != 0 && (self.0[(b1 >> 6) as usize] >> (b1 & 63)) & 1 != 0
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

    /// Extracts the required ancestor filter for a complex selector: every key
    /// `ancestor_keys` yields.
    pub fn for_selector(sel: &ComplexSelector) -> Self {
        let mut bloom = Self::EMPTY;
        ancestor_keys(sel, |_, h| bloom.insert_hash(h));
        bloom
    }

    /// Up to four distinct keys `sel` requires on strict ancestors, IDs first, then classes,
    /// then types, packed losslessly as 24-bit fields (`0` marks an unused slot). Keeping the
    /// most selective four of more drops requirements only, so a rejection stays a proof.
    pub(crate) fn pack_selector_hashes(sel: &ComplexSelector) -> [u32; 3] {
        let mut keep = [0u32; 4];
        let mut n = 0;
        for kind in [KeyKind::Id, KeyKind::Class, KeyKind::Type] {
            ancestor_keys(sel, |k, h| {
                if k == kind && n < keep.len() && !keep[..n].contains(&h) {
                    keep[n] = h;
                    n += 1;
                }
            });
        }
        let [h0, h1, h2, h3] = keep;
        [h0 | ((h1 & 0xff) << 24), (h1 >> 8) | ((h2 & 0xffff) << 16), (h2 >> 16) | (h3 << 8)]
    }

    /// False when a key of `packed` (from `pack_selector_hashes`) is missing: the selector
    /// cannot match. True requires full selector matching.
    #[inline]
    pub(crate) const fn might_contain_hashes(self, packed: [u32; 3]) -> bool {
        let [w0, w1, w2] = packed;
        let keys = [
            w0 & 0x00ff_ffff,
            (w0 >> 24) | ((w1 & 0xffff) << 8),
            (w1 >> 16) | ((w2 & 0xff) << 16),
            w2 >> 8,
        ];
        let mut i = 0;
        while i < keys.len() {
            if keys[i] != 0 && !self.has_hash(keys[i]) {
                return false;
            }
            i += 1;
        }
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Id,
    Class,
    Type,
}

/// Calls `f` with each key a complex selector requires on strict ancestors.
///
/// Soundness invariant (zero false negatives):
/// In `ComplexSelector::compounds`, `compounds[0]` is the subject and each
/// `compounds[i].combinator` steps leftwards to `compounds[i + 1]`. Because every
/// matched compound lies on either `el`, a strict ancestor of `el`, or a sibling of
/// one of those, stepping across `Child` or `Descendant` ALWAYS lands on a strict
/// ancestor of `el`, whereas `NextSibling` / `SubsequentSibling` steps sideways onto
/// a sibling (not an ancestor). Only unconditional top-level `Id`, `Class`, and `Type`
/// simples on strict-ancestor compounds are recorded (never inside `:not`, `:is`,
/// `:where`, `:has`, or `:host`), and none for `::slotted()` or `::part()` selectors.
fn ancestor_keys(sel: &ComplexSelector, mut f: impl FnMut(KeyKind, u32)) {
    if sel.compounds.len() <= 1 || sel.slotted.is_some() || sel.part.is_some() {
        return;
    }
    for i in 0..sel.compounds.len() - 1 {
        if !matches!(sel.compounds[i].combinator, Combinator::Child | Combinator::Descendant) {
            continue;
        }
        for simple in &sel.compounds[i + 1].simples {
            match simple {
                SimpleSelector::Id(id) => f(KeyKind::Id, hash24(b'#', id, false)),
                SimpleSelector::Class(cls) => f(KeyKind::Class, hash24(b'.', cls, false)),
                SimpleSelector::Type(_, tag) => f(KeyKind::Type, hash24(b'<', tag, true)),
                _ => {}
            }
        }
    }
}

/// A non-zero 24-bit key (`1..=0xff_ffff`) from domain-separated FNV-1a + SplitMix64 mixing.
/// Its bits 0..10 and 10..20 are the two bit positions in `[0, 1024)`.
#[inline]
pub(crate) fn hash24(domain: u8, s: &str, ascii_lower: bool) -> u32 {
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
    let h24 = (h as u32) & 0x00ff_ffff;
    if h24 == 0 { 1 } else { h24 }
}
