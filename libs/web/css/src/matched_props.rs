#![forbid(unsafe_code)]
//! The matched-properties cache: one worker's memo of the cascade's result for an exact run of
//! matched declaration blocks under the same parent style. Siblings share styles through the
//! runtime's sharing cache; this cache also answers the repeated cards, rows and links of a large
//! page whose parents differ, and canonicalises their inherited styles, so their descendants hit
//! by pointer.
//!
//! A key is the engine's epoch, the viewport, the container sizes the container-relative units
//! read, the pseudo-element, the union of the block flags and each declaration block the cascade
//! applies, in order (rule, context, importance and origin; a hint set's block by address). An entry
//! also keeps the parent it was computed under; a hit needs the same inherited and custom-property
//! `Arc`s (equal values are not enough: `-0.0 == 0.0`, and `attr()` taint follows `Arc` identity),
//! the same blockification and grid context and, when the cascade inherited a non-inherited value
//! (`tr, td { vertical-align: inherit }`), a bit-identical parent box. A cascade that read the
//! element itself (`attr()`, tree counts, its language, MathML display, scroll state) is never
//! stored. Each worker owns its scratch, so the table takes no lock; it is a fixed set-associative
//! table, so memory stays bounded, and a full set takes a style only on its second miss, so styles
//! seen once neither push out repeated ones nor cost a page that repeats nothing a store each.

use crate::grid_shorthand::GridContext;
use crate::shorthand::Block;
use crate::style::{BoxStyle, ComputedStyle, CustomProperties, Edges, InheritedStyle};
use crate::values::{LengthOrAuto, LengthPercentage};
use std::sync::Arc;

const WAYS: usize = 4;
const SETS: usize = 128;
/// Slots of the table of hashes missed once while their set was full.
const SEEN: usize = 1024;

/// What a cascade read besides its key.
#[derive(Clone, Copy, Default)]
pub(crate) struct CascadeReads {
    /// The element itself: an attribute, its tree position, language, namespace or scroll state.
    pub(crate) element: bool,
    /// A non-inherited value of the parent taken via `inherit`.
    pub(crate) parent_box: bool,
}

/// The parent-box state every cascade reads.
type ParentBoxKey = (bool, bool, Option<GridContext>, Option<&'static str>);

fn parent_box_key(parent: &ComputedStyle) -> ParentBoxKey {
    (parent.box_style.blockify_children, parent.box_style.ext.as_ref().is_some_and(|e| e.inlinify_children),
        crate::grid_shorthand::grid_context(parent), parent.box_style.legacy_justify_items())
}

struct Entry {
    hash: u64,
    key: Box<[u64]>,
    /// The hint blocks the key names by address, kept alive so no other block takes the address.
    _hint_blocks: Box<[Arc<Block>]>,
    parent_inherited: Arc<InheritedStyle>,
    parent_custom: Arc<CustomProperties>,
    parent_box_key: ParentBoxKey,
    /// The parent's box, when the cascade inherited a non-inherited value from it.
    parent_box: Option<Box<BoxStyle>>,
    style: ComputedStyle,
}

impl Entry {
    fn parent_matches(&self, parent: &ComputedStyle) -> bool {
        Arc::ptr_eq(&self.parent_inherited, &parent.inherited)
            && Arc::ptr_eq(&self.parent_custom, &parent.custom_properties)
            && self.parent_box_key == parent_box_key(parent)
            && self.parent_box.as_deref().is_none_or(|b| same_box(b, &parent.box_style))
    }
}

/// Bit-identical boxes: `Eq` fields by value, floats by bits, `calc()` and the shared groups by
/// pointer, and no rare-property extension on either side.
fn same_box(a: &BoxStyle, b: &BoxStyle) -> bool {
    fn eq<T: Eq>(a: &T, b: &T) -> bool {
        a == b
    }
    fn bits(a: f32, b: f32) -> bool {
        a.to_bits() == b.to_bits()
    }
    fn length(a: &LengthPercentage, b: &LengthPercentage) -> bool {
        use LengthPercentage as L;
        match (a, b) {
            (L::Px(a), L::Px(b)) | (L::Percent(a), L::Percent(b)) => bits(*a, *b),
            (L::Calc(a), L::Calc(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    fn size(a: &LengthOrAuto, b: &LengthOrAuto) -> bool {
        use LengthOrAuto as L;
        match (a, b) {
            (L::Length(a), L::Length(b)) => length(a, b),
            (L::FitContent(a), L::FitContent(b)) | (L::Stretch(a), L::Stretch(b)) => match (a, b) {
                (Some(a), Some(b)) => length(a, b),
                (a, b) => a.is_none() && b.is_none(),
            },
            (L::Auto, L::Auto) | (L::MinContent, L::MinContent) | (L::MaxContent, L::MaxContent) | (L::Content, L::Content) => true,
            _ => false,
        }
    }
    fn edges<T>(a: &Edges<T>, b: &Edges<T>, same: fn(&T, &T) -> bool) -> bool {
        (0..4).all(|i| same(a.side(i), b.side(i)))
    }
    fn shared<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        }
    }
    // Destructured so a new field cannot be left out of the comparison.
    let BoxStyle {
        reads_viewport, inherits_color, inherits_font_size, display, position, float, clear, overflow_x, overflow_y,
        flex_direction, flex_wrap, justify_content, justify_content_stretch, align_items, align_self,
        align_content, blockify_children, width, height, margin, padding, border_width, first_letter,
        limits, pos, paint, fx, grid, misc, anim, ext,
    } = a;
    eq(reads_viewport, &b.reads_viewport)
        && eq(inherits_color, &b.inherits_color)
        && eq(inherits_font_size, &b.inherits_font_size)
        && eq(display, &b.display)
        && eq(position, &b.position)
        && eq(float, &b.float)
        && eq(clear, &b.clear)
        && eq(overflow_x, &b.overflow_x)
        && eq(overflow_y, &b.overflow_y)
        && eq(flex_direction, &b.flex_direction)
        && eq(flex_wrap, &b.flex_wrap)
        && eq(justify_content, &b.justify_content)
        && eq(justify_content_stretch, &b.justify_content_stretch)
        && eq(align_items, &b.align_items)
        && eq(align_self, &b.align_self)
        && eq(align_content, &b.align_content)
        && eq(blockify_children, &b.blockify_children)
        && size(width, &b.width)
        && size(height, &b.height)
        && edges(margin, &b.margin, size)
        && edges(padding, &b.padding, length)
        && border_width.sides().into_iter().zip(b.border_width.sides()).all(|(a, b)| bits(a, b))
        && shared(first_letter, &b.first_letter)
        && Arc::ptr_eq(limits, &b.limits)
        && Arc::ptr_eq(pos, &b.pos)
        && Arc::ptr_eq(paint, &b.paint)
        && Arc::ptr_eq(fx, &b.fx)
        && Arc::ptr_eq(grid, &b.grid)
        && Arc::ptr_eq(misc, &b.misc)
        && shared(anim, &b.anim)
        && ext.is_none()
        && b.ext.is_none()
}

/// Counters of a [`crate::StyleScratch`]'s matched-properties cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchedPropertiesStats {
    /// Styles the cache answered.
    pub hits: u64,
    /// Cacheable styles it did not hold; each was cascaded, and stored unless its set was full and
    /// it was missed there for the first time.
    pub misses: u64,
    /// Styles it cannot answer: a root, an inline style, a shadow context, tree counts, an
    /// attribute-tainted animation, or a cascade that read the element itself.
    pub uncacheable: u64,
}

pub(crate) struct MatchedPropsCache {
    enabled: bool,
    /// `SETS` sets of `WAYS` entries, most recently used first; empty until the first store.
    slots: Vec<Option<Box<Entry>>>,
    len: usize,
    /// Hashes of styles missed once while their set was full, direct-mapped; empty until needed.
    /// Only hashes: a stale one costs at most a store.
    seen: Vec<u64>,
    /// The key of the style being looked up.
    pub(crate) key: Vec<u64>,
    pub(crate) stats: MatchedPropertiesStats,
}

impl Default for MatchedPropsCache {
    fn default() -> Self {
        Self { enabled: true, slots: Vec::new(), len: 0, seen: Vec::new(), key: Vec::new(), stats: Default::default() }
    }
}

/// Folds one word into a key hash.
#[inline]
pub(crate) fn mix(hash: u64, word: u64) -> u64 {
    (hash.rotate_left(26) ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

impl MatchedPropsCache {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.clear();
        }
    }

    /// Drops every entry, and the styles and blocks it keeps alive.
    pub(crate) fn clear(&mut self) {
        if self.len != 0 {
            self.slots.iter_mut().for_each(|slot| *slot = None);
            self.len = 0;
        }
    }

    /// The hash of `self.key` under `parent`'s inherited and custom-property `Arc`s.
    pub(crate) fn hash(&self, parent: &ComputedStyle) -> u64 {
        let seed = mix(Arc::as_ptr(&parent.inherited) as usize as u64, Arc::as_ptr(&parent.custom_properties) as usize as u64);
        self.key.iter().fold(seed, |hash, &word| mix(hash, word))
    }

    fn set_start(hash: u64) -> usize {
        (hash >> 40) as usize % SETS * WAYS
    }

    /// The style stored for `self.key` under `parent`.
    pub(crate) fn lookup(&mut self, hash: u64, parent: &ComputedStyle) -> Option<ComputedStyle> {
        let start = Self::set_start(hash);
        let set = self.slots.get_mut(start..start + WAYS);
        let found = set.as_ref().and_then(|set| set.iter().map_while(Option::as_ref)
            .position(|e| e.hash == hash && *e.key == *self.key && e.parent_matches(parent)));
        let (Some(set), Some(way)) = (set, found) else { return None };
        set[..=way].rotate_right(1);
        self.stats.hits += 1;
        set[0].as_ref().map(|e| e.style.clone())
    }

    /// Stores `style`, the cascade of `self.key` under `parent` after a missed lookup, unless it
    /// read the element or its set is full and this is its first miss there.
    pub(crate) fn insert(&mut self, hash: u64, parent: &ComputedStyle, style: &ComputedStyle, reads: CascadeReads,
        hint_blocks: Vec<Arc<Block>>) {
        if reads.element {
            self.stats.uncacheable += 1;
            return;
        }
        self.stats.misses += 1;
        if self.slots.is_empty() {
            self.slots.resize_with(SETS * WAYS, || None);
        }
        let start = Self::set_start(hash);
        if self.slots[start + WAYS - 1].is_none() {
            self.len += 1;
        } else {
            if self.seen.is_empty() {
                self.seen.resize(SEEN, 0);
            }
            let seen = &mut self.seen[(hash >> 50) as usize % SEEN];
            if *seen != hash {
                *seen = hash;
                return;
            }
        }
        let set = &mut self.slots[start..start + WAYS];
        set.rotate_right(1);
        set[0] = Some(Box::new(Entry {
            hash,
            key: self.key.as_slice().into(),
            _hint_blocks: hint_blocks.into_boxed_slice(),
            parent_inherited: Arc::clone(&parent.inherited),
            parent_custom: Arc::clone(&parent.custom_properties),
            parent_box_key: parent_box_key(parent),
            parent_box: reads.parent_box.then(|| Box::new(parent.box_style.clone())),
            style: style.clone(),
        }));
    }
}

// An entry is the style plus a few words; its key and kept blocks live beside it.
const _: () = assert!(std::mem::size_of::<Entry>() <= 448);

#[cfg(test)]
mod tests {
    use crate::{parse_stylesheet, StyleEngine};

    #[test]
    fn every_engine_change_takes_a_new_epoch() {
        let other = StyleEngine::new();
        let mut engine = StyleEngine::new();
        let mut epochs = vec![other.epoch, engine.epoch];
        let changes: [&dyn Fn(&mut StyleEngine); 10] = [
            &|e| e.add_author_stylesheet(parse_stylesheet("p { color: red }")),
            &|e| e.set_presentational_hints(parse_stylesheet("td { width: 1px }")),
            &|e| {
                let rule = crate::parse_property_rule(&crate::tokenize("--x"), &crate::tokenize("syntax: '*'; inherits: true"));
                assert_eq!(e.register_property(rule.expect("a rule")), Ok(()));
            },
            &|e| e.adopt_registry(&other.registry, true),
            &|e| {
                e.set_font_unit_table(Vec::new().into());
            },
            &|e| e.set_scroll_states(Default::default()),
            &|e| e.adopt_inline_cache(&other),
            &|e| e.set_sheet_source(0, crate::RuleOriginKind::AdoptedStylesheet(0)),
            &|e| e.set_selector_profiling(true),
            &|e| e.clear_author_sheets(),
        ];
        for change in changes {
            change(&mut engine);
            epochs.push(engine.epoch);
        }
        let count = epochs.len();
        epochs.sort_unstable();
        epochs.dedup();
        assert_eq!(epochs.len(), count, "each engine and each change has its own epoch");
    }
}
