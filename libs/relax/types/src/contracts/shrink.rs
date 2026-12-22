//! Loops that end because a slice gets shorter: every way back to the header leaves some slice
//! strictly shorter than it was there. A length is never negative, so the trips are finite.
use super::prove::{Flow, Proof};
use super::BodyContractSummary;
use crate::fxhash::HashSet;
use crate::mir::dominators::Dominators;
use crate::mir::{BasicBlock, Body, Local, StatementKind};
use crate::range_domain::{Cmp, Lin, VarId as V};
use crate::types::TyKind;
use std::collections::{BTreeMap, BTreeSet};

/// A block, and the returned variant when the proof keeps those apart.
pub(super) type Point = (usize, Option<i128>);

/// The blocks of the natural loop of `head`, or nothing if an edge enters it elsewhere.
fn members(dom: &Dominators, head: BasicBlock, tails: &[BasicBlock]) -> HashSet<usize> {
    let mut found = HashSet::default();
    if tails.iter().any(|&t| !dom.dominates(head, t)) { return found; }
    found.insert(head.0 as usize);
    let mut stack = tails.to_vec();
    while let Some(b) = stack.pop() {
        if found.insert(b.0 as usize) { stack.extend(dom.predecessors[b.0 as usize].iter().copied().filter(|&p| dom.is_reachable(p))); }
    }
    found
}

/// The headers of the loops shown to end. `entry` holds at every visit of a loop's header.
pub(super) fn bounded(p: &mut Proof, body: &Body, order: &[BasicBlock], rank: &[usize], entry: &BTreeMap<Point, Flow>, params: &[Lin]) -> Vec<u32> {
    let mut proven = Vec::new();
    let slices: Vec<Local> = (0..body.local_decls.len() as u32).map(Local).filter(|&x|
        matches!(*p.tcx.tys.kind(body.local_decls.ty(x)), TyKind::Ref(_, t, _) if matches!(p.tcx.tys.kind(t), TyKind::Slice(_) | TyKind::Str))
            && !p.exposed(x)).collect();
    if slices.is_empty() { return proven; }
    let mut dom = None;
    for &head in order {
        let h = head.0 as usize;
        let dom: &Dominators = dom.get_or_insert_with(|| Dominators::new(body));
        let tails: Vec<_> = dom.predecessors[h].iter().copied().filter(|&t| dom.is_reachable(t) && rank[t.0 as usize] >= rank[h]).collect();
        if tails.is_empty() { continue; }
        let inside = members(dom, head, &tails);
        // (a slice no trip hands to the next measures nothing)
        let moved: Vec<Local> = slices.iter().copied().filter(|&x| p.used_from(h, x) && inside.iter().any(|&b| body.basic_blocks[b].statements.iter().any(|s|
            matches!(&s.kind, StatementKind::Assign(dst, _) if dst.is_local() && dst.local == x)))).collect();
        if moved.is_empty() { continue; }
        // each trip starts from any state the header can have, with the lengths there remembered
        let before: Vec<V> = moved.iter().map(|_| p.fresh()).collect();
        let rooted = p.rooted.len();
        p.rooted.extend(&before);
        let mut states: BTreeMap<Point, Flow> = BTreeMap::new();
        for (&(b, tag), s) in entry.range((h, None)..).take_while(|((b, _), _)| *b == h) {
            let mut s = s.clone();
            for (&x, &old) in moved.iter().zip(&before) { s.ranges.assign_copy(old, V(x.0)); }
            states.insert((b, tag), s);
        }
        let mut pending: BTreeSet<(usize, Option<i128>)> = states.keys().map(|&(_, tag)| (rank[h], tag)).collect();
        // the slices each point leaves shorter on its edges back to the header
        let mut shorter: BTreeMap<Point, Vec<bool>> = BTreeMap::new();
        while let Some((r, tag)) = pending.pop_first() {
            let i = order[r].0 as usize;
            let state = states[&(i, tag)].clone();
            let mut all = vec![true; moved.len()];
            for (j, mut edge) in p.transfer(i, state, params, &mut BodyContractSummary::default()) {
                if edge.ranges.is_bottom() || !inside.contains(&j) { continue; }
                if j == h {
                    for ((ok, &x), &old) in all.iter_mut().zip(&moved).zip(&before) { *ok &= edge.proves((Lin::var(V(x.0)), Cmp::Lt, Lin::var(old))); }
                    continue;
                }
                p.enter(&mut edge, j);
                let key = p.key(&edge);
                let changed = match states.get_mut(&(j, key)) {
                    Some(old) => old.merge(&edge, rank[j] <= r),
                    None => { states.insert((j, key), edge); true }
                };
                if changed { pending.insert((rank[j], key)); }
            }
            shorter.insert((i, tag), all);
            // the states only lose facts from here on: what one way back fails to show stays unshown
            if (0..moved.len()).all(|k| shorter.values().any(|all| !all[k])) { break; }
        }
        p.rooted.truncate(rooted);
        if (0..moved.len()).any(|k| shorter.values().all(|all| all[k])) { proven.push(head.0); }
    }
    proven
}
