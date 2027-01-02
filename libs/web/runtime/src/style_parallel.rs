#![forbid(unsafe_code)]
//! The DOM, shadow engines and style sharing cache stay borrowed on the site thread.
//! Long-lived workers prepare owned batches of sibling declarations ahead of the walk.
//! A full queue or a late result falls back to local preparation. No site thread waits
//! for another tab, and no document outlives its pass on account of a worker.

#[path = "style_sharing.rs"]
mod style_sharing;

use crate::dom_adapter::{DomElement, TopLayerSet};
use crate::shadow_js::DocumentShadow;
use crate::tree_build::{flat_kids, is_replaced, is_replaced_box, list_hint, table_hints, ContainerBox, ContainerState, Styles};
use makepad_web_css::{
    AncestorBloom, ComputedStyle, ContainerEntry, ContainerScope, Content, Display, PartLevel, PseudoElement, RuleSet,
    ShadowStyleCtx, StyleEngine, StyleScratch, ViewportCtx, ViewportInvalidation,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::{AcqRel, Acquire, Relaxed}};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use crate::style_inline::InlineStyles;
pub(crate) use style_sharing::SharedStyles;
use style_sharing::{ContainerEpochs, Probe, ProbeCtx, StyleSharingCache};

/// Minimum total DOM node count before parallel style fan-out is considered.
const PARALLEL_MIN_DOM_NODES: usize = 1024;
/// Maximum concurrent worker threads for style resolution.
const MAX_STYLE_THREADS: usize = 16;

/// Style threads (a pass's own thread and its helpers) running across every concurrent
/// parallel pass in the process. A pass takes permits with [`acquire_style_workers`], never
/// waiting, and runs on as many threads as it got (on its own thread alone with none).
pub(crate) static ACTIVE_STYLE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// The declarations a style thread takes at a time: few enough that one slow core holds up no
/// others, enough that taking them costs nothing beside parsing them.
const STYLE_CHUNK: usize = 8;

/// The most style threads all passes together run: see [`style_threads_for`].
fn style_worker_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| style_threads_for(std::thread::available_parallelism().map_or(1, |n| n.get())))
}

/// The cores, at most [`MAX_STYLE_THREADS`]. With six or fewer, half of them: the interface, the
/// network and the picture decoders run beside the pass, and there some of the cores are slow ones.
fn style_threads_for(cores: usize) -> usize {
    if cores <= 6 { cores.div_ceil(2) } else { cores.min(MAX_STYLE_THREADS) }
}

/// The process's user-agent engine, for shadow trees without sheets of their own: parsed and
/// indexed once, never per pass or per worker.
pub(crate) fn ua_engine() -> &'static StyleEngine {
    static UA_ENGINE: OnceLock<StyleEngine> = OnceLock::new();
    UA_ENGINE.get_or_init(StyleEngine::new)
}

/// The permits a pass holds from a worker budget, returned on drop (also while unwinding).
struct StyleWorkerPermits<'a> {
    active: &'a AtomicUsize,
    granted: usize,
}

impl Drop for StyleWorkerPermits<'_> {
    fn drop(&mut self) {
        if self.granted != 0 {
            self.active.fetch_sub(self.granted, AcqRel);
        }
    }
}

/// Takes up to `want` permits while `active` stays at most `cap`, in one compare-and-swap
/// loop: never blocks, and grants nothing once the budget is spent.
fn acquire_style_workers(active: &AtomicUsize, cap: usize, want: usize) -> StyleWorkerPermits<'_> {
    let mut granted;
    let mut cur = active.load(Acquire);
    loop {
        granted = want.min(cap.saturating_sub(cur));
        if granted == 0 {
            break;
        }
        match active.compare_exchange_weak(cur, cur + granted, AcqRel, Acquire) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
    StyleWorkerPermits { active, granted }
}

/// How a pass runs: in parallel from which budget, and with the style sharing cache.
#[derive(Clone, Copy)]
struct PassOptions<'b> {
    parallel: bool,
    share: bool,
    budget: &'b AtomicUsize,
    cap: usize,
    resize: Option<&'b SizeStyles<'b>>,
}

impl PassOptions<'_> {
    fn standard() -> Self {
        Self { parallel: true, share: true, budget: &ACTIVE_STYLE_WORKERS, cap: style_worker_cap(), resize: None }
    }
}

/// The engine whose rules an element is matched in: its shadow tree's, or
/// the bare user-agent engine for a shadow tree without one, never the
/// document's for an element inside a shadow tree.
pub(crate) fn engine_for_node<'a>(
    dom: &Dom,
    node: NodeId,
    doc_engine: &'a StyleEngine,
    shadow_engines: &'a crate::shadow_engines::ShadowEngines,
    ua_engine: &'a StyleEngine,
) -> &'a StyleEngine {
    let root = dom.subtree_root(node);
    if dom.shadow_host(root).is_some() {
        shadow_engines.get(&root).unwrap_or(ua_engine)
    } else {
        doc_engine
    }
}

/// Top-down strict-ancestor bloom filter at the root of a pass, updated in O(1) per DOM parent.
const ROOT_ANCESTOR_BLOOM: Option<AncestorBloom> = Some(AncestorBloom::EMPTY);

/// Shared immutable inputs of one style pass.
pub(crate) struct StyleScope<'a> {
    pub dom: &'a Dom,
    doc_engine: &'a StyleEngine,
    pub shadow: &'a crate::shadow_js::DocumentShadow,
    top_layer: Option<TopLayerSet<'a>>,
    hints: &'a RuleSet,
    sizes: &'a ContainerState,
    vp: ViewportCtx,
    pub dynamic_containers: bool,
    pub named_containers: bool,
    /// The style sharing cache is on: not while the selector profiler counts matching work.
    share: bool,
}

impl<'a> StyleScope<'a> {
    pub(crate) fn new(
        dom: &'a Dom, engine: &'a StyleEngine, shadow: &'a DocumentShadow, vp: ViewportCtx,
        sizes: &'a ContainerState, hints: &'a RuleSet, top_layer: Option<TopLayerSet<'a>>, share: bool,
    ) -> Self {
        let any = |has: fn(&StyleEngine) -> bool| has(engine) || shadow.shadow_engines.values().any(has);
        Self {
            dom, doc_engine: engine, shadow, top_layer, hints, sizes, vp,
            dynamic_containers: any(StyleEngine::has_dynamic_container_queries),
            named_containers: any(StyleEngine::has_name_only_container_queries),
            share: share && !engine.is_selector_profiling(),
        }
    }

    pub(crate) fn defer(&self, node: NodeId, style: &ComputedStyle) -> bool {
        self.sizes.defer(node, style)
    }

    /// The engine `node` is matched in and where it sits, for a walk that starts at it.
    pub(crate) fn enter(&self, node: NodeId, parent: Option<NodeId>) -> (&'a StyleEngine, Walk) {
        let bloom = Some(AncestorBloom::from_ancestors(DomElement::scoped(self.dom, node)));
        (engine_for_node(self.dom, node, self.doc_engine, &self.shadow.shadow_engines, ua_engine()), Walk { depth: 0, bloom, parent })
    }

    /// The query container of `node`'s descendants, retaining the shared style.
    pub(crate) fn shared_container_entry(&self, node: NodeId, style: &Arc<ComputedStyle>) -> ContainerEntry {
        self.sizes.get(&node).unwrap_or(&ContainerBox::default()).shared_entry(style, self.tree_count(node))
    }

    fn tree_count(&self, node: NodeId) -> Option<makepad_web_css::TreeCountCtx> {
        self.dynamic_containers.then(|| makepad_web_css::TreeCountCtx::for_element(DomElement::scoped(self.dom, node)))
    }
}

/// Cascade the rendered flat tree. Unrendered descendants are resolved on demand by CSSOM.
pub(crate) fn compute_styles(
    dom: &Dom,
    doc: NodeId,
    engine: &StyleEngine,
    shadow: &crate::shadow_js::DocumentShadow,
    vp: ViewportCtx,
    sizes: &HashMap<NodeId, ContainerBox>,
) -> Styles {
    let inputs = ContainerState { sizes: sizes.clone(), ..Default::default() };
    compute_styles_with_table_hints(dom, doc, engine, shadow, vp, &inputs, &table_hints(dom, doc), None, None)
}

/// [`compute_styles`] with the document's table hints already built (the page keeps
/// them across passes and rebuilds them only when a hint attribute changed).
pub(crate) fn compute_styles_with_table_hints(
    dom: &Dom,
    doc: NodeId,
    engine: &StyleEngine,
    shadow: &crate::shadow_js::DocumentShadow,
    vp: ViewportCtx,
    sizes: &ContainerState,
    hints: &RuleSet,
    top_layer: Option<TopLayerSet<'_>>,
    resize: Option<&SizeStyles<'_>>,
) -> Styles {
    let opts = PassOptions { resize, ..PassOptions::standard() };
    compute_styles_inner(dom, doc, engine, shadow, vp, sizes, hints, top_layer, opts)
}

pub(crate) enum SizeChange<V = ViewportCtx> {
    Viewport(V),
    Containers(makepad_web_css::FastSet<NodeId>),
}

/// Reuse only the base cascade. Animation samples and transition endpoints
/// are applied by the same reconciliation as on an ordinary style pass.
pub(crate) struct SizeStyles<'a> {
    change: SizeChange<ViewportInvalidation>,
    previous: &'a Styles,
    base: &'a Styles,
    sampled_pseudos: bool,
    pub reused: std::cell::Cell<usize>,
}

impl<'a> SizeStyles<'a> {
    pub fn new(host: &'a crate::js_host::WebHost, change: SizeChange) -> Self {
        let change = match change {
            SizeChange::Viewport(from) => {
                let mut subjects = ViewportInvalidation::default();
                for engine in std::iter::once(&host.engine).chain(host.shadow.shadow_engines.values()) {
                    subjects.include(engine, from, host.media_ctx());
                }
                SizeChange::Viewport(subjects)
            }
            SizeChange::Containers(roots) => SizeChange::Containers(roots),
        };
        let sampled_pseudos = !host.animations.pseudo_base.is_empty() || host.animations.markers_changed;
        Self { change, previous: &host.styles, base: &host.base_styles, sampled_pseudos, reused: Default::default() }
    }

    fn previous(&self, n: NodeId) -> Option<&Arc<ComputedStyle>> {
        self.base.elements.get_arc(&n).or_else(|| self.previous.elements.get_arc(&n))
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_styles_inner(
    dom: &Dom,
    doc: NodeId,
    engine: &StyleEngine,
    shadow: &crate::shadow_js::DocumentShadow,
    vp: ViewportCtx,
    sizes: &ContainerState,
    hints: &RuleSet,
    top_layer: Option<TopLayerSet<'_>>,
    opts: PassOptions<'_>,
) -> Styles {
    #[cfg(test)]
    LAST_PARALLEL_WORK.replace(PassStats::default());
    let Some(root) = dom.document_element(doc) else { return Styles::default() };
    let scope = StyleScope::new(dom, engine, shadow, vp, sizes, hints, top_layer, opts.share);
    let want = if opts.parallel && dom.node_count() >= PARALLEL_MIN_DOM_NODES { opts.cap } else { 0 };
    let permits = acquire_style_workers(opts.budget, opts.cap, want);
    #[cfg(test)]
    LAST_PARALLEL_WORK.with_borrow_mut(|w| w.granted = permits.granted);
    let pool = (permits.granted > 1).then(StylePool::shared);
    let mut worker = Box::new(StyleWorker::new(pool, engine.inline_cache()));
    worker.styles.containers.has_effects = sizes.has_effects;
    worker.styles.containers.shown_auto.clone_from(&sizes.shown_auto);
    style_tree(&scope, root, &mut worker, opts.resize);
    #[cfg(test)]
    LAST_PARALLEL_WORK.with_borrow_mut(|w| w.add(&worker));
    worker.styles
}

/// The trees a shadow context is read from.
#[derive(Clone, Copy)]
pub(crate) struct ShadowTrees<'a> {
    pub dom: &'a Dom,
    pub doc_engine: &'a StyleEngine,
    pub shadow: &'a DocumentShadow,
    pub top_layer: Option<TopLayerSet<'a>>,
}

impl<'a> ShadowTrees<'a> {
    fn element(&self, node: NodeId) -> DomElement<'a> {
        DomElement::scoped(self.dom, node).with_top_layer(self.top_layer)
    }

    /// Each level names the part in its host's tree. Only explicitly forwarded names cross
    /// the next shadow boundary.
    fn part_levels(&self, node: NodeId, part: &str) -> Vec<PartLevel<'a, DomElement<'a>>> {
        use makepad_web_css::Token;
        let mut levels = Vec::new();
        let mut names: Vec<_> = part.split_ascii_whitespace().map(str::to_owned).collect();
        let mut root = self.dom.subtree_root(node);
        while let Some(host) = self.dom.shadow_host(root) {
            if names.is_empty() { break; }
            root = self.dom.subtree_root(host);
            let engine = if self.dom.shadow_host(root).is_some() {
                self.shadow.shadow_engines.get(&root).unwrap_or_else(|| ua_engine())
            } else { self.doc_engine };
            let mut forwarded = Vec::new();
            if let Some(exports) = self.dom.get_attr(host, "exportparts") {
                let tokens = makepad_web_css::tokenize(exports);
                for item in tokens.split(|t| *t == Token::Comma) {
                    let mut words = item.iter().filter(|t| **t != Token::Whitespace);
                    let Some(Token::Ident(inner)) = words.next() else { continue };
                    let outer = match (words.next(), words.next(), words.next()) {
                        (None, None, None) => inner,
                        (Some(Token::Colon), Some(Token::Ident(outer)), None) => outer,
                        _ => continue,
                    };
                    if names.iter().any(|name| inner == name) && !forwarded.iter().any(|name| outer == name) { forwarded.push(outer.to_string()); }
                }
            }
            levels.push(PartLevel { engine, host: self.element(host), names, slotted: false, own: None });
            names = forwarded;
        }
        for i in 1..levels.len() {
            let above = (DomElement::shadow_host(self.dom, levels[i].host.node).with_top_layer(self.top_layer), levels[i].names.clone());
            levels[i - 1].own = Some(above);
        }
        levels
    }

    /// Runs `f` with the contexts that reach `node` from other trees: the tree it hosts, the
    /// trees of its slot and of the slots that one is assigned to in turn, and the trees
    /// its parts are exposed in.
    pub(crate) fn with_context<R>(&self, node: NodeId,
        f: impl for<'c> FnOnce(&'c (dyn Fn() -> ShadowStyleCtx<'c, DomElement<'a>> + 'c), bool) -> R) -> R {
        let data = self.dom.element_data(node);
        let host_engine = data.and_then(|d| d.shadow_root).map(|sr| self.shadow.shadow_engines.get(&sr).unwrap_or_else(|| ua_engine()));
        let mut levels = data.and_then(|d| d.attr("part")).map(|part| self.part_levels(node, part)).unwrap_or_default();
        let first = self.dom.assigned_slot(node);
        let mut slot_engine = None;
        let mut next = first;
        while let Some(slot) = next {
            if let Some(engine) = self.shadow.shadow_engines.get(&self.dom.subtree_root(slot)) {
                if slot_engine.is_none() {
                    slot_engine = Some((engine, slot));
                } else {
                    levels.push(PartLevel { engine, host: self.element(slot), names: Vec::new(), slotted: true, own: None });
                }
            }
            next = self.dom.assigned_slot(slot);
        }
        f(&|| ShadowStyleCtx {
            parts: &levels,
            host_engine: host_engine.map(|e| (e, DomElement::shadow_host(self.dom, node).with_top_layer(self.top_layer))),
            slotted_engine: slot_engine.map(|(e, slot)| (e, self.element(slot))),
        }, first.is_some())
    }
}

/// Where an element sits in the walk.
#[derive(Clone, Copy)]
pub(crate) struct Walk {
    pub depth: usize,
    /// The filter of the element's strict ancestors, when the pass keeps one.
    bloom: Option<AncestorBloom>,
    /// The flat-tree parent.
    parent: Option<NodeId>,
}

impl Walk {
    const ROOT: Self = Self { depth: 0, bloom: ROOT_ANCESTOR_BLOOM, parent: None };
}

/// The engine a flat-tree child of `node` is matched in.
fn child_engine<'a>(s: &'a StyleScope<'_>, node: NodeId, child: NodeId, inner: &'a StyleEngine) -> &'a StyleEngine {
    if s.dom.parent(child) == Some(node) {
        inner
    } else {
        engine_for_node(s.dom, child, s.doc_engine, &s.shadow.shadow_engines, ua_engine())
    }
}

/// Siblings share the flat-tree parent. A slot can mix children from different
/// DOM trees, so choose each child's engine and strict-ancestor filter on entry.
#[derive(Clone, Copy)]
pub(crate) struct Siblings<'a> {
    parent: NodeId,
    inner: &'a StyleEngine,
    shadow_host: bool,
    depth: usize,
    /// The strict-ancestor filter of a child whose DOM parent is `parent`: the parent's own
    /// filter extended by the parent once, not once per child.
    child_bloom: Option<AncestorBloom>,
}

impl<'a> Siblings<'a> {
    /// The flat-tree children of `node`, which is matched in `engine`.
    pub(crate) fn of(s: &'a StyleScope<'_>, node: NodeId, data: &ElementData, engine: &'a StyleEngine, walk: Walk) -> Self {
        let host_engine = data.shadow_root.map(|sr| s.shadow.shadow_engines.get(&sr).unwrap_or_else(|| ua_engine()));
        Self {
            parent: node, inner: host_engine.unwrap_or(engine), shadow_host: host_engine.is_some(), depth: walk.depth,
            child_bloom: walk.bloom.map(|b| b.with_element(DomElement::scoped(s.dom, node))),
        }
    }

    /// The engine `child` is matched in, and where it sits.
    #[inline]
    pub(crate) fn enter(self, s: &'a StyleScope<'_>, child: NodeId) -> (&'a StyleEngine, Walk) {
        let engine = if self.shadow_host { self.inner } else { child_engine(s, self.parent, child, self.inner) };
        // A slotted child or a shadow root's child has other DOM ancestors: walk them.
        let bloom = self.child_bloom.map(|b| if s.dom.parent(child) == Some(self.parent) {
            b
        } else {
            AncestorBloom::from_ancestors(DomElement::scoped(s.dom, child))
        });
        (engine, Walk { depth: self.depth + 1, bloom, parent: Some(self.parent) })
    }

}

/// Only immutable CSS text crosses the thread boundary. The weak destination
/// also protects a subsequent navigation from results of a previous document.
/// Every worker of a batch takes its next chunk as it finishes one.
struct Prepare {
    cache: Weak<Mutex<makepad_web_css::InlineStyleCache>>,
    texts: Vec<Arc<str>>,
    taken: AtomicUsize,
}

impl Prepare {
    fn run(&self) {
        while let Some(chunk) = self.texts.chunks(STYLE_CHUNK).nth(self.taken.fetch_add(1, Relaxed)) {
            for text in chunk {
                let Some(cache) = self.cache.upgrade() else { return };
                let block = StyleEngine::prepare_inline_block(&crate::paint_worklet_css::spell(text));
                let (_, evicted) = cache.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(text, block);
                drop(evicted);
                #[cfg(test)]
                WORKER_BLOCKS.fetch_add(1, Relaxed);
            }
        }
    }
}

#[test]
fn a_batch_is_prepared_once_however_many_threads_share_it() {
    assert_eq!([1, 2, 4, 6, 8, 64].map(style_threads_for), [1, 1, 2, 3, 8, 16]);
    let engine = StyleEngine::new();
    let texts: Vec<Arc<str>> = (0..STYLE_CHUNK * 5 + 3).map(|n| format!("width: {n}px").into()).collect();
    let batch = Prepare { cache: Arc::downgrade(engine.inline_cache()), texts: texts.clone(), taken: AtomicUsize::new(0) };
    std::thread::scope(|s| for _ in 0..3 { s.spawn(|| batch.run()); });
    assert_eq!(batch.taken.load(Acquire), 6 + 3, "six chunks, and each thread found the end");
    let cache = engine.inline_cache().lock().unwrap();
    assert!(texts.iter().all(|text| cache.contains(text)));
}

struct StylePool {
    senders: Vec<mpsc::SyncSender<Arc<Prepare>>>,
    next: AtomicUsize,
}

#[cfg(test)]
static THREADS_SPAWNED: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static WORKER_BLOCKS: AtomicUsize = AtomicUsize::new(0);

impl StylePool {
    fn shared() -> &'static Self {
        static POOL: OnceLock<StylePool> = OnceLock::new();
        POOL.get_or_init(|| {
            let mut senders = Vec::new();
            for _ in 1..style_worker_cap() {
                // Buffer one batch while the previous batch is being processed.
                // Overflow is already covered by the caller's synchronous cascade.
                let (tx, rx) = mpsc::sync_channel::<Arc<Prepare>>(1);
                match std::thread::Builder::new().name("web-style".into()).spawn(move || {
                    while let Ok(batch) = rx.recv() { batch.run(); }
                }) {
                    Ok(_) => {
                        #[cfg(test)]
                        THREADS_SPAWNED.fetch_add(1, Relaxed);
                        senders.push(tx);
                    }
                    Err(e) => {
                        eprintln!("Style worker unavailable, using local cascade: {e}");
                        break;
                    }
                }
            }
            StylePool { senders, next: AtomicUsize::new(0) }
        })
    }

    fn prepare(&self, engine: &StyleEngine, dom: &Dom, children: &[NodeId]) {
        if self.senders.is_empty() { return; }
        let cache = engine.inline_cache();
        let mut unique = std::collections::HashSet::new();
        let mut texts = Vec::new();
        for &child in children {
            let Some(text) = dom.get_attr(child, "style") else { continue };
            if text.len() > makepad_web_css::INLINE_CACHE_MAX_TEXT || !unique.insert(text) { continue; }
            let Ok(entries) = cache.try_lock() else { continue };
            if !entries.contains(text) { texts.push(Arc::from(text)); }
        }
        if texts.is_empty() { return; }
        // The walk starts at the other end.
        texts.reverse();
        let mut wanted = texts.len().div_ceil(STYLE_CHUNK).min(self.senders.len());
        let batch = Arc::new(Prepare { cache: Arc::downgrade(cache), texts, taken: AtomicUsize::new(0) });
        // The walk computes any miss, including work no worker had room for.
        for _ in 0..self.senders.len() {
            if wanted == 0 { break; }
            let index = self.next.fetch_add(1, Relaxed) % self.senders.len();
            if self.senders[index].try_send(batch.clone()).is_ok() { wanted -= 1; }
        }
    }
}

pub(crate) struct StyleWorker<'p, 'a> {
    pool: Option<&'p StylePool>,
    styles: Styles,
    scratch: StyleScratch,
    ancestors: Vec<ContainerEntry>,
    /// Names `ancestors`' contents for the sharing cache.
    epochs: ContainerEpochs,
    sharing: StyleSharingCache<'a>,
    inline: InlineStyles<'a>,
}

impl<'p, 'a> StyleWorker<'p, 'a> {
    fn new(pool: Option<&'p StylePool>, inline_cache: &'a Mutex<makepad_web_css::InlineStyleCache>) -> Self {
        Self {
            pool,
            styles: Styles::default(),
            scratch: StyleScratch::default(),
            ancestors: Vec::new(),
            epochs: ContainerEpochs::default(),
            sharing: StyleSharingCache::default(),
            inline: InlineStyles::new(inline_cache),
        }
    }

    /// A worker for walks that start inside `s`'s document, each at [`Self::start_in`].
    pub(crate) fn within(s: &'a StyleScope<'_>) -> Self {
        Self::new(None, s.doc_engine.inline_cache())
    }

    /// Rebuild the ancestor chain in place, using the pass's query features.
    pub(crate) fn start_in(&mut self, scope: &StyleScope<'_>, host: &crate::js_host::WebHost, root: NodeId) {
        crate::tree_build::collect_container_ancestors(
            &host.styles, &host.base_styles, scope.dom, root, scope.dynamic_containers, &mut self.ancestors,
        );
        self.epochs.reset(self.ancestors.is_empty());
    }

    pub(crate) fn containers(&self) -> &[ContainerEntry] { &self.ancestors }

    pub(crate) fn push_container(&mut self, entry: ContainerEntry) {
        self.ancestors.push(entry);
        self.epochs.push();
    }

    pub(crate) fn pop_container(&mut self) {
        self.ancestors.pop();
        self.epochs.pop();
    }
}

/// What the last pass on this thread did, for tests.
#[cfg(test)]
#[derive(Default)]
struct PassStats {
    split_parents: Vec<NodeId>,
    /// Workers that styled at least one element.
    workers: usize,
    /// Style threads the budget granted (0 for a serial pass).
    granted: usize,
    share_hits: usize,
    share_misses: usize,
    inline_parsed: usize,
}

#[cfg(test)]
impl PassStats {
    fn add(&mut self, w: &StyleWorker<'_, '_>) {
        self.workers += usize::from(!w.styles.elements.is_empty());
        self.share_hits += w.sharing.hits;
        self.share_misses += w.sharing.misses;
        self.inline_parsed += w.inline.parsed;
    }
}

#[cfg(test)]
std::thread_local! {
    // Measured per pass on the calling thread, independent of concurrent tests.
    static LAST_PARALLEL_WORK: std::cell::RefCell<PassStats> = std::cell::RefCell::new(PassStats::default());
}

/// The style of `node` and of its `::marker`, `::before` and `::after`, from the cascade.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn cascade_element<'a: 'c, 'c>(
    s: &'a StyleScope<'_>,
    engine: &'a StyleEngine,
    node: NodeId,
    element: DomElement<'a>,
    parent: Option<&ComputedStyle>,
    hints: &RuleSet,
    ctx: impl Fn() -> ShadowStyleCtx<'c, DomElement<'a>>,
    worker: &mut StyleWorker<'_, 'a>,
    walk: Walk,
) -> SharedStyles {
    let data = s.dom.element_data(node).expect("an element");
    let inline = data.attr("style").and_then(|text| worker.inline.block(text));
    let containers = ContainerScope { ancestors: &worker.ancestors };
    let style = Arc::new(engine.compute_style_scoped_cq_bloom_with_prepared_inline_scratch(
        element, parent, inline.as_deref(), s.vp, Some(hints), ctx(), containers, walk.bloom.as_ref(), &mut worker.scratch,
    ));
    // A container's own pseudo-elements query it too.
    let own = style.box_style.holds_query_container(s.named_containers);
    if own { worker.ancestors.push(s.shared_container_entry(node, &style)); }
    let containers = ContainerScope { ancestors: &worker.ancestors };
    let mut pseudo = |pe| engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
        element, pe, &style, s.vp, ctx(), containers, walk.bloom.as_ref(), &mut worker.scratch,
    );
    let marker = if style.box_style.display == Display::ListItem { pseudo(PseudoElement::Marker) } else { None };
    // Pseudos belong to the boundary itself. CSSOM and counters can read
    // them even when its generated boxes are absent from layout.
    let has_children = style.box_style.display != Display::None && !is_replaced_box(data, &style);
    let mut generated = |pe| pseudo(pe).filter(|g: &ComputedStyle| {
        matches!(g.box_style.misc.content, Content::Text(_) | Content::Items(_))
            || crate::tree_build::build_images::content_image(&g.box_style).is_some()
    });
    let (before, after) = if has_children { (generated(PseudoElement::Before), generated(PseudoElement::After)) } else { (None, None) };
    if own { worker.ancestors.pop(); }
    SharedStyles { style, marker: marker.map(Arc::new), before: before.map(Arc::new), after: after.map(Arc::new) }
}

/// The styles of the element `node` and of its generated boxes, as every pass resolves them:
/// shared with one that must have the same, or from the cascade.
pub(crate) fn resolve_element<'a>(
    s: &'a StyleScope<'_>,
    engine: &'a StyleEngine,
    node: NodeId,
    data: &'a ElementData,
    parent: Option<&Arc<ComputedStyle>>,
    worker: &mut StyleWorker<'_, 'a>,
    walk: Walk,
) -> SharedStyles {
    let dom = s.dom;
    let element = DomElement::scoped(dom, node).with_top_layer(s.top_layer);
    let trees = ShadowTrees { dom, doc_engine: s.doc_engine, shadow: s.shadow, top_layer: s.top_layer };
    let list_hint = list_hint(data);
    let hints = list_hint.as_ref().unwrap_or(s.hints);
    trees.with_context(node, |ctx, slotted| {
        let probe = (s.share && list_hint.is_none()).then(|| Probe::new(ProbeCtx {
            dom, node, data, element, engine, hints: s.hints, parent, parent_node: walk.parent, slotted,
            epoch: worker.epochs.current(), bloom: walk.bloom, replaced: is_replaced(data),
        })).flatten();
        let shared = probe.as_ref().and_then(|p| {
            worker.sharing.lookup(p, hints, s.vp, ContainerScope { ancestors: &worker.ancestors }, &mut worker.scratch)
        });
        shared.unwrap_or_else(|| {
            let computed = cascade_element(s, engine, node, element, parent.map(|p| &**p), hints, ctx, worker, walk);
            // A container's pseudo-elements answer to its own size: they are not another's.
            if let Some(probe) = probe.filter(|_| !computed.style.box_style.holds_query_container(s.named_containers)) {
                worker.sharing.insert(probe, computed.clone());
            }
            computed
        })
    })
}

/// Keep the parent Arc in the open frame until its last child is complete.
/// Walking down borrows it and walking back up moves it straight into the map.
fn style_tree<'a>(s: &'a StyleScope<'_>, root: NodeId, worker: &mut StyleWorker<'_, 'a>, resize: Option<&SizeStyles<'_>>) {
    struct Frame<'a> {
        node: NodeId,
        style: Arc<ComputedStyle>,
        siblings: Siblings<'a>,
        pending: std::vec::IntoIter<NodeId>,
        container: bool,
        recascade: bool,
    }

    let dom = s.dom;
    let mut path: Vec<Frame<'a>> = Vec::new();
    let mut current = Some((root, s.doc_engine, Walk::ROOT));
    loop {
        if let Some((node, engine, walk)) = current.take() {
            let data = dom.element_data(node).expect("element in flat walk");
            let parent = path.last();
            let inherited_change = parent.is_some_and(|frame| frame.recascade);
            // A container's own pseudos and all flat descendants can query
            // its new size, even through an unchanged intermediate style.
            let mut recascade = matches!(resize.map(|p| &p.change), Some(SizeChange::Containers(roots))
                if inherited_change || roots.contains(&node));
            let saved = resize.filter(|_| !recascade && !inherited_change).and_then(|pass| {
                let old = pass.previous(node)?;
                if let SizeChange::Viewport(subjects) = &pass.change {
                    if old.box_style.reads_viewport || subjects.affects(DomElement::scoped(dom, node), &mut worker.scratch) {
                        return None;
                    }
                }
                let prev = pass.previous;
                // The sparse base map holds only elements. A sampled pseudo
                // must not become the base for its next animation sample.
                if pass.sampled_pseudos && (prev.before.contains_key(&node)
                    || prev.after.contains_key(&node) || prev.marker.contains_key(&node)) {
                    return None;
                }
                pass.reused.set(pass.reused.get() + 1);
                Some(SharedStyles {
                    style: old.clone(), marker: prev.marker.get_arc(&node).cloned(),
                    before: prev.before.get_arc(&node).cloned(), after: prev.after.get_arc(&node).cloned(),
                })
            });
            let SharedStyles { style, marker, before, after } = saved.unwrap_or_else(|| {
                let mut fresh = resolve_element(s, engine, node, data, parent.map(|frame| &frame.style), worker, walk);
                // Propagate viewport changes one level at a time. A child's
                // unchanged cascade stops propagation. Preserve its Arc so
                // descendants compare shared inherited maps by identity.
                if let Some(pass) = resize {
                    if let Some(old) = pass.previous(node).filter(|old| **old == fresh.style) {
                        fresh.style = old.clone();
                    } else {
                        recascade = true;
                    }
                }
                fresh
            });
            for (map, pseudo) in [(&mut worker.styles.marker, marker), (&mut worker.styles.before, before), (&mut worker.styles.after, after)] {
                if let Some(pseudo) = pseudo {
                    if !worker.styles.has_named_counters_or_quotes && crate::tree_build::style_uses_named_counters_or_quotes(&pseudo) {
                        worker.styles.has_named_counters_or_quotes = true;
                    }
                    map.insert_arc(node, pseudo);
                }
            }
            let has_children = style.box_style.display != Display::None && !s.defer(node, &style) && !is_replaced_box(data, &style);
            let bs = &style.box_style;
            let is_container = bs.holds_query_container(s.named_containers);
            if is_container {
                worker.styles.containers.insert(node, s.sizes.get(&node).cloned().unwrap_or_default());
                worker.push_container(s.shared_container_entry(node, &style));
                worker.styles.max_container_depth = worker.styles.max_container_depth.max(worker.ancestors.len());
            }
            let special = (data.is_html("button") || data.ns == Namespace::Svg)
                && bs.display != Display::None && !s.defer(node, &style);
            if has_children || special {
                let mut kids = flat_kids(dom, node, data, s.shadow).filter(|&c| dom.element_data(c).is_some());
                if let Some(first) = kids.next() {
                    let siblings = Siblings::of(s, node, data, engine, walk);
                    let rest: Vec<_> = kids.collect();
                    if let Some(pool) = worker.pool.filter(|_| !rest.is_empty()) {
                        #[cfg(test)]
                        LAST_PARALLEL_WORK.with_borrow_mut(|w| w.split_parents.push(node));
                        pool.prepare(s.doc_engine, dom, &rest);
                    }
                    let (engine, walk) = siblings.enter(s, first);
                    current = Some((first, engine, walk));
                    path.push(Frame { node, style, siblings, pending: rest.into_iter(), container: is_container, recascade });
                    continue;
                }
            }
            if is_container { worker.pop_container(); }
            worker.styles.insert_element_arc(node, style);
        }
        let Some(top) = path.last_mut() else { break };
        if let Some(child) = top.pending.next() {
            let (engine, walk) = top.siblings.enter(s, child);
            current = Some((child, engine, walk));
        } else if let Some(frame) = path.pop() {
            if frame.container { worker.pop_container(); }
            worker.styles.insert_element_arc(frame.node, frame.style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::Size;
    use crate::shadow_js::DocumentShadow;

    const SERIAL: PassOptions<'static> =
        PassOptions { parallel: false, share: true, budget: &ACTIVE_STYLE_WORKERS, cap: MAX_STYLE_THREADS, resize: None };
    use makepad_web_css::parse_stylesheet;
    use makepad_web_dom::{HtmlParser, ShadowMode};

    fn assert_same_styles(serial: &Styles, parallel: &Styles) {
        assert_eq!(serial.elements, parallel.elements);
        assert_eq!(serial.before, parallel.before);
        assert_eq!(serial.after, parallel.after);
        assert_eq!(serial.marker, parallel.marker);
        assert_eq!(serial.containers, parallel.containers);
        assert_eq!(serial.max_container_depth, parallel.max_container_depth);
        assert_eq!(serial.auto_sizing, parallel.auto_sizing);
        assert_eq!(serial.has_named_counters_or_quotes, parallel.has_named_counters_or_quotes);
        assert_eq!(serial.has_extra_images, parallel.has_extra_images);
    }

    #[test]
    fn persistent_pool_reuses_workers_and_borrowed_styles() {
        let html = format!("<!doctype html><body><main>{}</main>", "<div class=card><i>x</i></div>".repeat(350));
        let (mut dom, doc) = HtmlParser::parse_document(&html);
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(".card{margin:1px}"));
        let (shadow, hints, sizes) = (DocumentShadow::default(), table_hints(&dom, doc), ContainerState::default());
        let budget = AtomicUsize::new(0);
        let opts = PassOptions { budget: &budget, cap: 4, ..PassOptions::standard() };
        let pass = |dom: &Dom| compute_styles_inner(dom, doc, &engine, &shadow, Default::default(), &sizes, &hints, None, opts);
        let cards: Vec<_> = dom.descendants(doc).filter(|&n| dom.get_attr(n, "class") == Some("card")).collect();
        let initial = pass(&dom);
        let spawned = THREADS_SPAWNED.load(Acquire);
        let prepared = WORKER_BLOCKS.load(Acquire);
        assert!(dom.node_count() >= PARALLEL_MIN_DOM_NODES);
        let first = &initial.elements[&cards[0]];
        let holders = Arc::strong_count(first);
        let allocations = initial.elements.values_arcs().map(Arc::as_ptr).collect::<std::collections::HashSet<_>>().len();
        assert!(allocations < cards.len() && holders == cards.len());
        for n in &cards {
            assert!(std::ptr::eq(initial.elements.get(n).unwrap(), &**first));
        }
        assert_eq!(Arc::strong_count(first), holders);
        let mut restyles = 0;
        for i in 1..=20 {
            dom.set_attr(cards[1], "style", &format!("margin-left:{}px", i + 1));
            let styles = pass(&dom);
            assert_ne!(styles.elements[&cards[1]], initial.elements[&cards[1]]);
            assert_eq!(styles.elements[&cards[0]], initial.elements[&cards[0]]);
            assert_eq!(LAST_PARALLEL_WORK.take().granted, 4);
            restyles += 1;
        }
        let spawned_after_warmup = THREADS_SPAWNED.load(Acquire) - spawned;
        let blocks = WORKER_BLOCKS.load(Acquire) - prepared;
        if style_worker_cap() > 1 { assert!(spawned > 0 && blocks > 0); }
        eprintln!("restyles={restyles} threads_spawned_after_warmup={spawned_after_warmup} allocations={allocations} shared_holders={holders} worker_blocks={blocks}");
        assert_eq!((restyles, spawned_after_warmup), (20, 0));
    }

    #[test]
    fn parallel_style_resolution_matches_serial_exactly() {
        let mut html = String::from("<!doctype html><html><head><style>.card{color:#222;padding:8px;margin:4px}.card:nth-child(2n){background:#eee}p{font-size:14px}</style></head><body><div class=wrap>");
        for i in 0..210 {
            html.push_str(&format!("<div class=card><span>Item {i}</span><p>Body {i}</p></div>"));
        }
        html.push_str("</div></body></html>");
        let (dom, doc) = HtmlParser::parse_document(&html);
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            ".card{color:#222;padding:8px;margin:4px}.card:nth-child(2n){background:#eee}p{font-size:14px}",
        ));
        let shadow = DocumentShadow::default();
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let sizes = ContainerState::default();
        let hints = table_hints(&dom, doc);
        let serial = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, SERIAL);
        let parallel = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, PassOptions::standard());
        assert_same_styles(&serial, &parallel);
    }

    #[test]
    fn parallel_worksteal_splits_deep_single_spine_tree_and_matches_serial() {
        let mut html = String::from("<!doctype html><html><head></head><body>");
        html.push_str(&"<script></script>".repeat(32));
        html.push_str("<div id=main><div id=cnt><div id=rso>");
        for _ in 0..19 {
            html.push_str("<article>");
            html.push_str(&"<p><span></span></p>".repeat(12));
            html.push_str("</article>");
        }
        html.push_str("<article id=overview>");
        // 40 result groups of 15 elements each, all below a single heavy card.
        for _ in 0..40 {
            html.push_str("<section>");
            html.push_str(&"<p><span></span></p>".repeat(7));
            html.push_str("</section>");
        }
        html.push_str("<div id=host><b id=answer></b><i id=badge></i></div></article></div></div></div></body></html>");
        let (mut dom, doc) = HtmlParser::parse_document(&html);
        assert!(dom.node_count() >= PARALLEL_MIN_DOM_NODES);
        let host = dom.get_element_by_id(doc, "host").unwrap();
        let root = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
        let slot = dom.create_element(Namespace::Html, "slot");
        let inside = dom.create_element(Namespace::Html, "strong");
        dom.append_child(root, slot).unwrap();
        dom.append_child(root, inside).unwrap();
        let mut shadow_engine = StyleEngine::new();
        shadow_engine.add_author_stylesheet(parse_stylesheet(":host strong {display:grid}"));
        let mut shadow = DocumentShadow::default();
        let inputs = crate::shadow_engines::EngineInputs { doc, texts: Vec::new(), adopted: Vec::new(), hints: String::new() };
        shadow.shadow_engines.insert(root, inputs, shadow_engine, true);

        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "#rso {container-type:inline-size}
             #overview {container-name:card;container-type:inline-size}
             @container card (min-width:100px) { #main #answer {display:flex} }
             #badge {display:list-item;list-style-image:url(marker.png);content-visibility:auto}
             #badge::before {content:counter(hits)} #badge::after {content:'end'} #badge::marker {content:'*'}",
        ));
        let by_id = |id| dom.get_element_by_id(doc, id).unwrap();
        let sized = |w, h| ContainerBox { size: Some(Size::new(w, h)), fallback: None };
        let sizes = ContainerState {
            sizes: HashMap::from([(by_id("rso"), sized(700.0, 400.0)), (by_id("overview"), sized(300.0, 100.0))]),
            ..Default::default()
        };
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let hints = table_hints(&dom, doc);
        let serial = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, SERIAL);
        // A budget of its own: concurrent tests' passes cannot take this pass's threads.
        let budget = AtomicUsize::new(0);
        let opts = PassOptions { budget: &budget, cap: 4, ..PassOptions::standard() };
        let parallel = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, opts);
        let splits = LAST_PARALLEL_WORK.take().split_parents;
        assert!(splits.len() > 1 && splits.contains(&by_id("rso")), "the results beneath the spine must split");
        assert_eq!(serial.elements[&inside].box_style.display, Display::Grid);
        assert_eq!(serial.elements[&by_id("answer")].box_style.display, Display::Flex);
        assert_eq!(serial.containers, sizes);
        assert_eq!(serial.max_container_depth, 2);
        let badge = by_id("badge");
        assert!(serial.before.contains_key(&badge) && serial.after.contains_key(&badge) && serial.marker.contains_key(&badge));
        assert!(!serial.auto_sizing.is_empty() && serial.has_named_counters_or_quotes && serial.has_extra_images);
        assert_same_styles(&serial, &parallel);
    }
    #[test]
    fn style_parallel_inline_style_cache_and_global_worker_budget_prevent_oversubscription() {
        // Texts no other test (nor a rerun in a warm process) uses: the inline cache is the process's.
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let run = RUNS.fetch_add(1, Relaxed);
        let text = |i: usize| format!("color: rgb(3, 1, {i}); --inline-cache-budget-test: {run}");
        let mut html = String::from("<!doctype html><html><body>");
        for i in 0..600 {
            html.push_str(&format!("<div class=row><span style='{}'>x</span></div>", text(i % 10)));
        }
        html.push_str("</body></html>");
        let (mut dom, doc) = HtmlParser::parse_document(&html);
        assert!(dom.node_count() >= PARALLEL_MIN_DOM_NODES);
        let spans: Vec<NodeId> = dom.descendants(doc).filter(|&n| dom.element_data(n).is_some_and(|d| d.is_html("span"))).collect();
        let engine = StyleEngine::new();
        let (shadow, sizes) = (DocumentShadow::default(), ContainerState::default());
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let pass = |dom: &Dom, opts| {
            let styles = compute_styles_inner(dom, doc, &engine, &shadow, vp, &sizes, &table_hints(dom, doc), None, opts);
            (styles, LAST_PARALLEL_WORK.take())
        };

        // Each distinct text is parsed once per process, then found by every later element and pass.
        let (first, stats) = pass(&dom, SERIAL);
        assert_eq!(stats.inline_parsed, 10);
        let (again, stats) = pass(&dom, SERIAL);
        assert_eq!(stats.inline_parsed, 0, "the second pass parses nothing");
        assert_same_styles(&first, &again);
        assert!(spans.iter().enumerate().all(|(i, n)| first.elements[n].inherited.color.b as usize == i % 10));
        // A changed attribute is another key: never a stale block.
        dom.set_attr(spans[0], "style", &format!("color: rgb(3, 1, 99); --inline-cache-budget-test: {run}"));
        let (changed, stats) = pass(&dom, SERIAL);
        assert_eq!((stats.inline_parsed, changed.elements[&spans[0]].inherited.color.b), (1, 99));
        assert_eq!(changed.elements[&spans[1]], first.elements[&spans[1]]);

        // A budget of its own: a spent budget runs the pass serially; a free one grants its cap.
        let budget = AtomicUsize::new(0);
        let opts = PassOptions { budget: &budget, cap: 3, ..PassOptions::standard() };
        let held = acquire_style_workers(&budget, 3, 3);
        let (serial, stats) = pass(&dom, opts);
        assert_eq!((held.granted, stats.granted, stats.workers, budget.load(Acquire)), (3, 0, 1, 3));
        drop(held);
        let (parallel, stats) = pass(&dom, opts);
        assert_eq!((stats.granted, budget.load(Acquire)), (3, 0), "a pass returns its permits");
        assert_same_styles(&serial, &parallel);
        let (held, rest) = (acquire_style_workers(&budget, 3, 2), acquire_style_workers(&budget, 3, 5));
        assert_eq!((held.granted, rest.granted, budget.load(Acquire)), (2, 1, 3), "at most the cap");
        drop((held, rest));
        let unwound = std::panic::catch_unwind(|| {
            let _permits = acquire_style_workers(&budget, 3, 3);
            panic!("a style worker failed");
        });
        assert!(unwound.is_err() && budget.load(Acquire) == 0, "unwinding returns the permits");

        // Concurrent passes on the process budget never run more style threads than its cap.
        /// Stops the watcher when the passes are joined, and when a failed pass unwinds the scope.
        struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::Release); }
        }
        let done = std::sync::atomic::AtomicBool::new(false);
        let watch_passes = |fail: bool| std::thread::scope(|scope| {
            done.store(false, Relaxed);
            let stop = Stop(&done);
            let watch = scope.spawn(|| {
                let mut peak = 0;
                while !done.load(Acquire) {
                    peak = peak.max(ACTIVE_STYLE_WORKERS.load(Acquire));
                    std::thread::yield_now();
                }
                peak
            });
            let passes: Vec<_> = (0..4).map(|i| {
                let (pass, dom) = (&pass, &dom);
                scope.spawn(move || {
                    assert!(!(fail && i == 0), "a deliberately failing pass");
                    pass(dom, PassOptions::standard()).1.granted
                })
            }).collect();
            let granted: Vec<usize> = passes.into_iter().map(|h| h.join().expect("a pass")).collect();
            drop(stop);
            assert!(granted.iter().all(|&g| g <= style_worker_cap()));
            watch.join().expect("the watcher")
        });
        // A failed pass unwinds the scope instead of leaving the watcher spinning.
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| watch_passes(true))).is_err());
        let peak = watch_passes(false);
        assert!(peak <= style_worker_cap(), "{peak} style threads over a cap of {}", style_worker_cap());
    }
}
