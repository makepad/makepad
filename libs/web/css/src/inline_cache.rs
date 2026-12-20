#![forbid(unsafe_code)]
//! Per-[`StyleEngine`](crate::StyleEngine) cache of prepared `style` attribute blocks.
//!
//! Each `StyleEngine` owns its own two-generation byte-budgeted cache so distinct documents
//! and sites never share inline-style cache entries or contend on a cross-site global lock.

use crate::PreparedBlock;
use std::collections::HashMap;
use std::sync::Arc;

/// Maximum distinct entries kept in one cache generation before rotating.
pub const INLINE_GENERATION: usize = 2048;
/// Maximum total UTF-8 bytes of `style` attribute text kept in one generation before rotating.
pub const INLINE_GENERATION_BYTES: usize = 1 << 20;
/// A longer `style` attribute is prepared per element and pass, never cached.
pub const INLINE_CACHE_MAX_TEXT: usize = INLINE_GENERATION_BYTES / 4;

pub type InlineCacheMap = HashMap<Arc<str>, Option<Arc<PreparedBlock>>>;
pub type InlineCacheEntry = (Arc<str>, Option<Arc<PreparedBlock>>);

/// Two-generation byte-budgeted cache of prepared inline `style` blocks owned by one `StyleEngine`.
#[derive(Default)]
pub struct InlineStyleCache {
    current: InlineCacheMap,
    previous: InlineCacheMap,
    current_bytes: usize,
}

impl InlineStyleCache {
    /// A speculative worker need not promote entries or take a reference.
    pub fn contains(&self, text: &str) -> bool {
        self.current.contains_key(text) || self.previous.contains_key(text)
    }

    /// Returns the entry for `text` (promoting it from `previous` into `current` if needed),
    /// plus any evicted generation map for the caller to drop outside the lock.
    pub fn get(&mut self, text: &str) -> (Option<InlineCacheEntry>, InlineCacheMap) {
        if let Some((k, v)) = self.current.get_key_value(text) {
            return (Some((Arc::clone(k), v.clone())), InlineCacheMap::new());
        }
        let Some((k, v)) = self.previous.remove_entry(text) else {
            return (None, InlineCacheMap::new());
        };
        let evicted = self.insert(Arc::clone(&k), v.clone());
        (Some((k, v)), evicted)
    }

    /// Returns the cached entry for `text` (if another style worker inserted it meanwhile),
    /// or inserts `block` under a new `Arc<str>` key. Each text is charged once.
    pub fn get_or_insert(&mut self, text: &str, block: Option<Arc<PreparedBlock>>) -> (InlineCacheEntry, InlineCacheMap) {
        if let (Some(entry), evicted) = self.get(text) {
            return (entry, evicted);
        }
        let key: Arc<str> = Arc::from(text);
        let evicted = self.insert(Arc::clone(&key), block.clone());
        ((key, block), evicted)
    }

    /// Admits an entry, rotating `current` into `previous` when it would exceed the generation
    /// budget. Returns any evicted generation for the caller to drop outside the lock.
    pub fn insert(&mut self, text: Arc<str>, block: Option<Arc<PreparedBlock>>) -> InlineCacheMap {
        let mut evicted = InlineCacheMap::new();
        if self.current.len() >= INLINE_GENERATION || self.current_bytes + text.len() > INLINE_GENERATION_BYTES {
            evicted = std::mem::replace(&mut self.previous, std::mem::take(&mut self.current));
            self.current_bytes = 0;
        }
        self.current_bytes += text.len();
        self.current.insert(text, block);
        evicted
    }

    #[cfg(test)]
    pub(crate) fn current_len(&self) -> usize { self.current.len() }
    #[cfg(test)]
    pub(crate) fn previous_len(&self) -> usize { self.previous.len() }
    #[cfg(test)]
    pub(crate) fn current_bytes(&self) -> usize { self.current_bytes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StyleEngine;

    #[test]
    fn inline_style_cache_charges_text_before_admitting_and_rotates_generations() {
        let text = |c: char| Arc::<str>::from(c.to_string().repeat(INLINE_CACHE_MAX_TEXT));
        let mut cache = InlineStyleCache::default();
        for c in ['a', 'b', 'c', 'd'] {
            assert!(cache.insert(text(c), None).is_empty());
        }
        assert_eq!((cache.current_len(), cache.current_bytes()), (4, INLINE_GENERATION_BYTES));
        assert!(cache.insert(text('e'), None).is_empty(), "nothing older to evict");
        assert_eq!((cache.current_len(), cache.previous_len(), cache.current_bytes()), (1, 4, INLINE_CACHE_MAX_TEXT));
        let (found, evicted) = cache.get(&text('a'));
        assert!(found.is_some() && evicted.is_empty() && cache.previous_len() == 3);
        assert_eq!(cache.current_bytes(), 2 * INLINE_CACHE_MAX_TEXT);
        let block = StyleEngine::prepare_inline_block("color: red");
        let ((key, kept), _) = cache.get_or_insert(&text('e'), block);
        assert!(kept.is_none() && cache.current.get_key_value(&*key).is_some_and(|(k, _)| Arc::ptr_eq(k, &key)));
        assert_eq!((cache.current_len(), cache.current_bytes()), (2, 2 * INLINE_CACHE_MAX_TEXT));
        cache.insert(text('f'), None);
        cache.insert(text('g'), None);
        let evicted = cache.insert(text('h'), None);
        assert_eq!((evicted.len(), cache.previous_len(), cache.current_len()), (3, 4, 1));
    }

    #[test]
    fn separate_style_engines_do_not_share_inline_style_cache() {
        let a = StyleEngine::new();
        let b = StyleEngine::new();
        assert!(!Arc::ptr_eq(a.inline_cache(), b.inline_cache()), "distinct engines own isolated inline caches");
        let block = StyleEngine::prepare_inline_block("color: rgb(1, 2, 3)");
        let _ = a.inline_cache().lock().unwrap().get_or_insert("color: rgb(1, 2, 3)", block);
        assert!(a.inline_cache().lock().unwrap().get("color: rgb(1, 2, 3)").0.is_some());
        assert!(b.inline_cache().lock().unwrap().get("color: rgb(1, 2, 3)").0.is_none(), "other engine must not observe site A's cached inline style");
        let mut rebuilt = StyleEngine::new();
        rebuilt.adopt_inline_cache(&a);
        assert!(Arc::ptr_eq(rebuilt.inline_cache(), a.inline_cache()), "adopted cache survives same-document engine rebuild");
    }
}
