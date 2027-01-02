//! Which callees of a build cannot unwind, proven bottom-up over the bodies its snapshot offers.
//! A slot is an instance key within one Unit; these keys never escape to disk (cache.rs encodes
//! stable function keys). rustc_middle/src/ty/layout.rs:1236,1300 and rustc_ty_utils/src/abi.rs:601
//! attach unwinding to the callee instance/ABI. Relax additionally reads its RIR.

use relax_backend::rir::{CallRef, Callee, Func, Term};
use relax_codegen::opt;
use std::cell::{OnceCell, RefCell};
use std::sync::Arc;

type Candidate = (u32, Arc<Func>, u8);
type Build = Result<(Func, Vec<(u32, usize)>), String>;
type Optimize<'a> = dyn FnMut(&mut Func, &dyn Fn(u32) -> bool) -> Result<Vec<(u32, usize)>, String> + 'a;

// A kept call in an active frame can reach the replacement after
// an edit. That version may unwind, even without an inline guard.
fn stable_body((_, body, attrs): &Candidate) -> Option<&Arc<Func>> {
    (attrs & opt::ATTR_PATCHABLE == 0).then_some(body)
}

/// Whether a panic leaves `f`, given which callees cannot unwind. As `opt::body_may_unwind`, but
/// the pad of an invoked call counts only when that call may unwind.
fn unwinds_out(f: &Func, nounwind: &mut dyn FnMut(u32) -> bool) -> bool {
    let mut seen = vec![false; f.blocks.len()];
    let mut work = vec![0u32];
    while let Some(b) = work.pop() {
        if seen.get(b as usize).is_none_or(|&s| s) { continue; }
        seen[b as usize] = true;
        let block = f.blocks.at(b as usize);
        let mut thrown = false;
        for (k, i) in block.insts.iter().enumerate() {
            let Some(CallRef { callee, .. }) = f.ops.as_call(i) else { continue };
            let out = match callee {
                Callee::Fn(slot) => !nounwind(slot),
                other => opt::may_unwind(&f.ops, other, &|_| false),
            };
            if k + 1 == block.insts.len() && matches!(block.term, Term::Invoke(..)) { thrown = out; }
            else if out { return true; }
        }
        match block.term {
            Term::Resume => return true,
            Term::Invoke(next, pad) => {
                work.push(next);
                if thrown { work.push(pad); }
            }
            ref term => work.extend(term.succs(&f.ops)),
        }
    }
    false
}

/// A candidate asked about: a node of the call graph, in the order they were first reached.
struct Node<'a> {
    /// On Tarjan's stack: its component is not complete.
    open: bool,
    holds: bool,
    /// Its body, unless that is editable or unwinds whatever its callees do.
    body: Option<&'a Func>,
    /// While open, the callees `body` asks of; then those its answer stands on.
    on: Vec<u32>,
}

#[derive(Default)]
struct Graph<'a> {
    at: crate::fxhash::HashMap<u32, usize>,
    nodes: Vec<Node<'a>>,
    stack: Vec<usize>,
}

impl Graph<'_> {
    /// The answer of a candidate reached before; `None` for a slot without one.
    fn answer(&self, slot: u32) -> Option<bool> {
        self.at.get(&slot).map(|&at| self.nodes[at].holds)
    }

    /// Whether the callees `body` was built to stand on still cannot unwind, by the candidates'
    /// own answers. Only then does its certificate speak for a callee without a candidate.
    fn certified(&self, body: &Func) -> bool {
        certificate(body).all(|c| self.answer(c) != Some(false))
    }

    /// Whether node `at` cannot unwind, by the answers its callees have now; `on` gets those used.
    fn proves(&self, at: usize, on: &mut Vec<u32>) -> bool {
        let Node { body: Some(body), on: asks, .. } = &self.nodes[at] else { return false };
        let certified = self.certified(body);
        on.clear();
        let out = unwinds_out(body, &mut |c| {
            let holds = asks.binary_search(&c).is_ok()
                && self.answer(c).unwrap_or_else(|| certified && certificate(body).any(|x| x == c));
            if holds { on.push(c); }
            holds
        });
        // calls the certificate names may be gone from the body and still have shaped it
        if certified { on.extend(certificate(body)); }
        !out
    }
}

/// The callees `body` was built to stand on, with all that their answers stood on.
fn certificate(body: &Func) -> impl Iterator<Item = u32> + '_ {
    body.aux().nounwind_inputs.iter().filter(|x| x.1).map(|x| x.0)
}

/// The answers over one immutable snapshot, solved as they are asked. Tarjan's strongly connected
/// components, callees first; within one, the greatest fixpoint, as a pad can keep one member's
/// panic from another. A callee with an editable body may unwind, and so may one without a body
/// here, unless its caller's certificate has it (`Graph::certified`).
struct Proofs<'a> {
    candidates: &'a [Candidate],
    index: OnceCell<crate::fxhash::HashMap<u32, usize>>,
    graph: RefCell<Graph<'a>>,
}

impl<'a> Proofs<'a> {
    fn new(candidates: &'a [Candidate]) -> Self {
        Self { candidates, index: OnceCell::new(), graph: RefCell::default() }
    }

    /// The first candidate of a slot counts, whatever its attributes. A short list is searched;
    /// a longer one is indexed at the first question.
    fn find(&self, slot: u32) -> Option<&'a Candidate> {
        if self.candidates.len() <= 8 { return self.candidates.iter().find(|c| c.0 == slot); }
        let index = self.index.get_or_init(|| {
            let mut first = crate::fxhash::HashMap::default();
            for (at, c) in self.candidates.iter().enumerate() { first.entry(c.0).or_insert(at); }
            first
        });
        index.get(&slot).map(|&at| &self.candidates[at])
    }

    fn nounwind(&self, slot: u32) -> bool {
        // (no node for a slot without a candidate: `Graph::answer` tells them apart)
        if self.find(slot).is_none() { return false; }
        let g = &mut *self.graph.borrow_mut();
        self.solve(g, slot);
        g.answer(slot) == Some(true)
    }

    /// Answers the candidate `slot`, or leaves it open and returns the oldest open node it
    /// reaches (`usize::MAX`: none, it is answered).
    fn solve(&self, g: &mut Graph<'a>, slot: u32) -> usize {
        if let Some(&at) = g.at.get(&slot) {
            return if g.nodes[at].open { at } else { usize::MAX };
        }
        let me = g.nodes.len();
        // what unwinds by itself needs no answer about its callees
        let mut on = Vec::new();
        let body = self.find(slot).and_then(stable_body).map(|b| &**b)
            .filter(|b| !unwinds_out(b, &mut |c| { on.push(c); true }));
        on.sort_unstable();
        on.dedup();
        let reaches: Vec<u32> = body.map_or_else(Vec::new, |b| on.iter().copied().chain(certificate(b)).filter(|&c| self.find(c).is_some()).collect());
        g.at.insert(slot, me);
        g.nodes.push(Node { open: true, holds: body.is_some(), body, on });
        g.stack.push(me);
        let low = reaches.into_iter().fold(me, |low, c| low.min(self.solve(g, c)));
        if low < me { return low; }
        // `me` is the root of its component: the nodes from it up
        let root = g.stack.iter().rposition(|&at| at == me).unwrap();
        let component = g.stack.split_off(root);
        let mut on = Vec::new();
        loop {
            let mut changed = false;
            for &at in component.iter().rev() {
                if g.nodes[at].holds && !g.proves(at, &mut on) {
                    g.nodes[at].holds = false;
                    changed = true;
                }
            }
            if !changed { break; }
        }
        // the answers are final: what each stands on takes the place of what it asked of
        for at in component {
            on.clear();
            if g.nodes[at].holds { g.proves(at, &mut on); }
            on.sort_unstable();
            on.dedup();
            let node = &mut g.nodes[at];
            node.open = false;
            node.on = on.clone();
        }
        usize::MAX
    }

    /// `asked` with every callee its true answers stand on: the caller is built again when any of
    /// those bodies changes.
    fn inputs(self, asked: crate::fxhash::HashMap<u32, bool>) -> Vec<(u32, bool)> {
        let g = self.graph.into_inner();
        let mut inputs = asked;
        let mut work: Vec<u32> = inputs.iter().filter(|x| *x.1).map(|x| *x.0).collect();
        let mut seen: crate::fxhash::HashSet<u32> = work.iter().copied().collect();
        while let Some(slot) = work.pop() {
            inputs.insert(slot, true);
            let Some(node) = g.at.get(&slot).map(|&at| &g.nodes[at]) else { continue };
            work.extend(node.on.iter().copied().filter(|&c| seen.insert(c)));
        }
        let mut inputs: Vec<_> = inputs.into_iter().collect();
        inputs.sort_unstable();
        inputs
    }
}

/// Runs `build` with the answers of one snapshot and records those it stood on, for the build's
/// certificate. No answer outlives this call.
pub(crate) fn optimize_snapshot(mut f: Func, candidates: &[Candidate], build: &mut Optimize<'_>) -> Build {
    let proofs = Proofs::new(candidates);
    let used = RefCell::new(crate::fxhash::HashMap::default());
    let answer = |callee| *used.borrow_mut().entry(callee).or_insert_with(|| proofs.nounwind(callee));
    let inlined = build(&mut f, &answer)?;
    // The resident recorder and cross-prewarmer publish the same facts
    // about the resulting body, including surviving out-of-line calls.
    opt::body_may_unwind(&f, &answer);
    let inputs = proofs.inputs(used.into_inner());
    if let Some(a) = f.aux_for(!inputs.is_empty()) { a.nounwind_inputs = inputs; }
    Ok((f, inlined))
}

/// One build's snapshot, fixed before the build leaves the owner.
pub(crate) struct QueryCx<'a>(&'a [Candidate]);

impl<'a> QueryCx<'a> {
    pub(crate) fn new(candidates: &'a [Candidate]) -> Self { Self(candidates) }

    pub(crate) fn optimize(self, _slot: u32, f: Func, build: &mut Optimize<'_>) -> Build {
        optimize_snapshot(f, self.0, build)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(callees: &[u32]) -> Func {
        let mut f = Func::new("nounwind-test".into(), 0);
        f.block();
        for &callee in callees {
            let call = f.ops.call(Callee::Fn(callee), [], []);
            f.blocks.at_mut(0).push(call, 0);
        }
        f.blocks[0].term = Term::Ret0;
        f
    }

    /// `body(callees)` whose first call is invoked, with a pad that calls `cleanup` and resumes.
    fn invoking(callee: u32, cleanup: &[u32]) -> Func {
        let mut f = body(&[callee]);
        f.block();
        f.block();
        f.blocks[0].term = Term::Invoke(1, 2);
        f.blocks[1].term = Term::Ret0;
        for &c in cleanup {
            let call = f.ops.call(Callee::Fn(c), [], []);
            f.blocks.at_mut(2).push(call, 0);
        }
        f.blocks[2].term = Term::Resume;
        f
    }

    fn answers(candidates: &[Candidate], slots: &[u32]) -> Vec<bool> {
        let proofs = Proofs::new(candidates);
        slots.iter().map(|&s| proofs.nounwind(s)).collect()
    }

    #[test]
    fn an_answer_records_every_body_it_stands_on() {
        // 1 -> 2 -> {3, 4}, 4 -> 3; 5 -> 99 unwinds
        let mut declared = body(&[3, 7]);
        declared.aux_mut().nounwind_inputs.push((7, true));
        let candidates = [(1, Arc::new(body(&[2])), 0), (2, Arc::new(body(&[3, 4])), 0), (3, Arc::new(body(&[])), 0),
            (4, Arc::new(declared), 0), (5, Arc::new(body(&[3, 99])), 0), (6, Arc::new(body(&[])), 0)];
        let ask = |slots: &'static [u32]| optimize_snapshot(body(&[]), &candidates, &mut |_, read| {
            for &s in slots { read(s); }
            Ok(vec![])
        }).unwrap().0.aux().nounwind_inputs.clone();
        assert_eq!(ask(&[1]), [(1, true), (2, true), (3, true), (4, true), (7, true)]);
        assert_eq!(ask(&[5]), [(5, false)], "a callee that may unwind is assumed nothing of");
        assert_eq!(ask(&[6, 5]), [(5, false), (6, true)]);
    }

    /// Every member of a cycle has the cycle's answer, whichever is asked first.
    #[test]
    fn a_cycle_is_answered_as_one() {
        let graph = |third: &[u32]| [(1, Arc::new(body(&[2])), 0u8), (2, Arc::new(body(&[3, 1])), 0),
            (3, Arc::new(body(third)), 0), (4, Arc::new(body(&[4])), 0), (5, Arc::new(body(&[1, 4])), 0)];
        for order in [[1, 2, 3], [2, 3, 1], [3, 1, 2]] {
            assert_eq!(answers(&graph(&[1]), &order), [true; 3], "{order:?}");
            assert_eq!(answers(&graph(&[1, 99]), &order), [false; 3], "{order:?}");
            assert_eq!(answers(&graph(&[99, 1]), &order), [false; 3], "{order:?}");
        }
        assert_eq!(answers(&graph(&[1]), &[5, 4, 99]), [true, true, false]);
        assert_eq!(answers(&graph(&[1, 99]), &[5, 4, 99]), [false, true, false]);
        // 1 -> 2 -> {3 -> 1, 4 -> 3}: 4 joins the open cycle through 3
        let joined = |last: &[u32]| [(1, Arc::new(body(&[2])), 0u8), (2, Arc::new(body(&[3, 4])), 0),
            (3, Arc::new(body(&[1])), 0), (4, Arc::new(body(last)), 0)];
        assert_eq!(answers(&joined(&[3]), &[1, 2, 3, 4]), [true; 4]);
        assert_eq!(answers(&joined(&[3, 99]), &[1, 2, 3, 4]), [false; 4]);
    }

    /// A pad that ends the program splits a cycle's answers, which no order of asking changes.
    #[test]
    fn a_cycle_through_a_pad_is_answered_per_member() {
        let mut aborts = invoking(2, &[]);
        aborts.blocks[2].term = Term::Unreachable;
        let ring = [(1, Arc::new(aborts), 0u8), (2, Arc::new(body(&[3, 99])), 0), (3, Arc::new(body(&[1])), 0)];
        for order in [[1u32, 2, 3], [1, 3, 2], [2, 1, 3], [2, 3, 1], [3, 1, 2], [3, 2, 1]] {
            assert_eq!(answers(&ring, &order), order.map(|s| s != 2), "{order:?}");
        }
    }

    /// `body(callees)` as built with `inputs` for answers.
    fn certified(callees: &[u32], inputs: &[(u32, bool)]) -> Arc<Func> {
        let mut f = body(callees);
        f.aux_mut().nounwind_inputs = inputs.to_vec();
        Arc::new(f)
    }

    fn inputs(candidates: &[Candidate], asked: &[u32]) -> Vec<(u32, bool)> {
        let proofs = Proofs::new(candidates);
        let asked = asked.iter().map(|&s| (s, proofs.nounwind(s))).collect();
        proofs.inputs(asked)
    }

    /// 2 calls 3, which called 4 when 2 was built: whoever stands on 2 stands on 4 too.
    #[test]
    fn a_certificate_is_carried_whole() {
        let two = certified(&[3], &[(3, true), (4, true), (5, false)]);
        let want = [(2, true), (3, true), (4, true)];
        assert_eq!(inputs(&[(2, two.clone(), 0)], &[2]), want, "3 has no body here");
        assert_eq!(inputs(&[(2, two.clone(), 0), (3, certified(&[4], &[(4, true)]), 0)], &[2]), want, "3 has one");
        assert_eq!(inputs(&[(2, two.clone(), 0), (3, Arc::new(body(&[])), 0)], &[2]), want, "3 has another now");
        assert_eq!(inputs(&[(2, two, 0), (4, Arc::new(body(&[])), 0)], &[2]), want, "only 4 has a body");
    }

    /// A candidate answers for itself, whatever a certificate says of it.
    #[test]
    fn a_certificate_overrules_no_candidate() {
        let two = certified(&[3], &[(3, true), (4, true)]);
        let leaf = Arc::new(body(&[]));
        for other in [(leaf.clone(), opt::ATTR_PATCHABLE), (Arc::new(body(&[99])), 0)] {
            let three = [(2, two.clone(), 0), (3, other.0.clone(), other.1)];
            let four = [(2, two.clone(), 0), (4, other.0, other.1)];
            for asked in [[2, 3], [3, 2]] { assert_eq!(inputs(&three, &asked), [(2, false), (3, false)]); }
            // 3 without a body stood on 4, which may unwind now
            for asked in [[2, 4], [4, 2]] { assert_eq!(inputs(&four, &asked), [(2, false), (4, false)]); }
        }
    }

    /// The answers of every graph of four bodies are the greatest fixpoint's, in every order asked.
    #[test]
    fn answers_are_the_greatest_fixpoint() {
        for edges in 0u32..1 << 16 {
            // (one graph in 7, with every fourth holding a body that unwinds by itself)
            if edges % 7 != 0 { continue; }
            let calls = |v: u32| (0..4).filter(move |t| edges >> (v * 4 + t) & 1 != 0);
            let throws = if edges % 4 == 0 { 0 } else { edges % 4 };
            let candidates: Vec<Candidate> = (0..4).map(|v| {
                let mut c: Vec<u32> = calls(v).collect();
                if v == throws { c.push(99); }
                (v, Arc::new(body(&c)), 0)
            }).collect();
            let mut want = [true; 4];
            want[throws as usize] = false;
            for _ in 0..4 { for v in 0..4 { want[v as usize] &= calls(v).all(|t| want[t as usize]); } }
            for first in 0..4 {
                let proofs = Proofs::new(&candidates);
                for k in 0..4 {
                    let v = (first + k) % 4;
                    assert_eq!(proofs.nounwind(v), want[v as usize], "graph {edges:#x}, slot {v}, first {first}");
                }
            }
        }
    }

    /// An edit can put a panic into a patchable callee while its caller's frame is live.
    #[test]
    fn no_answer_crosses_an_editable_callee() {
        let leaf = Arc::new(body(&[]));
        let chain = |last: (Arc<Func>, u8)| [(1, Arc::new(body(&[2])), 0u8), (2, Arc::new(body(&[3])), 0), (3, last.0, last.1)];
        assert_eq!(answers(&chain((leaf.clone(), 0)), &[1, 2, 3]), [true; 3], "sealed, or a callee no edit reaches");
        assert_eq!(answers(&chain((leaf, opt::ATTR_PATCHABLE)), &[1, 2, 3]), [false; 3], "live");
        // a stable cycle through it is no better
        let ring = [(1, Arc::new(body(&[2])), 0u8), (2, Arc::new(body(&[1])), opt::ATTR_PATCHABLE)];
        assert_eq!(answers(&ring, &[1, 2]), [false; 2]);
    }

    /// A pad is run only when its call unwinds.
    #[test]
    fn a_pad_counts_with_its_call() {
        let candidates = |callee: &[u32]| [(1, Arc::new(invoking(2, &[99])), 0u8), (2, Arc::new(body(callee)), 0)];
        assert_eq!(answers(&candidates(&[]), &[1]), [true]);
        assert_eq!(answers(&candidates(&[99]), &[1]), [false]);
        // a pad that ends the program lets nothing out
        let mut aborts = invoking(99, &[]);
        aborts.blocks[2].term = Term::Unreachable;
        assert_eq!(answers(&[(1, Arc::new(aborts), 0)], &[1]), [true]);
    }

    #[test]
    fn the_first_body_of_a_slot_answers() {
        let first = Arc::new(body(&[]));
        let other = Arc::new(body(&[99]));
        assert_eq!(answers(&[(1, first.clone(), 0), (1, other, 0)], &[1]), [true]);
        assert_eq!(answers(&[(1, first.clone(), opt::ATTR_PATCHABLE), (1, first, 0)], &[1]), [false]);
        assert_eq!(answers(&[], &[1]), [false]);
    }

    #[test]
    fn optimizer_records_both_answers_and_preserves_cleanup() {
        use opt::ATTR_PATCHABLE;
        let f = invoking(1, &[99]);
        let leaf = Arc::new(body(&[]));
        for (candidates, known) in [
            (vec![], false),
            (vec![(1, leaf.clone(), 0)], true),
            (vec![(1, leaf, ATTR_PATCHABLE)], false),
        ] {
            let q = QueryCx::new(&candidates);
            let mut optimize = |out: &mut Func, nounwind: &dyn Fn(u32) -> bool| {
                opt::demote_invokes(out, nounwind);
                // Repeated consultation must be deduplicated.
                assert_eq!(nounwind(1), known);
                assert!(!nounwind(77));
                Ok(vec![])
            };
            let (resident, _) = q.optimize(0, f.clone(), &mut optimize).unwrap();
            let (sealed, _) = optimize_snapshot(f.clone(), &candidates, &mut optimize).unwrap();
            for out in [resident, sealed] {
                assert_eq!(matches!(out.blocks[0].term, Term::Jump(1)), known);
                assert_eq!(matches!(out.blocks[0].term, Term::Invoke(1, 2)), !known);
                assert_eq!(out.aux().nounwind_inputs, [(1, known), (77, false)]);
            }
        }
    }

    /// The first candidate of a slot answers in a searched and in an indexed snapshot alike.
    #[test]
    fn indexed_snapshot_keeps_the_first_duplicate() {
        use opt::ATTR_PATCHABLE;
        let (leaf, unwinds) = (Arc::new(body(&[])), Arc::new(body(&[99])));
        let mut candidates = vec![
            (1, leaf.clone(), 0), (1, unwinds.clone(), 0),
            (2, unwinds, 0), (2, leaf.clone(), 0),
            (3, leaf.clone(), ATTR_PATCHABLE), (3, leaf.clone(), 0),
        ];
        let expected = [(1, true), (2, false), (3, false), (77, false)];
        for filler in [0, 40] {
            candidates.extend((100..100 + filler).map(|slot| (slot, leaf.clone(), 0)));
            assert_eq!(candidates.len() > 8, filler != 0);
            let (out, _) = optimize_snapshot(body(&[]), &candidates, &mut |_, read| {
                for (slot, known) in expected { assert_eq!(read(slot), known, "slot {slot}, {} candidates", candidates.len()); }
                Ok(vec![])
            }).unwrap();
            assert_eq!(out.aux().nounwind_inputs, expected);
        }
    }

    #[test]
    fn sealed_body_records_optimizer_and_remaining_call_inputs() {
        let (out, _) = optimize_snapshot(body(&[7]), &[], &mut |_, read| {
            assert!(!read(8));
            Ok(vec![])
        }).unwrap();
        assert_eq!(out.aux().nounwind_inputs, [(7, false), (8, false)]);
    }

    #[test]
    fn unreachable_unwind_does_not_taint_body_and_resume_does() {
        let mut f = body(&[]);
        f.block();
        f.blocks[1].term = Term::Resume;
        assert_eq!(answers(&[(1, Arc::new(f.clone()), 0)], &[1]), [true]);
        f.blocks[0].term = Term::Jump(1);
        assert_eq!(answers(&[(1, Arc::new(f), 0)], &[1]), [false]);
    }
}
