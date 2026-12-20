#![forbid(unsafe_code)]
//! Reusable per-worker storage. Indices keep the buffers independent of borrowed sheets,
//! inline declarations and DOM handles, so a worker can switch documents safely.
use crate::engine::RuleSet;
use crate::media_cache::WorkerMedia;
use crate::scoping::Stage;
use crate::cascade_revert::RevertKind;
use crate::nth_cache::NthIndexCache;
use crate::prepared_fast::{CssWideKeyword, FastValue};
use crate::matched_props::{MatchedPropertiesStats, MatchedPropsCache};
use crate::shorthand::{Block, Builder, Longhand, Prepared};
use crate::{PropId, Token};
use std::cell::RefCell;
use std::sync::LazyLock;

pub(crate) type Entry = (usize, Stage);

pub(crate) struct Sources<'a, E: crate::SelectorElement> {
    pub parts: &'a [crate::PartLevel<'a, E>],
    pub doc: &'a RuleSet,
    pub pres_hints: &'a RuleSet,
    pub hints: Option<&'a RuleSet>,
    pub host: Option<&'a RuleSet>,
    pub slot: Option<&'a RuleSet>,
    pub inline: Option<&'a Block>,
}

impl<'a, E: crate::SelectorElement> Sources<'a, E> {
    pub(crate) fn declaration(&self, (index, st): Entry) -> &'a Prepared {
        let block = match st.context {
            0 | 4 => &self.doc.rules[st.rule_id as usize].block,
            1 => &self.hints.unwrap().rules[st.rule_id as usize].block,
            2 => &self.host.unwrap().rules[st.rule_id as usize].block,
            3 => &self.slot.unwrap().rules[st.rule_id as usize].block,
            5 => self.inline.unwrap(),
            crate::cascade_match::PRES_HINT_CONTEXT => &self.pres_hints.rules[st.rule_id as usize].block,
            k => &self.parts[k - crate::cascade_match::PART_CONTEXT].engine.rules.rules[st.rule_id as usize].block,
        };
        if st.important { &block.important[index] } else { &block.normal[index] }
    }
}

/// One longhand's value in the cascade: a declaration's own tokens or token-free value, a
/// substitution result, or `unset` (invalid at computed-value time).
pub(crate) enum Value {
    Specified(usize),
    Static(&'static [Token]),
    Color([makepad_web_types::Color; 2]),
    CssWide(CssWideKeyword),
    Fast(FastValue),
    Substituted(Vec<Token>),
    Unset,
    /// Rollback without a lower declaration supplies no author value.
    Reverted,
}

impl Stage {
    /// A declaration from an outer part rule sees a singleton in that tree.
    pub(crate) fn part_tree_counts(self) -> Option<crate::values::UnitExtrasGuard> {
        (self.context >= crate::cascade_match::PART_CONTEXT).then(|| crate::values::UnitExtrasGuard::push(
            crate::values::UnitExtras { sibling_index: Some(1), sibling_count: Some(1), ..crate::values::unit_extras() }))
    }
}

impl Value {
    pub(crate) fn apply(&self, builder: &mut Builder<'_>, id: PropId, sources: &Sources<'_, impl crate::SelectorElement>, st: Stage) -> bool {
        let _counts = st.part_tree_counts();
        match self {
            Self::Color(colors) => {
                let rgba = colors[usize::from(builder.dark_mode)];
                if id == PropId::Color {
                    builder.set_foreground(rgba, None, false);
                } else {
                    builder.set_box_color(id, Some(rgba), None, None);
                }
                true
            }
            Self::CssWide(kw) => Prepared::apply_css_wide(builder, id, *kw),
            Self::Fast(value) => Prepared::apply_fast(builder, id, *value),
            _ => builder.apply_checked(id, self.tokens(sources, st)),
        }
    }

    /// The value's tokens; empty for the token-free `Color`, `CssWide` and `Fast`, which
    /// `apply`, `revert_kind` and `is_ident_ci` read instead.
    pub(crate) fn tokens<'a>(&'a self, sources: &Sources<'a, impl crate::SelectorElement>, stage: Stage) -> &'a [Token] {
        match self {
            Self::Specified(index) => sources.declaration((*index, stage)).tokens(),
            Self::Static(tokens) => tokens,
            Self::Substituted(tokens) => tokens,
            Self::Unset | Self::Reverted => {
                static UNSET: LazyLock<[Token; 1]> = LazyLock::new(|| [Token::Ident("unset".into())]);
                &UNSET[..]
            }
            Self::Color(_) | Self::CssWide(_) | Self::Fast(_) => &[],
        }
    }

    /// The rollback a `revert`, `revert-layer` or `revert-rule` value asks for.
    pub(crate) fn revert_kind(&self, sources: &Sources<'_, impl crate::SelectorElement>, stage: Stage) -> Option<RevertKind> {
        match self {
            Self::CssWide(kw) => kw.revert_kind(),
            Self::Color(_) | Self::Fast(_) => None,
            _ => crate::cascade_revert::revert_kind(self.tokens(sources, stage)),
        }
    }

    /// The value is the single identifier `word`, compared ASCII case-insensitively.
    pub(crate) fn is_ident_ci(&self, sources: &Sources<'_, impl crate::SelectorElement>, stage: Stage, word: &str) -> bool {
        match self {
            Self::CssWide(kw) => kw.name().eq_ignore_ascii_case(word),
            Self::Color(_) | Self::Fast(_) => false,
            _ => crate::shorthand::ident_in(self.tokens(sources, stage), &[word]),
        }
    }
}

#[derive(Default)]
pub struct StyleScratch {
    pub(crate) candidates: Vec<u32>,
    pub(crate) matched_prox: Vec<(u32, u32)>,
    pub(crate) matched: Vec<u32>,
    pub(crate) important: Vec<u32>,
    pub(crate) host: Vec<u32>,
    pub(crate) slotted: Vec<u32>,
    pub(crate) part: Vec<Vec<u32>>,
    pub(crate) part_media: Vec<WorkerMedia>,
    pub(crate) seq: Vec<Entry>,
    pub(crate) dir_decls: Vec<(Value, Stage)>,
    pub(crate) longhands: Vec<(PropId, Value, Stage)>,
    pub(crate) expanded: Vec<Longhand>,
    visited_seen: Vec<u32>,
    gen: u32,
    pub(crate) media: WorkerMedia,
    pub(crate) host_media: WorkerMedia,
    pub(crate) slot_media: WorkerMedia,
    /// The state the pseudo-classes after a pseudo-element test while a
    /// pseudo-element's style is computed; the default outside that.
    pub(crate) pseudo_state: crate::PseudoElemState,
    pub(crate) highlight_name: String,
    pub(crate) range_index: u32,
    /// `PseudoElement::mask` bits of the pseudo-elements whose rules cascade
    /// with the one being computed (`::scroll-button()` aliases); 0 outside that.
    pub(crate) pseudo_alias_mask: u64,
    /// Sibling positions for `:nth-*` and `:*-of-type`, per sibling list and DOM generation.
    pub(crate) nth_cache: NthIndexCache,
    /// Styles of earlier cascades, by matched declarations and parent style.
    pub(crate) matched_props: MatchedPropsCache,
}

// A worker's scratch moves between threads and may be shared read-only: no interior mutability.
const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<StyleScratch>();
};

impl StyleScratch {
    pub fn new() -> Self { Self::default() }

    /// Returns the scratch to its new state: every buffer, media cache, visited-set generation and
    /// cached sibling position dropped, with its memory. Call it when the scratch outlives a
    /// document, or after a DOM change whose generation the elements'
    /// `SelectorElement::nth_cache_keys` do not report.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Turns the matched-properties cache off (every style cascaded afresh, its entries dropped)
    /// or back on. It is on in a new scratch.
    pub fn set_matched_properties_cache(&mut self, on: bool) {
        self.matched_props.set_enabled(on);
    }

    /// How the matched-properties cache answered since the scratch was made or reset.
    pub fn matched_properties_stats(&self) -> MatchedPropertiesStats {
        self.matched_props.stats
    }

    /// Clear cascade results after collecting this element's candidates.
    pub(crate) fn clear_for_element(&mut self) {
        self.matched_prox.clear();
        self.matched.clear();
        self.important.clear();
        self.host.clear();
        self.slotted.clear();
        for rules in &mut self.part { rules.clear(); }
        self.seq.clear();
        self.dir_decls.clear();
        self.longhands.clear();
        self.expanded.clear();
    }

    pub(crate) fn start_candidates(&mut self, count: usize) {
        self.candidates.clear();
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.visited_seen.fill(0);
            self.gen = 1;
        }
        if self.visited_seen.len() < count { self.visited_seen.resize(count, 0); }
    }

    pub(crate) fn add_candidate(&mut self, index: u32) {
        let stamp = &mut self.visited_seen[index as usize];
        if *stamp != self.gen {
            self.candidates.push(index);
            *stamp = self.gen;
        }
    }

    pub(crate) fn add_candidates(&mut self, indices: &[u32]) {
        for &index in indices { self.add_candidate(index); }
    }
}

pub(crate) fn with_scratch<T>(f: impl FnOnce(&mut StyleScratch) -> T) -> T {
    thread_local! { static SCRATCH: RefCell<StyleScratch> = RefCell::default(); }
    SCRATCH.with(|cell| match cell.try_borrow_mut() {
        Ok(mut scratch) => {
            // One call's sibling positions never reach a later call on another DOM state, even
            // after a call that unwound before its own clear; nor do its cached styles outlive it.
            scratch.nth_cache.clear();
            scratch.matched_props.clear();
            let out = f(&mut scratch);
            scratch.nth_cache.clear();
            scratch.matched_props.clear();
            out
        }
        // A caller-supplied SelectorElement can itself invoke the cascade.
        Err(_) => f(&mut StyleScratch::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generation_wrap_keeps_first_match_and_drops_duplicates() {
        let mut s = StyleScratch::new();
        s.start_candidates(2);
        s.add_candidates(&[1, 0, 1]);
        assert_eq!(s.candidates, [1, 0]);
        s.gen = u32::MAX;
        s.start_candidates(3);
        s.add_candidates(&[0, 2, 1, 0]);
        assert_eq!(s.candidates, [0, 2, 1]);
    }
}
