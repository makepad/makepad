//! Intern media conditions and their nesting. Each viewport snapshot stores one bit per chain.
use crate::{MediaQueryList, ViewportCtx};
use crate::media::{Condition, MediaCmp, MediaFeature, MediaQuery, MediaType};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

type Bits = Arc<OnceLock<Vec<u64>>>;

#[derive(Default)]
pub(crate) struct MediaEvalCache {
    queries: Vec<MediaQueryList>,
    custom: HashMap<String, MediaQueryList>,
    custom_order: OnceLock<Vec<String>>,
    chains: Vec<(u32, usize)>,
    // Replacing the identity invalidates worker-local snapshots, including after sheet clearing.
    identity: Arc<()>,
    current: Mutex<Option<(ViewportCtx, Bits)>>,
}

#[derive(Default)]
pub(crate) struct WorkerMedia {
    cached: Option<(Arc<()>, ViewportCtx, Bits)>,
}

impl MediaEvalCache {
    pub(crate) fn define(&mut self, name: &str, value: &[crate::Token]) {
        let query = if crate::shorthand::ident_in(value, &["true", "false"]) {
            MediaQueryList { queries: vec![MediaQuery {
                negated: crate::shorthand::ident_in(value, &["false"]), media_type: MediaType::All, condition: None,
            }] }
        } else { crate::parse_media_query_list(value) };
        self.custom.insert(name.to_owned(), query);
        self.custom_order.take();
        self.invalidate();
    }

    fn invalidate(&mut self) {
        self.identity = Arc::new(());
        *self.current.get_mut().unwrap() = None;
    }

    pub(crate) fn intern(&mut self, parent: u32, query: MediaQueryList) -> u32 {
        let q = self.queries.iter().position(|v| v == &query).unwrap_or_else(|| {
            self.queries.push(query);
            self.queries.len() - 1
        });
        if let Some(i) = self.chains.iter().position(|&chain| chain == (parent, q)) {
            return i as u32 + 1;
        }
        self.chains.push((parent, q));
        self.invalidate();
        self.chains.len() as u32
    }

    fn eval(&self, vp: ViewportCtx) -> Vec<u64> {
        let values: Vec<_> = if self.custom.is_empty() {
            self.queries.iter().map(|q| q.matches(&vp)).collect()
        } else {
            let order = self.custom_order.get_or_init(|| self.definition_order());
            let mut custom = HashMap::with_capacity(order.len());
            for name in order {
                custom.insert(name.as_str(), query_matches(&self.custom[name], &vp, &custom));
            }
            self.queries.iter().map(|q| query_matches(q, &vp, &custom)).collect()
        };
        let mut bits = vec![0; self.chains.len().div_ceil(64)];
        for (i, &(parent, q)) in self.chains.iter().enumerate() {
            if values[q] && matches_media(&bits, parent) {
                bits[i / 64] |= 1 << (i % 64);
            }
        }
        bits
    }

    /// Visit dependencies first, then walk the reverse graph in reverse finish
    /// order to exclude every cycle, even behind a short-circuited condition.
    fn definition_order(&self) -> Vec<String> {
        fn references<'a>(c: &'a Condition<MediaFeature>, refs: &mut Vec<&'a str>) {
            match c {
                Condition::Leaf(f) if f.cmp == MediaCmp::Bool && f.name.starts_with("--") => refs.push(&f.name),
                Condition::And(cs) | Condition::Or(cs) => cs.iter().for_each(|c| references(c, refs)),
                Condition::Not(inner) => references(inner, refs),
                _ => {}
            }
        }
        let mut users = HashMap::<&str, Vec<&str>>::new();
        let mut cyclic = HashSet::new();
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        let mut refs = Vec::new();
        for root in self.custom.keys() {
            let mut work = vec![(root.as_str(), false)];
            while let Some((name, finish)) = work.pop() {
                if finish { order.push(name); continue; }
                if !visited.insert(name) { continue; }
                work.push((name, true));
                for condition in self.custom[name].queries.iter().filter_map(|q| q.condition.as_ref()) {
                    references(condition, &mut refs);
                }
                for dep in refs.drain(..) {
                    if dep == name { cyclic.insert(name); }
                    if self.custom.contains_key(dep) {
                        users.entry(dep).or_default().push(name);
                        work.push((dep, false));
                    }
                }
            }
        }
        visited.clear();
        let mut component = Vec::new();
        for &root in order.iter().rev() {
            if !visited.insert(root) { continue; }
            component.push(root);
            let mut i = 0;
            while i < component.len() {
                if let Some(next) = users.get(component[i]) {
                    component.extend(next.iter().copied().filter(|n| visited.insert(*n)));
                }
                i += 1;
            }
            if component.len() > 1 { cyclic.extend(component.iter().copied()); }
            component.clear();
        }
        order.into_iter().filter(|name| !cyclic.contains(name)).map(str::to_owned).collect()
    }

    pub(crate) fn bits<'a>(&self, vp: ViewportCtx, worker: &'a mut WorkerMedia) -> &'a [u64] {
        if self.chains.is_empty() { return &[]; }
        if !worker.cached.as_ref().is_some_and(|(id, old, _)| Arc::ptr_eq(id, &self.identity) && *old == vp) {
            let mut current = self.current.lock().unwrap();
            if !current.as_ref().is_some_and(|(old, _)| *old == vp) {
                *current = Some((vp, Arc::default()));
            }
            worker.cached = Some((self.identity.clone(), vp, current.as_ref().unwrap().1.clone()));
        }
        worker.cached.as_ref().unwrap().2.get_or_init(|| self.eval(vp))
    }
}

fn query_matches(list: &MediaQueryList, vp: &ViewportCtx, custom: &HashMap<&str, bool>) -> bool {
    list.queries.is_empty() || list.queries.iter().any(|q| q.matches_with(&|f| {
        if f.cmp == MediaCmp::Bool && f.name.starts_with("--") { custom.get(f.name.as_str()).copied() }
        else { f.matches(vp) }
    }))
}

#[inline]
pub(crate) fn matches_media(bits: &[u64], id: u32) -> bool {
    if id == 0 { return true; }
    let bit = (id - 1) as usize;
    bits[bit / 64] & (1 << (bit % 64)) != 0
}
