use super::format::Output;
use super::index::{source, CodeViewIndex, Kind};
use crate::program::{Program, DefId};
use std::collections::BTreeSet;

impl CodeViewIndex {
    pub(super) fn invariants(&self, d: DefId, out: &mut Output) {
        let it = &self.items[&d];
        for (id, note) in &it.invariants { out.invariant(id, &it.path, note); }
    }

    pub(super) fn slice(&self, p: &Program, d: DefId, related: bool, budget: usize, out: &mut Output) {
        let it = &self.items[&d];
        let src = source(p, d);
        // The graph around an item is filled first, leaving the body at least
        // a third of the budget; the body then takes all that remains.
        let reserve = (budget / 3).min(out.item_len(p, d, it, &src));
        let mut rest = out.section(budget - reserve);
        self.surround(p, d, related, &mut rest);
        out.item(p, d, it, &src, budget.saturating_sub(rest.len() + 32));
        out.append(rest);
    }

    fn surround(&self, p: &Program, d: DefId, related: bool, out: &mut Output) {
        let it = &self.items[&d];
        let mut ancestor = d;
        while self.items.contains_key(&ancestor) {
            self.invariants(ancestor, out);
            ancestor = p.def(ancestor).parent;
        }
        if !related { return; }
        for (_, kind, note) in &it.facts.notes { out.row(kind, "", note, 0); }
        let mut shown = BTreeSet::new();
        let mut external = Vec::new();
        for (edge, label) in self.reverse(d).filter(|e| e.kind == Kind::Call).map(|e|(e, "caller"))
            .chain(it.facts.edges.iter().filter_map(|e| match e.kind {
                Kind::Call => Some((e, "callee")),
                Kind::Type | Kind::Construct => Some((e, "type")),
                _ => None,
            })) {
            if !shown.insert((label, edge.other)) || edge.other == d { continue; }
            if let Some(item) = self.items.get(&edge.other) {
                out.related(label, item);
                if label == "type" { self.invariants(edge.other, out); }
            } else {
                external.push((label, edge));
            }
            if out.full() { return; }
        }
        self.impact(p, d, true, out);
        // Keep workspace signatures and tests ahead of library helpers.
        let mut external = external.into_iter();
        while let Some((label, edge)) = external.next() {
            if out.full() { out.skip(1 + external.len()); break; }
            out.row(label, &self.path(p, edge.other), edge.detail, 0);
        }
    }
}
