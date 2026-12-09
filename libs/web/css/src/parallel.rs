#![forbid(unsafe_code)]
//! Safe pure-Rust (`#![forbid(unsafe_code)]`) parallel CSS style resolution.
//!
//! Provides deterministic multi-threaded batch and DOM-tree style resolution using
//! `std::thread::scope` and incremental O(1) [`AncestorBloom`] propagation. Results are
//! guaranteed bit-exact identical in both style values and pre-order element sequence to
//! single-threaded resolution.

use crate::bloom::AncestorBloom;
use crate::container::ContainerScope;
use crate::engine::StyleEngine;
use crate::scoping::ShadowStyleCtx;
use crate::scratch::{with_scratch, StyleScratch};
use crate::parser::Declaration;
use crate::selector::SelectorElement;
use crate::style::{ComputedStyle, ViewportCtx};
use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Minimum number of elements before spawning worker threads via `std::thread::scope`.
pub const PARALLEL_STYLE_THRESHOLD: usize = 256;

/// One element style-resolution job for [`StyleEngine::compute_styles_parallel`].
pub struct StyleRequest<'a, E: SelectorElement> {
    pub el: E,
    pub parent: Option<&'a ComputedStyle>,
    pub inline: &'a [Declaration],
    /// Precomputed strict-ancestor Bloom filter for `el`, or `None` to build lazily.
    pub ancestor_bloom: Option<AncestorBloom>,
}

fn available_workers() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// Scales thread count to the problem size so OS thread creation never swamps work on
/// high-core-count machines (e.g., 36+ cores on a 2,000–5,000 element pass).
fn workers_for_work(work_units: usize, max_workers: usize) -> usize {
    if work_units < PARALLEL_STYLE_THRESHOLD || max_workers <= 1 {
        return 1;
    }
    (work_units / PARALLEL_STYLE_THRESHOLD).clamp(2, max_workers.min(16))
}

/// Detaches `Arc<InheritedStyle>` (including `text_shadow` and `ext`) and `Arc<CustomProperties>`
/// onto a per-worker allocation so worker threads never bounce shared parent `Arc` reference-count
/// cache lines across cores.
fn unshare_parent(p: &ComputedStyle) -> ComputedStyle {
    let mut copy = p.clone();
    let mut inh = (*copy.inherited).clone();
    inh.text_shadow = Arc::from(inh.text_shadow.as_ref());
    inh.ext = inh.ext.as_deref().map(|e| Arc::new(e.clone()));
    copy.inherited = Arc::new(inh);
    let custom: crate::style::CustomProperties = copy
        .custom_properties
        .iter()
        .map(|(k, v)| (Arc::<str>::from(&**k), Arc::new((**v).clone())))
        .collect();
    copy.custom_properties = Arc::new(custom);
    copy
}

fn direct_children<E: SelectorElement>(el: E) -> Vec<E> {
    let mut out = Vec::new();
    let mut cur = el.first_element_child();
    while let Some(c) = cur {
        out.push(c);
        cur = c.next_element_sibling();
    }
    out
}

/// Counts nodes across `roots` in pre-order, stopping early once `limit` is reached.
fn count_capped<E: SelectorElement>(roots: &[E], limit: usize) -> usize {
    let mut stack: Vec<E> = roots.iter().copied().rev().collect();
    let mut count = 0usize;
    while let Some(el) = stack.pop() {
        count += 1;
        if count >= limit {
            return count;
        }
        let mut child = el.first_element_child();
        let start = stack.len();
        while let Some(c) = child {
            stack.push(c);
            child = c.next_element_sibling();
        }
        stack[start..].reverse();
    }
    count
}

impl StyleEngine {
    /// Resolves a batch of independent element style requests in parallel using
    /// `std::thread::scope` when `items.len() >= PARALLEL_STYLE_THRESHOLD`.
    ///
    /// Output order and computed styles are bit-exact identical to sequential resolution.
    pub fn compute_styles_parallel<E: SelectorElement + Sync>(
        &self,
        items: &[StyleRequest<'_, E>],
        vp: ViewportCtx,
    ) -> Vec<ComputedStyle> {
        let max_workers = available_workers();
        let n_chunks = workers_for_work(items.len(), max_workers).min(items.len());
        if items.len() < PARALLEL_STYLE_THRESHOLD || n_chunks <= 1 {
            return with_scratch(|scratch| items.iter().map(|req| self.compute_style_req(req, req.parent, vp, scratch)).collect());
        }
        let chunk_size = items.len().div_ceil(n_chunks);
        let chunks: Vec<&[StyleRequest<'_, E>]> = items.chunks(chunk_size).collect();
        // One scratch per chunk: its requests share the sibling positions it records.
        let run_chunk = |chunk: &[StyleRequest<'_, E>]| -> Vec<ComputedStyle> { with_scratch(|scratch| {
            let mut cached_ptr: Option<*const ComputedStyle> = None;
            let mut cached_local: Option<ComputedStyle> = None;
            let mut out = Vec::with_capacity(chunk.len());
            for req in chunk {
                let local_parent = match req.parent {
                    None => None,
                    Some(p) => {
                        let ptr = std::ptr::from_ref(p);
                        if cached_ptr != Some(ptr) {
                            cached_ptr = Some(ptr);
                            cached_local = Some(unshare_parent(p));
                        }
                        cached_local.as_ref()
                    }
                };
                out.push(self.compute_style_req(req, local_parent, vp, scratch));
            }
            out
        }) };
        let mut per_chunk: Vec<Vec<ComputedStyle>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(chunks.len().saturating_sub(1));
            for chunk in &chunks[..chunks.len() - 1] {
                handles.push(scope.spawn(move || run_chunk(chunk)));
            }
            let last = run_chunk(chunks[chunks.len() - 1]);
            let mut all = Vec::with_capacity(chunks.len());
            for h in handles {
                all.push(h.join().expect("parallel style worker panicked"));
            }
            all.push(last);
            all
        });
        let mut out = Vec::with_capacity(items.len());
        for mut chunk_res in per_chunk.drain(..) {
            out.append(&mut chunk_res);
        }
        out
    }

    /// `req`'s style under `parent`, as `compute_style_with_bloom` (or `compute_style` without a
    /// filter) gives it, with the caller's scratch.
    #[inline]
    fn compute_style_req<E: SelectorElement>(&self, req: &StyleRequest<'_, E>, parent: Option<&ComputedStyle>,
        vp: ViewportCtx, scratch: &mut StyleScratch) -> ComputedStyle {
        self.compute_style_scoped_cq_bloom_with_scratch(req.el, parent, req.inline, vp, None, ShadowStyleCtx::default(),
            ContainerScope::EMPTY, req.ancestor_bloom.as_ref(), scratch)
    }

    /// Resolves an entire DOM forest sequentially in pre-order DFS, propagating
    /// [`AncestorBloom`] incrementally in O(1) per element.
    pub fn resolve_tree_sequential<'a, E, F>(
        &self,
        roots: &[E],
        vp: ViewportCtx,
        inline_of: F,
    ) -> Vec<(E, ComputedStyle)>
    where
        E: SelectorElement,
        F: Fn(E) -> Cow<'a, [Declaration]>,
    {
        let mut out = Vec::new();
        self.resolve_subtrees_seq(roots, None, AncestorBloom::EMPTY, vp, &inline_of, &mut out);
        out
    }

    /// Resolves an entire DOM forest in parallel using `std::thread::scope` and
    /// incremental O(1) [`AncestorBloom`] propagation whenever the subtree contains at
    /// least [`PARALLEL_STYLE_THRESHOLD`] elements.
    ///
    /// Output order (pre-order DFS) and every [`ComputedStyle`] are bit-exact identical
    /// to [`StyleEngine::resolve_tree_sequential`].
    pub fn resolve_tree_parallel<'a, E, F>(
        &self,
        roots: &[E],
        vp: ViewportCtx,
        inline_of: F,
    ) -> Vec<(E, ComputedStyle)>
    where
        E: SelectorElement + Send + Sync,
        F: Fn(E) -> Cow<'a, [Declaration]> + Sync,
    {
        let workers = available_workers();
        if workers <= 1 || roots.is_empty() || count_capped(roots, PARALLEL_STYLE_THRESHOLD) < PARALLEL_STYLE_THRESHOLD {
            return self.resolve_tree_sequential(roots, vp, inline_of);
        }
        let mut out = Vec::new();
        self.resolve_siblings_par(roots, None, AncestorBloom::EMPTY, vp, &inline_of, workers, &mut out);
        out
    }

    /// Resolves the subtrees of `siblings` in order with one scratch, so all of them share the
    /// sibling positions it records.
    fn resolve_subtrees_seq<'a, E, F>(
        &self,
        siblings: &[E],
        parent: Option<&ComputedStyle>,
        ancestor_bloom: AncestorBloom,
        vp: ViewportCtx,
        inline_of: &F,
        out: &mut Vec<(E, ComputedStyle)>,
    ) where
        E: SelectorElement,
        F: Fn(E) -> Cow<'a, [Declaration]>,
    {
        with_scratch(|scratch| {
            for &el in siblings {
                self.resolve_subtree_in(el, parent, &ancestor_bloom, vp, inline_of, out, scratch);
            }
        });
    }

    /// One subtree in pre-order with the caller's scratch. Each element's style is
    /// `compute_style_with_bloom`'s.
    #[allow(clippy::too_many_arguments)]
    fn resolve_subtree_in<'a, E, F>(
        &self,
        el: E,
        parent: Option<&ComputedStyle>,
        ancestor_bloom: &AncestorBloom,
        vp: ViewportCtx,
        inline_of: &F,
        out: &mut Vec<(E, ComputedStyle)>,
        scratch: &mut StyleScratch,
    ) where
        E: SelectorElement,
        F: Fn(E) -> Cow<'a, [Declaration]>,
    {
        let inline = inline_of(el);
        let style = self.compute_style_scoped_cq_bloom_with_scratch(el, parent, inline.as_ref(), vp, None,
            ShadowStyleCtx::default(), ContainerScope::EMPTY, Some(ancestor_bloom), scratch);
        let idx = out.len();
        out.push((el, style));
        let mut child = el.first_element_child();
        if child.is_some() {
            let child_bloom = ancestor_bloom.with_element(el);
            let parent_style = out[idx].1.clone();
            while let Some(c) = child {
                self.resolve_subtree_in(c, Some(&parent_style), &child_bloom, vp, inline_of, out, scratch);
                child = c.next_element_sibling();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_node_par<'a, E, F>(
        &self,
        el: E,
        parent: Option<&ComputedStyle>,
        ancestor_bloom: AncestorBloom,
        vp: ViewportCtx,
        inline_of: &F,
        thread_budget: usize,
        out: &mut Vec<(E, ComputedStyle)>,
    ) where
        E: SelectorElement + Send + Sync,
        F: Fn(E) -> Cow<'a, [Declaration]> + Sync,
    {
        if thread_budget <= 1 {
            self.resolve_subtrees_seq(std::slice::from_ref(&el), parent, ancestor_bloom, vp, inline_of, out);
            return;
        }
        let inline = inline_of(el);
        let style = self.compute_style_with_bloom(el, parent, inline.as_ref(), vp, ancestor_bloom);
        let children = direct_children(el);
        if children.is_empty() {
            out.push((el, style));
            return;
        }
        let child_bloom = ancestor_bloom.with_element(el);
        let idx = out.len();
        out.push((el, style));
        let parent_style = out[idx].1.clone();
        if children.len() == 1 {
            self.resolve_node_par(children[0], Some(&parent_style), child_bloom, vp, inline_of, thread_budget, out);
        } else {
            self.resolve_siblings_par(&children, Some(&parent_style), child_bloom, vp, inline_of, thread_budget, out);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_siblings_par<'a, E, F>(
        &self,
        siblings: &[E],
        parent: Option<&ComputedStyle>,
        ancestor_bloom: AncestorBloom,
        vp: ViewportCtx,
        inline_of: &F,
        thread_budget: usize,
        out: &mut Vec<(E, ComputedStyle)>,
    ) where
        E: SelectorElement + Send + Sync,
        F: Fn(E) -> Cow<'a, [Declaration]> + Sync,
    {
        if thread_budget <= 1 || siblings.is_empty() {
            self.resolve_subtrees_seq(siblings, parent, ancestor_bloom, vp, inline_of, out);
            return;
        }
        if siblings.len() == 1 {
            self.resolve_node_par(siblings[0], parent, ancestor_bloom, vp, inline_of, thread_budget, out);
            return;
        }
        // Estimate total work under `siblings` up to a generous cap so we size worker count
        // proportionally to real work without oversubscribing thread spawn overhead.
        let sample_cap = PARALLEL_STYLE_THRESHOLD.saturating_mul(thread_budget).max(PARALLEL_STYLE_THRESHOLD);
        let est_nodes = count_capped(siblings, sample_cap);
        if est_nodes < PARALLEL_STYLE_THRESHOLD {
            self.resolve_subtrees_seq(siblings, parent, ancestor_bloom, vp, inline_of, out);
            return;
        }
        let desired_workers = workers_for_work(est_nodes, thread_budget).max(2).min(thread_budget);

        // Wide fan-out: whenever we have enough sibling subtrees to feed workers (at least
        // `desired_workers`, or >= 4 siblings), use dynamic work-stealing across chunks.
        if siblings.len() >= desired_workers || siblings.len() >= 4 {
            let n_workers = desired_workers.min(siblings.len());
            let n_tasks = (n_workers * 2).min(siblings.len());
            let chunk_size = siblings.len().div_ceil(n_tasks);
            let tasks: Vec<&[E]> = siblings.chunks(chunk_size).collect();
            let next_task = AtomicUsize::new(0);
            let n_workers = n_workers.min(tasks.len());
            let cap_per_task = (est_nodes / tasks.len()).max(8);
            let mut per_worker: Vec<Vec<(usize, Vec<(E, ComputedStyle)>)>> = std::thread::scope(|scope| {
                // One scratch per worker: its tasks are runs of the same siblings.
                let run_worker = || with_scratch(|scratch| {
                    let local_parent = parent.map(unshare_parent);
                    let p_ref = local_parent.as_ref();
                    let mut local = Vec::new();
                    loop {
                        let t = next_task.fetch_add(1, Ordering::Relaxed);
                        if t >= tasks.len() {
                            break;
                        }
                        let mut buf = Vec::with_capacity(cap_per_task);
                        for &el in tasks[t] {
                            self.resolve_subtree_in(el, p_ref, &ancestor_bloom, vp, inline_of, &mut buf, scratch);
                        }
                        local.push((t, buf));
                    }
                    local
                });
                let mut handles = Vec::with_capacity(n_workers.saturating_sub(1));
                for _ in 0..n_workers - 1 {
                    handles.push(scope.spawn(run_worker));
                }
                let last = run_worker();
                let mut all = Vec::with_capacity(n_workers);
                for h in handles {
                    all.push(h.join().expect("parallel style tree worker panicked"));
                }
                all.push(last);
                all
            });
            let mut ordered: Vec<(usize, Vec<(E, ComputedStyle)>)> = per_worker.drain(..).flatten().collect();
            ordered.sort_by_key(|(t, _)| *t);
            let total: usize = ordered.iter().map(|(_, b)| b.len()).sum();
            out.reserve(total);
            for (_, mut buf) in ordered {
                out.append(&mut buf);
            }
            return;
        }

        // Narrow branching (2..3 siblings, e.g., `[head, body]` or binary layout):
        // check how many siblings carry heavy subtrees and either pass full budget to
        // the single heavy child or split the thread budget across heavy siblings.
        let weights: Vec<usize> = siblings.iter().map(|&el| count_capped(&[el], PARALLEL_STYLE_THRESHOLD)).collect();
        let heavy_min = PARALLEL_STYLE_THRESHOLD / 2;
        let heavy_count = weights.iter().filter(|&&w| w >= heavy_min).count();
        if heavy_count <= 1 {
            for (&el, &w) in siblings.iter().zip(&weights) {
                if w >= heavy_min {
                    self.resolve_node_par(el, parent, ancestor_bloom, vp, inline_of, thread_budget, out);
                } else {
                    self.resolve_subtrees_seq(std::slice::from_ref(&el), parent, ancestor_bloom, vp, inline_of, out);
                }
            }
            return;
        }

        let budget_to_split = desired_workers.max(heavy_count).min(thread_budget);
        let per_heavy = (budget_to_split / heavy_count).max(1);
        let mut extra = budget_to_split.saturating_sub(per_heavy * heavy_count);
        let budgets: Vec<usize> = weights
            .iter()
            .map(|&w| {
                if w >= heavy_min {
                    let b = per_heavy + usize::from(extra > 0);
                    extra = extra.saturating_sub(1);
                    b
                } else {
                    1
                }
            })
            .collect();
        let mut results: Vec<Vec<(E, ComputedStyle)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(siblings.len().saturating_sub(1));
            for (&el, &b) in siblings[..siblings.len() - 1].iter().zip(&budgets[..budgets.len() - 1]) {
                handles.push(scope.spawn(move || {
                    let local_parent = parent.map(unshare_parent);
                    let mut buf = Vec::new();
                    self.resolve_node_par(el, local_parent.as_ref(), ancestor_bloom, vp, inline_of, b, &mut buf);
                    buf
                }));
            }
            let local_parent = parent.map(unshare_parent);
            let mut last = Vec::new();
            self.resolve_node_par(
                siblings[siblings.len() - 1],
                local_parent.as_ref(),
                ancestor_bloom,
                vp,
                inline_of,
                budgets[budgets.len() - 1],
                &mut last,
            );
            let mut all = Vec::with_capacity(siblings.len());
            for h in handles {
                all.push(h.join().expect("parallel style branch worker panicked"));
            }
            all.push(last);
            all
        });
        for mut buf in results.drain(..) {
            out.append(&mut buf);
        }
    }
}
