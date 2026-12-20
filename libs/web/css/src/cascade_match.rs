#![forbid(unsafe_code)]
//! Candidate matching and rule ordering for a single element or pseudo-element.
use crate::container::QueryContext;
use crate::engine::{Origin, Rule, RuleSet, StyleEngine};
use crate::media_cache::{matches_media, WorkerMedia};
use crate::nth_cache::NthIndexCache;
use crate::scoping::{ShadowStyleCtx, Stage};
use crate::scratch::{Entry, StyleScratch};
use crate::shorthand::Block;
use crate::{AncestorBloom, PseudoElemState, PseudoElement, SelectorElement};
use std::cmp::Reverse;

/// What candidate matching did with one rule for one element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectorEvent {
    /// The rule's bucket named the element.
    Candidate,
    /// The ancestor filter proved its selector cannot match: no selector walk.
    BloomRejected,
    /// Its selector (and `@scope` chain) was evaluated.
    FullCheck,
    Matched,
}

/// Where candidate matching reports per-rule events. `()` is the cascade's own sink: its calls
/// compile to nothing, so an engine that is not being profiled runs the code it always ran.
pub(crate) trait SelectorSink {
    fn count(&mut self, rule: u32, event: SelectorEvent);
}

impl SelectorSink for () {
    #[inline(always)]
    fn count(&mut self, _: u32, _: SelectorEvent) {}
}

fn append_block(seq: &mut Vec<Entry>, block: &Block, st: Stage) {
    let count = if st.important { block.important.len() } else { block.normal.len() };
    seq.extend((0..count).map(|i| (i, st)));
}

// Contexts below PART_CONTEXT are the fixed UA, table/list hints, host, slot, author, inline
// and engine-owned dynamic presentational-hint sources.
pub(crate) const PRES_HINT_CONTEXT: usize = 6;
pub(crate) const PART_CONTEXT: usize = 7;

fn append_rules(seq: &mut Vec<Entry>, indices: &[u32], engine: &StyleEngine,
    context: usize, important: bool, flags: &mut u8) {
    for &i in indices {
        let r = &engine.rules.rules[i as usize];
        if (context == 0 && r.origin != Origin::UserAgent) || (context == 4 && r.origin == Origin::UserAgent) {
            continue;
        }
        let origin = if context != 0 { 1 } else if important { 2 } else { 0 };
        let layer_rank = if context == 0 { 0 } else { engine.rank(r) };
        *flags |= r.block.flags;
        append_block(seq, &r.block, Stage { origin, context, layer_rank, important, rule_id: i });
    }
}

impl StyleEngine {
    fn rank(&self, r: &Rule) -> u32 {
        // Presentational hints precede even the earliest author layer, and revert-layer
        // can roll back to them. They still share the author origin for revert.
        if r.origin == Origin::PresentationalHint { return 0; }
        self.layer_ranks.get(r.layer as usize).copied().unwrap_or(u32::MAX).saturating_add(1)
    }

    #[allow(clippy::too_many_arguments)]
    fn scoped_rules<E: SelectorElement>(&self, bucket: &[u32], pseudo: Option<PseudoElement>,
        queries: QueryContext<'_, E>, media: &mut WorkerMedia, out: &mut Vec<u32>,
        proximities: &mut Vec<(u32, u32)>, (state, aliases, highlight): (PseudoElemState, u64, &str), nth: &mut NthIndexCache,
        mut test: impl FnMut(&Rule, &mut NthIndexCache) -> Option<u32>) {
        if bucket.is_empty() { return; }
        let bits = self.media.bits(queries.viewport, media);
        let aliases = pseudo.map_or(0, |pe| crate::carousel_props::alias_mask(pe, aliases));
        proximities.clear();
        proximities.extend(bucket.iter().copied().filter_map(|i| {
            let r = &self.rules.rules[i as usize];
            let pe_ok = r.selector.pseudo_element == pseudo
                || r.selector.pseudo_element.is_some_and(|pe| pe.mask() & aliases != 0);
            if pe_ok && matches_media(bits, r.media)
                && self.container_matches(r.container, queries)
                && (pseudo.is_none() || r.selector.matches_pseudo(state, highlight)) { test(r, &mut *nth).map(|p| (i, p)) } else { None }
        }));
        proximities.sort_unstable_by_key(|&(i, prox)| {
            let r = &self.rules.rules[i as usize];
            (r.origin, self.rank(r), r.selector.specificity, Reverse(prox), r.order)
        });
        out.extend(proximities.iter().map(|&(i, _)| i));
    }

    fn shadow_important(&self, rules: &mut [u32]) {
        if self.layer_ranks.len() > 1 {
            // Preserve specificity, scope proximity and source order within a layer.
            rules.sort_by_key(|&i| {
                let r = &self.rules.rules[i as usize];
                (r.origin, Reverse(self.rank(r)))
            });
        }
    }

    /// Returns the union of participating block flags, or None for an unmatched pseudo.
    /// Unprofiled, this costs one `Option` test per element over `collect_cascade_into`; while
    /// the selector profiler is armed it also queues the element's events and adds them to the
    /// shared counters under one short lock (never held while a selector is matched).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_cascade<E: SelectorElement>(&self, el: E, pseudo: Option<PseudoElement>,
        queries: QueryContext<'_, E>, inline: Option<&Block>, hints: Option<&RuleSet>, shadow: &ShadowStyleCtx<'_, E>,
        bloom: Option<&AncestorBloom>, s: &mut StyleScratch) -> Option<u8> {
        let Some(shared) = &self.selector_profile else {
            return self.collect_cascade_into(el, pseudo, queries, inline, hints, shadow, bloom, s, ());
        };
        let mut events: Vec<(u32, SelectorEvent)> = Vec::new();
        let flags = self.collect_cascade_into(el, pseudo, queries, inline, hints, shadow, bloom, s, &mut events);
        let mut profile = shared.lock().unwrap_or_else(|e| e.into_inner());
        for (rule, event) in events {
            profile.record(rule, event);
        }
        flags
    }

    /// `collect_cascade`, reporting what happened to each candidate rule of this engine to `sink`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_cascade_into<E: SelectorElement>(&self, el: E, pseudo: Option<PseudoElement>,
        queries: QueryContext<'_, E>, inline: Option<&Block>, hints: Option<&RuleSet>, shadow: &ShadowStyleCtx<'_, E>,
        bloom: Option<&AncestorBloom>, s: &mut StyleScratch,
        mut sink: impl SelectorSink) -> Option<u8> {
        self.rules.candidates(el, pseudo, s);
        if pseudo.is_some() && s.candidates.is_empty() && shadow.host_engine.is_none() && shadow.slotted_engine.is_none() && shadow.parts.is_empty()
            && (self.rules.part_rules.is_empty() || el.attr("part").is_none()) {
            return None;
        }
        s.clear_for_element();
        let mut checked_ancestor_selector = false;
        // The caller's filter is read in place; one is built here only when none was given.
        let mut lazy_bloom: Option<AncestorBloom> = None;
        let mut accepts_ancestors = |hashes: [u32; 3]| {
            if hashes == [0; 3] { return true; }
            if let Some(bloom) = bloom.or(lazy_bloom.as_ref()) { return bloom.might_contain_hashes(hashes); }
            // One selector can walk its ancestors directly. Only build a missing filter
            // when a second selector can amortize the full walk to the root.
            if !checked_ancestor_selector {
                checked_ancestor_selector = true;
                return true;
            }
            lazy_bloom.insert(AncestorBloom::from_ancestors(el)).might_contain_hashes(hashes)
        };
        if !s.candidates.is_empty() {
            let bits = self.media.bits(queries.viewport, &mut s.media);
            let state = s.pseudo_state;
            let highlight = &s.highlight_name;
            let (rules, hot) = (&self.rules.rules, &self.rules.rules_hot);
            // A bucket proves a selector only for an ordinary element: a featureless shadow host
            // matches no type, ID or class, whatever its `class` attribute holds.
            // A folded tag bucket cannot prove the case of a foreign element's name.
            let bucket_proves = pseudo.is_none() && el.shadow_host_argument().is_none()
                && el.namespace_uri() == Some("http://www.w3.org/1999/xhtml");
            for &i in &s.candidates {
                // Only the 16-byte `RuleHot` is read unless a condition or a pseudo-element
                // needs the rule, or the bucket does not prove the selector.
                let h = hot[i as usize];
                sink.count(i, SelectorEvent::Candidate);
                if h.has_conditions() || pseudo.is_some() {
                    let r = &rules[i as usize];
                    if !(matches_media(bits, r.media) && self.container_matches(r.container, queries)
                        && (pseudo.is_none() || r.selector.matches_pseudo(state, highlight))) {
                        continue;
                    }
                }
                if h.has_hashes() && !accepts_ancestors(h.hashes) {
                    sink.count(i, SelectorEvent::BloomRejected);
                    continue;
                }
                sink.count(i, SelectorEvent::FullCheck);
                let prox = if h.bucket_is_match() && bucket_proves {
                    Some(u32::MAX)
                } else {
                    self.match_rule_scope(&rules[i as usize], el, Some(&mut s.nth_cache))
                };
                if let Some(prox) = prox {
                    sink.count(i, SelectorEvent::Matched);
                    s.matched_prox.push((i, prox));
                }
            }
        }
        // `:host::part()` (CSS Shadow Parts §3) styles the host tree's own parts: the same
        // encapsulation context as that tree's other rules.
        if !self.rules.part_rules.is_empty() {
            if let Some(part) = el.attr("part") {
                if let Some(host) = crate::selector_match::containing_host(el) {
                    let names: Vec<String> = part.split_ascii_whitespace().map(str::to_owned).collect();
                    let bits = self.media.bits(queries.viewport, &mut s.media);
                    for &i in &self.rules.part_rules {
                        let r = &self.rules.rules[i as usize];
                        if r.selector.pseudo_element != pseudo || !r.selector.may_match_shadow_host(false)
                            || !matches_media(bits, r.media) || !self.container_matches(r.container, queries)
                            || (pseudo.is_some() && !r.selector.matches_pseudo(s.pseudo_state, &s.highlight_name)) {
                            continue;
                        }
                        let nth = &mut s.nth_cache;
                        let mut matches = |scope: Option<&crate::selector_match::ElementPath>| {
                            r.selector.matches_part_in_scope_cached(host, &names, el, scope, Some(&mut *nth))
                        };
                        let prox = if r.scope == 0 { matches(None).then_some(u32::MAX) } else { self.scoped_proximity(r, host, matches) };
                        if let Some(prox) = prox {
                            s.matched_prox.push((i, prox));
                        }
                    }
                }
            }
        }
        s.matched_prox.sort_unstable_by_key(|&(i, prox)| {
            let r = &self.rules.rules[i as usize];
            (r.origin, self.rank(r), r.selector.specificity, Reverse(prox), r.order)
        });
        s.matched.extend(s.matched_prox.iter().map(|&(i, _)| i));
        if self.layer_ranks.len() > 1 {
            s.matched_prox.retain(|&(i, _)| !self.rules.rules[i as usize].block.important.is_empty());
            s.matched_prox.sort_unstable_by_key(|&(i, prox)| {
                let r = &self.rules.rules[i as usize];
                (r.origin, Reverse(self.rank(r)), r.selector.specificity, Reverse(prox), r.order)
            });
        }
        s.important.extend(s.matched_prox.iter().filter_map(|&(i, _)| {
            (!self.rules.rules[i as usize].block.important.is_empty()).then_some(i)
        }));
        if let Some((e, host)) = shadow.host_engine {
            e.scoped_rules(&e.rules.host_rules, pseudo, queries, &mut s.host_media, &mut s.host,
                &mut s.matched_prox, (s.pseudo_state, s.pseudo_alias_mask, &s.highlight_name), &mut s.nth_cache,
                |r, nth| e.match_rule_scope(r, host, Some(nth)));
        }
        if let Some((e, slot)) = shadow.slotted_engine {
            e.scoped_rules(&e.rules.slotted_rules, pseudo, queries, &mut s.slot_media, &mut s.slotted,
                &mut s.matched_prox, (s.pseudo_state, s.pseudo_alias_mask, &s.highlight_name), &mut s.nth_cache,
                |r, nth| r.selector.matches_slotted_cached(el, slot, Some(nth)).then_some(u32::MAX));
        }
        s.part.resize_with(shadow.parts.len(), Vec::new);
        s.part_media.resize_with(shadow.parts.len(), Default::default);
        for (k, level) in shadow.parts.iter().enumerate() {
            let e = level.engine;
            if level.slotted {
                e.scoped_rules(&e.rules.slotted_rules, pseudo, queries, &mut s.part_media[k], &mut s.part[k],
                    &mut s.matched_prox, (s.pseudo_state, s.pseudo_alias_mask, &s.highlight_name), &mut s.nth_cache,
                    |r, nth| r.selector.matches_slotted_cached(el, level.host, Some(nth)).then_some(u32::MAX));
                continue;
            }
            e.scoped_rules(&e.rules.part_rules, pseudo, queries, &mut s.part_media[k], &mut s.part[k],
                &mut s.matched_prox, (s.pseudo_state, s.pseudo_alias_mask, &s.highlight_name), &mut s.nth_cache, |r, nth| {
                    let mut matches = |scope: Option<&crate::selector_match::ElementPath>| {
                        r.selector.matches_part_in_scope_cached(level.host, &level.names, el, scope, Some(&mut *nth))
                            || level.own.as_ref().is_some_and(|(host, names)| r.selector.may_match_shadow_host(false)
                                && r.selector.matches_part_in_scope_cached(*host, names, el, scope, Some(&mut *nth)))
                    };
                    if r.scope == 0 { return matches(None).then_some(u32::MAX); }
                    e.scoped_proximity(r, level.host, matches)
                });
        }
        if pseudo.is_some() && s.part.iter().all(Vec::is_empty) && s.matched.is_empty() && s.important.is_empty() && s.host.is_empty() && s.slotted.is_empty() {
            return None;
        }
        let mut flags = 0;
        append_rules(&mut s.seq, &s.matched, self, 0, false, &mut flags);
        if let Some(hints) = hints {
            hints.candidates(el, pseudo, s);
            s.matched_prox.clear();
            for &i in &s.candidates {
                let r = &hints.rules[i as usize];
                if accepts_ancestors(hints.rules_hot[i as usize].hashes) && r.selector.matches_in_scope_cached(el, None, Some(&mut s.nth_cache)) {
                    s.matched_prox.push((i, 0));
                }
            }
            // Hints have zero specificity; matched hints follow sheet order.
            s.matched_prox.sort_unstable();
            for &(i, _) in &s.matched_prox {
                let block = &hints.rules[i as usize].block;
                flags |= block.flags;
                append_block(&mut s.seq, block, Stage { origin: 1, context: 1, layer_rank: 0, important: false, rule_id: i });
            }
        }
        if let Some((e, _)) = shadow.host_engine { append_rules(&mut s.seq, &s.host, e, 2, false, &mut flags); }
        for (k, level) in shadow.parts.iter().enumerate().rev().filter(|(_, level)| level.slotted) {
            append_rules(&mut s.seq, &s.part[k], level.engine, PART_CONTEXT + k, false, &mut flags);
        }
        if let Some((e, _)) = shadow.slotted_engine { append_rules(&mut s.seq, &s.slotted, e, 3, false, &mut flags); }
        if pseudo.is_none() && !self.pres_hints.is_empty() {
            self.pres_hints.candidates(el, None, s);
            s.matched_prox.clear();
            for &i in &s.candidates {
                let r = &self.pres_hints.rules[i as usize];
                if accepts_ancestors(self.pres_hints.rules_hot[i as usize].hashes)
                    && r.selector.matches_in_scope_cached(el, None, Some(&mut s.nth_cache)) {
                    s.matched_prox.push((i, 0));
                }
            }
            s.matched_prox.sort_unstable();
            for &(i, _) in &s.matched_prox {
                let block = &self.pres_hints.rules[i as usize].block;
                flags |= block.flags;
                append_block(&mut s.seq, block, Stage { origin: 1, context: PRES_HINT_CONTEXT, layer_rank: 0, important: false, rule_id: i });
            }
        }
        let inline_stage = Stage { origin: 1, context: 5, layer_rank: 0, important: false, rule_id: u32::MAX };
        append_rules(&mut s.seq, &s.matched, self, 4, false, &mut flags);
        if let Some(block) = inline {
            flags |= block.flags;
            append_block(&mut s.seq, block, inline_stage);
        }
        for (k, level) in shadow.parts.iter().enumerate().filter(|(_, level)| !level.slotted) {
            append_rules(&mut s.seq, &s.part[k], level.engine, PART_CONTEXT + k, false, &mut flags);
        }
        for (k, level) in shadow.parts.iter().enumerate().rev().filter(|(_, level)| !level.slotted) {
            level.engine.shadow_important(&mut s.part[k]);
            append_rules(&mut s.seq, &s.part[k], level.engine, PART_CONTEXT + k, true, &mut flags);
        }
        append_rules(&mut s.seq, &s.important, self, 4, true, &mut flags);
        if let Some(block) = inline { append_block(&mut s.seq, block, Stage { important: true, ..inline_stage }); }
        if let Some((e, _)) = shadow.slotted_engine {
            e.shadow_important(&mut s.slotted);
            append_rules(&mut s.seq, &s.slotted, e, 3, true, &mut flags);
        }
        for (k, level) in shadow.parts.iter().enumerate().filter(|(_, level)| level.slotted) {
            level.engine.shadow_important(&mut s.part[k]);
            append_rules(&mut s.seq, &s.part[k], level.engine, PART_CONTEXT + k, true, &mut flags);
        }
        if let Some((e, _)) = shadow.host_engine {
            e.shadow_important(&mut s.host);
            append_rules(&mut s.seq, &s.host, e, 2, true, &mut flags);
        }
        append_rules(&mut s.seq, &s.important, self, 0, true, &mut flags);
        Some(flags)
    }
}
