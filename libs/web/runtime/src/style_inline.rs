#![forbid(unsafe_code)]
//! Per-worker view of the owning [`StyleEngine`]'s prepared `style` attribute cache:
//! each distinct text is parsed and prepared once per document/site engine, then reused
//! across elements, parallel style workers and passes with zero cross-site sharing.

use makepad_web_css::{InlineStyleCache, PreparedBlock, StyleEngine, INLINE_CACHE_MAX_TEXT};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A worker's own last texts (at most this many, of at most [`INLINE_L1_BYTES`]), looked up
/// without the engine's lock.
const INLINE_L1: usize = 256;
const INLINE_L1_BYTES: usize = 256 * 1024;

type InlineMap = HashMap<Arc<str>, Option<Arc<PreparedBlock>>>;

/// A worker's view of the owning engine's inline-style cache: its own recent texts, then the engine's cache.
pub(super) struct InlineStyles<'a> {
    shared: &'a Mutex<InlineStyleCache>,
    l1: InlineMap,
    l1_bytes: usize,
    #[cfg(test)]
    pub(super) parsed: usize,
}

impl<'a> InlineStyles<'a> {
    pub(super) fn new(shared: &'a Mutex<InlineStyleCache>) -> Self {
        Self {
            shared,
            l1: InlineMap::new(),
            l1_bytes: 0,
            #[cfg(test)]
            parsed: 0,
        }
    }

    /// The prepared block of a `style` attribute's text (`None` when it declares nothing).
    pub(super) fn block(&mut self, text: &str) -> Option<Arc<PreparedBlock>> {
        if text.bytes().all(|b| b.is_ascii_whitespace()) {
            return None;
        }
        if text.len() > INLINE_CACHE_MAX_TEXT {
            #[cfg(test)]
            { self.parsed += 1; }
            return StyleEngine::prepare_inline_block(&crate::paint_worklet_css::spell(text));
        }
        if let Some(block) = self.l1.get(text) {
            return block.clone();
        }
        let lock = || self.shared.lock().unwrap_or_else(|e| e.into_inner());
        // Each statement unlocks before the evicted generation it returns is dropped.
        let (found, evicted) = lock().get(text);
        drop(evicted);
        let (key, block) = found.unwrap_or_else(|| {
            // Parse outside the lock.
            #[cfg(test)]
            { self.parsed += 1; }
            let prepared = StyleEngine::prepare_inline_block(&crate::paint_worklet_css::spell(text));
            let (entry, evicted) = lock().get_or_insert(text, prepared);
            drop(evicted);
            entry
        });
        if self.l1.len() >= INLINE_L1 || self.l1_bytes + key.len() > INLINE_L1_BYTES {
            self.l1.clear();
            self.l1_bytes = 0;
        }
        self.l1_bytes += key.len();
        self.l1.insert(key, block.clone());
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_styles_worker_cache_is_isolated_per_engine_and_enforces_l1_budget() {
        let engine_a = StyleEngine::new();
        let engine_b = StyleEngine::new();
        let mut worker_a = InlineStyles::new(engine_a.inline_cache());

        // A longer text bypasses both L1 and the engine's cache.
        let long = format!("color: red; --pad: '{}'", "x".repeat(INLINE_CACHE_MAX_TEXT));
        assert!(worker_a.block(&long).is_some() && worker_a.block(&long).is_some() && worker_a.parsed == 2);
        assert!(worker_a.l1.is_empty() && worker_a.l1_bytes == 0);

        // The worker's L1 cache counts bytes: a text past its budget resets L1 cleanly.
        let short = "color: rgb(9, 8, 7); --inline-l1-budget-test: 1";
        worker_a.l1_bytes = INLINE_L1_BYTES;
        assert!(worker_a.block(short).is_some());
        assert_eq!((worker_a.l1.len(), worker_a.l1_bytes, worker_a.parsed), (1, short.len(), 3));

        // A second worker on the SAME engine hits the engine's cache (0 new parses).
        let mut worker_a2 = InlineStyles::new(engine_a.inline_cache());
        assert!(worker_a2.block(short).is_some() && worker_a2.parsed == 0);

        // A worker on a DIFFERENT engine (different site) misses and parses independently (no cross-site leak).
        let mut worker_b = InlineStyles::new(engine_b.inline_cache());
        assert!(worker_b.block(short).is_some() && worker_b.parsed == 1);
    }
}
