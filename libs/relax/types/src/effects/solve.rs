use super::*;
use EffectBits as E;
use crate::borrowck::body::CheckedBody;
use crate::diag::{Diagnostic, Suggestion};
use crate::fxhash::{HashMap, HashSet};
use crate::program::DefKind;
use crate::scc::Sccs;
use crate::tcx::Tcx;
use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Effects {
    bits: E,
    open: E,
    min: Option<u8>,
    max: Option<u8>,
    unranked: bool,
}

impl Effects {
    fn join(&mut self, other: Self) {
        self.bits |= other.bits;
        self.open |= other.open;
        self.min = self.min.into_iter().chain(other.min).min();
        self.max = self.max.max(other.max);
        self.unranked |= other.unranked;
    }

    fn allowed(mut self, allow: E) -> Self {
        self.bits &= !allow;
        self.open &= if allow.contains(E::INDIRECT_OPEN) { E::NONE } else { !allow };
        if allow.contains(E::LOCK) { self.unranked = false; }
        self
    }
}

struct Frame {
    owner: DefId,
    name: String,
    index: usize,
    contract: EffectContract,
    local: Effects,
    unresolved: Option<Site>,
    edges: Vec<Edge>,
}

#[derive(Clone, Copy)]
struct Edge {
    to: usize,
    rel: u32,
    held: Option<u8>,
}

type Summaries = HashMap<DefId, Arc<BodyEffectSummary>>;

/// One hop of a violation's call path: a fn (or `{closure}`) and where in it the path goes on --
/// its call of the next hop, or the effect's own site at the last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectHop {
    pub name: String,
    pub file: String,
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViolationKind {
    /// E9001: the contract forbids an effect the fn reaches
    Forbidden,
    /// E9001: an indirect call with no guarantee against a forbidden effect
    IndirectOpen,
    /// E9002: `irq_context` reaches an undeclared lock or one above its ceiling
    LockCeiling,
    /// E9002: a call while holding a rank reaches a lower or equal one
    LockOrder,
}

impl ViolationKind {
    /// The stable tag (JSON `kind`).
    pub fn code(self) -> &'static str {
        match self {
            Self::Forbidden => "forbidden",
            Self::IndirectOpen => "indirect_open",
            Self::LockCeiling => "lock_ceiling",
            Self::LockOrder => "lock_order",
        }
    }

    pub fn error(self) -> &'static str {
        match self {
            Self::Forbidden | Self::IndirectOpen => "E9001",
            Self::LockCeiling | Self::LockOrder => "E9002",
        }
    }
}

/// An effect contract violation and the shortest call path that reaches it. Its `Display` is the
/// diagnostic `verify` reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectViolation {
    /// the fn whose contract breaks (`LockOrder`: the fn holding the rank)
    pub owner: DefId,
    pub fn_name: String,
    /// where it is reported: the fn's start (`LockOrder`: its call that reaches the lower rank)
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub kind: ViolationKind,
    /// the owner's contract directive (`no_alloc`, `rt_audio`, ..), if it has one
    pub contract: Option<&'static str>,
    /// the forbidden effects, comma separated (`Forbidden`, `IndirectOpen`)
    pub forbidden: String,
    /// the ceiling (`LockCeiling`) or the rank held (`LockOrder`)
    pub rank: Option<u8>,
    /// the path from the owner (`LockOrder`: from the callee) to the effect
    pub witness: Vec<EffectHop>,
    /// the effect site at the path's end (`Vec::push`), when its last fn has one
    pub site: Option<String>,
    /// the lock rank the path's last fn declares
    pub site_rank: Option<u8>,
    pub help: &'static str,
}

impl EffectViolation {
    /// `a -> b -> Vec::push (rank n) [file:line:col -> ..]`
    fn path(&self) -> String {
        let mut chain: Vec<&str> = self.witness.iter().map(|h| h.name.as_str()).collect();
        chain.extend(self.site.as_deref());
        let rank = self.site_rank.map_or(String::new(), |n| format!(" (rank {n})"));
        let sites: Vec<String> = self.witness.iter().map(|h| format!("{}:{}:{}", h.file, h.line, h.col)).collect();
        format!("{}{rank} [{}]", chain.join(" -> "), sites.join(" -> "))
    }

    fn message(&self) -> String {
        let path = self.path();
        match self.kind {
            ViolationKind::Forbidden => format!("{} forbids `{}`: fn {path}", self.contract.unwrap_or("effect contract"), self.forbidden),
            ViolationKind::IndirectOpen => format!("indirect_open: no guarantee against {}: fn {path}", self.forbidden),
            ViolationKind::LockCeiling => format!("irq_context requires a declared lock rank at most {}: fn {path}", self.rank.unwrap_or(0)),
            ViolationKind::LockOrder => format!("lock order inversion while holding rank {}: fn {} -> {path}", self.rank.unwrap_or(0), self.fn_name),
        }
    }

    /// Keep the one-line chain in the summary for text consumers. JSON clients
    /// also get a navigable source location for each individual hop.
    pub fn diagnostic(&self, prog: &Program) -> Diagnostic {
        let mut d = Diagnostic::new("effects", &self.file, self.line, self.col, self.message());
        d.code = self.kind.error().into();
        d.item = Some(prog.def_path(self.owner));
        for (i, hop) in self.witness.iter().enumerate() {
            let at = format!("{}:{}:{} in {}", hop.file, hop.line, hop.col, hop.name);
            if let Some(next) = self.witness.get(i + 1) {
                d.notes.push(format!("call {}: {at} -> {}", i + 1, next.name));
            } else if let Some(site) = &self.site {
                d.notes.push(format!("root: {at} -> {site}"));
            } else if let Some(rank) = self.site_rank {
                d.notes.push(format!("root: {at} acquires rank {rank}"));
            }
        }
        d.suggestion = Some(Suggestion { message: self.help.into(), replacement: None });
        d
    }
}

impl std::fmt::Display for EffectViolation {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}:{}:{}: {}: {} -- help: {}", self.file, self.line, self.col, self.kind.error(), self.message(), self.help)
    }
}

/// Makes the summaries of the fns it is given, in their order.
type Summarize<'a> = &'a mut dyn FnMut(&[DefId], &(dyn Fn(DefId) -> Arc<BodyEffectSummary> + Sync)) -> Vec<Arc<BodyEffectSummary>>;

/// Verify all roots, including unmodified callers of changed bodies. The check
/// supplies fresh and replayed records. Reload enters with candidate type checks.
/// The diagnostics: `verify_structured`'s violations in words.
pub fn verify(prog: &Program, tcx: &Tcx, crates: &[bool], summaries: Summaries) -> Vec<String> {
    verify_structured(prog, tcx, crates, summaries).iter().map(|v| v.to_string()).collect()
}

/// The violations `verify` reports, sorted and deduplicated by their diagnostic.
pub fn verify_structured(prog: &Program, tcx: &Tcx, crates: &[bool], summaries: Summaries) -> Vec<EffectViolation> {
    verify_with(prog, tcx, crates, summaries, &Demand::of(prog), &mut |defs, make| defs.iter().map(|&d| make(d)).collect())
}

/// `verify_structured` for a caller that knows the program's `demand` and has workers for the
/// summaries `summaries` lacks (`summarize`).
pub fn verify_with(prog: &Program, tcx: &Tcx, crates: &[bool], mut summaries: Summaries, demand: &Demand, summarize: Summarize) -> Vec<EffectViolation> {
    let own = |d: DefId| crates.get(prog.def(d).krate as usize) == Some(&true) && CheckedBody::item(prog, d).is_some();
    let mut roots: Vec<DefId> = demand.roots.iter().copied().filter(|&d| own(d)).collect();
    // A caller need not carry a directive to invert two ranked acquisitions, but it holds the
    // first across a call of its own: only those bodies' callees are searched.
    if !demand.ranked.is_empty() {
        // (where every body is asked, one without a summary was replayed from before that)
        let unknown: Vec<DefId> = demand.rank_callers(prog).iter().copied()
            .filter(|d| summaries.get(d).is_none_or(|s| demand.every && s.is_unasked()) && own(*d)).collect();
        let made = summarize(&unknown, &|d| Arc::new(demand::own_summary(prog, tcx, demand, d)));
        summaries.extend(unknown.into_iter().zip(made));
        // Visibility only filters missing summaries. A supplied summary can hold a rank
        // acquired indirectly. Keep all such roots in the original definition order.
        let start = roots.len();
        roots.extend(summaries.iter().filter_map(|(&d, s)| {
            (s.holds_rank() && (d.0 as usize) < prog.defs.len() && matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn)
                && prog.is_live_def(d) && own(d)).then_some(d)
        }));
        roots[start..].sort_unstable();
    }
    verify_from(prog, tcx, crates, roots, summaries, summarize)
}

/// The violations of fn `d`'s own contract (makepad inspect `remarks`): `verify_structured`'s
/// search from `d` alone, through what it calls. None for a fn without one.
pub fn verify_fn(prog: &Program, tcx: &Tcx, d: DefId) -> Vec<EffectViolation> {
    let c = contract(prog, d);
    if (c.forbid.is_empty() && c.lock_ceiling.is_none()) || CheckedBody::item(prog, d).is_none() {
        return Vec::new();
    }
    let mut crates = vec![false; prog.crates.len()];
    crates[prog.def(d).krate as usize] = true;
    let mut v = verify_from(prog, tcx, &crates, vec![d], Summaries::default(), &mut |defs, make| defs.iter().map(|&d| make(d)).collect());
    v.retain(|x| x.owner == d);
    v
}

/// The violations reachable from `roots` (reported for fns of `crates`).
fn verify_from(prog: &Program, tcx: &Tcx, crates: &[bool], roots: Vec<DefId>, mut summaries: Summaries, summarize: Summarize) -> Vec<EffectViolation> {
    let mut ids = HashMap::default();
    let mut frames = Vec::new();
    // Breadth first, a level at a time: the level's missing summaries are made together, and
    // its frames are numbered in the order one queue would reach them.
    let mut level = roots;
    while !level.is_empty() {
        let mut met = HashSet::default();
        level.retain(|d| !ids.contains_key(d) && met.insert(*d));
        let missing: Vec<DefId> = level.iter().copied().filter(|d| summaries.get(d).is_none_or(|s| s.is_unasked())).collect();
        let made = summarize(&missing, &|d| Arc::new(demand::summary_of(prog, tcx, d)));
        summaries.extend(missing.into_iter().zip(made));
        let mut next = Vec::new();
        for d in level {
            let c = contract(prog, d);
            ids.insert(d, frames.len());
            for (index, node) in summaries[&d].0.iter().enumerate() {
                let own = if index == 0 { c.clone() } else { EffectContract::default() };
                let rank = own.lock_rank;
                let mut local = Effects { min: rank, max: rank, ..Default::default() };
                if rank.is_some() { local.bits |= E::LOCK; }
                for site in &node.sites {
                    local.bits |= site.bits;
                    local.open |= site.open;
                    local.unranked |= site.bits.contains(E::LOCK) && rank.is_none();
                }
                for call in &node.calls {
                    for target in std::iter::once(call.target).chain(call.args.iter().map(|x| x.1)) {
                        if let Target::Item(to) = target {
                            if !ids.contains_key(&to) && (CheckedBody::item(prog, to).is_some() || contract(prog, to).lock_rank.is_some()) {
                                next.push(to);
                            }
                        }
                    }
                }
                let name = if node.drop_glue { "{drop glue}".into() }
                    else if index != 0 { "{closure}".into() }
                    else if let Some(ty) = summary::receiver(prog, tcx, d) { format!("{ty}::{}", prog.name(d)) }
                    else { prog.name(d).to_string() };
                frames.push(Frame { owner: d, name, index, contract: own, local, unresolved: None, edges: Vec::new() });
            }
        }
        level = next;
    }
    if frames.is_empty() { return Vec::new(); }
    let node = |i: usize| &summaries[&frames[i].owner].0[frames[i].index];
    let mut edges = vec![Vec::new(); frames.len()];
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Slot { Invoke(u32), Drop(u32), Compare(u32) }
    let mut unresolved = vec![None; frames.len()];
    let mut params = vec![HashSet::default(); frames.len()];
    let mut users = vec![Vec::new(); frames.len()];
    // A closure and its owner share their type parameters. Only a reachable
    // invocation (direct or passed to a helper) activates the closure's uses.
    let mut captures = vec![Vec::new(); frames.len()];
    let mut work = VecDeque::new();
    // Generic forwarding propagates the callee's *used* slots only. A function
    // accepting but never calling F contributes no edge to its caller's closure.
    for i in 0..frames.len() {
        for &(p, _) in &node(i).drop_params {
            if params[i].insert(Slot::Drop(p)) { work.push_back((i, Slot::Drop(p))); }
        }
        for call in &node(i).calls {
            match call.target {
                Target::Scalar => unreachable!("scalar is a type substitution"),
                Target::Compare(p) => if params[i].insert(Slot::Compare(p)) { work.push_back((i, Slot::Compare(p))); },
                Target::Param(p) => if params[i].insert(Slot::Invoke(p)) { work.push_back((i, Slot::Invoke(p))); },
                Target::Closure(n) => {
                    let to = ids[&frames[i].owner] + n as usize;
                    edges[i].push(Edge { to, rel: call.rel, held: call.held });
                    captures[to].push(i);
                }
                Target::Item(d) => if let Some(&j) = ids.get(&d) {
                    edges[i].push(Edge { to: j, rel: call.rel, held: call.held });
                    users[j].push((i, call));
                },
            }
        }
    }
    while let Some((j, slot)) = work.pop_front() {
        for &i in &captures[j] {
            if params[i].insert(slot) { work.push_back((i, slot)); }
        }
        for &(i, call) in &users[j] {
            if let Slot::Compare(p) = slot {
                match call.args.iter().find(|arg| arg.0 == p).map(|arg| arg.1) {
                    Some(Target::Scalar) => {}
                    Some(Target::Param(q)) => {
                        if params[i].insert(Slot::Compare(q)) { work.push_back((i, Slot::Compare(q))); }
                    }
                    _ => { unresolved[i].get_or_insert(call.rel); }
                }
                continue;
            }
            let Slot::Invoke(param) = slot else {
                for &(p, n) in &call.drop_args {
                    if slot != Slot::Drop(p) { continue; }
                    let to = ids[&frames[i].owner] + n as usize;
                    edges[i].push(Edge { to, rel: call.rel, held: call.held });
                    // The substitution may itself contain T (e.g. [T] in
                    // drop_in_place), so pass these obligations on to our callers.
                    for &(q, _) in &node(to).drop_params {
                        if params[i].insert(Slot::Drop(q)) { work.push_back((i, Slot::Drop(q))); }
                    }
                }
                continue;
            };
            for &(_, arg) in call.args.iter().filter(|(p, _)| *p == param) {
                let to = match arg {
                    Target::Scalar | Target::Compare(_) => None,
                    Target::Item(d) => ids.get(&d).copied(),
                    Target::Closure(n) => {
                        let to = ids[&frames[i].owner] + n as usize;
                        captures[to].push(i);
                        for captured in params[to].clone() {
                            if params[i].insert(captured) { work.push_back((i, captured)); }
                        }
                        Some(to)
                    }
                    Target::Param(p) => {
                        if params[i].insert(Slot::Invoke(p)) { work.push_back((i, Slot::Invoke(p))); }
                        None
                    }
                };
                if let Some(to) = to { edges[i].push(Edge { to, rel: call.rel, held: call.held }); }
            }
        }
    }
    for (i, (f, e)) in frames.iter_mut().zip(edges).enumerate() {
        f.edges = e;
        // A generic contract must stand on its own, even if every visible
        // caller happens to pass a scalar.
        if !f.contract.forbid.is_empty() && params[i].iter().any(|slot| matches!(slot, Slot::Compare(_))) {
            unresolved[i].get_or_insert(0);
        }
        if let Some(rel) = unresolved[i] {
            f.local.open |= E::ALL;
            f.local.bits |= E::INDIRECT_OPEN;
            f.unresolved = Some(Site { bits: E::INDIRECT_OPEN, open: E::ALL, rel, name: "unresolved ordering implementation".into() });
        } else if !f.contract.forbid.is_empty() && params[i].iter().any(|slot| {
            // Callbacks are effect-polymorphic. Check their captured values'
            // drops with the invocation at each concrete substitution.
            matches!(slot, Slot::Drop(p) if !params[i].contains(&Slot::Invoke(*p)))
        }) {
            let rel = summaries[&f.owner].0[f.index].drop_params.first().map_or(0, |p| p.1);
            f.local.open |= E::ALL;
            f.local.bits |= E::INDIRECT_OPEN;
            f.unresolved = Some(Site { bits: E::INDIRECT_OPEN, open: E::ALL, rel, name: "unconstrained generic destructor".into() });
        }
    }
    let effects = solve(&frames);
    diagnostics(prog, crates, &summaries, &frames, &effects)
}

/// Sccs numbers successors first. Only cycles need iteration. A contract's
/// exceptions are applied at its own boundary on every trip around a cycle.
fn solve(frames: &[Frame]) -> Vec<Effects> {
    let graph: Vec<Vec<usize>> = frames.iter().map(|f| f.edges.iter().map(|e| e.to).collect()).collect();
    let sccs = Sccs::new(&graph);
    let mut members = vec![Vec::new(); sccs.num_sccs()];
    for i in 0..frames.len() { members[sccs.scc(i)].push(i); }
    let mut result = vec![Effects::default(); frames.len()];
    for group in members {
        loop {
            let mut changed = false;
            for &i in &group {
                let mut out = frames[i].local;
                for &j in &graph[i] { out.join(result[j]); }
                out = out.allowed(frames[i].contract.allow);
                if out != result[i] { result[i] = out; changed = true; }
            }
            if !changed || group.len() == 1 { break; }
        }
    }
    result
}

/// (file, line, column) of `rel` bytes into `d`'s item.
fn location(prog: &Program, d: DefId, rel: u32) -> (String, u32, u32) {
    place(prog, d, start(prog, d).saturating_add(rel))
}

fn place(prog: &Program, d: DefId, pos: u32) -> (String, u32, u32) {
    let file = prog.def(d).file as usize;
    let (line, col) = prog.files[file].error_line_col(pos);
    (prog.file_paths[file].to_string(), line as u32, col as u32)
}

fn bit_names(mut bits: E) -> String {
    let mut names = Vec::new();
    while !bits.is_empty() {
        names.push(E(1 << bits.0.trailing_zeros()).name());
        bits.0 &= bits.0 - 1;
    }
    names.join(", ")
}

pub fn audit(prog: &Program, crates: &[bool]) -> Vec<String> {
    let mut lines: Vec<_> = audit_diagnostics(prog, crates).into_iter().map(|d|
        format!("{}:{}:{}: {}: {}", d.file, d.line, d.col, d.item.as_deref().unwrap_or_default(), d.message)).collect();
    lines.sort();
    lines
}

pub fn audit_diagnostics(prog: &Program, crates: &[bool]) -> Vec<Diagnostic> {
    let mut notes = Vec::new();
    for i in 0..prog.defs.len() {
        let d = DefId(i as u32);
        let def = prog.def(d);
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::Impl | DefKind::Mod | DefKind::ForeignFn)
            || crates.get(def.krate as usize) != Some(&true) || !prog.is_live_def(d) { continue; }
        for (pos, bits, reason) in crate::item_hints::allow_sites(prog, d) {
            let (file, line, col) = place(prog, d, pos);
            let mut note = Diagnostic::new("effects", file, line, col, "");
            note.code = "allow_effect".into();
            note.severity = crate::diag::Severity::Note;
            note.message = format!("allow_effect({}, reason = {reason:?})", bit_names(bits));
            note.item = Some(prog.def_path(d));
            notes.push(note);
        }
    }
    notes.sort_by(|a, b| (&a.file, a.line, a.col).cmp(&(&b.file, b.line, b.col)));
    notes
}

#[derive(Clone, Copy)]
enum Violation {
    Bit(E),
    Open(E),
    Held(u8),
    Ceiling(u8),
}

impl Violation {
    fn reaches(self, e: Effects) -> bool {
        match self {
            Self::Bit(bit) => e.bits.contains(bit),
            Self::Open(bit) => e.open.contains(bit),
            Self::Held(held) => e.min.is_some_and(|rank| rank <= held),
            Self::Ceiling(max) => e.unranked || e.max.is_some_and(|rank| rank > max),
        }
    }
}

/// A violation's path: (hops, the effect site's name, the last fn's lock rank).
type Witness = (Vec<EffectHop>, Option<String>, Option<u8>);

/// Search only for a failing bit, following paths where it survives exceptions.
/// The first local source is the shortest call chain, including inside an SCC.
fn witness(prog: &Program, summaries: &Summaries, frames: &[Frame], effects: &[Effects], root: usize, why: Violation) -> Witness {
    let mut queue = VecDeque::from([root]);
    let mut prev = HashMap::default();
    prev.insert(root, (root, 0));
    while let Some(i) = queue.pop_front() {
        let f = &frames[i];
        if why.reaches(f.local) {
            let site = summaries[&f.owner].0[f.index].sites.iter().chain(f.unresolved.iter()).find(|s| why.reaches(Effects {
                bits: s.bits, open: s.open, unranked: s.bits.contains(E::LOCK) && f.contract.lock_rank.is_none(), ..Default::default()
            }));
            let mut hops = Vec::new();
            let mut at = i;
            let mut rel = site.map_or(0, |s| s.rel);
            loop {
                let frame = &frames[at];
                let (file, line, col) = location(prog, frame.owner, rel);
                hops.push(EffectHop { name: frame.name.clone(), file, line, col });
                if at == root { break; }
                (at, rel) = prev[&at];
            }
            hops.reverse();
            return (hops, site.map(|s| s.name.clone()), f.contract.lock_rank);
        }
        for edge in &f.edges {
            if why.reaches(effects[edge.to]) && !prev.contains_key(&edge.to) {
                prev.insert(edge.to, (i, edge.rel));
                queue.push_back(edge.to);
            }
        }
    }
    unreachable!("an inferred violation has a source")
}

fn remedy(bit: E) -> &'static str {
    match bit {
        E::ALLOC => "reserve storage before entering this path",
        E::DEALLOC => "transfer ownership to a caller that can release the value",
        E::LOCK | E::BLOCKING_WAIT => "use a nonblocking handoff to a worker",
        E::UNBOUNDED_LOOP => "use a finite iterator or a decreasing retry budget",
        E::PANIC => "handle failure explicitly or prove the operation in bounds",
        E::GLOBAL_MUT | E::CLOCK_ENV => "pass the input explicitly",
        _ => "perform I/O outside the checked path",
    }
}

fn diagnostics(prog: &Program, crates: &[bool], summaries: &Summaries, frames: &[Frame], effects: &[Effects]) -> Vec<EffectViolation> {
    let mut errors = Vec::new();
    for (i, f) in frames.iter().enumerate() {
        if crates.get(prog.def(f.owner).krate as usize) != Some(&true) { continue; }
        let report = |rel: u32, kind: ViolationKind, forbidden: String, rank: Option<u8>, (witness, site, site_rank): Witness, help: &'static str| {
            let (file, line, col) = location(prog, f.owner, rel);
            let fn_name = prog.name(f.owner).to_string();
            EffectViolation { owner: f.owner, fn_name, file, line, col, kind, contract: f.contract.directive(), forbidden, rank, witness, site, site_rank, help }
        };
        let mut bad = effects[i].bits & f.contract.forbid;
        while !bad.is_empty() {
            let bit = E(1 << bad.0.trailing_zeros());
            bad.0 &= bad.0 - 1;
            let path = witness(prog, summaries, frames, effects, i, Violation::Bit(bit));
            errors.push(report(0, ViolationKind::Forbidden, bit.name().to_string(), None, path, remedy(bit)));
        }
        let open = effects[i].open & f.contract.forbid;
        if !open.is_empty() {
            let path = witness(prog, summaries, frames, effects, i, Violation::Open(E(1 << open.0.trailing_zeros())));
            let help = match path.1.as_deref() {
                Some("unconstrained generic destructor") => "return ownership to the caller or require Copy",
                Some("unresolved ordering implementation") => "use a concrete primitive comparison or audit the comparator",
                _ => "annotate the trait method or audit the call with allow_effect",
            };
            errors.push(report(0, ViolationKind::IndirectOpen, bit_names(open), None, path, help));
        }
        if let Some(max) = f.contract.lock_ceiling {
            let why = Violation::Ceiling(max);
            if why.reaches(effects[i]) {
                let path = witness(prog, summaries, frames, effects, i, why);
                errors.push(report(0, ViolationKind::LockCeiling, String::new(), Some(max), path, "declare the acquisition rank or move the lock outside interrupt context"));
            }
        }
        for edge in &f.edges {
            let Some(held) = edge.held else { continue };
            let why = Violation::Held(held);
            if !why.reaches(effects[edge.to]) { continue; }
            let path = witness(prog, summaries, frames, effects, edge.to, why);
            errors.push(report(edge.rel, ViolationKind::LockOrder, String::new(), Some(held), path, "acquire in strictly increasing order"));
        }
    }
    // (in the order and with the duplicates of their diagnostics)
    let mut keyed: Vec<(String, EffectViolation)> = errors.into_iter().map(|v| (v.to_string(), v)).collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.dedup_by(|a, b| a.0 == b.0);
    keyed.into_iter().map(|x| x.1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysroot_helpers_and_drop_substitutions() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            #[relax::no_panic]
            pub fn split(xs: &[u8], n: usize) { let _ = xs.split_at(n); }
            #[relax::no_panic]
            pub fn subrange(xs: &[u8], n: usize) -> &[u8] { &xs[..n] }
            #[relax::no_panic]
            pub fn copy(dst: &mut [u8], src: &[u8]) { dst.copy_from_slice(src); }
            #[relax::no_alloc]
            pub fn stable(xs: &mut [i32]) { xs.sort(); }
            #[relax::no_alloc]
            pub fn unstable(xs: &mut [i32]) { xs.sort_unstable(); }
            #[derive(PartialEq, Eq)]
            pub struct Logged(i32);
            impl PartialOrd for Logged {
                fn partial_cmp(&self, rhs: &Self) -> Option<core::cmp::Ordering> {
                    let _entry = Box::new(self.0);
                    self.0.partial_cmp(&rhs.0)
                }
            }
            impl Ord for Logged {
                fn cmp(&self, rhs: &Self) -> core::cmp::Ordering { self.0.cmp(&rhs.0) }
            }
            #[relax::no_alloc]
            pub fn custom(xs: &mut [Logged]) { xs.sort_unstable(); }
            #[relax::no_alloc]
            pub fn mapped(xs: &[i32]) -> i32 { xs.iter().map(|x| *x).sum() }
            #[relax::no_alloc]
            pub fn growing(xs: &[i32], out: &mut Vec<i32>) -> i32 {
                xs.iter().map(|x| { out.push(*x); *x }).sum()
            }
            #[relax::no_panic]
            pub fn overflow(xs: &[i32]) -> i32 { xs.iter().sum() }
            #[relax::no_alloc]
            pub fn text() -> String { String::from("x") }
            fn reset<T>(v: &mut Vec<T>) { v.clear(); }
            fn forward<T>(t: T) -> T { t }
            #[relax::no_alloc]
            pub fn moved(s: String) -> String { forward(s) }
            #[relax::no_alloc]
            pub fn direct(v: &mut Vec<String>) { v.clear(); }
            #[relax::no_panic]
            pub fn generic_drop<T>(_x: T) {}
            pub struct Explodes;
            impl Drop for Explodes { fn drop(&mut self) { panic!() } }
            #[relax::no_panic]
            pub fn clear_bombs(v: &mut Vec<Explodes>) { reset(v); }
            #[relax::no_alloc]
            pub fn generic<T>(v: &mut Vec<T>) { v.clear(); }
            #[relax::no_alloc]
            pub fn owned(v: &mut Vec<String>) { reset(v); }
            #[relax::no_alloc]
            pub fn plain(v: &mut Vec<f32>) { reset(v); }
            #[relax::effect(lock)]
            fn acquire() {}
            #[relax::no_lock]
            pub fn locked() { acquire(); }
            #[relax::no_lock]
            pub fn once(v: &std::sync::OnceLock<u32>) { v.get_or_init(|| 1); }
        "#, 2021, "sysroot_effects");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let violations = verify_structured(&prog, &tcx, &crates, Default::default());
        let errors: Vec<_> = violations.iter().map(ToString::to_string).collect();
        for (name, bit) in [("split", "panic"), ("clear_bombs", "panic"), ("subrange", "panic"), ("copy", "panic"), ("stable", "alloc"),
            ("growing", "alloc"), ("overflow", "panic"), ("text", "alloc"), ("owned", "dealloc"), ("direct", "dealloc"), ("locked", "lock"), ("once", "lock")] {
            assert!(violations.iter().any(|v| v.fn_name == name && v.kind == ViolationKind::Forbidden && v.forbidden == bit),
                "missing {name} {bit}: {errors:#?}");
        }
        assert!(violations.iter().any(|v| v.fn_name == "generic_drop" && v.kind == ViolationKind::IndirectOpen), "{errors:#?}");
        assert!(violations.iter().any(|v| v.fn_name == "generic" && v.kind == ViolationKind::IndirectOpen), "{errors:#?}");
        assert!(violations.iter().any(|v| v.fn_name == "custom" && v.forbidden.contains("alloc")), "{errors:#?}");
        assert!(!violations.iter().any(|v| matches!(v.fn_name.as_str(), "plain" | "moved" | "unstable" | "mapped")), "{errors:#?}");
    }

    /// A body no directive asks about has no summary of its own, and a check that supplies those
    /// reports what a search that makes every summary reports.
    #[test]
    fn unasked_bodies_change_no_violation() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            pub struct Guard;
            impl Drop for Guard { fn drop(&mut self) {} }
            pub struct Table;
            impl Table {
                #[relax::lock_rank(1)] fn low(&self) -> Guard { Guard }
                #[relax::lock_rank(8)] fn high(&self) -> Guard { Guard }
            }
            fn middle(t: &Table) { inner(t); }
            fn inner(t: &Table) { let _g = t.low(); }
            pub fn inverted(t: &Table) { let _g = t.high(); middle(t); }
            pub fn by_path(t: &Table) { let _g = Table::high(t); middle(t); }
            pub fn in_closure(t: &Table) { let f = || { let _g = t.high(); middle(t); }; f(); }
            pub fn by_value(t: &Table) { let f = Table::high; let _g = f(t); middle(t); }
            pub fn plain(t: &Table) { middle(t); }
            pub fn alone(x: u32) -> u32 { x + 1 }
            #[relax::no_panic] pub fn proves(x: u32) -> u32 { alone(x) }
            mod other { pub fn far(xs: &[u32]) -> u32 { xs[0] } }
        "#, 2021, "unasked");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let demand = Demand::of(&prog);
        assert!(demand.stands(&prog));
        let (mut all, mut asked, mut unasked) = (Summaries::default(), Summaries::default(), Vec::new());
        for owner in crate::borrowck::body::owners(&prog).filter(|o| prog.def(o.owner).krate == user) {
            let d = owner.owner;
            let body = tcx.typeck_unstored(&prog, d);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            let full = summarize(&prog, &tcx, &body);
            assert!(demand.asks(&body) || !full.holds_rank(), "an unasked body holds no rank: {}", prog.name(d));
            if !demand.asks(&body) { unasked.push(prog.name(d)); }
            asked.insert(d, Arc::new(if demand.asks(&body) { full.clone() } else { BodyEffectSummary::unasked() }));
            all.insert(d, Arc::new(full));
        }
        unasked.sort();
        assert_eq!(unasked, ["alone", "drop", "far", "middle", "plain"]);
        let whole = verify_structured(&prog, &tcx, &crates, all);
        let mut names: Vec<_> = whole.iter().map(|v| v.fn_name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["by_path", "by_value", "in_closure", "inverted", "proves"], "{whole:#?}");
        assert_eq!(verify_structured(&prog, &tcx, &crates, asked.clone()), whole, "the check's summaries");
        assert_eq!(verify_structured(&prog, &tcx, &crates, Summaries::default()), whole, "no summaries");
        // the summaries made on workers change nothing either
        let made = verify_with(&prog, &tcx, &crates, asked, &demand, &mut |defs, make| crate::lint::par_each(defs, |&d| make(d)));
        assert_eq!(made, whole, "summaries made in parallel");
    }

    #[test]
    fn replayed_rank_holders_are_roots_even_outside_the_acquisition_scope() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            mod locks {
                #[relax::lock_rank(1)] fn low() {}
                pub fn helper() { low(); }
            }
            pub fn caller() { locks::helper(); }
        "#, 2021, "rank_scopes");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let demand = Demand::of(&prog);
        let callers: Vec<_> = demand.rank_callers(&prog).iter().copied()
            .filter(|&d| prog.def(d).krate == user).map(|d| prog.name(d)).collect();
        assert_eq!(callers, ["low", "helper"]);
        let caller = crate::borrowck::body::owners(&prog).find(|o| prog.def(o.owner).krate == user && prog.name(o.owner) == "caller").unwrap().owner;
        let mut summary = summarize(&prog, &tcx, &tcx.typeck_unstored(&prog, caller));
        summary.0[0].calls[0].held = Some(8);
        let mut replay = Summaries::default();
        replay.insert(caller, Arc::new(summary));
        let errors = verify_with(&prog, &tcx, &crates, replay.clone(), &demand, &mut |defs, make| {
            defs.iter().map(|&d| {
                let summary = make(d);
                replay.insert(d, summary.clone());
                summary
            }).collect()
        });
        assert_eq!(errors.len(), 1);
        assert_eq!((errors[0].owner, errors[0].kind, errors[0].site_rank), (caller, ViolationKind::LockOrder, Some(1)));
        assert_eq!(verify_with(&prog, &tcx, &crates, replay, &demand, &mut |defs, _| {
            assert!(defs.is_empty());
            Vec::new()
        }), errors);
    }

    /// `verify`'s diagnostics are the structured violations in words, one for one, and each
    /// violation names its call path hop by hop.
    #[test]
    fn verify_structured_is_what_verify_reports() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            pub struct Guard;
            impl Drop for Guard { fn drop(&mut self) {} }
            #[makepad::lock_rank(0)] fn low() -> Guard { Guard }
            #[makepad::lock_rank(8)] fn high() -> Guard { Guard }
            fn inner() { let _lo = low(); }
            pub fn inverted() { let _hi = high(); inner(); }
            #[makepad::irq_context]
            pub fn too_high() { let _hi = high(); }
            #[makepad::bounded_loop]
            pub fn outer() { middle(); }
            fn middle() { spin(); }
            fn spin() { loop {} }
        "#, 2021, "effects_structured");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let structured = verify_structured(&prog, &tcx, &crates, Default::default());
        let text: Vec<String> = structured.iter().map(|v| v.to_string()).collect();
        assert_eq!(verify(&prog, &tcx, &crates, Default::default()), text);
        fn of<'a>(v: &'a [EffectViolation], kind: ViolationKind, name: &str) -> &'a EffectViolation {
            v.iter().find(|x| x.kind == kind && x.fn_name == name).unwrap_or_else(|| panic!("no {kind:?} of {name}: {v:#?}"))
        }
        fn hops(v: &EffectViolation) -> Vec<&str> {
            v.witness.iter().map(|h| h.name.as_str()).collect()
        }
        let unbounded = of(&structured, ViolationKind::Forbidden, "outer");
        assert_eq!(hops(unbounded), ["outer", "middle", "spin"], "{text:#?}");
        assert!(unbounded.site.is_some() && unbounded.witness.iter().all(|h| h.line > 0 && h.file == unbounded.file), "{unbounded:#?}");
        let d = unbounded.diagnostic(&prog);
        assert_eq!(d.code, "E9001");
        assert_eq!(d.item.as_deref(), Some("effects_structured::outer"));
        assert_eq!(d.notes.len(), 3);
        assert!(d.notes[0].contains("outer -> middle") && d.notes[2].contains("unproven loop"));
        assert!(d.suggestion.is_some());
        let own: Vec<EffectViolation> = structured.iter().filter(|v| v.owner == unbounded.owner).cloned().collect();
        assert_eq!(verify_fn(&prog, &tcx, unbounded.owner), own, "the search from one fn finds its own violations");
        let order = of(&structured, ViolationKind::LockOrder, "inverted");
        assert_eq!(order.diagnostic(&prog).code, "E9002");
        assert_eq!((order.rank, hops(order), order.site_rank), (Some(8), vec!["inner", "low"], Some(0)), "{text:#?}");
        let ceiling = of(&structured, ViolationKind::LockCeiling, "too_high");
        assert_eq!((hops(ceiling), ceiling.site_rank), (vec!["too_high", "high"], Some(8)), "{text:#?}");
    }
}
