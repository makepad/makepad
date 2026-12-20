//! The closure is much larger than the emitted module. Keep call and address
//! edges in memory and unpack instructions only for an inline or final emission.
use super::{incremental, address_taken, packed::Wire, optimize_body, OptObjective, Unit};
use relax_backend::{rir::{Callee, Func, Inst, Term}, wasm};
use relax_codegen::opt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

pub(super) fn limits() -> opt::InlineLimits {
    opt::InlineLimits {
        budget: usize::MAX / 4, leaf_insts: 8, leaf_blocks: 2, hint_insts: 0,
        chain_insts: 0, chain_single_insts: 0, always_insts: 800, free_any: false,
        ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false,
        lto: true, xcrate: opt::XCratePolicy::disabled(),
    }
}

fn forward(f: &Func) -> Option<u32> {
    let [b] = &f.blocks[..] else { return None };
    let [Inst::Call(Callee::Fn(next), args, results)] = &b.insts[..] else { return None };
    let Term::Ret(ret) = &b.term else { return None };
    (!f.naked && f.cabi.is_none() && f.slots.is_empty() && args == &f.params
        && results == ret && !f.guard_call(0, 0)).then_some(*next)
}

// Both prices matter: a caller may disappear in a later round.
#[derive(Clone, Copy, Hash)]
pub(super) struct Prices {
    regular: bool,
    always: bool,
    loop_free: bool,
    small: bool,
    forward: bool,
}

pub(super) fn prices(id: u32, f: &Func) -> Prices {
    let lim = limits();
    let eligible = |attr| opt::inline_rule(f, id, f.params.len(), f.rets.len(), attr, &lim).is_some();
    let size = opt::inst_count(f);
    let regular = eligible(0);
    let always = regular || eligible(opt::ATTR_ALWAYS);
    let loop_free = size <= lim.always_insts && (f.blocks.len() == 1 && matches!(f.blocks[0].term, Term::Ret(_))
        || relax_backend::regalloc::loop_depths(f, &relax_backend::regalloc::reachable(f)).iter().all(|d| *d == 0));
    Prices { regular, always, loop_free, small: size <= 120, forward: forward(f).is_some() }
}

pub(super) struct Node {
    pub(super) bytes: Box<[u8]>,
    open: OnceLock<Box<Func>>,
    calls: Vec<(u32, bool)>,
    taken: Vec<u32>,
    price: Prices,
    has_sret_calls: bool,
}

impl Node {
    pub(super) fn pack(id: u32, f: &Func) -> Self {
        let mut bytes = Vec::new();
        f.put(&mut bytes);
        let calls = f.blocks.iter().flat_map(|b| &b.insts).filter_map(|i| match i {
            Inst::Call(Callee::Fn(c), ..) => Some((*c, true)),
            Inst::Call(Callee::CFn(c, _), ..) => Some((*c, false)),
            _ => None,
        }).collect();
        Self { bytes: bytes.into_boxed_slice(), open: OnceLock::new(), calls, taken: Vec::new(),
            price: prices(id, f), has_sret_calls: !f.sret_callees.is_empty() }
    }

    pub(super) fn body(&self) -> &Func {
        self.open.get_or_init(|| Box::new(Func::get(&mut &*self.bytes).expect("packed Wasm RIR")))
    }

    fn unpack(self) -> Box<Func> {
        if let Some(f) = self.open.into_inner() { f }
        else { Box::new(Func::get(&mut &*self.bytes).expect("packed Wasm RIR")) }
    }

    fn eligible(&self, attr: u8) -> bool {
        if attr == 0 { self.price.regular } else { self.price.always }
    }
}

#[derive(Default)]
pub(super) struct Graph {
    pub(super) nodes: Vec<Option<Node>>,
    pub(super) order: Vec<u32>,
}

impl Graph {
    pub(super) fn insert(&mut self, u: &Unit, id: u32, f: &Func, mut node: Node) {
        address_taken(u, [f], &mut node.taken, &mut HashSet::new());
        if self.nodes.len() <= id as usize { self.nodes.resize_with(u.fns.len(), || None); }
        self.nodes[id as usize] = Some(node);
        self.order.push(id);
    }

    pub(super) fn bytes(&self) -> usize {
        self.nodes.iter().flatten().map(|n| n.bytes.len()).sum()
    }

    pub(super) fn finish(self, workers: usize) -> (Vec<u32>, BTreeMap<u32, Box<Func>>) {
        let mut nodes = self.nodes;
        let mut bodies: Vec<_> = self.order.iter().map(|&id| (id, nodes[id as usize].take(), None)).collect();
        drop(nodes);
        wasm::parallel_mut(&mut bodies, workers, |_, (_, node, dest)| {
            *dest = Some(node.take().unwrap().unpack());
        });
        (self.order, bodies.into_iter().map(|(id, _, f)| (id, f.unwrap())).collect())
    }

    fn retain_live(&mut self, roots: &[u32]) {
        let mut live = vec![false; self.nodes.len()];
        let mut work = roots.to_vec();
        while let Some(id) = work.pop() {
            if std::mem::replace(&mut live[id as usize], true) { continue; }
            let n = self.nodes[id as usize].as_ref().unwrap();
            work.extend(n.calls.iter().map(|e| e.0));
            work.extend_from_slice(&n.taken);
        }
        self.order.retain(|&id| {
            if live[id as usize] { return true; }
            self.nodes[id as usize] = None;
            false
        });
    }

    pub(super) fn collapse(&mut self, preserve: impl Fn(u32) -> bool) -> HashMap<u32, u32> {
        let mut edges = HashMap::new();
        for &id in &self.order {
            let node = self.nodes[id as usize].as_ref().unwrap();
            if !node.price.forward || preserve(id) { continue; }
            let next = node.calls[0].0;
            if id == next { continue; }
            let f = node.body();
            let g = self.nodes[next as usize].as_ref().unwrap().body();
            if g.cabi.is_none() && f.rets == g.rets && f.sret.is_some() == g.sret.is_some()
                && f.params.iter().map(|p| f.vregs[p.0 as usize]).eq(g.params.iter().map(|p| g.vregs[p.0 as usize])) {
                edges.insert(id, next);
            }
        }
        let dest = wasm::resolve_forwarders(edges);
        if dest.is_empty() { return dest; }
        for &id in &self.order {
            let node = self.nodes[id as usize].as_mut().unwrap();
            let mut changed = false;
            for (to, direct) in &mut node.calls {
                if !*direct { continue; }
                if let Some(&next) = dest.get(to) { *to = next; changed = true; }
            }
            if !changed && !node.has_sret_calls { continue; }
            let mut f = node.open.take().unwrap_or_else(|| Box::new(Func::get(&mut &*node.bytes).unwrap()));
            if !changed && !f.sret_callees.iter().any(|c| dest.contains_key(c)) { continue; }
            redirect(&mut f, &dest);
            let mut bytes = Vec::new();
            f.put(&mut bytes);
            node.bytes = bytes.into_boxed_slice();
            node.price = prices(id, &f);
        }
        dest
    }

    // Follow direct calls in discovery order. Back edges to active ancestors
    // have depth zero. Calls at the same level see the same frozen inputs.
    fn levels(&self) -> Vec<Vec<u32>> {
        let mut levels = Vec::new();
        let mut depth = vec![None; self.nodes.len()];
        let mut stack = Vec::new();
        let calls = |id: u32| self.nodes[id as usize].as_ref().unwrap().calls.iter().rev()
            .filter_map(move |&(c, direct)| (direct && c != id).then_some(c));
        for &root in &self.order {
            if depth[root as usize].is_some() { continue; }
            depth[root as usize] = Some(0);
            stack.push((root, calls(root), 0usize));
            while let Some((id, todo, level)) = stack.last_mut() {
                if let Some(c) = todo.next() {
                    if let Some(d) = depth[c as usize] { *level = (*level).max(d); }
                    else {
                        depth[c as usize] = Some(0);
                        stack.push((c, calls(c), 0));
                    }
                } else {
                    if levels.len() == *level { levels.push(Vec::new()); }
                    levels[*level].push(*id);
                    depth[*id as usize] = Some(*level + 1);
                    let d = *level + 1;
                    stack.pop();
                    if let Some((_, _, parent)) = stack.last_mut() { *parent = (*parent).max(d); }
                }
            }
        }
        levels
    }

    pub(super) fn inline(&mut self, u: &Unit, roots: &[u32], workers: usize, mut cache: Option<&mut incremental::Cache>, phase: impl Fn(&str)) {
        let never: Vec<_> = (0..self.nodes.len()).map(|i| super::super::inline_never(u, i as u32)).collect();
        let options = &u.prog.session.options;
        let reader = super::super::ro_reader(u);
        let lim = limits();
        for _ in 0..6 {
            let dest = self.collapse(|id| never[id as usize]);
            if !dest.is_empty() { self.retain_live(roots); }
            if let Some(c) = cache.as_deref_mut() { c.redirect(&dest); }
            let mut refs = vec![0usize; self.nodes.len()];
            let mut by_export = vec![false; self.nodes.len()];
            for &id in roots { refs[id as usize] = 2; }
            for &id in &self.order {
                let node = self.nodes[id as usize].as_ref().unwrap();
                for &t in &node.taken { refs[t as usize] = 2; }
            }
            for &id in &self.order {
                let exported = roots.contains(&id);
                for &(c, _) in &self.nodes[id as usize].as_ref().unwrap().calls {
                    refs[c as usize] += 1;
                    by_export[c as usize] |= exported;
                }
            }
            let mut attrs = vec![0u8; self.nodes.len()];
            for &id in &self.order {
                let i = id as usize;
                if refs[i] != 1 { continue; }
                let p = self.nodes[i].as_ref().unwrap().price;
                if (p.loop_free || p.small && !by_export[i]) && !crate::jit::keep_reachable(u, id) {
                    attrs[i] = opt::ATTR_ALWAYS;
                }
            }
            let mut sites = 0;
            let mut batch = Vec::new();
            let mut removed = Vec::new();
            for level in self.levels() {
                for id in level {
                    let Some(node) = &self.nodes[id as usize] else { continue };
                    if node.calls.iter().any(|&(c, direct)| direct && id != c && !never[c as usize]
                        && self.nodes[c as usize].as_ref().is_some_and(|n| n.eligible(attrs[c as usize]))) {
                        batch.push((id, None, 0, Vec::new(), Vec::new()));
                    }
                }
                for (id, old, _, _, _) in &mut batch { *old = self.nodes[*id as usize].take(); }
                let nodes = &self.nodes;
                wasm::parallel_mut(&mut batch, workers, |_, (id, slot, count, previous, step)| {
                    let reads = std::cell::RefCell::new(Vec::new());
                    let lookup = |c: u32| {
                        let j = c as usize;
                        let n = nodes.get(j)?.as_ref()?;
                        if never[j] || !n.eligible(attrs[j]) { return None; }
                        Some((n.body() as *const Func, attrs[j]))
                    };
                    let get = |c: u32| {
                        let found = lookup(c);
                        if cache.is_some() { reads.borrow_mut().push((c, found.is_some())); }
                        found
                    };
                    let node = slot.as_mut().unwrap();
                    let mut f = node.open.take().unwrap_or_else(|| Box::new(Func::get(&mut &*node.bytes).unwrap()));
                    *count = opt::inline_calls_with_objective(options, &mut f, *id, &get, &|_| true, &lim, OptObjective::SizeCompressed).len();
                    let reads = reads.into_inner();
                    let track = cache.as_deref().filter(|x| x.affected[*id as usize]
                        || reads.iter().any(|&(c, ok)| ok && x.affected[c as usize]));
                    if *count > 0 {
                        let ro = track.map_or(reader, |x| x.reader(reader));
                        optimize_body(options, ro, &mut f, OptObjective::SizeCompressed);
                    }
                    if track.is_some() {
                        *step = incremental::step(*id, &node.bytes, &f, &reads, &attrs, nodes, *count);
                    }
                    if *count > 0 {
                        *previous = std::mem::take(&mut node.calls);
                        *node = Node::pack(*id, &f);
                    }
                    if *count > 0 || !never[*id as usize] && node.eligible(attrs[*id as usize]) { node.open = OnceLock::from(f); }
                });
                for (id, n, count, previous, step) in batch.drain(..) {
                    if let Some(c) = cache.as_deref_mut() { c.step(id, step); }
                    let mut node = n.unwrap();
                    if count > 0 {
                        sites += count;
                        removed.extend(previous.into_iter().map(|e| e.0));
                        let f = node.open.get().unwrap();
                        address_taken(u, [&**f], &mut node.taken, &mut HashSet::new());
                        for &(c, _) in &node.calls { refs[c as usize] += 1; }
                        if !node.eligible(attrs[id as usize]) { node.open.take(); }
                    }
                    self.nodes[id as usize] = Some(node);
                }
                while let Some(id) = removed.pop() {
                    refs[id as usize] -= 1;
                    if refs[id as usize] == 0 {
                        if let Some(node) = self.nodes[id as usize].take() {
                            removed.extend(node.calls.into_iter().map(|e| e.0));
                        }
                    }
                }
            }
            phase(&format!("inline {sites}"));
            if sites == 0 { break; }
            self.retain_live(roots);
        }
    }
}

pub(super) fn redirect(f: &mut Func, dest: &HashMap<u32, u32>) {
    for i in f.blocks.iter_mut().flat_map(|b| &mut b.insts) {
        if let Inst::Call(Callee::Fn(id), ..) = i {
            if let Some(&next) = dest.get(id) { *id = next; }
        }
    }
    for id in &mut f.sret_callees {
        if let Some(&next) = dest.get(id) { *id = next; }
    }
}
