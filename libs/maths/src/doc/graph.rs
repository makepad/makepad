//! What each block uses and defines, and the order that follows from it.

use super::{BlockId, Document};
use crate::expr::SymId;
use crate::splash::lower;
use std::collections::{HashMap, HashSet, VecDeque};

/// Definitions that contradict each other. The blocks concerned have no value until the text is mended.
#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    /// Several blocks define one name.
    Duplicate { name: SymId, blocks: Vec<BlockId> },
    /// Each block uses what the next defines, and the last what the first does.
    Cycle { blocks: Vec<BlockId> },
}

/// The blocks of a document by what they use. The order of the text does not matter to it.
#[derive(Clone, Debug, Default)]
pub struct Graph {
    /// The blocks that define each name, in the order of the text.
    definers: HashMap<SymId, Vec<BlockId>>,
    uses: HashMap<BlockId, Vec<SymId>>,
    order: Vec<BlockId>,
    problems: Vec<Problem>,
}

impl Graph {
    pub fn new(document: &Document) -> Graph {
        let mut g = Graph::default();
        for (_, b) in document.blocks() {
            if let Some(name) = b.defines() {
                g.definers.entry(name).or_default().push(b.id);
            }
        }
        // With all definitions known, a defined `u` holds no units anywhere in the text.
        let units = !g.definers.contains_key(&SymId::new("u"));
        for (_, b) in document.blocks() {
            let texts = b.formulas().into_iter().filter_map(|f| f.syntax.as_ref().ok());
            let free = texts.filter_map(|s| lower(&s.source, units).ok()).flat_map(|l| l.free);
            let mut uses: Vec<SymId> = free.map(|f| SymId::new(&f.name)).filter(|n| g.definers.contains_key(n)).collect();
            uses.sort_by_key(|n| n.name());
            uses.dedup();
            g.uses.insert(b.id, uses);
        }
        let mut names: Vec<_> = g.definers.iter().filter(|d| d.1.len() > 1).collect();
        names.sort_by_key(|d| d.0.name());
        g.problems = names.into_iter().map(|(name, blocks)| Problem::Duplicate { name: *name, blocks: blocks.clone() }).collect();
        g.sort(document);
        g
    }

    /// The blocks whose definitions `id` uses.
    pub fn sources(&self, id: BlockId) -> Vec<BlockId> {
        self.uses(id).iter().flat_map(|n| self.definers.get(n).into_iter().flatten()).copied().collect()
    }

    /// The names defined in the document that `id` uses.
    pub fn uses(&self, id: BlockId) -> &[SymId] {
        self.uses.get(&id).map_or(&[], |u| u)
    }

    /// The blocks that define a name: more than one is a [`Problem`].
    pub fn definers(&self, name: SymId) -> &[BlockId] {
        self.definers.get(&name).map_or(&[], |d| d)
    }

    /// Every block that depends on `id`, directly or not, in the order of evaluation.
    pub fn dependents(&self, id: BlockId) -> Vec<BlockId> {
        let mut dirty = HashSet::from([id]);
        // In this order the sources come first, but for the blocks of a cycle.
        loop {
            let known = dirty.len();
            for b in &self.order {
                if !dirty.contains(b) && self.sources(*b).iter().any(|s| dirty.contains(s)) {
                    dirty.insert(*b);
                }
            }
            if dirty.len() == known {
                break;
            }
        }
        self.order.iter().copied().filter(|b| *b != id && dirty.contains(b)).collect()
    }

    /// All blocks, each after those it uses; independent ones in the order of the text, and those of cycles last.
    pub fn order(&self) -> &[BlockId] {
        &self.order
    }

    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }

    /// The problem a block is part of.
    pub fn problem(&self, id: BlockId) -> Option<&Problem> {
        self.problems.iter().find(|p| match p {
            Problem::Duplicate { blocks, .. } | Problem::Cycle { blocks } => blocks.contains(&id),
        })
    }

    /// Kahn's algorithm. What it leaves over is on a cycle or behind one.
    fn sort(&mut self, document: &Document) {
        let ids: Vec<BlockId> = document.blocks().map(|b| b.1.id).collect();
        let place: HashMap<BlockId, usize> = ids.iter().enumerate().map(|(i, b)| (*b, i)).collect();
        let sources: Vec<Vec<usize>> = ids.iter().map(|b| {
            let mut s: Vec<usize> = self.sources(*b).iter().map(|s| place[s]).collect();
            s.sort_unstable();
            s.dedup();
            s
        }).collect();
        let mut users = vec![Vec::new(); ids.len()];
        let mut waiting: Vec<usize> = sources.iter().map(Vec::len).collect();
        for (i, s) in sources.iter().enumerate() {
            s.iter().for_each(|s| users[*s].push(i));
        }
        let mut ready: std::collections::BTreeSet<usize> = (0..ids.len()).filter(|i| waiting[*i] == 0).collect();
        let mut done = vec![false; ids.len()];
        while let Some(i) = ready.pop_first() {
            done[i] = true;
            self.order.push(ids[i]);
            for u in &users[i] {
                waiting[*u] -= 1;
                if waiting[*u] == 0 {
                    ready.insert(*u);
                }
            }
        }
        let mut told = vec![false; ids.len()];
        for i in (0..ids.len()).filter(|i| !done[*i]) {
            self.order.push(ids[i]);
            if told[i] {
                continue;
            }
            // The shortest way from the block through its sources back to itself.
            let mut from: HashMap<usize, usize> = HashMap::new();
            let mut queue = VecDeque::from([i]);
            while let Some(b) = queue.pop_front() {
                for s in sources[b].iter().filter(|s| !done[**s]) {
                    if !from.contains_key(s) {
                        from.insert(*s, b);
                        queue.push_back(*s);
                    }
                }
                if from.contains_key(&i) {
                    break;
                }
            }
            if !from.contains_key(&i) {
                continue;
            }
            let (mut cycle, mut b) = (vec![ids[i]], from[&i]);
            told[i] = true;
            while b != i {
                cycle.push(ids[b]);
                told[b] = true;
                b = from[&b];
            }
            cycle[1..].reverse();
            self.problems.push(Problem::Cycle { blocks: cycle });
        }
    }
}
