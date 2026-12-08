//! Candidate matching and rule ordering for a single element or pseudo-element.
#![forbid(unsafe_code)]
use crate::engine::{Origin, Rule, RuleSet, StyleEngine};
use crate::media_cache::{matches_media, WorkerMedia};
use crate::scoping::{ShadowStyleCtx, Stage};
use crate::scratch::{Entry, StyleScratch};
use crate::selector::ComplexSelector;
use crate::shorthand::Block;
use crate::{AncestorBloom, ContainerScope, PseudoElemState, PseudoElement, SelectorElement, ViewportCtx};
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

fn append_rules(seq: &mut Vec<Entry>, indices: &[u32], engine: &StyleEngine,
    context: u8, important: bool, flags: &mut u8) {
    for &i in indices {
        let r = &engine.rules.rules[i as usize];
        if (context == 0 && r.origin != Origin::UserAgent) || (context == 4 && r.origin != Origin::Author) {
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
        self.layer_ranks.get(r.layer as usize).copied().unwrap_or(u32::MAX)
    }

    #[allow(clippy::too_many_arguments)]
    fn scoped_rules(&self, bucket: &[u32], pseudo: Option<PseudoElement>, vp: ViewportCtx,
        containers: ContainerScope<'_>, media: &mut WorkerMedia, out: &mut Vec<u32>,
        (state, aliases): (PseudoElemState, u32), test: impl Fn(&ComplexSelector) -> bool) {
        if bucket.is_empty() { return; }
        let bits = self.media.bits(vp, media);
        let aliases = pseudo.map_or(0, |pe| crate::carousel_props::alias_mask(pe, aliases));
        out.extend(bucket.iter().copied().filter(|&i| {
            let r = &self.rules.rules[i as usize];
            let pe_ok = r.selector.pseudo_element == pseudo
                || r.selector.pseudo_element.is_some_and(|pe| pe.mask() & aliases != 0);
            pe_ok && matches_media(bits, r.media)
                && self.container_matches(r.container, containers)
                && (pseudo.is_none() || r.selector.matches_post_pseudo_state(state)) && test(&r.selector)
        }));
        out.sort_unstable_by_key(|&i| {
            let r = &self.rules.rules[i as usize];
            (r.origin, self.rank(r), r.selector.specificity, r.order)
        });
    }

    fn shadow_important(&self, rules: &mut [u32]) {
        if self.layer_ranks.len() > 1 {
            rules.sort_unstable_by_key(|&i| {
                let r = &self.rules.rules[i as usize];
                (r.origin, Reverse(self.rank(r)), r.selector.specificity, r.order)
            });
        }
    }

    /// Returns the union of participating block flags, or None for an unmatched pseudo.
    /// Unprofiled, this costs one `Option` test per element over `collect_cascade_into`; while
    /// the selector profiler is armed it also queues the element's events and adds them to the
    /// shared counters under one short lock (never held while a selector is matched).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_cascade<E: SelectorElement>(&self, el: E, pseudo: Option<PseudoElement>,
        vp: ViewportCtx, inline: Option<&Block>, hints: Option<&RuleSet>, shadow: &ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>, bloom: Option<AncestorBloom>, s: &mut StyleScratch) -> Option<u8> {
        let Some(shared) = &self.selector_profile else {
            return self.collect_cascade_into(el, pseudo, vp, inline, hints, shadow, containers, bloom, s, ());
        };
        let mut events: Vec<(u32, SelectorEvent)> = Vec::new();
        let flags = self.collect_cascade_into(el, pseudo, vp, inline, hints, shadow, containers, bloom, s, &mut events);
        let mut profile = shared.lock().unwrap_or_else(|e| e.into_inner());
        for (rule, event) in events {
            profile.record(rule, event);
        }
        flags
    }

    /// `collect_cascade`, reporting what happened to each candidate rule of this engine to `sink`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_cascade_into<E: SelectorElement>(&self, el: E, pseudo: Option<PseudoElement>,
        vp: ViewportCtx, inline: Option<&Block>, hints: Option<&RuleSet>, shadow: &ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>, mut bloom: Option<AncestorBloom>, s: &mut StyleScratch,
        mut sink: impl SelectorSink) -> Option<u8> {
        self.rules.candidates(el, pseudo, s);
        if pseudo.is_some() && s.candidates.is_empty() && shadow.host_engine.is_none() && shadow.slotted_engine.is_none() {
            return None;
        }
        s.clear_for_element();
        let mut checked_ancestor_selector = false;
        let mut accepts_ancestors = |r: &Rule| {
            if r.ancestor_bloom.is_empty() { return true; }
            // One selector can walk its ancestors directly. Only build a missing filter
            // when a second selector can amortize the full walk to the root.
            if bloom.is_none() && !checked_ancestor_selector {
                checked_ancestor_selector = true;
                return true;
            }
            bloom.get_or_insert_with(|| AncestorBloom::from_ancestors(el)).might_contain(r.ancestor_bloom)
        };
        if !s.candidates.is_empty() {
            let bits = self.media.bits(vp, &mut s.media);
            let state = s.pseudo_state;
            for &i in &s.candidates {
                let r = &self.rules.rules[i as usize];
                sink.count(i, SelectorEvent::Candidate);
                if matches_media(bits, r.media) && self.container_matches(r.container, containers)
                    && (pseudo.is_none() || r.selector.matches_post_pseudo_state(state)) {
                    if !accepts_ancestors(r) {
                        sink.count(i, SelectorEvent::BloomRejected);
                        continue;
                    }
                    sink.count(i, SelectorEvent::FullCheck);
                    if let Some(prox) = self.match_rule_scope(r, el) {
                        sink.count(i, SelectorEvent::Matched);
                        s.matched_prox.push((i, prox));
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
            e.scoped_rules(&e.rules.host_rules, pseudo, vp, containers, &mut s.host_media, &mut s.host,
                (s.pseudo_state, s.pseudo_alias_mask), |r| r.matches(host));
        }
        if let Some((e, slot)) = shadow.slotted_engine {
            e.scoped_rules(&e.rules.slotted_rules, pseudo, vp, containers, &mut s.slot_media, &mut s.slotted,
                (s.pseudo_state, s.pseudo_alias_mask), |r| r.matches_slotted(el, slot));
        }
        if pseudo.is_some() && s.matched.is_empty() && s.important.is_empty() && s.host.is_empty() && s.slotted.is_empty() {
            return None;
        }
        let mut flags = 0;
        append_rules(&mut s.seq, &s.matched, self, 0, false, &mut flags);
        if let Some(hints) = hints {
            hints.candidates(el, pseudo, s);
            s.matched_prox.clear();
            for &i in &s.candidates {
                let r = &hints.rules[i as usize];
                if accepts_ancestors(r) && r.selector.matches(el) { s.matched_prox.push((i, 0)); }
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
        if let Some((e, _)) = shadow.slotted_engine { append_rules(&mut s.seq, &s.slotted, e, 3, false, &mut flags); }
        let inline_stage = Stage { origin: 1, context: 5, layer_rank: 0, important: false, rule_id: u32::MAX };
        append_rules(&mut s.seq, &s.matched, self, 4, false, &mut flags);
        if let Some(block) = inline {
            flags |= block.flags;
            append_block(&mut s.seq, block, inline_stage);
        }
        append_rules(&mut s.seq, &s.important, self, 4, true, &mut flags);
        if let Some(block) = inline { append_block(&mut s.seq, block, Stage { important: true, ..inline_stage }); }
        if let Some((e, _)) = shadow.slotted_engine {
            e.shadow_important(&mut s.slotted);
            append_rules(&mut s.seq, &s.slotted, e, 3, true, &mut flags);
        }
        if let Some((e, _)) = shadow.host_engine {
            e.shadow_important(&mut s.host);
            append_rules(&mut s.seq, &s.host, e, 2, true, &mut flags);
        }
        append_rules(&mut s.seq, &s.important, self, 0, true, &mut flags);
        Some(flags)
    }
}
