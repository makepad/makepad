//! Intern media conditions and their nesting. Each viewport snapshot stores one bit per chain.
use crate::{MediaQueryList, ViewportCtx};
use std::sync::{Arc, Mutex, OnceLock};

type Bits = Arc<OnceLock<Vec<u64>>>;

#[derive(Default)]
pub(crate) struct MediaEvalCache {
    queries: Vec<MediaQueryList>,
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
    pub(crate) fn intern(&mut self, parent: u32, query: MediaQueryList) -> u32 {
        let q = self.queries.iter().position(|v| v == &query).unwrap_or_else(|| {
            self.queries.push(query);
            self.queries.len() - 1
        });
        if let Some(i) = self.chains.iter().position(|&chain| chain == (parent, q)) {
            return i as u32 + 1;
        }
        self.chains.push((parent, q));
        self.identity = Arc::new(());
        *self.current.get_mut().unwrap() = None;
        self.chains.len() as u32
    }

    fn eval(&self, vp: ViewportCtx) -> Vec<u64> {
        let values: Vec<_> = self.queries.iter().map(|q| q.matches(&vp)).collect();
        let mut bits = vec![0; self.chains.len().div_ceil(64)];
        for (i, &(parent, q)) in self.chains.iter().enumerate() {
            if values[q] && matches_media(&bits, parent) {
                bits[i / 64] |= 1 << (i % 64);
            }
        }
        bits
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

#[inline]
pub(crate) fn matches_media(bits: &[u64], id: u32) -> bool {
    if id == 0 { return true; }
    let bit = (id - 1) as usize;
    bits[bit / 64] & (1 << (bit % 64)) != 0
}
