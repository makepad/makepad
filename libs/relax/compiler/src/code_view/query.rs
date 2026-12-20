use super::format::{location, Output};
use super::index::{CodeViewIndex, Edge, Kind};
use super::Query;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

impl CodeViewIndex {
    pub(super) fn resolve(&self, p: &Program, root: u32, name: &str, budget: usize) -> Result<DefId, String> {
        let root = p.mods[p.crates[root as usize].root_mod as usize].def;
        if name == "crate" || name == "." { return Ok(root); }
        let name = name.trim_start_matches("::");
        let path = name.strip_prefix("crate::").map(|s| format!("{}::{s}", p.name(root)));
        let name = path.as_deref().unwrap_or(name);
        let Some(ids) = self.names.get(name) else { return Err(format!("unknown symbol '{name}'")); };
        if let [d] = ids.as_slice() { return Ok(*d); }
        // A test harness and its plain library have separate DefIds for
        // one source identity. Prefer the harness for source navigation.
        let exact = ids.iter().any(|d| self.items[d].path == name);
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for &d in ids {
            let it = &self.items[&d];
            if exact && it.path != name { continue; }
            if seen.insert(it.key) { candidates.push(d); }
        }
        if let [d] = candidates.as_slice() {
            return Ok(ids.iter().copied().find(|i| self.items[i].key == self.items[d].key &&
                p.crates[p.def(*i).krate as usize].cfg.set.iter().any(|flag| flag == "test")).unwrap_or(*d));
        }
        let mut message = format!("ambiguous '{name}'");
        for (i, d) in candidates.iter().enumerate() {
            let item = &self.items[d];
            let candidate = format!("{} {} ({:032x})", if i == 0 { ":" } else { "," }, item.path, item.key);
            if message.len() + candidate.len() > budget {
                let more = format!(" (+{} matches)", candidates.len() - i);
                if message.len() + more.len() <= budget { message.push_str(&more); }
                break;
            }
            message.push_str(&candidate);
        }
        Err(message)
    }

    pub(super) fn path(&self, p: &Program, d: DefId) -> String {
        if d == NO_DEF { return "<indirect>".into(); }
        self.items.get(&d).map(|it| it.path.clone()).or_else(|| self.external.get(&d).cloned()).unwrap_or_else(|| p.def_path(d))
    }

    pub(super) fn query(&self, p: &Program, root: u32, q: &Query<'_>) -> Result<String, String> {
        let mut out = Output::new(q);
        let roots = match (q.op, q.target) {
            ("tree", "") => vec![p.mods[p.crates[root as usize].root_mod as usize].def],
            ("tree" | "invariants", "workspace") | ("invariants", "") => self.roots.clone(),
            _ => vec![self.resolve(p, root, q.target, q.budget)?],
        };
        match q.op {
            "tree" | "outline" => self.tree(&roots, q.depth, &mut out),
            "invariants" => for d in self.descendants(&roots) { self.invariants(d, &mut out); },
            "locks" | "unsafe-surface" | "hot-check" => self.audit(p, q, &roots, &mut out),
            _ => {
                let d = roots[0];
                match q.op {
                    "item" | "slice" => self.slice(p, d, q.op == "slice", q.budget, &mut out),
                    "splash" => {
                        let item = &self.items[&d];
                        out.outline(item, 0, 0);
                        for child in &item.children { out.outline(&self.items[child], 1, 0); }
                        for line in self.splash.get(&d).into_iter().flatten() { out.row("splash", "", line, 1); }
                    }
                    "path" => {
                        let to = self.resolve(p, root, q.to, q.budget)?;
                        let mut found = false;
                        let mut incomplete = false;
                        self.walk(&[d], false, q.depth, |id, _, _, parents| {
                            if id == NO_DEF || self.items.get(&id).is_some_and(|it| it.facts.notes.iter().any(|n| n.1 == "incomplete")) {
                                incomplete = true;
                            }
                            if id != to { return true; }
                            out.row("path", &self.chain(p, id, parents), "", 0);
                            found = true;
                            false
                        });
                        if !found {
                            let limit = if q.depth == usize::MAX { String::new() } else { format!(" within {} calls", q.depth) };
                            out.row(if incomplete { "unknown" } else { "unreachable" }, q.target,
                                &format!("-> {}{limit} in resolved graph", q.to), 0);
                        }
                    }
                    "callers" | "callees" => self.walk(&[d], q.op == "callers", q.depth, |id, depth, detail, parents| {
                        let parent = parents.get(&id).copied().unwrap_or(NO_DEF);
                        let via = if depth > 1 { format!("via {}", self.path(p, parent)) } else { String::new() };
                        out.row(detail, &self.path(p, id), &via, depth);
                        !out.full()
                    }),
                    "impact" | "tests" => self.impact(p, d, q.op == "tests", &mut out),
                    _ => self.references(p, d, q, &mut out),
                }
            }
        }
        Ok(out.finish())
    }

    fn tree(&self, roots: &[DefId], limit: usize, out: &mut Output) {
        let mut stack: Vec<_> = roots.iter().rev().map(|&d| (d, 0)).collect();
        while let Some((id, depth)) = stack.pop() {
            let it = &self.items[&id];
            let fold = depth == limit;
            if out.full() { out.skip(1); continue; }
            out.outline(it, depth, if fold { it.children.len() } else { 0 });
            if !fold && !out.full() { stack.extend(it.children.iter().rev().map(|&d| (d, depth + 1))); }
        }
    }

    pub(super) fn descendants(&self, roots: &[DefId]) -> Vec<DefId> {
        let mut ids = roots.to_vec();
        let mut i = 0;
        while i < ids.len() {
            ids.extend(&self.items[&ids[i]].children);
            i += 1;
        }
        ids
    }

    pub(super) fn reverse(&self, d: DefId) -> impl Iterator<Item = &Edge> {
        self.incoming.get(&d).into_iter().flatten()
    }

    fn references(&self, p: &Program, d: DefId, q: &Query<'_>, out: &mut Output) {
        let filter = match q.op {
            "readers" => "read", "writers" => "write", "constructors" => "construct",
            "matchers" => "match", "impls" => "impl", _ => q.kind,
        };
        let wild = (p.def(d).kind == DefKind::Variant).then_some(p.def(d).parent);
        for edge in self.reverse(d).chain(wild.into_iter().flat_map(|id|self.reverse(id)).filter(|e| e.detail == "_")) {
            if !filter.is_empty() && edge.kind.name() != filter { continue; }
            let it = &self.items[&edge.other];
            out.site(edge.kind.name(), &it.path, edge.detail, &location(p, edge.other, edge.at));
            if out.full() { break; }
        }
    }

    /// Multi-source BFS. Each node enters once. The predecessor map also
    /// provides a shortest witness without copying paths into the queue.
    pub(super) fn walk(&self, roots: &[DefId], reverse: bool, max: usize,
        mut emit: impl FnMut(DefId, usize, &str, &HashMap<DefId, DefId>) -> bool) {
        let mut parents = HashMap::new();
        let mut queue = VecDeque::new();
        for &d in roots {
            parents.insert(d, NO_DEF);
            queue.push_back((d, 0, ""));
        }
        while let Some((d, depth, detail)) = queue.pop_front() {
            if !emit(d, depth, detail, &parents) { break; }
            if depth >= max || d == NO_DEF { continue; }
            let edges = if reverse { self.incoming.get(&d) } else { self.items.get(&d).map(|it| &it.facts.edges) };
            for e in edges.into_iter().flatten().filter(|e| e.kind == Kind::Call) {
                if e.other != NO_DEF {
                    if parents.contains_key(&e.other) { continue; }
                    parents.insert(e.other, d);
                }
                queue.push_back((e.other, depth + 1, e.detail));
            }
        }
    }

    pub(super) fn chain(&self, p: &Program, mut d: DefId, parents: &HashMap<DefId, DefId>) -> String {
        let mut parts = Vec::new();
        while d != NO_DEF { parts.push(self.path(p, d)); d = parents[&d]; }
        parts.reverse();
        parts.join(" -> ")
    }

    fn audit(&self, p: &Program, q: &Query<'_>, roots: &[DefId], out: &mut Output) {
        let scope = self.descendants(roots);
        self.walk(&scope, false, q.depth, |d, _, _, parents| {
            let Some(it) = self.items.get(&d) else { return true };
            for (at, kind, detail) in &it.facts.notes {
                let show = match q.op {
                    "unsafe-surface" => kind.starts_with("unsafe"),
                    "locks" => matches!(*kind, "lock" | "held" | "lock-order"),
                    // Outside effects only `code effects` reports.
                    _ => !kind.starts_with("unsafe") && !matches!(*kind, "held" | "fs_io" | "net_io" | "proc_io" | "clock_env" | "panic"),
                };
                if show || *kind == "incomplete" {
                    out.site(kind, &self.chain(p, d, parents), detail, &location(p, d, *at));
                    if out.full() { return false; }
                }
            }
            true
        });
    }

    pub(super) fn impact(&self, p: &Program, d: DefId, tests_only: bool, out: &mut Output) {
        let mut crates = BTreeSet::new();
        let mut seeds = self.names[&format!("{:032x}", self.items[&d].key)].clone();
        if !tests_only || !matches!(p.def(d).kind, DefKind::Fn | DefKind::AssocFn) {
            let mut seen: HashSet<_> = seeds.iter().copied().collect();
            let mut layout = d;
            while matches!(p.def(layout).kind, DefKind::Variant | DefKind::Field) { layout = p.def(layout).parent; }
            if !tests_only && self.items.get(&layout).is_some_and(|it| it.badges.iter().any(|b| b.starts_with("repr(C"))) {
                out.row("layout", &self.items[&layout].path, "#[repr(C)]", 0);
            }
            for e in seeds.clone().into_iter().flat_map(|id| self.reverse(id)) {
                if e.kind != Kind::Call && seen.insert(e.other) {
                    if !tests_only { out.row(e.kind.name(), &self.items[&e.other].path, e.detail, 0); }
                    seeds.push(e.other);
                }
            }
        }
        let mut emitted = HashSet::new();
        self.walk(&seeds, true, usize::MAX, |id, depth, _, _| {
            let Some(it) = self.items.get(&id) else { return true };
            crates.insert(p.syms.str(p.crates[p.def(id).krate as usize].name));
            if !emitted.insert(it.key) { return true; }
            if it.test { out.related("test", it); }
            else if !tests_only && depth > 0 {
                out.row(if depth == 1 { "caller" } else { "transitive" }, &it.path, "", 0);
            }
            !out.full()
        });
        if !tests_only { out.row("crates", &crates.into_iter().collect::<Vec<_>>().join(", "), "", 0); }
    }
}
