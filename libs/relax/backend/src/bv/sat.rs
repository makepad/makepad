//! Stage 3B of [`super`]: a compact CDCL SAT solver. Two watched literals per clause (each watch
//! carries a blocker literal), EVSIDS branching on an activity heap with phase saving, first-UIP
//! conflict analysis with recursive learned-clause minimization, Luby restarts (64 conflicts a
//! unit), and a learned-clause database trimmed by LBD (glue <= 2 kept for good). Every run is
//! capped by a conflict count and a deadline and fails closed to [`SatOutcome::Unknown`]; every
//! model is checked against all original clauses before it is returned. [`solve_aig`] Tseitin-
//! encodes the cone of an AIG literal; [`sweep`] (FRAIG-lite) first merges the cone's
//! simulation-equivalent nodes that small SAT checks prove equal.

use relax_base::fxhash::HashMap;
use std::time::Instant;

use super::aig::{Aig, AigNode, Lit};

/// `var << 1 | negated`
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct SatLit(pub u32);

impl SatLit {
    pub fn new(var: u32, neg: bool) -> SatLit {
        SatLit(var << 1 | neg as u32)
    }

    pub fn var(self) -> u32 {
        self.0 >> 1
    }

    pub fn is_neg(self) -> bool {
        self.0 & 1 != 0
    }

    fn idx(self) -> usize {
        self.0 as usize
    }
}

impl std::ops::Not for SatLit {
    type Output = SatLit;

    fn not(self) -> SatLit {
        SatLit(self.0 ^ 1)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SatLimits {
    pub max_conflicts: u64,
    /// Checked every 256 conflicts
    pub deadline: Option<Instant>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SatOutcome {
    /// A value per variable, satisfying every clause
    Sat(Vec<bool>),
    Unsat,
    Unknown(SatStop),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SatStop {
    Conflicts,
    Deadline,
    /// The model failed its own check (a solver bug, never trusted)
    ModelCheck,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct SatStats {
    pub conflicts: u64,
    pub decisions: u64,
    pub propagations: u64,
    pub restarts: u64,
    pub learnts_removed: u64,
}

const UNDEF: u8 = 2;
const NO_REASON: u32 = u32::MAX;
const RESTART_BASE: u64 = 64;
const VAR_DECAY: f64 = 0.95;
const CLAUSE_DECAY: f64 = 0.999;
/// Learned clauses with this glue or less are never trimmed
const KEEP_GLUE: u32 = 2;

struct Clause {
    lits: Vec<SatLit>,
    learnt: bool,
    lbd: u32,
    act: f64,
    deleted: bool,
}

#[derive(Clone, Copy)]
struct Watch {
    cref: u32,
    blocker: SatLit,
}

/// Unassigned variables by activity, most active on top
struct VarHeap {
    heap: Vec<u32>,
    pos: Vec<u32>,
}

const NOT_IN_HEAP: u32 = u32::MAX;

impl VarHeap {
    fn insert(&mut self, v: u32, act: &[f64]) {
        if self.pos[v as usize] != NOT_IN_HEAP {
            return;
        }
        self.pos[v as usize] = self.heap.len() as u32;
        self.heap.push(v);
        self.up(self.heap.len() - 1, act);
    }

    fn bumped(&mut self, v: u32, act: &[f64]) {
        let p = self.pos[v as usize];
        if p != NOT_IN_HEAP {
            self.up(p as usize, act);
        }
    }

    fn pop(&mut self, act: &[f64]) -> Option<u32> {
        let top = *self.heap.first()?;
        let last = self.heap.pop().unwrap();
        self.pos[top as usize] = NOT_IN_HEAP;
        if !self.heap.is_empty() {
            self.heap[0] = last;
            self.pos[last as usize] = 0;
            self.down(0, act);
        }
        Some(top)
    }

    fn up(&mut self, mut i: usize, act: &[f64]) {
        let v = self.heap[i];
        while i > 0 {
            let p = (i - 1) / 2;
            if act[self.heap[p] as usize] >= act[v as usize] {
                break;
            }
            self.heap[i] = self.heap[p];
            self.pos[self.heap[i] as usize] = i as u32;
            i = p;
        }
        self.heap[i] = v;
        self.pos[v as usize] = i as u32;
    }

    fn down(&mut self, mut i: usize, act: &[f64]) {
        let v = self.heap[i];
        let n = self.heap.len();
        loop {
            let l = 2 * i + 1;
            if l >= n {
                break;
            }
            let c = if l + 1 < n && act[self.heap[l + 1] as usize] > act[self.heap[l] as usize] { l + 1 } else { l };
            if act[self.heap[c] as usize] <= act[v as usize] {
                break;
            }
            self.heap[i] = self.heap[c];
            self.pos[self.heap[i] as usize] = i as u32;
            i = c;
        }
        self.heap[i] = v;
        self.pos[v as usize] = i as u32;
    }
}

pub struct Solver {
    clauses: Vec<Clause>,
    originals: Vec<Vec<SatLit>>,
    /// Per literal: the clauses watching it, visited when it becomes false
    watches: Vec<Vec<Watch>>,
    assigns: Vec<u8>,
    level: Vec<u32>,
    reason: Vec<u32>,
    trail: Vec<SatLit>,
    trail_lim: Vec<usize>,
    qhead: usize,
    activity: Vec<f64>,
    var_inc: f64,
    cla_inc: f64,
    heap: VarHeap,
    phase: Vec<bool>,
    seen: Vec<bool>,
    level_stamp: Vec<u64>,
    stamp: u64,
    stack: Vec<SatLit>,
    to_clear: Vec<SatLit>,
    ok: bool,
    num_learnts: usize,
    max_learnts: f64,
    pub stats: SatStats,
}

impl Default for Solver {
    fn default() -> Solver {
        Solver::new()
    }
}

/// Element `i` (from 1) of the Luby sequence 1 1 2 1 1 2 4 1 1 2 ...
fn luby(mut i: u64) -> u64 {
    loop {
        let k = 64 - i.leading_zeros();
        if i == (1u64 << k) - 1 {
            return 1 << (k - 1);
        }
        i -= (1 << (k - 1)) - 1;
    }
}

impl Solver {
    pub fn new() -> Solver {
        Solver {
            clauses: Vec::new(),
            originals: Vec::new(),
            watches: Vec::new(),
            assigns: Vec::new(),
            level: Vec::new(),
            reason: Vec::new(),
            trail: Vec::new(),
            trail_lim: Vec::new(),
            qhead: 0,
            activity: Vec::new(),
            var_inc: 1.0,
            cla_inc: 1.0,
            heap: VarHeap { heap: Vec::new(), pos: Vec::new() },
            phase: Vec::new(),
            seen: Vec::new(),
            level_stamp: Vec::new(),
            stamp: 0,
            stack: Vec::new(),
            to_clear: Vec::new(),
            ok: true,
            num_learnts: 0,
            max_learnts: 0.0,
            stats: SatStats::default(),
        }
    }

    pub fn num_vars(&self) -> u32 {
        self.assigns.len() as u32
    }

    pub fn new_var(&mut self) -> u32 {
        let v = self.assigns.len() as u32;
        self.assigns.push(UNDEF);
        self.level.push(0);
        self.reason.push(NO_REASON);
        self.activity.push(0.0);
        self.phase.push(false);
        self.seen.push(false);
        self.watches.push(Vec::new());
        self.watches.push(Vec::new());
        self.heap.pos.push(NOT_IN_HEAP);
        self.heap.insert(v, &self.activity);
        v
    }

    fn value(&self, l: SatLit) -> u8 {
        match self.assigns[l.var() as usize] {
            UNDEF => UNDEF,
            a => a ^ l.is_neg() as u8,
        }
    }

    fn decision_level(&self) -> u32 {
        self.trail_lim.len() as u32
    }

    /// Adds a clause before solving (its variables must exist)
    pub fn add_clause(&mut self, lits: &[SatLit]) {
        let mut c = lits.to_vec();
        c.sort_unstable();
        c.dedup();
        assert!(c.iter().all(|l| l.var() < self.num_vars()), "clause over an unknown variable");
        if c.windows(2).any(|p| p[0].var() == p[1].var()) {
            return;
        }
        self.originals.push(c.clone());
        if !self.ok {
            return;
        }
        match c.len() {
            0 => self.ok = false,
            1 => match self.value(c[0]) {
                1 => {}
                0 => self.ok = false,
                _ => self.assign(c[0], NO_REASON),
            },
            _ => {
                self.attach(c, false, 0);
            }
        }
    }

    fn attach(&mut self, lits: Vec<SatLit>, learnt: bool, lbd: u32) -> u32 {
        let cref = self.clauses.len() as u32;
        self.watches[lits[0].idx()].push(Watch { cref, blocker: lits[1] });
        self.watches[lits[1].idx()].push(Watch { cref, blocker: lits[0] });
        self.clauses.push(Clause { lits, learnt, lbd, act: 0.0, deleted: false });
        if learnt {
            self.num_learnts += 1;
        }
        cref
    }

    fn assign(&mut self, l: SatLit, reason: u32) {
        let v = l.var() as usize;
        self.assigns[v] = !l.is_neg() as u8;
        self.level[v] = self.decision_level();
        self.reason[v] = reason;
        self.trail.push(l);
    }

    /// Unit propagation; the conflicting clause, if any
    fn propagate(&mut self) -> Option<u32> {
        while self.qhead < self.trail.len() {
            let p = self.trail[self.qhead];
            self.qhead += 1;
            self.stats.propagations += 1;
            let false_lit = !p;
            let mut ws = std::mem::take(&mut self.watches[false_lit.idx()]);
            let (mut i, mut j) = (0, 0);
            let mut conflict = None;
            while i < ws.len() {
                let w = ws[i];
                i += 1;
                if self.value(w.blocker) == 1 {
                    ws[j] = w;
                    j += 1;
                    continue;
                }
                let c = w.cref as usize;
                if self.clauses[c].deleted {
                    continue;
                }
                if self.clauses[c].lits[0] == false_lit {
                    self.clauses[c].lits.swap(0, 1);
                }
                let first = self.clauses[c].lits[0];
                let nw = Watch { cref: w.cref, blocker: first };
                if first != w.blocker && self.value(first) == 1 {
                    ws[j] = nw;
                    j += 1;
                    continue;
                }
                let mut moved = false;
                for k in 2..self.clauses[c].lits.len() {
                    let l = self.clauses[c].lits[k];
                    if self.value(l) != 0 {
                        self.clauses[c].lits.swap(1, k);
                        self.watches[l.idx()].push(nw);
                        moved = true;
                        break;
                    }
                }
                if moved {
                    continue;
                }
                ws[j] = nw;
                j += 1;
                if self.value(first) == 0 {
                    conflict = Some(w.cref);
                    while i < ws.len() {
                        ws[j] = ws[i];
                        j += 1;
                        i += 1;
                    }
                } else {
                    self.assign(first, w.cref);
                }
            }
            ws.truncate(j);
            self.watches[false_lit.idx()] = ws;
            if conflict.is_some() {
                return conflict;
            }
        }
        None
    }

    fn bump_var(&mut self, v: u32) {
        let a = &mut self.activity[v as usize];
        *a += self.var_inc;
        if *a > 1e100 {
            self.activity.iter_mut().for_each(|x| *x *= 1e-100);
            self.var_inc *= 1e-100;
        }
        self.heap.bumped(v, &self.activity);
    }

    fn bump_clause(&mut self, cref: u32) {
        let c = &mut self.clauses[cref as usize];
        if !c.learnt {
            return;
        }
        c.act += self.cla_inc;
        if c.act > 1e20 {
            self.clauses.iter_mut().filter(|c| c.learnt).for_each(|c| c.act *= 1e-20);
            self.cla_inc *= 1e-20;
        }
    }

    fn abstract_level(&self, v: usize) -> u32 {
        1 << (self.level[v] & 31)
    }

    /// First-UIP learned clause (asserting literal first, a literal of the backtrack level
    /// second), the level to backtrack to, and its LBD
    fn analyze(&mut self, mut confl: u32) -> (Vec<SatLit>, u32, u32) {
        let dl = self.decision_level();
        let mut learnt = vec![SatLit(0)];
        let mut path = 0u32;
        let mut p: Option<SatLit> = None;
        let mut idx = self.trail.len();
        loop {
            self.bump_clause(confl);
            let start = p.is_some() as usize;
            for k in start..self.clauses[confl as usize].lits.len() {
                let q = self.clauses[confl as usize].lits[k];
                let v = q.var() as usize;
                if !self.seen[v] && self.level[v] > 0 {
                    self.bump_var(v as u32);
                    self.seen[v] = true;
                    if self.level[v] >= dl {
                        path += 1;
                    } else {
                        learnt.push(q);
                    }
                }
            }
            loop {
                idx -= 1;
                if self.seen[self.trail[idx].var() as usize] {
                    break;
                }
            }
            let pl = self.trail[idx];
            p = Some(pl);
            confl = self.reason[pl.var() as usize];
            self.seen[pl.var() as usize] = false;
            path -= 1;
            if path == 0 {
                break;
            }
        }
        learnt[0] = !p.unwrap();

        // drop literals the others already imply
        self.to_clear.clear();
        self.to_clear.extend_from_slice(&learnt[1..]);
        let abs = learnt[1..].iter().fold(0u32, |a, l| a | self.abstract_level(l.var() as usize));
        let mut j = 1;
        for i in 1..learnt.len() {
            let l = learnt[i];
            if self.reason[l.var() as usize] == NO_REASON || !self.redundant(l, abs) {
                learnt[j] = l;
                j += 1;
            }
        }
        learnt.truncate(j);

        let bt = if learnt.len() == 1 {
            0
        } else {
            let mut max_i = 1;
            for i in 2..learnt.len() {
                if self.level[learnt[i].var() as usize] > self.level[learnt[max_i].var() as usize] {
                    max_i = i;
                }
            }
            learnt.swap(1, max_i);
            self.level[learnt[1].var() as usize]
        };

        self.stamp += 1;
        if self.level_stamp.len() <= dl as usize {
            self.level_stamp.resize(dl as usize + 1, 0);
        }
        let mut lbd = 0;
        for l in &learnt {
            let lv = self.level[l.var() as usize] as usize;
            if self.level_stamp[lv] != self.stamp {
                self.level_stamp[lv] = self.stamp;
                lbd += 1;
            }
        }
        for k in 0..self.to_clear.len() {
            let v = self.to_clear[k].var() as usize;
            self.seen[v] = false;
        }
        (learnt, bt, lbd)
    }

    /// Whether `p` follows from the learned clause's other literals through reason clauses
    fn redundant(&mut self, p: SatLit, abs: u32) -> bool {
        self.stack.clear();
        self.stack.push(p);
        let top = self.to_clear.len();
        while let Some(q) = self.stack.pop() {
            let c = self.reason[q.var() as usize] as usize;
            for k in 1..self.clauses[c].lits.len() {
                let l = self.clauses[c].lits[k];
                let v = l.var() as usize;
                if self.seen[v] || self.level[v] == 0 {
                    continue;
                }
                if self.reason[v] != NO_REASON && self.abstract_level(v) & abs != 0 {
                    self.seen[v] = true;
                    self.stack.push(l);
                    self.to_clear.push(l);
                } else {
                    for k in top..self.to_clear.len() {
                        let v = self.to_clear[k].var() as usize;
                        self.seen[v] = false;
                    }
                    self.to_clear.truncate(top);
                    return false;
                }
            }
        }
        true
    }

    fn cancel_until(&mut self, lvl: u32) {
        if self.decision_level() <= lvl {
            return;
        }
        let start = self.trail_lim[lvl as usize];
        for k in (start..self.trail.len()).rev() {
            let l = self.trail[k];
            let v = l.var() as usize;
            self.phase[v] = !l.is_neg();
            self.assigns[v] = UNDEF;
            self.reason[v] = NO_REASON;
            self.heap.insert(v as u32, &self.activity);
        }
        self.trail.truncate(start);
        self.trail_lim.truncate(lvl as usize);
        self.qhead = start;
    }

    fn locked(&self, cref: usize) -> bool {
        let l0 = self.clauses[cref].lits[0];
        self.reason[l0.var() as usize] == cref as u32 && self.value(l0) == 1
    }

    /// Drops the worse half of the learned clauses above glue 2
    fn reduce_db(&mut self) {
        let mut cands: Vec<usize> = (0..self.clauses.len())
            .filter(|&i| {
                let c = &self.clauses[i];
                c.learnt && !c.deleted && c.lbd > KEEP_GLUE && !self.locked(i)
            })
            .collect();
        cands.sort_by(|&a, &b| {
            let (x, y) = (&self.clauses[a], &self.clauses[b]);
            y.lbd.cmp(&x.lbd).then(x.act.total_cmp(&y.act))
        });
        for &i in &cands[..cands.len() / 2] {
            let c = &mut self.clauses[i];
            c.deleted = true;
            c.lits = Vec::new();
            self.num_learnts -= 1;
            self.stats.learnts_removed += 1;
        }
        let clauses = &self.clauses;
        self.watches.iter_mut().for_each(|ws| ws.retain(|w| !clauses[w.cref as usize].deleted));
    }

    fn pick(&mut self) -> Option<SatLit> {
        while let Some(v) = self.heap.pop(&self.activity) {
            if self.assigns[v as usize] == UNDEF {
                return Some(SatLit::new(v, !self.phase[v as usize]));
            }
        }
        None
    }

    /// Searches for a model; the solver is back at level 0 afterwards, so clauses may be added
    /// and it may be asked again
    pub fn solve(&mut self, limits: &SatLimits) -> SatOutcome {
        let out = self.search(limits);
        self.cancel_until(0);
        out
    }

    fn search(&mut self, limits: &SatLimits) -> SatOutcome {
        if !self.ok {
            return SatOutcome::Unsat;
        }
        let mut luby_i = 1;
        let mut restart_at = luby(luby_i) * RESTART_BASE;
        let mut since_restart = 0u64;
        self.max_learnts = (self.clauses.len() as f64 / 3.0).max(2000.0);
        loop {
            if let Some(confl) = self.propagate() {
                self.stats.conflicts += 1;
                since_restart += 1;
                if self.trail_lim.is_empty() {
                    self.ok = false;
                    return SatOutcome::Unsat;
                }
                let (learnt, bt, lbd) = self.analyze(confl);
                self.cancel_until(bt);
                let first = learnt[0];
                if learnt.len() == 1 {
                    self.assign(first, NO_REASON);
                } else {
                    let cref = self.attach(learnt, true, lbd);
                    self.bump_clause(cref);
                    self.assign(first, cref);
                }
                self.var_inc /= VAR_DECAY;
                self.cla_inc /= CLAUSE_DECAY;
                if self.stats.conflicts >= limits.max_conflicts {
                    return SatOutcome::Unknown(SatStop::Conflicts);
                }
                if self.stats.conflicts % 256 == 0 && limits.deadline.is_some_and(|d| Instant::now() >= d) {
                    return SatOutcome::Unknown(SatStop::Deadline);
                }
            } else if since_restart >= restart_at {
                self.cancel_until(0);
                self.stats.restarts += 1;
                luby_i += 1;
                restart_at = luby(luby_i) * RESTART_BASE;
                since_restart = 0;
                if self.num_learnts as f64 >= self.max_learnts {
                    self.reduce_db();
                    self.max_learnts *= 1.1;
                }
            } else {
                let Some(lit) = self.pick() else { return self.checked_model() };
                self.stats.decisions += 1;
                self.trail_lim.push(self.trail.len());
                self.assign(lit, NO_REASON);
            }
        }
    }

    fn checked_model(&self) -> SatOutcome {
        let model: Vec<bool> = self.assigns.iter().map(|&a| a == 1).collect();
        if self.originals.iter().all(|c| c.iter().any(|l| model[l.var() as usize] != l.is_neg())) {
            SatOutcome::Sat(model)
        } else {
            SatOutcome::Unknown(SatStop::ModelCheck)
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AigVerdict {
    Unsat,
    /// A value per AIG node (nodes outside the cone are false)
    Sat(Vec<bool>),
    Unknown(SatStop),
}

/// Tseitin variables of AIG nodes, added cone by cone: `g = a & b` as `(!a | !b | g)`,
/// `(a | !g)`, `(b | !g)`
struct Tseitin {
    var_of: Vec<u32>,
    cone: Vec<u32>,
}

impl Tseitin {
    fn new() -> Tseitin {
        Tseitin { var_of: Vec::new(), cone: Vec::new() }
    }

    /// Clauses for the part of `root`'s cone not encoded yet; `root` as a solver literal
    fn encode(&mut self, aig: &Aig, s: &mut Solver, root: Lit) -> SatLit {
        if self.var_of.len() < aig.len() {
            self.var_of.resize(aig.len(), u32::MAX);
        }
        let first = self.cone.len();
        let mut stack = vec![root.node()];
        while let Some(n) = stack.pop() {
            if self.var_of[n as usize] != u32::MAX {
                continue;
            }
            self.var_of[n as usize] = s.new_var();
            self.cone.push(n);
            if let AigNode::And(a, b) = aig.node(n) {
                stack.push(a.node());
                stack.push(b.node());
            }
        }
        for k in first..self.cone.len() {
            let n = self.cone[k];
            let g = SatLit::new(self.var_of[n as usize], false);
            match aig.node(n) {
                AigNode::Const => s.add_clause(&[!g]),
                AigNode::Input(_) => {}
                AigNode::And(a, b) => {
                    let (a, b) = (self.lit(a), self.lit(b));
                    s.add_clause(&[!a, !b, g]);
                    s.add_clause(&[a, !g]);
                    s.add_clause(&[b, !g]);
                }
            }
        }
        self.lit(root)
    }

    fn lit(&self, l: Lit) -> SatLit {
        SatLit::new(self.var_of[l.node() as usize], l.is_inv())
    }

    /// Forgets every variable, for a new solver
    fn reset(&mut self) {
        for &n in &self.cone {
            self.var_of[n as usize] = u32::MAX;
        }
        self.cone.clear();
    }
}

/// Whether `root` can be true, by CDCL on the Tseitin encoding of its cone
pub fn solve_aig(aig: &Aig, root: Lit, limits: &SatLimits) -> (AigVerdict, SatStats) {
    let mut s = Solver::new();
    let mut t = Tseitin::new();
    let r = t.encode(aig, &mut s, root);
    s.add_clause(&[r]);
    let verdict = match s.solve(limits) {
        SatOutcome::Unsat => AigVerdict::Unsat,
        SatOutcome::Sat(model) => {
            let mut vals = vec![false; aig.len()];
            for &n in &t.cone {
                vals[n as usize] = model[t.var_of[n as usize] as usize];
            }
            AigVerdict::Sat(vals)
        }
        SatOutcome::Unknown(r) => AigVerdict::Unknown(r),
    };
    (verdict, s.stats)
}

/// Conflicts one candidate equivalence of [`sweep`] may take
const SWEEP_CHECK_CONFLICTS: u64 = 100;
/// Refuted candidates after which a simulation class proposes no more
const SWEEP_CLASS_REFUTED: u32 = 4;

/// An AIG rebuilt by [`sweep`]
pub struct Swept {
    pub aig: Aig,
    /// Per node of the original AIG, its literal in the new one (inputs keep their numbers;
    /// nodes outside the root's cone map to the constant)
    pub map: Vec<Lit>,
    pub root: Lit,
    /// Nodes merged into an equal earlier one
    pub merged: u32,
    pub conflicts: u64,
}

/// FRAIG-lite: rebuilds the cone of `root` in topological order and merges each node into the
/// earlier node (or constant) with the same simulation signature, up to complement, once SAT
/// proves the two equal. A merge makes the nodes above it structurally equal in turn, so two
/// computations of one value written differently (adder trees against SWAR steps, a borrow
/// chain that never borrows) collapse bottom-up in small checks instead of one large miter.
/// `sims[r][n]` is node `n`'s value in the 64 patterns of simulation round `r`. Every merge is
/// proven, so the new root is the old root's function; `root` itself is left to the caller. The
/// checks stop once they took `max_conflicts` or encoded `max_nodes` nodes.
pub fn sweep(aig: &Aig, root: Lit, sims: &[Vec<u64>], max_conflicts: u64, max_nodes: usize, deadline: Option<Instant>) -> Swept {
    let n = aig.len();
    let mut in_cone = vec![false; n];
    let mut stack = vec![root.node()];
    while let Some(v) = stack.pop() {
        if std::mem::replace(&mut in_cone[v as usize], true) {
            continue;
        }
        if let AigNode::And(a, b) = aig.node(v) {
            stack.push(a.node());
            stack.push(b.node());
        }
    }
    // no budget: the rebuild is never larger than the original
    let mut out = Aig::new(usize::MAX);
    let mut map = vec![Lit::FALSE; n];
    for v in 0..n {
        if let AigNode::Input(_) = aig.node(v as u32) {
            map[v] = out.input();
        }
    }
    // classes by signature, normalized so the first pattern is 0: the representative and the
    // candidates refuted against it
    let mut classes: HashMap<Vec<u64>, (Lit, u32)> = HashMap::default();
    classes.insert(vec![0; sims.len()], (Lit::FALSE, 0));
    let (mut merged, mut used, mut encoded) = (0, 0u64, 0usize);
    let mut t = Tseitin::new();
    for v in 0..n {
        let AigNode::And(a, b) = aig.node(v as u32) else { continue };
        if !in_cone[v] {
            continue;
        }
        let fa = map[a.node() as usize].negate_if(a.is_inv());
        let fb = map[b.node() as usize].negate_if(b.is_inv());
        let l = out.and(fa, fb);
        map[v] = l;
        let inv = sims.first().is_some_and(|w| w[v] & 1 == 1);
        let key: Vec<u64> = sims.iter().map(|w| if inv { !w[v] } else { w[v] }).collect();
        let norm = l.negate_if(inv);
        let class = classes.entry(key).or_insert((norm, 0));
        let rep = class.0;
        if rep == norm || class.1 >= SWEEP_CLASS_REFUTED || v == root.node() as usize || used >= max_conflicts || encoded >= max_nodes {
            continue;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            continue;
        }
        // satisfiable iff the two differ somewhere
        let mut s = Solver::new();
        t.reset();
        let (x, y) = (t.encode(&out, &mut s, rep), t.encode(&out, &mut s, norm));
        s.add_clause(&[x, y]);
        s.add_clause(&[!x, !y]);
        let limits = SatLimits { max_conflicts: (max_conflicts - used).min(SWEEP_CHECK_CONFLICTS), deadline };
        let r = s.solve(&limits);
        used += s.stats.conflicts;
        encoded += t.cone.len();
        match r {
            SatOutcome::Unsat => {
                map[v] = rep.negate_if(inv);
                merged += 1;
            }
            _ => class.1 += 1,
        }
    }
    let root = map[root.node() as usize].negate_if(root.is_inv());
    Swept { aig: out, map, root, merged, conflicts: used }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> SatLimits {
        SatLimits { max_conflicts: 1_000_000, deadline: None }
    }

    fn lit(v: u32, neg: bool) -> SatLit {
        SatLit::new(v, neg)
    }

    fn satisfies(model: &[bool], clauses: &[Vec<SatLit>]) -> bool {
        clauses.iter().all(|c| c.iter().any(|l| model[l.var() as usize] != l.is_neg()))
    }

    /// `pigeons` pigeons in `holes` holes, at most one per hole
    fn pigeonhole(pigeons: u32, holes: u32) -> SatOutcome {
        let mut s = Solver::new();
        let p = |i: u32, j: u32| i * holes + j;
        for _ in 0..pigeons * holes {
            s.new_var();
        }
        for i in 0..pigeons {
            let c: Vec<SatLit> = (0..holes).map(|j| lit(p(i, j), false)).collect();
            s.add_clause(&c);
        }
        for j in 0..holes {
            for a in 0..pigeons {
                for b in a + 1..pigeons {
                    s.add_clause(&[lit(p(a, j), true), lit(p(b, j), true)]);
                }
            }
        }
        s.solve(&limits())
    }

    #[test]
    fn luby_sequence() {
        let seq: Vec<u64> = (1..=15).map(luby).collect();
        assert_eq!(seq, [1, 1, 2, 1, 1, 2, 4, 1, 1, 2, 1, 1, 2, 4, 8]);
    }

    #[test]
    fn pigeonhole_unsat() {
        assert_eq!(pigeonhole(4, 3), SatOutcome::Unsat);
        assert_eq!(pigeonhole(5, 4), SatOutcome::Unsat);
        assert!(matches!(pigeonhole(4, 4), SatOutcome::Sat(_)));
    }

    #[test]
    fn random_3sat_models_satisfy_every_clause() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut sat, mut unsat) = (0, 0);
        for round in 0..40 {
            let vars = 40;
            // ratios around the 4.26 threshold: both answers turn up
            let n_clauses = vars * (35 + round % 15) / 10;
            let mut s = Solver::new();
            for _ in 0..vars {
                s.new_var();
            }
            let mut clauses = Vec::new();
            for _ in 0..n_clauses {
                let c: Vec<SatLit> = (0..3).map(|_| lit((next() % vars as u64) as u32, next() & 1 == 1)).collect();
                s.add_clause(&c);
                clauses.push(c);
            }
            match s.solve(&limits()) {
                SatOutcome::Sat(model) => {
                    assert!(satisfies(&model, &clauses), "round {} model fails a clause", round);
                    sat += 1;
                }
                SatOutcome::Unsat => unsat += 1,
                SatOutcome::Unknown(r) => panic!("round {} stopped: {:?}", round, r),
            }
        }
        assert!(sat > 0 && unsat > 0, "sat {} unsat {}", sat, unsat);
    }

    #[test]
    fn conflict_cap_fails_closed() {
        let mut s = Solver::new();
        let p = |i: u32, j: u32| i * 5 + j;
        for _ in 0..30 {
            s.new_var();
        }
        for i in 0..6 {
            let c: Vec<SatLit> = (0..5).map(|j| lit(p(i, j), false)).collect();
            s.add_clause(&c);
        }
        for j in 0..5 {
            for a in 0..6 {
                for b in a + 1..6 {
                    s.add_clause(&[lit(p(a, j), true), lit(p(b, j), true)]);
                }
            }
        }
        assert_eq!(s.solve(&SatLimits { max_conflicts: 3, deadline: None }), SatOutcome::Unknown(SatStop::Conflicts));
    }

    #[test]
    fn units_and_empty_clauses() {
        let mut s = Solver::new();
        let (a, b) = (s.new_var(), s.new_var());
        s.add_clause(&[lit(a, false)]);
        s.add_clause(&[lit(a, true), lit(b, false)]);
        assert_eq!(s.solve(&limits()), SatOutcome::Sat(vec![true, true]));
        s.add_clause(&[lit(b, true)]);
        assert_eq!(s.solve(&limits()), SatOutcome::Unsat);
        let mut t = Solver::new();
        t.add_clause(&[]);
        assert_eq!(t.solve(&limits()), SatOutcome::Unsat);
    }
}
