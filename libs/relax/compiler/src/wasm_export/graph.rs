//! The closure is much larger than the emitted module. Keep call and address
//! edges in memory and unpack instructions only for an inline or final emission.
use super::{incremental, address_taken, packed::Wire, optimize_static_body, OptObjective, StaticWasmOptions, Ticker, Unit};
use relax_backend::{any_call, any_ret, passes, regalloc, rir::{CallRef, Callee, Cond, Func, IOp, Inst, Term}, wasm};
use relax_codegen::opt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

pub(super) fn limits() -> opt::InlineLimits {
    opt::InlineLimits {
        budget: usize::MAX / 4, leaf_insts: 8, leaf_blocks: 2, hint_insts: 0,
        chain_insts: 0, chain_single_insts: 0, always_insts: 800, free_any: false,
        ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false,
        lto: true,
    }
}

fn forward(f: &Func) -> Option<u32> {
    if f.blocks.len() != 1 { return None; }
    let b = f.blocks.at(0);
    let [i] = &b.insts[..] else { return None };
    let Some(CallRef { callee: Callee::Fn(next), args, rets: results, .. }) = f.ops.as_call(i) else { return None };
    let Some(ret) = f.ops.as_ret(&b.term) else { return None };
    (!f.naked() && f.aux().cabi.is_none() && f.slots.is_empty() && args.iter().copied().eq(f.param_vregs())
        && results == ret).then_some(next)
}

// Both prices matter: a caller may disappear in a later round.
#[derive(Clone, Copy, Hash)]
pub(super) struct Prices {
    regular: bool,
    always: bool,
    loop_free: bool,
    small: bool,
    forward: bool,
    pub(super) optimize: bool,
    has_slots: bool,
    predicate: bool,
    rotate: bool,
    nested: bool,
    loop_call: bool,
    nested_call: bool,
    leaf_loop: bool,
}

#[derive(Clone, Copy, Hash, PartialEq)]
enum CallKind { Direct, InLoop, Foreign }

impl CallKind {
    fn direct(self) -> bool { self != Self::Foreign }
}

pub(super) fn classify(id: u32, f: &Func) -> (Prices, Vec<u32>) {
    let lim = limits();
    let eligible = |attr| opt::inline_rule(f, id, f.params.len(), f.rets().len(), attr, &lim).is_some();
    let size = opt::inst_count(f);
    let regular = eligible(0);
    let always = regular || eligible(opt::ATTR_ALWAYS);
    let depth = if passes::forward_only(f) { Vec::new() } else {
        regalloc::loop_depths(f, &regalloc::reachable(f))
    };
    let has_loop = depth.iter().any(|d| *d != 0);
    let loop_free = size <= lim.always_insts && !has_loop;
    let nested = depth.iter().any(|d| *d > 1);

    // Restrict the full loop pipeline to nested loops, numeric work,
    // or loops with enough local memory traffic per call to promote.
    let mut mem = 0;
    let mut calls = 0;
    let mut numeric = false;
    for (b, &d) in f.blocks.iter().zip(&depth) {
        if d == 0 { continue; }
        for inst in b.insts {
            match inst {
                Inst::FBin(..) | Inst::FCmp(..) | Inst::FUnary(..) | Inst::VX(..) => numeric = true,
                Inst::Load(..) | Inst::Store(..) | Inst::Copy(..) => mem += 1,
                any_call!() => calls += 1,
                _ => {}
            }
        }
    }
    let optimize = has_loop && (nested || numeric || mem >= 3 * calls);

    // Price the returning path. A bounds panic or allocation failure on
    // a diverging path shouldn't stop an accessor from being scalarized.
    let small = size <= 120;
    let compact = size <= 64;
    let calls = if compact {
        f.blocks.iter().filter(|b| !matches!(b.term, Term::Unreachable))
            .flat_map(|b| b.insts).filter(|i| matches!(i, any_call!())).count()
    } else { 0 };
    // A literal argument can reduce an entire call to its first return.
    let fast_return = small && f.blocks.first().is_some_and(|b| matches!(b.term, Term::Branch(c, t, _)
        if matches!(f.blocks[t as usize].term, any_ret!()) && f.blocks.insts(t as usize).len() <= lim.leaf_insts
        && matches!(b.insts, [Inst::ICmpI(Cond::Eq, _, flag, x, _)] if c == *flag && f.is_param(*x))));
    let loop_call = fast_return || compact && loop_free && (calls == 0 || size <= 24 && calls == 1);
    let nested_call = compact && loop_free && calls <= 2;
    let leaf_loop = compact && has_loop && calls == 0;
    let has_slots = !f.slots.is_empty();
    let mut rotate = false;
    let mut predicate = false;
    if size <= 20 && calls == 0 && loop_free {
        let mut left = false;
        let mut right = false;
        let mut loads = 0;
        let mut test = false;
        let mut pure = true;
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            pure &= passes::is_pure(i);
            match i {
                Inst::IBin(IOp::Shl, ..) => left = true,
                Inst::IBin(IOp::Shr, ..) => right = true,
                Inst::Load(..) => loads += 1,
                Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) => test = true,
                _ => {}
            }
        }
        rotate = left && right;
        predicate = pure && test && loads >= 2;
    }
    (Prices { regular, always, loop_free, small, forward: forward(f).is_some(),
        has_slots, rotate, predicate, optimize, nested, loop_call, nested_call, leaf_loop }, depth)
}

pub(super) struct Node {
    pub(super) bytes: Box<[u8]>,
    open: OnceLock<Box<Func>>,
    calls: Vec<(u32, CallKind)>,
    taken: Vec<u32>,
    price: Prices,
    has_sret_callees: bool,
}

impl Node {
    pub(super) fn pack(id: u32, f: &Func) -> Self {
        let mut bytes = Vec::new();
        f.put(&mut bytes);
        let (price, depth) = classify(id, f);
        let mut calls = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            let kind = if depth.get(bi).is_some_and(|d| *d != 0) { CallKind::InLoop } else { CallKind::Direct };
            for i in b.insts {
                match i {
                    _ if let Some(CallRef { callee: Callee::Fn(c), .. }) = f.ops.as_call(i) => calls.push((c, kind)),
                    _ if let Some(CallRef { callee: Callee::CFn(c, _), .. }) = f.ops.as_call(i) => calls.push((c, CallKind::Foreign)),
                    _ => {}
                }
            }
        }
        Self { bytes: bytes.into_boxed_slice(), open: OnceLock::new(), calls, taken: Vec::new(),
            price, has_sret_callees: !f.aux().sret_callees.is_empty() }
    }

    pub(super) fn body(&self) -> &Func {
        self.open.get_or_init(|| Box::new(Func::get(&mut &*self.bytes).expect("packed Wasm RIR")))
    }

    fn unpack(self) -> Box<Func> {
        if let Some(f) = self.open.into_inner() { f }
        else { Box::new(Func::get(&mut &*self.bytes).expect("packed Wasm RIR")) }
    }

    fn attr(&self, callee: &Node, attr: u8, in_loop: bool, optimize: bool) -> u8 {
        let p = callee.price;
        if optimize && (p.leaf_loop || p.rotate || self.price.has_slots && p.predicate
            || in_loop && (p.loop_call || self.price.nested && p.nested_call)) {
            opt::ATTR_ALWAYS
        } else { attr }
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

    // Freeze the optimized loops, so an unchanged link needs no loop analysis.
    // The remaining signatures and memory layout are still whole-module decisions.
    pub(super) fn optimize_loops(&mut self, u: &Unit, ro: passes::RoReader, workers: usize, snapshot: bool) {
        let config = super::loop_opt::Config::new(u);
        let mut bodies: Vec<_> = self.nodes.iter_mut().flatten().filter(|n| n.price.optimize).collect();
        let ticker = Ticker::new("loops", bodies.len());
        wasm::parallel_mut(&mut bodies, workers, |_, node| {
            let mut f = node.open.take().unwrap_or_else(|| Box::new(Func::get(&mut &*node.bytes).unwrap()));
            config.apply(&u.prog.session.options, &mut f, ro);
            if snapshot {
                let mut bytes = Vec::new();
                f.put(&mut bytes);
                node.bytes = bytes.into_boxed_slice();
            }
            node.open = OnceLock::from(f);
            ticker.tick();
        });
    }

    pub(super) fn finish(self, workers: usize) -> (Vec<u32>, BTreeMap<u32, Box<Func>>) {
        let mut nodes = self.nodes;
        let mut bodies: Vec<_> = self.order.iter().map(|&id| (id, nodes[id as usize].take(), None)).collect();
        drop(nodes);
        let ticker = Ticker::new("assemble", bodies.len());
        wasm::parallel_mut(&mut bodies, workers, |_, (_, node, dest)| {
            *dest = Some(node.take().unwrap().unpack());
            ticker.tick();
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
            if g.aux().cabi.is_none() && f.rets() == g.rets() && f.sret().is_some() == g.sret().is_some()
                && f.params.iter().map(|p| f.cls(p.vreg)).eq(g.params.iter().map(|p| g.cls(p.vreg))) {
                edges.insert(id, next);
            }
        }
        let dest = wasm::resolve_forwarders(edges);
        if dest.is_empty() { return dest; }
        for &id in &self.order {
            let node = self.nodes[id as usize].as_mut().unwrap();
            let mut changed = false;
            for (to, kind) in &mut node.calls {
                if !kind.direct() { continue; }
                if let Some(&next) = dest.get(to) { *to = next; changed = true; }
            }
            if !changed && !node.has_sret_callees { continue; }
            let mut f = node.open.take().unwrap_or_else(|| Box::new(Func::get(&mut &*node.bytes).unwrap()));
            if !changed && !f.aux().sret_callees.iter().any(|c| dest.contains_key(c)) { continue; }
            redirect(&mut f, &dest);
            let mut bytes = Vec::new();
            f.put(&mut bytes);
            node.bytes = bytes.into_boxed_slice();
            node.price = classify(id, &f).0;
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
            .filter_map(move |&(c, kind)| (kind.direct() && c != id).then_some(c));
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

    pub(super) fn inline(&mut self, u: &Unit, opts: &StaticWasmOptions, roots: &[u32], workers: usize, mut cache: Option<&mut incremental::Cache>, phase: impl Fn(&str)) {
        let never: Vec<_> = (0..self.nodes.len()).map(|i| super::super::inline_never(u, i as u32)).collect();
        let options = &u.prog.session.options;
        let reader = super::super::ro_reader(u);
        let lim = limits();
        let optimize = opts.optimize_loops();
        // One bottom-up sweep exposes most leaf sites. A second catches
        // new loops and forwarders without growing chains at cold sites.
        let rounds = if optimize { 2 } else { 6 };
        for pass in 1..=rounds {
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
            let mut visited = 0;
            // Each level visits its original slots once, including newly removed callees.
            // Its inlining callers count as they finish, the rest when the level ends.
            let ticker = Ticker::new(format!("optimize {pass}"), self.order.len());
            for level in self.levels() {
                visited += level.len();
                for id in level {
                    let Some(node) = &self.nodes[id as usize] else { continue };
                    if node.calls.iter().any(|&(c, kind)| kind.direct() && id != c && !never[c as usize]
                        && self.nodes[c as usize].as_ref().is_some_and(|n|
                            n.eligible(node.attr(n, attrs[c as usize], kind == CallKind::InLoop, optimize)))) {
                        batch.push((id, None, 0, Vec::new(), Vec::new()));
                    }
                }
                for (id, old, _, _, _) in &mut batch { *old = self.nodes[*id as usize].take(); }
                let nodes = &self.nodes;
                wasm::parallel_mut(&mut batch, workers, |_, (id, slot, count, previous, step)| {
                    let node = slot.as_mut().unwrap();
                    let mut f = node.open.take().unwrap_or_else(|| Box::new(Func::get(&mut &*node.bytes).unwrap()));
                    // The inliner looks up a callee once per caller. Reuse its
                    // loop price for any other call to that same definition.
                    let hot: HashSet<_> = node.calls.iter()
                        .filter_map(|&(id, kind)| (kind == CallKind::InLoop).then_some(id)).collect();
                    let reads = std::cell::RefCell::new(Vec::new());
                    let lookup = |c: u32| {
                        let j = c as usize;
                        let n = nodes.get(j)?.as_ref()?;
                        let attr = node.attr(n, attrs[j], hot.contains(&c), optimize);
                        if never[j] || !n.eligible(attr) { return None; }
                        Some((n.body() as *const Func, attr))
                    };
                    let get = |c: u32| {
                        let found = lookup(c);
                        if cache.is_some() { reads.borrow_mut().push((c, found.map(|(_, attr)| attr))); }
                        found
                    };
                    *count = opt::inline_calls_with_objective(options, &mut f, *id, &get, &|_| true, &lim, OptObjective::SizeCompressed).len();
                    let reads = reads.into_inner();
                    let track = cache.as_deref().filter(|x| x.affected[*id as usize]
                        || reads.iter().any(|&(c, ok)| ok.is_some() && x.affected[c as usize]));
                    if *count > 0 {
                        let ro = track.map_or(reader, |x| x.reader(reader));
                        optimize_static_body(options, ro, &mut f, opts);
                    }
                    if track.is_some() {
                        *step = incremental::step(*id, &node.bytes, &f, &reads, nodes, *count);
                    }
                    if *count > 0 {
                        *previous = std::mem::take(&mut node.calls);
                        *node = Node::pack(*id, &f);
                    }
                    if *count > 0 || !never[*id as usize] && node.eligible(attrs[*id as usize]) { node.open = OnceLock::from(f); }
                    ticker.tick();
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
                ticker.reach(visited);
            }
            phase(&format!("inline {sites}"));
            if sites == 0 { break; }
            self.retain_live(roots);
        }
    }
}

pub(super) fn redirect(f: &mut Func, dest: &HashMap<u32, u32>) {
    for bi in 0..f.blocks.len() {
        for i in &mut *f.blocks.insts_mut(bi) {
            if let Some(CallRef { callee: Callee::Fn(id), .. }) = f.ops.as_call(i) {
                if let Some(&next) = dest.get(&id) { f.ops.set_callee(i, Callee::Fn(next)); }
            }
        }
    }
    for id in f.aux_if().into_iter().flat_map(|a| &mut a.sret_callees) {
        if let Some(&next) = dest.get(id) { *id = next; }
    }
}
