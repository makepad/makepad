//! Reusable per-worker storage. Indices keep the buffers independent of borrowed sheets,
//! inline declarations and DOM handles, so a worker can switch documents safely.
#![forbid(unsafe_code)]
use crate::engine::RuleSet;
use crate::media_cache::WorkerMedia;
use crate::scoping::Stage;
use crate::shorthand::{Block, Builder, Longhand, Prepared};
use crate::{PropId, Token};
use std::cell::RefCell;
use std::sync::LazyLock;

pub(crate) type Entry = (usize, Stage);

pub(crate) struct Sources<'a> {
    pub doc: &'a RuleSet,
    pub hints: Option<&'a RuleSet>,
    pub host: Option<&'a RuleSet>,
    pub slot: Option<&'a RuleSet>,
    pub inline: Option<&'a Block>,
}

impl<'a> Sources<'a> {
    pub(crate) fn declaration(&self, (index, st): Entry) -> &'a Prepared {
        let block = match st.context {
            0 | 4 => &self.doc.rules[st.rule_id as usize].block,
            1 => &self.hints.unwrap().rules[st.rule_id as usize].block,
            2 => &self.host.unwrap().rules[st.rule_id as usize].block,
            3 => &self.slot.unwrap().rules[st.rule_id as usize].block,
            5 => self.inline.unwrap(),
            _ => unreachable!("unknown cascade context"),
        };
        if st.important { &block.important[index] } else { &block.normal[index] }
    }
}

pub(crate) enum Value {
    Specified(usize),
    Color(usize, [makepad_web_types::Color; 2]),
    Substituted(Vec<Token>),
    Unset,
}

impl Value {
    pub(crate) fn apply(&self, builder: &mut Builder<'_>, id: PropId, sources: &Sources<'_>, st: Stage) -> bool {
        if let Self::Color(_, colors) = self {
            let rgba = colors[usize::from(builder.dark_mode)];
            if id == PropId::Color {
                builder.set_foreground(rgba, None, false);
            } else {
                builder.set_box_color(id, rgba, None, None);
            }
            true
        } else {
            builder.apply_checked(id, self.tokens(sources, st))
        }
    }

    pub(crate) fn tokens<'a>(&'a self, sources: &Sources<'a>, stage: Stage) -> &'a [Token] {
        match self {
            Self::Specified(index) | Self::Color(index, _) => sources.declaration((*index, stage)).tokens(),
            Self::Substituted(tokens) => tokens,
            Self::Unset => {
                static UNSET: LazyLock<[Token; 1]> = LazyLock::new(|| [Token::Ident("unset".into())]);
                &UNSET[..]
            }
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
    /// `PseudoElement::mask` bits of the pseudo-elements whose rules cascade
    /// with the one being computed (`::scroll-button()` aliases); 0 outside that.
    pub(crate) pseudo_alias_mask: u32,
}

impl StyleScratch {
    pub fn new() -> Self { Self::default() }

    /// Clear cascade results after collecting this element's candidates.
    pub(crate) fn clear_for_element(&mut self) {
        self.matched_prox.clear();
        self.matched.clear();
        self.important.clear();
        self.host.clear();
        self.slotted.clear();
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
        Ok(mut scratch) => f(&mut scratch),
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
