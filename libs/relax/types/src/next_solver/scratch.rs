//! An active root or canonical goal owns its storage. The TLS only holds idle,
//! empty storage and is never borrowed while a goal runs (including on unwind).
use super::canonical::CanonicalizerState;
use super::search_graph::{SearchGraph, SearchGraphConfig};
use crate::fxhash::HashMap;
use crate::infer::InferCtxtInner;
use crate::zone_alloc;
use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

#[derive(Default)]
struct SolverScratch {
    graphs: Vec<SearchGraph>,
    infers: Vec<PooledInferStorage>,
}

crate::memo_local! {
    static SOLVER_SCRATCH: RefCell<SolverScratch>;
}

/// Whether idle storage may keep this buffer: not one an arena holds, nor one of a program domain,
/// whose heap ends before the thread does (whatever the phase now: the run phase that allocated it
/// may have ended).
#[inline]
pub(super) fn can_keep_buffer(ptr: *const u8, capacity: usize, limit: usize) -> bool {
    capacity <= limit && (capacity == 0 || !(zone_alloc::compiler_owns(ptr) || zone_alloc::burst_owns(ptr) || zone_alloc::domain_owns(ptr)))
}

#[inline]
pub(crate) fn recycle_vec<T>(v: &mut Vec<T>, max_cap: usize) {
    v.clear();
    if !can_keep_buffer(v.as_ptr().cast(), v.capacity(), max_cap) {
        *v = Vec::new();
    }
}

// Retain only the original kept bucket allocation. A zero kept capacity
// also covers tables that have never had a kept allocation.
#[inline]
pub(crate) fn recycle_map<K, V>(map: &mut HashMap<K, V>, kept_cap: usize) {
    if kept_cap != 0 {
        map.clear();
        if map.capacity() == kept_cap { return; }
    }
    *map = HashMap::default();
}

// The pool's own backing vector must also live on the kept heap.
pub(super) fn push_pooled<T>(pool: &mut Vec<T>, value: T, limit: usize) {
    if pool.len() >= limit { return; }
    if pool.len() == pool.capacity() {
        zone_alloc::kept_with(|| pool.push(value));
    } else {
        pool.push(value);
    }
}

pub(crate) struct SearchGraphGuard(Option<SearchGraph>);

impl SearchGraphGuard {
    pub(crate) fn new(config: SearchGraphConfig) -> Self {
        let idle = SOLVER_SCRATCH.with(|s| s.borrow_mut().graphs.pop());
        let graph = if let Some(mut graph) = idle {
            graph.set_config(config);
            graph
        } else {
            zone_alloc::kept_with(|| SearchGraph::new_kept(config))
        };
        Self(Some(graph))
    }
}

impl Deref for SearchGraphGuard {
    type Target = SearchGraph;
    fn deref(&self) -> &SearchGraph { self.0.as_ref().unwrap() }
}

impl DerefMut for SearchGraphGuard {
    fn deref_mut(&mut self) -> &mut SearchGraph { self.0.as_mut().unwrap() }
}

impl Drop for SearchGraphGuard {
    fn drop(&mut self) {
        let mut graph = self.0.take().unwrap();
        graph.reset_for_pool();
        let _ = SOLVER_SCRATCH.try_with(|s| push_pooled(&mut s.borrow_mut().graphs, graph, 4));
    }
}

pub(crate) struct PooledInferStorage {
    pub(crate) inner: InferCtxtInner,
    pub(crate) canonicalizer: CanonicalizerState,
}

impl PooledInferStorage {
    pub(crate) fn take() -> Self {
        let idle = SOLVER_SCRATCH.with(|s| s.borrow_mut().infers.pop());
        idle.unwrap_or_else(|| zone_alloc::kept_with(|| Self {
            inner: InferCtxtInner::new_kept(),
            canonicalizer: CanonicalizerState::new_kept(),
        }))
    }

    pub(crate) fn recycle(mut self) {
        self.inner.reset_for_pool();
        self.canonicalizer.reset_for_pool();
        let _ = SOLVER_SCRATCH.try_with(|s| push_pooled(&mut s.borrow_mut().infers, self, 24));
    }
}

pub(crate) fn trim_thread_pool() {
    let _ = SOLVER_SCRATCH.try_with(|s| *s.borrow_mut() = SolverScratch::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infer::{InferCtxt, opaque_types::{OpaqueTypeKey, ProvisionalHiddenType}, region_constraints::SubregionOrigin};
    use crate::next_solver::search_graph::PathKind;
    use crate::tcx::{Tcx, TypingMode};

    #[test]
    fn solver_scratch_reentrant_nesting_panic_unwind_and_zero_stale_state() {
        fn nest(tcx: &Tcx, level: usize) {
            let mut graph = SearchGraphGuard::new(SearchGraphConfig { recursion_limit: level, ..Default::default() });
            let infcx = InferCtxt::new_pooled(tcx, TypingMode::PostAnalysis, Default::default());
            assert!(graph.is_empty());
            assert!(!infcx.in_snapshot());
            graph.push_goal(level as u32, PathKind::Inductive, level);
            let _snapshot = infcx.start_snapshot();
            let ty = infcx.next_ty_var();
            infcx.next_const_var();
            infcx.next_int_var();
            infcx.next_float_var();
            let a = infcx.next_region_var();
            let b = infcx.next_region_var();
            infcx.register_ty_outlives(ty, a);
            {
                let mut inner = infcx.inner.borrow_mut();
                inner.unwrap_region_constraints().make_subregion(&tcx.tys, SubregionOrigin::Misc, a, b, true);
                let key = OpaqueTypeKey { def_id: crate::program::NO_DEF, args: Default::default() };
                inner.opaque_types().register(key.clone(), ProvisionalHiddenType::new(ty));
                inner.opaque_types().add_duplicate(key, ProvisionalHiddenType::new(ty));
            }
            if level == 1 { panic!("unwind a live solver snapshot"); }
            nest(tcx, level - 1);
        }

        trim_thread_pool();
        let tcx = Tcx::new();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| nest(&tcx, 3))).unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"unwind a live solver snapshot"));
        SOLVER_SCRATCH.with(|s| assert_eq!((s.borrow().graphs.len(), s.borrow().infers.len()), (3, 3)));

        let mut active = Vec::new();
        for depth in [7, 11, 13] {
            let graph = SearchGraphGuard::new(SearchGraphConfig { recursion_limit: depth, ..Default::default() });
            let infcx = InferCtxt::new_pooled(&tcx, TypingMode::PostAnalysis, Default::default());
            assert!(graph.is_empty());
            assert_eq!(graph.recursion_limit(), depth);
            assert!(!infcx.in_snapshot());
            assert_eq!(infcx.num_region_vars(), 0);
            {
                let mut inner = infcx.inner.borrow_mut();
                assert_eq!(inner.type_variables().mutations(), 0);
                assert_eq!(inner.type_variables().num_vars(), 0);
                assert!(inner.unwrap_region_constraints().constraints().is_empty());
                assert!(inner.region_obligations().is_empty());
                assert!(inner.opaque_types().is_empty());
                assert_eq!(inner.const_unification_table().mutations(), 0);
                assert_eq!(inner.const_unification_table().len(), 0);
                assert_eq!(inner.int_unification_table().len(), 0);
                assert_eq!(inner.float_unification_table().len(), 0);
            }
            active.push((graph, infcx));
        }
    }

    /// A buffer of a program domain's heap is not kept, in the run phase or after it; one of the kept
    /// heap is.
    #[test]
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows))]
    fn solver_scratch_keeps_no_domain_buffer() {
        use std::alloc::{GlobalAlloc, Layout};
        use zone_alloc::domain;
        if !zone_alloc::compiler_arena_enabled() { return; }
        // SAFETY: no program allocator and no statics, so nothing is required of them.
        let heap = unsafe { domain::DomainHeap::new(None, (0, 0)) }.unwrap();
        let outer = domain::current();
        let layout = Layout::new::<[u64; 8]>();
        // SAFETY: `heap` outlives the scope this thread is in it, and each block goes back to the
        // allocator it came from with its own layout.
        let (owned, domain_kept, kept_kept, kept_after) = unsafe {
            domain::enter(&*heap);
            let kept = zone_alloc::kept_with(|| zone_alloc::RelaxAlloc.alloc(layout));
            let run = relax_session::phase::run();
            let ptr = zone_alloc::RelaxAlloc.alloc(layout);
            assert!(!kept.is_null() && !ptr.is_null());
            let in_run = (zone_alloc::domain_owns(ptr), can_keep_buffer(ptr, 8, 256), can_keep_buffer(kept, 8, 256));
            drop(run);
            assert!(!relax_session::phase::in_run());
            let seen = (in_run.0, in_run.1, in_run.2, can_keep_buffer(ptr, 8, 256));
            zone_alloc::RelaxAlloc.dealloc(ptr, layout);
            zone_alloc::RelaxAlloc.dealloc(kept, layout);
            domain::restore(outer);
            seen
        };
        assert!(owned, "the run phase allocates in the domain");
        assert!(!domain_kept && kept_kept);
        assert!(!kept_after, "the domain still holds the block once the run phase is over");
    }

    #[test]
    fn solver_scratch_drops_oversized_and_compiler_arena_buffers_on_recycle() {
        // Retiring every thread's memos would invalidate other tests' live type scratch.
        const CHILD: &str = "RELAX_TEST_RETIRE_SOLVER_SCRATCH";
        if std::env::var_os(CHILD).is_none() {
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "next_solver::scratch::tests::solver_scratch_drops_oversized_and_compiler_arena_buffers_on_recycle"])
                .env(CHILD, "1"));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        let tcx = Tcx::new();
        let take = || InferCtxt::new_pooled(&tcx, TypingMode::PostAnalysis, Default::default());
        let buffer = |cx: &InferCtxt<'_>| cx.inner.borrow_mut().type_variables().eq_buffer();
        let _phase = zone_alloc::compiler();
        // Native libtest can use the system allocator for Vec. Exercise the
        // retention decision with real arena addresses there as well.
        if zone_alloc::compiler_arena_enabled() {
            use std::alloc::{GlobalAlloc, Layout};
            let layout = Layout::new::<u32>();
            for burst in [false, true] {
                let _job = zone_alloc::job("solver-scratch-test", burst);
                // SAFETY: this block goes back to the same allocator with the same layout.
                let ptr = unsafe { zone_alloc::RelaxAlloc.alloc(layout) };
                assert!(!ptr.is_null());
                let owned = if burst { zone_alloc::burst_owns(ptr) } else { zone_alloc::compiler_owns(ptr) };
                let keep = can_keep_buffer(ptr, 1, 256);
                unsafe { zone_alloc::RelaxAlloc.dealloc(ptr, layout); }
                assert!(owned && !keep, "arena buffer below the cap must be discarded (burst={burst})");
            }
        }
        let infcx = take();
        let (kept, kept_cap) = buffer(&infcx);
        assert_eq!(kept_cap, 32);
        assert!(!zone_alloc::compiler_owns(kept) && !zone_alloc::burst_owns(kept));
        for _ in 0..257 { infcx.next_ty_var(); }
        assert!(buffer(&infcx).1 > 256);
        drop(infcx);

        let infcx = take();
        assert_eq!(buffer(&infcx).1, 0, "discard oversized table");
        // A kept Vec stays kept on realloc. Grow from zero to exercise a fresh
        // compiler-phase allocation, below the size cap, on a routed allocator.
        infcx.next_ty_var();
        let (ptr, cap) = buffer(&infcx);
        assert!(cap > 0 && cap <= kept_cap);
        let arena = zone_alloc::compiler_owns(ptr) || zone_alloc::burst_owns(ptr);
        drop(infcx);
        let infcx = take();
        let (ptr, capacity) = buffer(&infcx);
        assert_eq!(capacity, if arena { 0 } else { cap });
        assert!(!zone_alloc::compiler_owns(ptr) && !zone_alloc::burst_owns(ptr));
        drop(infcx);

        SOLVER_SCRATCH.with(|s| assert_eq!(s.borrow().infers.len(), 1));
        crate::memo_local::retire_all();
        SOLVER_SCRATCH.with(|s| assert_eq!(s.borrow().infers.capacity(), 0));
    }
}
