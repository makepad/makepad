//! Questions over the whole reference graph: effect contracts and witnesses, and
//! the tests a set of changed files can reach.
use super::file_view::shown;
use super::format::{location, Output};
use super::index::{span, CodeViewIndex, Kind};
use super::Query;
use crate::effects::EffectBits;
use crate::jit::Unit;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use std::collections::{BTreeMap, BTreeSet, HashSet};

fn names(mut bits: EffectBits) -> String {
    let mut names = Vec::new();
    while !bits.is_empty() {
        names.push(EffectBits(1 << bits.0.trailing_zeros()).name());
        bits.0 &= bits.0 - 1;
    }
    names.join(", ")
}

/// The effect a fact of the index witnesses.
fn effect_of(note: &str) -> Option<&'static str> {
    Some(match note {
        "alloc" => "alloc", "lock" => "lock", "blocking" => "blocking_wait", "loop" => "unbounded_loop",
        "fs_io" => "fs_io", "net_io" => "net_io", "proc_io" => "proc_io", "clock_env" => "clock_env",
        "panic" => "panic", "unsafe fn" | "unsafe block" => "unsafe_op", "spawn" => "spawn",
        _ => return None,
    })
}

impl CodeViewIndex {
    /// Declared contracts and audited exceptions in scope, the shortest call
    /// chain to each effect the index sees, and the checker's own violations.
    pub(super) fn effects(&self, u: &Unit, root: u32, q: &Query<'_>) -> Result<String, String> {
        let p = &u.prog;
        let roots = if q.target.is_empty() || q.target == "workspace" { self.roots.clone() }
            else { vec![self.resolve(p, root, q.target, q.budget)?] };
        let scope = self.descendants(&roots);
        let mut out = Output::new(q);
        let mut seen = HashSet::new();
        let mut spans = Vec::new();
        let mut crates = vec![false; p.crates.len()];
        for &d in &scope {
            let it = &self.items[&d];
            let def = p.def(d);
            crates[def.krate as usize] = true;
            let (file, lo, hi) = span(p, d);
            let pf = &p.files[file as usize];
            if lo < pf.src_len {
                spans.push((file, pf.error_line_col(lo).0, pf.error_line_col(hi.min(pf.src_len)).0));
            }
            if !seen.insert(it.key) { continue; }
            if matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
                let c = crate::effects::contract(p, d);
                let mut parts = Vec::new();
                if !c.forbid.is_empty() {
                    let name = c.directive().map_or(String::new(), |n| format!("{n}: "));
                    parts.push(format!("{name}forbids {}", names(c.forbid)));
                }
                if let Some(rank) = c.lock_rank { parts.push(format!("lock_rank({rank})")); }
                if !parts.is_empty() {
                    out.site("contract", &it.path, &parts.join(", "), &location(p, d, 0));
                }
            }
            for (at, bits, reason) in crate::item_hints::allow_sites(p, d) {
                let (line, col) = pf.error_line_col(at);
                out.site("allow_effect", &it.path, &format!("{}: {reason}", names(bits)),
                    &format!("{}:{line}:{col}", shown(&p.file_paths[file as usize])));
            }
        }
        let mut found = BTreeSet::new();
        self.walk(&scope, false, q.depth, |d, _, detail, parents| {
            if d == NO_DEF {
                if found.insert("indirect_open") { out.row("effect", "indirect_open", detail, 0); }
                return true;
            }
            let Some(it) = self.items.get(&d) else { return true };
            for (at, note, site) in &it.facts.notes {
                let Some(effect) = effect_of(note) else { continue };
                if !found.insert(effect) { continue; }
                out.site("effect", effect, &format!("{}: {site}", self.chain(p, d, parents)), &location(p, d, *at));
            }
            true
        });
        for message in crate::effects::verify(p, &u.tcx, &crates, Default::default()) {
            let in_scope = spans.iter().any(|&(file, first, last)| {
                let Some(rest) = message.strip_prefix(p.file_paths[file as usize].as_str()) else { return false };
                rest.split(':').nth(1).and_then(|s| s.parse::<usize>().ok()).is_some_and(|line| first <= line && line <= last)
            });
            if in_scope { out.row("violation", &message, "", 0); }
        }
        Ok(out.finish())
    }

    fn test_name(&self, p: &Program, d: DefId) -> (String, String) {
        let path = &self.items[&d].path;
        let name = path.split_once("::").map_or(path.as_str(), |s| s.1);
        (p.crates[p.def(d).krate as usize].root_path().to_owned(), name.to_owned())
    }

    /// The tests that reach an item of a changed file through any reference.
    /// Whatever the graph cannot follow widens to every test and says so.
    pub(super) fn affected(&self, u: &Unit, root: u32, q: &Query<'_>, changed: &[&str]) -> String {
        let p = &u.prog;
        let canon = |path: &str| {
            let path = std::path::Path::new(&crate::dirs::workspace_dir()).join(path);
            std::fs::canonicalize(&path).map_or_else(|_| path.display().to_string(), |p| p.display().to_string())
        };
        let package = std::path::Path::new(&canon(p.crates[root as usize].root_path())).ancestors().skip(1)
            .find(|dir| dir.join("Cargo.toml").is_file()).map(|dir| dir.to_path_buf());
        let files = self.sources(p);
        let sources: BTreeMap<_, _> = files.keys().map(|path| (canon(path), path.clone())).collect();
        let mut everything = Vec::new();
        let mut notes = Vec::new();
        let mut wanted = BTreeSet::new();
        for &path in changed {
            let path = canon(path);
            if !path.ends_with(".rs") { notes.push(format!("not a Rust source: {}", shown(&path))); continue; }
            if let Some(source) = sources.get(&path) {
                wanted.insert(source.clone());
            } else if package.as_ref().is_some_and(|dir| std::path::Path::new(&path).starts_with(dir)) {
                everything.push(format!("unindexed source in the package: {}", shown(&path)));
            } else {
                notes.push(format!("outside the checked crates: {}", shown(&path)));
            }
        }
        let mut queue = Vec::new();
        let mut covered = BTreeSet::new();
        for (&d, it) in &self.items {
            let (file, lo, _) = span(p, d);
            let location = p.source_location(file, lo);
            let authored = location.source.path();
            if wanted.contains(authored) {
                queue.push(d);
                covered.insert(authored.to_owned());
            }
            if it.facts.notes.iter().any(|n| n.1 == "incomplete") {
                everything.push(format!("incomplete facts for {}", it.path));
            }
        }
        for path in wanted.difference(&covered) { everything.push(format!("no items found in {}", shown(path))); }
        for path in &wanted {
            let pf = &p.files[files[path] as usize];
            if pf.src[..pf.src_len as usize].windows(12).any(|w| w == b"macro_rules!") {
                everything.push(format!("macro definitions in {}", shown(path)));
            }
        }
        let mut reached: HashSet<DefId> = queue.iter().copied().collect();
        while let Some(d) = queue.pop() {
            let mut next: Vec<_> = self.reverse(d).map(|e| e.other).collect();
            let def = p.def(d);
            if let Some(it) = self.items.get(&d) {
                // Calls through a trait name the trait's item.
                next.extend(it.facts.edges.iter().filter(|e| e.kind == Kind::Impl && e.detail == "dispatch").map(|e| e.other));
                // Code outside the index can call a trait implementation
                // through the type (operators, Drop, iteration, formatting).
                if def.kind == DefKind::Impl {
                    next.extend(it.facts.edges.iter().filter(|e| e.kind == Kind::Impl && e.detail == "self").map(|e| e.other));
                } else if def.parent != NO_DEF && p.def(def.parent).kind == DefKind::Impl
                    && u.tcx.impl_trait(p, def.parent).is_some_and(|t| !self.items.contains_key(&t)) {
                    next.push(def.parent);
                }
            }
            for id in next { if id != NO_DEF && reached.insert(id) { queue.push(id); } }
        }
        everything.sort();
        everything.dedup();
        let mut tests = BTreeMap::new();
        for (&d, it) in &self.items {
            if !it.test { continue; }
            *tests.entry(self.test_name(p, d)).or_insert(false) |= !everything.is_empty() || reached.contains(&d);
        }
        let mut out = Output::new(q);
        let roots: BTreeSet<_> = self.roots.iter().map(|&d| p.crates[p.def(d).krate as usize].root_path()).collect();
        if q.json { for root in roots { out.row("root", root, "", 0); } }
        for note in &everything { out.row("all", note, "", 0); }
        for note in &notes { out.row("note", note, "", 0); }
        for ((root, name), affected) in &tests {
            if *affected { out.row("test", name, root, 0); }
            else if q.json { out.row("other", name, root, 0); }
        }
        if !q.json {
            let n = tests.values().filter(|&&a| a).count();
            out.row(&format!("{n} affected of {} tests for {} changed file(s)", tests.len(), changed.len()), "", "", 0);
        }
        out.finish()
    }
}
