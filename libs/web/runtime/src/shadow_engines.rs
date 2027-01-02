#![forbid(unsafe_code)]
//! The style engines of the shadow trees.
//!
//! The instances of a component carry the same sheets, so trees with equal inputs take one
//! engine: their rules are parsed, indexed and kept once, however many instances there are,
//! and another instance changes no rule of its document.

use makepad_web_css::{FastMap, StyleEngine};
use makepad_web_dom::NodeId;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What the engine of a shadow tree is built from.
#[derive(PartialEq, Eq, Hash)]
pub(crate) struct EngineInputs {
    /// The document of the tree: its registered custom properties hold in the tree too.
    pub doc: NodeId,
    /// The texts of the `<style>` elements.
    pub texts: Vec<String>,
    /// The adopted sheets, each with its generation.
    pub adopted: Vec<(u64, u64)>,
    /// The rules of the presentational attributes ([`crate::tree_build::presentational_hint_css`]).
    pub hints: String,
}

#[derive(Default)]
pub(crate) struct ShadowEngines {
    /// The slot in `engines` of each tree's, and what that was built from.
    trees: FastMap<NodeId, (usize, Arc<EngineInputs>)>,
    engines: Vec<Option<StyleEngine>>,
    /// The engines other trees with the same inputs may take.
    shared: HashMap<Arc<EngineInputs>, usize>,
    /// A tree lost an engine with `@font-face` rules: the document's faces are stale.
    faces_dropped: bool,
}

impl ShadowEngines {
    #[inline]
    pub fn get(&self, root: &NodeId) -> Option<&StyleEngine> {
        self.engines[self.trees.get(root)?.0].as_ref()
    }

    /// A handle that stays the same for as long as the tree at `root` keeps its engine.
    #[cfg(test)]
    pub fn build_of(&self, root: &NodeId) -> Arc<EngineInputs> { Arc::clone(&self.trees[root].1) }

    pub fn inputs(&self, root: &NodeId) -> Option<&EngineInputs> {
        self.trees.get(root).map(|(_, inputs)| &**inputs)
    }

    /// Each engine once, whatever the number of its trees.
    pub fn values(&self) -> impl Iterator<Item = &StyleEngine> {
        self.engines.iter().flatten()
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut StyleEngine> {
        self.engines.iter_mut().flatten()
    }

    /// The engines of the trees in `doc`, each once.
    pub fn of_doc_mut(&mut self, doc: NodeId) -> impl Iterator<Item = &mut StyleEngine> {
        let slots: HashSet<usize> = self.trees.values().filter(|(_, inputs)| inputs.doc == doc).map(|&(slot, _)| slot).collect();
        self.engines.iter_mut().enumerate().filter(move |(slot, _)| slots.contains(slot)).filter_map(|(_, engine)| engine.as_mut())
    }

    /// Every tree with its engine.
    pub fn iter(&self) -> impl Iterator<Item = (NodeId, &StyleEngine)> {
        self.trees.iter().filter_map(|(&root, &(slot, _))| Some((root, self.engines[slot].as_ref()?)))
    }

    /// Gives the tree at `root` the engine other trees with `inputs` have. Returns the inputs
    /// when there is none to take.
    pub fn share(&mut self, root: NodeId, inputs: EngineInputs) -> Result<(), EngineInputs> {
        let Some((inputs, &slot)) = self.shared.get_key_value(&inputs) else { return Err(inputs) };
        self.trees.insert(root, (slot, Arc::clone(inputs)));
        Ok(())
    }

    /// Gives the tree at `root` an engine built from `inputs`, which trees with the same
    /// inputs may share unless something in it is the tree's alone (`own`).
    pub fn insert(&mut self, root: NodeId, inputs: EngineInputs, engine: StyleEngine, own: bool) {
        let inputs = Arc::new(inputs);
        let slot = self.engines.iter().position(Option::is_none).unwrap_or_else(|| {
            self.engines.push(None);
            self.engines.len() - 1
        });
        self.engines[slot] = Some(engine);
        if !own { self.shared.insert(Arc::clone(&inputs), slot); }
        self.trees.insert(root, (slot, inputs));
    }

    /// Takes the engine from the tree at `root`; a build gives it another.
    pub fn remove(&mut self, root: &NodeId) {
        self.faces_dropped |= self.get(root).is_some_and(|e| !e.font_faces().is_empty());
        self.trees.remove(root);
    }

    /// Whether an engine with `@font-face` rules was taken from a tree since this was last asked.
    pub fn take_faces_dropped(&mut self) -> bool { std::mem::take(&mut self.faces_dropped) }

    /// Keeps the trees `keep` holds for and the engines they use.
    pub fn retain(&mut self, keep: impl Fn(&NodeId) -> bool) {
        let engines = &self.engines;
        let mut faces_dropped = false;
        self.trees.retain(|root, (slot, _)| {
            let kept = keep(root);
            faces_dropped |= !kept && engines[*slot].as_ref().is_some_and(|e| !e.font_faces().is_empty());
            kept
        });
        self.faces_dropped |= faces_dropped;
        let used: HashSet<usize> = self.trees.values().map(|&(slot, _)| slot).collect();
        self.shared.retain(|_, slot| used.contains(slot));
        for (slot, engine) in self.engines.iter_mut().enumerate() {
            if !used.contains(&slot) { *engine = None; }
        }
    }
}

#[cfg(test)]
#[path = "shadow_engines_tests.rs"]
mod tests;
