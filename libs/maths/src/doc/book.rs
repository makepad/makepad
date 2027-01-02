//! The values of a document's blocks, kept up to date.

use super::{Block, BlockId, BlockKind, Document, Formula, Graph, Problem, Step};
use crate::cas::simplify::{check_claim, check_sides, check_step, Assumptions, Side, Verdict};
use crate::error::{MathsError, Result};
use crate::expr::{Condition, EvalResult, Evidence, Expr, Registry, SymId};
use crate::splash::{Runtime, Stop};
use crate::syntax::{comparison, SyntaxKind};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What a block shows besides its text.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// A heading.
    Nothing,
    /// A definition's or a formula's value; a function shows its body.
    Value(EvalResult),
    /// The formulas inside prose, in order.
    Values(Vec<Result<EvalResult>>),
    /// A verdict for each line of a claim; `None` for the first line of a derivation, which claims nothing.
    Claims(Vec<Result<Option<Verdict>>>),
    /// The text does not parse, or its evaluation failed.
    Failed(MathsError),
    /// The definitions contradict each other.
    Contradiction(Problem),
    /// Something it uses has no value: the block at fault.
    Blocked(BlockId),
}

impl Outcome {
    /// Whether what depends on this block can go on.
    fn has_value(&self) -> bool {
        !matches!(self, Outcome::Failed(_) | Outcome::Contradiction(_) | Outcome::Blocked(_))
    }
}

/// What an outcome was computed from. Equal inputs give an equal outcome.
#[derive(Clone, PartialEq)]
struct Inputs {
    formulas: Vec<Result<Arc<str>>>,
    problem: Option<Problem>,
    sources: Vec<(SymId, Vec<(BlockId, u64)>)>,
}

struct Entry {
    /// `None` after a cancelled evaluation, which the next update tries again, and for a block to revisit.
    inputs: Option<Inputs>,
    outcome: Outcome,
    /// Changes when the outcome does.
    version: u64,
}

/// A document with its values. There is no other state: the same text gives the same values however it came about.
///
/// It holds a Splash VM, so it stays on the thread that made it; [`Book::stop_handle`] ends its work from another one.
pub struct Book {
    document: Document,
    graph: Graph,
    runtime: Runtime,
    entries: HashMap<BlockId, Entry>,
    /// The names that have a definition in `runtime`.
    installed: HashSet<SymId>,
    version: u64,
    evaluations: u64,
}

/// The name of a block's texts in the VM.
fn key(id: BlockId) -> String {
    format!("block {}", id.0)
}

impl Book {
    pub fn new(document: Document) -> Book {
        Self::with_registry(document, Registry::standard())
    }

    pub fn with_registry(document: Document, registry: Arc<Registry>) -> Book {
        Self::with_runtime(document, Runtime::with_registry(registry))
    }

    /// The book of a document in a runtime of the host's: with a [`Stop`] it has already, or names of its own.
    pub fn with_runtime(document: Document, runtime: Runtime) -> Book {
        let mut book = Book {
            graph: Graph::default(),
            runtime,
            entries: HashMap::new(),
            installed: HashSet::new(),
            version: 0,
            evaluations: 0,
            document: document.clone(),
        };
        book.update(document);
        book
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    pub fn outcome(&self, id: BlockId) -> Option<&Outcome> {
        self.entries.get(&id).map(|e| &e.outcome)
    }

    /// The VM with the definitions, to evaluate something beside the document ([`Runtime::eval`]) or to set its limits.
    pub fn runtime(&mut self) -> &mut Runtime {
        &mut self.runtime
    }

    /// What ends an update from another thread.
    pub fn stop_handle(&self) -> Stop {
        self.runtime.stop_handle()
    }

    /// How many blocks were evaluated since the book was opened.
    pub fn evaluations(&self) -> u64 {
        self.evaluations
    }

    /// Has the next update evaluate these blocks again though nothing they read changed: what computes them did.
    pub fn revisit(&mut self, blocks: impl IntoIterator<Item = BlockId>) {
        for id in blocks {
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.inputs = None;
            }
        }
    }

    /// Moves on to another revision, or back to an earlier one. Only blocks whose text or sources changed are evaluated
    /// again, and nothing beyond a block whose value stays the same. Answers which outcomes are new.
    pub fn update(&mut self, document: Document) -> Vec<BlockId> {
        self.graph = Graph::new(&document);
        self.document = document;
        let mut old = std::mem::take(&mut self.entries);
        let blocks: HashMap<BlockId, Arc<Block>> = self.document.blocks().map(|(_, b)| (b.id, b.clone())).collect();
        let gone: Vec<SymId> = self.installed.iter().copied().filter(|n| self.graph.definers(*n).is_empty()).collect();
        for name in gone {
            self.runtime.clear(name.name());
            self.installed.remove(&name);
        }
        let mut changed = Vec::new();
        for id in self.graph.order().to_vec() {
            let block = &blocks[&id];
            let inputs = Inputs {
                formulas: block.formulas().iter().map(|f| text(f)).collect(),
                problem: self.graph.problem(id).cloned(),
                sources: self.graph.uses(id).iter().map(|n| (*n, self.graph.definers(*n).iter().map(|d| (*d, self.entries.get(d).map_or(0, |e| e.version))).collect())).collect(),
            };
            let before = match old.remove(&id) {
                Some(entry) if entry.inputs.as_ref() == Some(&inputs) => {
                    self.entries.insert(id, entry);
                    continue;
                }
                before => before,
            };
            self.evaluations += 1;
            let outcome = self.evaluate(id, block, &inputs);
            let same = before.as_ref().is_some_and(|e| e.outcome == outcome);
            if !same {
                changed.push(id);
            }
            // A function reads the names in it when it is called: its formula stays the same while its values change.
            let settled = match &outcome {
                Outcome::Value(v) => v.expr.args_of("Function").is_none() || inputs.sources.is_empty() && before.as_ref().is_some_and(|e| e.inputs.as_ref() == Some(&inputs)),
                _ => true,
            };
            let version = match &before {
                Some(e) if same && settled => e.version,
                _ => {
                    self.version += 1;
                    self.version
                }
            };
            let inputs = Some(inputs).filter(|_| outcome != Outcome::Failed(MathsError::Cancelled));
            self.entries.insert(id, Entry { inputs, outcome, version });
        }
        old.keys().for_each(|id| self.runtime.forget(&key(*id)));
        changed
    }

    fn evaluate(&mut self, id: BlockId, block: &Block, inputs: &Inputs) -> Outcome {
        let own = block.defines();
        if let Some(name) = own {
            // Its own earlier value is no input.
            self.runtime.clear(name.name());
            self.installed.insert(name);
        }
        if let Some(problem) = &inputs.problem {
            return Outcome::Contradiction(problem.clone());
        }
        let blocked = self.graph.sources(id).into_iter().find(|s| self.entries.get(s).is_none_or(|e| !e.outcome.has_value()));
        if let Some(by) = blocked {
            // The first cause, not the last link.
            return Outcome::Blocked(if let Some(Outcome::Blocked(first)) = self.outcome(by) { *first } else { by });
        }
        let key = key(id);
        match &block.kind {
            BlockKind::Heading { .. } => Outcome::Nothing,
            BlockKind::Prose { .. } => {
                let formulas = inputs.formulas.iter().enumerate();
                Outcome::Values(formulas.map(|(i, f)| f.clone().and_then(|f| self.runtime.eval(&format!("{key}.{i}"), &f))).collect())
            }
            BlockKind::Claim(steps) => Outcome::Claims(self.claims(&key, steps)),
            BlockKind::Definition(s) => match text(&s.formula).and_then(|f| self.runtime.run_as(&key, &f)) {
                Ok(value) => Outcome::Value(value),
                Err(error) => Outcome::Failed(error),
            },
            BlockKind::Equation(f) => match text(f).and_then(|f| self.runtime.eval(&key, &f)) {
                Ok(value) => Outcome::Value(value),
                Err(error) => Outcome::Failed(error),
            },
        }
    }

    fn claims(&mut self, key: &str, steps: &[Step]) -> Vec<Result<Option<Verdict>>> {
        let sliders: Vec<SymId> = self.document.blocks().filter(|b| b.1.control().is_some()).filter_map(|b| b.1.defines()).collect();
        (0..steps.len()).map(|i| {
            let step = &steps[i];
            step.formula.syntax.as_ref().map_err(Clone::clone)?;
            if step.continues {
                let above = text(&steps[i - 1].formula)?;
                let own = text(&step.formula)?;
                return self.check(&sliders, &mut |r| {
                    let (a, b) = (r.eval(key, &above)?.into(), r.eval(key, &own)?.into());
                    check_step(r.env_mut(), &a, &b)
                }).map(Some);
            }
            if steps.get(i + 1).is_some_and(|s| s.continues) {
                return Ok(None);
            }
            self.check(&sliders, &mut |r| check(r, key, step)).map(Some)
        }).collect()
    }

    /// Checks a claim for every value of the sliders, or if that fails for their present ones.
    fn check(&mut self, sliders: &[SymId], claim: &mut dyn FnMut(&mut Runtime) -> Result<Verdict>) -> Result<Verdict> {
        let always = self.runtime.with_free(sliders, |r| claim(r));
        let settled = |v: &Verdict| matches!(v.evidence, Evidence::Proved | Evidence::Enclosed);
        if sliders.is_empty() || always.as_ref().is_ok_and(settled) || always.as_ref().is_err_and(MathsError::is_stop) {
            return always;
        }
        match claim(&mut self.runtime) {
            Ok(mut now) if settled(&now) => {
                for s in sliders {
                    if let Some(value) = self.runtime.number(s.name()) {
                        now.conditions.push(Condition::Note(format!("{} = {value}", s.name()).into()));
                    }
                }
                Ok(now)
            }
            _ => always,
        }
    }
}

/// A formula's text, if it parses.
fn text(f: &Formula) -> Result<Arc<str>> {
    f.syntax.as_ref().map(|s| s.source.clone()).map_err(Clone::clone)
}

/// Checks one statement. Each side is evaluated by itself: compared by the VM the whole may be just `true`.
fn check(r: &mut Runtime, key: &str, step: &Step) -> Result<Verdict> {
    let assumptions = match &step.given {
        Some(given) => Assumptions::new(&r.eval(key, &text(given)?)?.expr),
        None => Assumptions::default(),
    };
    let syntax = step.formula.syntax.as_ref().map_err(Clone::clone)?;
    let SyntaxKind::Compare(ops) = &syntax.root.kind else {
        return match r.eval(key, &syntax.source)?.expr {
            Expr::Bool(holds) => Ok(Verdict::settled(holds)),
            claim => check_claim(r.env_mut(), &claim, &assumptions),
        };
    };
    let sides: Vec<Side> = syntax.root.children.iter().map(|n| r.eval(key, syntax.text(n)).map(Side::from)).collect::<Result<_>>()?;
    let mut all = Verdict::new(Evidence::Proved);
    for (op, pair) in ops.iter().zip(sides.windows(2)) {
        let one = check_sides(r.env_mut(), comparison(op), pair, &assumptions)?;
        if one.evidence != Evidence::Proved {
            return Ok(one);
        }
        all.conditions.extend(one.conditions);
    }
    Ok(all)
}
