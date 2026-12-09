#![forbid(unsafe_code)]
//! Safe multi-threaded CSS style resolution (no unsafe code, `std::thread::scope`).
//!
//! Each element's computed style depends only on its DOM subtree, immutable `StyleEngine`s,
//! its parent's already-computed `ComputedStyle`, and the ancestor container-query stack.
//! Sibling subtrees are therefore completely data-independent and can be resolved in
//! parallel across CPU cores with zero `unsafe` and zero external crates.
//!
//! Workers borrow the DOM and engines for one pass, which only scoped threads can do in
//! safe Rust without owning or copying the document. Each walks depth-first with its own
//! scratch space and style maps, sharing sibling subtrees when other workers need work.

use crate::dom_adapter::{ScopedElement, TopLayerSet};
use crate::tree_build::{flat_kids, is_replaced, list_hint, table_hints, Styles};
use makepad_web_css::{
    parse_inline_style, AncestorBloom, ComputedStyle, ContainerEntry, ContainerScope, Content, Display,
    PseudoElement, RuleSet, ShadowStyleCtx, StyleEngine, StyleScratch, ViewportCtx,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_types::Size;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Minimum total DOM node count before parallel style fan-out is considered.
const PARALLEL_MIN_DOM_NODES: usize = 1024;
/// Below this depth workers finish their subtrees locally.
const PARALLEL_MAX_SPLIT_DEPTH: usize = 16;
/// Maximum concurrent worker threads for style resolution.
const MAX_STYLE_THREADS: usize = 16;

/// The engine whose rules an element is matched in: its shadow tree's, or
/// the bare user-agent engine for a shadow tree without one, never the
/// document's for an element inside a shadow tree.
pub(crate) fn engine_for_node<'a>(
    dom: &Dom,
    node: NodeId,
    doc_engine: &'a StyleEngine,
    shadow_engines: &'a HashMap<NodeId, StyleEngine>,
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

/// The filter of `child`'s strict ancestors: O(1) from its parent's when the flat-tree
/// parent is its DOM parent, an ancestor walk when it is slotted or a shadow root's child.
fn child_bloom(dom: &Dom, node: NodeId, child: NodeId, node_bloom: Option<AncestorBloom>) -> Option<AncestorBloom> {
    let bloom = node_bloom?;
    Some(if dom.parent(child) == Some(node) {
        bloom.with_element(ScopedElement::new(dom, node))
    } else {
        AncestorBloom::from_ancestors(ScopedElement::new(dom, child))
    })
}

/// Shared immutable context across a style pass (`Sync` for safe `std::thread::scope`).
struct StyleScope<'a> {
    dom: &'a Dom,
    doc_engine: &'a StyleEngine,
    shadow: &'a crate::shadow_js::DocumentShadow,
    ua: OnceLock<StyleEngine>,
    top_layer: Option<TopLayerSet<'a>>,
    hints: &'a RuleSet,
    sizes: &'a HashMap<NodeId, Option<Size>>,
    vp: ViewportCtx,
    dynamic_containers: bool,
}

impl StyleScope<'_> {
    fn ua(&self) -> &StyleEngine {
        self.ua.get_or_init(StyleEngine::new)
    }
}

fn merge_styles(dst: &mut Styles, src: Styles) {
    dst.elements.extend(src.elements);
    dst.before.extend(src.before);
    dst.after.extend(src.after);
    dst.marker.extend(src.marker);
    dst.containers.extend(src.containers);
    dst.max_container_depth = dst.max_container_depth.max(src.max_container_depth);
    dst.has_auto_sizing |= src.has_auto_sizing;
    dst.has_named_counters_or_quotes |= src.has_named_counters_or_quotes;
    dst.has_extra_images |= src.has_extra_images;
}

/// The styles of the elements that are rendered, walking the flat tree:
/// nothing under `display: none` is computed. Large sibling fan-outs resolve
/// in parallel via safe `std::thread::scope`.
pub(crate) fn compute_styles(
    dom: &Dom,
    doc: NodeId,
    engine: &StyleEngine,
    shadow: &crate::shadow_js::DocumentShadow,
    vp: ViewportCtx,
    sizes: &HashMap<NodeId, Option<Size>>,
) -> Styles {
    compute_styles_with_table_hints(dom, doc, engine, shadow, vp, sizes, &table_hints(dom, doc), None)
}

/// [`compute_styles`] with the document's table hints already built (the page keeps
/// them across passes and rebuilds them only when a hint attribute changed).
pub(crate) fn compute_styles_with_table_hints(
    dom: &Dom,
    doc: NodeId,
    engine: &StyleEngine,
    shadow: &crate::shadow_js::DocumentShadow,
    vp: ViewportCtx,
    sizes: &HashMap<NodeId, Option<Size>>,
    hints: &RuleSet,
    top_layer: Option<TopLayerSet<'_>>,
) -> Styles {
    compute_styles_inner(dom, doc, engine, shadow, vp, sizes, hints, top_layer, true)
}

#[allow(clippy::too_many_arguments)]
fn compute_styles_inner(
    dom: &Dom,
    doc: NodeId,
    engine: &StyleEngine,
    shadow: &crate::shadow_js::DocumentShadow,
    vp: ViewportCtx,
    sizes: &HashMap<NodeId, Option<Size>>,
    hints: &RuleSet,
    top_layer: Option<TopLayerSet<'_>>,
    allow_parallel: bool,
) -> Styles {
    #[cfg(test)]
    LAST_PARALLEL_WORK.replace((Vec::new(), 0));
    let Some(root) = dom.document_element(doc) else { return Styles::default() };
    let dynamic_containers = engine.has_dynamic_container_queries()
        || shadow.shadow_engines.values().any(StyleEngine::has_dynamic_container_queries);
    let scope = StyleScope { dom, doc_engine: engine, shadow, top_layer, ua: OnceLock::new(), hints, sizes, vp, dynamic_containers };
    if allow_parallel && dom.node_count() >= PARALLEL_MIN_DOM_NODES {
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(MAX_STYLE_THREADS);
        if workers > 1 {
            return parallel_styles(&scope, root, workers);
        }
    }
    let mut worker = StyleWorker::default();
    style_element(&scope, engine, root, None, &mut worker, Walk::ROOT);
    worker.styles
}

/// Each level names the part in its host's tree. Only explicitly forwarded names cross
/// the next shadow boundary.
fn part_levels<'a>(s: &'a StyleScope<'a>, node: NodeId, part: &str) -> Vec<makepad_web_css::PartLevel<'a, ScopedElement<'a>>> {
    use makepad_web_css::Token;
    let mut levels = Vec::new();
    let mut names: Vec<_> = part.split_ascii_whitespace().map(str::to_owned).collect();
    let mut root = s.dom.subtree_root(node);
    while let Some(host) = s.dom.shadow_host(root) {
        if names.is_empty() { break; }
        root = s.dom.subtree_root(host);
        let engine = if s.dom.shadow_host(root).is_some() {
            s.shadow.shadow_engines.get(&root).unwrap_or_else(|| s.ua())
        } else { s.doc_engine };
        let mut forwarded = Vec::new();
        if let Some(exports) = s.dom.get_attr(host, "exportparts") {
            let tokens = makepad_web_css::tokenize(exports);
            for item in tokens.split(|t| *t == Token::Comma) {
                let mut words = item.iter().filter(|t| **t != Token::Whitespace);
                let Some(Token::Ident(inner)) = words.next() else { continue };
                let outer = match (words.next(), words.next(), words.next()) {
                    (None, None, None) => inner,
                    (Some(Token::Colon), Some(Token::Ident(outer)), None) => outer,
                    _ => continue,
                };
                if names.contains(inner) && !forwarded.contains(outer) { forwarded.push(outer.clone()); }
            }
        }
        levels.push(makepad_web_css::PartLevel { engine, host: ScopedElement::new(s.dom, host).with_top_layer(s.top_layer), names });
        names = forwarded;
    }
    levels
}

/// Where an element sits in the walk.
#[derive(Clone, Copy)]
struct Walk {
    depth: usize,
    /// The filter of the element's strict ancestors, when the pass keeps one.
    bloom: Option<AncestorBloom>,
}

impl Walk {
    const ROOT: Self = Self { depth: 0, bloom: ROOT_ANCESTOR_BLOOM };
}

/// The engine a flat-tree child of `node` is matched in.
fn child_engine<'a>(s: &'a StyleScope<'_>, node: NodeId, child: NodeId, inner: &'a StyleEngine) -> &'a StyleEngine {
    if s.dom.parent(child) == Some(node) {
        inner
    } else {
        engine_for_node(s.dom, child, s.doc_engine, &s.shadow.shadow_engines, s.ua())
    }
}

/// Siblings share the flat-tree parent. A slot can mix children from different
/// DOM trees, so choose each child's engine and strict-ancestor filter on entry.
#[derive(Clone, Copy)]
struct Siblings<'a> {
    parent: NodeId,
    inner: &'a StyleEngine,
    shadow_host: bool,
    walk: Walk,
}

impl<'a> Siblings<'a> {
    #[inline]
    fn visit(self, s: &'a StyleScope<'_>, child: NodeId, parent_style: &ComputedStyle, worker: &mut StyleWorker<'_, 'a>) {
        let engine = if self.shadow_host { self.inner } else { child_engine(s, self.parent, child, self.inner) };
        let walk = Walk { depth: self.walk.depth + 1, bloom: child_bloom(s.dom, self.parent, child, self.walk.bloom) };
        style_element(s, engine, child, Some(parent_style), worker, walk);
    }
}

enum TaskNodes {
    Single(NodeId),
    Batch(Vec<NodeId>),
}

struct StyleTask<'a> {
    nodes: TaskNodes,
    siblings: Siblings<'a>,
    parent_style: Arc<ComputedStyle>,
    ancestors: Arc<[ContainerEntry]>,
}

struct WorkState<'a> {
    queue: Vec<StyleTask<'a>>,
    active: usize,
    done: bool,
    #[cfg(test)]
    split_parents: Vec<NodeId>,
}

struct WorkPool<'a> {
    state: Mutex<WorkState<'a>>,
    ready: Condvar,
    workers: usize,
    // These are hints for splitting. Termination only uses the state under the lock.
    active: AtomicUsize,
    queue_len: AtomicUsize,
    empty_ancestors: Arc<[ContainerEntry]>,
}

impl<'a> WorkPool<'a> {
    fn new(workers: usize) -> Self {
        Self {
            // The caller already owns the root before the other workers start.
            state: Mutex::new(WorkState {
                queue: Vec::new(),
                active: 1,
                done: false,
                #[cfg(test)]
                split_parents: Vec::new(),
            }),
            ready: Condvar::new(),
            workers,
            active: AtomicUsize::new(1),
            queue_len: AtomicUsize::new(0),
            empty_ancestors: Arc::from([]),
        }
    }

    #[inline]
    fn wants_split(&self, depth: usize) -> bool {
        depth < PARALLEL_MAX_SPLIT_DEPTH
            && (self.queue_len.load(Relaxed) < self.workers * 2 || self.active.load(Relaxed) < self.workers)
    }

    fn share(&self, siblings: Siblings<'a>, remaining: Vec<NodeId>, style: &ComputedStyle, ancestors: &[ContainerEntry]) {
        let parent_style = Arc::new(style.clone());
        let ancestors = if ancestors.is_empty() { self.empty_ancestors.clone() } else { Arc::from(ancestors) };
        let task = |nodes| StyleTask { nodes, siblings, parent_style: parent_style.clone(), ancestors: ancestors.clone() };
        // Build large batches before locking. Keep individual tasks for small fan-outs
        // so an idle worker can take even the last expensive sibling.
        if remaining.len() <= 32 {
            self.enqueue(remaining.into_iter().rev().map(|n| task(TaskNodes::Single(n))));
        } else {
            let batch_size = remaining.len().div_ceil(self.workers * 2);
            let batches: Vec<_> = remaining.chunks(batch_size).rev().map(|batch| task(TaskNodes::Batch(batch.to_vec()))).collect();
            self.enqueue(batches);
        }
    }

    fn enqueue(&self, tasks: impl IntoIterator<Item = StyleTask<'a>>) {
        let mut state = self.state.lock().unwrap();
        state.queue.extend(tasks);
        #[cfg(test)]
        {
            let parent = state.queue.last().unwrap().siblings.parent;
            state.split_parents.push(parent);
        }
        let queued = state.queue.len();
        self.queue_len.store(queued, Relaxed);
        let wake = queued.min(self.workers - state.active);
        drop(state);
        if wake == 1 {
            self.ready.notify_one();
        } else if wake > 1 {
            self.ready.notify_all();
        }
    }

    fn next_task(&self, finished: bool) -> Option<StyleTask<'a>> {
        let mut state = self.state.lock().unwrap();
        if finished {
            state.active -= 1;
            self.active.store(state.active, Relaxed);
        }
        loop {
            if state.done {
                return None;
            }
            if let Some(task) = state.queue.pop() {
                state.active += 1;
                self.active.store(state.active, Relaxed);
                self.queue_len.store(state.queue.len(), Relaxed);
                return Some(task);
            }
            if state.active == 0 {
                state.done = true;
                self.ready.notify_all();
                return None;
            }
            state = self.ready.wait(state).unwrap();
        }
    }
}

/// Wake waiting peers if a worker unwinds or spawning a thread panics before
/// the caller can start on the root. The scope then propagates the panic.
struct CancelOnPanic<'p, 'a>(&'p WorkPool<'a>);

impl Drop for CancelOnPanic<'_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.state.lock().unwrap_or_else(|e| e.into_inner()).done = true;
            self.0.ready.notify_all();
        }
    }
}

#[derive(Default)]
struct StyleWorker<'p, 'a> {
    pool: Option<&'p WorkPool<'a>>,
    styles: Styles,
    scratch: StyleScratch,
    ancestors: Vec<ContainerEntry>,
}

fn run_worker<'a>(s: &'a StyleScope<'_>, pool: &WorkPool<'a>, root: Option<NodeId>) -> Styles {
    let _guard = CancelOnPanic(pool);
    let mut worker = StyleWorker { pool: Some(pool), ..Default::default() };
    if let Some(root) = root {
        style_element(s, s.doc_engine, root, None, &mut worker, Walk::ROOT);
    }
    let mut finished = root.is_some();
    while let Some(task) = pool.next_task(finished) {
        worker.ancestors.clear();
        worker.ancestors.extend_from_slice(&task.ancestors);
        let mut visit = |child| task.siblings.visit(s, child, &task.parent_style, &mut worker);
        match task.nodes {
            TaskNodes::Single(child) => visit(child),
            TaskNodes::Batch(nodes) => nodes.into_iter().for_each(visit),
        }
        finished = true;
    }
    worker.styles
}

#[cfg(test)]
std::thread_local! {
    // Measured per pass on the calling thread, independent of concurrent tests.
    static LAST_PARALLEL_WORK: std::cell::RefCell<(Vec<NodeId>, usize)> = const { std::cell::RefCell::new((Vec::new(), 0)) };
}

fn parallel_styles(s: &StyleScope<'_>, root: NodeId, workers: usize) -> Styles {
    let pool = WorkPool::new(workers);
    let mut parts = std::thread::scope(|scope| {
        let _guard = CancelOnPanic(&pool);
        let handles: Vec<_> = (1..workers)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .stack_size(8 * 1024 * 1024)
                    .spawn_scoped(scope, || run_worker(s, &pool, None))
                    .ok()
            })
            .collect();
        let mut parts = vec![run_worker(s, &pool, Some(root))];
        parts.extend(handles.into_iter().map(|h| h.join().expect("style worker panicked")));
        parts
    });
    #[cfg(test)]
    LAST_PARALLEL_WORK.replace((pool.state.into_inner().unwrap().split_parents, parts.iter().filter(|p| !p.elements.is_empty()).count()));
    // Keep the largest map in place and reserve once for the other disjoint maps.
    let largest = (0..parts.len()).max_by_key(|&i| parts[i].elements.len()).unwrap();
    let mut styles = parts.swap_remove(largest);
    styles.elements.reserve(parts.iter().map(|p| p.elements.len()).sum());
    for part in parts {
        merge_styles(&mut styles, part);
    }
    styles
}

fn style_element<'a>(
    s: &'a StyleScope<'_>,
    engine: &'a StyleEngine,
    node: NodeId,
    parent: Option<&ComputedStyle>,
    worker: &mut StyleWorker<'_, 'a>,
    walk: Walk,
) {
    let dom = s.dom;
    let Some(data) = dom.element_data(node) else { return };
    let element = ScopedElement::new(dom, node).with_top_layer(s.top_layer);
    let host_engine = data.shadow_root.map(|sr| s.shadow.shadow_engines.get(&sr).unwrap_or_else(|| s.ua()));
    let slot = if dom
        .parent(node)
        .and_then(|p| dom.shadow_root(p))
        .is_some_and(|sr| s.shadow.manual_roots.contains(&sr))
    {
        s.shadow.manual_assigned_slot(dom, node)
    } else {
        dom.assigned_slot(node)
    };
    let slot_engine = slot.and_then(|slot| s.shadow.shadow_engines.get(&dom.subtree_root(slot)).zip(Some(slot)));
    let levels = data.attr("part").map(|part| part_levels(s, node, part)).unwrap_or_default();
    let ctx = || ShadowStyleCtx {
        parts: &levels,
        host_engine: host_engine.map(|e| (e, ScopedElement::shadow_host(dom, node).with_top_layer(s.top_layer))),
        slotted_engine: slot_engine.map(|(e, slot)| (e, ScopedElement::new(dom, slot).with_top_layer(s.top_layer))),
    };
    let inline = data.attr("style").map(parse_inline_style).unwrap_or_default();
    let list_hint = list_hint(data);
    let hints = list_hint.as_ref().unwrap_or(s.hints);
    let containers = ContainerScope { ancestors: &worker.ancestors };
    let style = engine.compute_style_scoped_cq_bloom_with_scratch(
        element, parent, &inline, s.vp, Some(hints), ctx(), containers, walk.bloom.as_ref(), &mut worker.scratch,
    );
    if style.box_style.display == Display::ListItem {
        if let Some(marker) = engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
            element, PseudoElement::Marker, &style, s.vp, ctx(), containers, walk.bloom.as_ref(), &mut worker.scratch,
        ) {
            worker.styles.note_counters_or_quotes(&marker);
            worker.styles.marker.insert(node, marker);
        }
    }
    let has_children = style.box_style.display != Display::None && !is_replaced(data);
    if has_children {
        for (pseudo, is_before) in [(PseudoElement::Before, true), (PseudoElement::After, false)] {
            if let Some(generated) = engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
                element, pseudo, &style, s.vp, ctx(), containers, walk.bloom.as_ref(), &mut worker.scratch,
            ) {
                if matches!(generated.box_style.content, Content::Text(_) | Content::Items(_))
                    || crate::tree_build::build_images::content_image(&generated.box_style).is_some()
                {
                    worker.styles.note_counters_or_quotes(&generated);
                    if is_before {
                        worker.styles.before.insert(node, generated);
                    } else {
                        worker.styles.after.insert(node, generated);
                    }
                }
            }
        }
    }
    let bs = &style.box_style;
    let is_container = bs.display != Display::None && bs.is_query_container();
    if is_container {
        let size = s.sizes.get(&node).copied().flatten();
        worker.styles.containers.insert(node, size);
        worker.ancestors.push(ContainerEntry { names: bs.container_names.clone(), kind: bs.container_type, size,
            tree: s.dynamic_containers.then(|| makepad_web_css::TreeCountCtx::for_element(element)) });
        worker.styles.max_container_depth = worker.styles.max_container_depth.max(worker.ancestors.len());
    }
    let style_label = data.is_html("button") && style.box_style.display != Display::None;
    let style_svg = data.ns == Namespace::Svg && style.box_style.display != Display::None;
    if (has_children || style_label || style_svg) && walk.depth < MAX_TREE_DEPTH {
        let mut children = flat_kids(dom, node, data, s.shadow).filter(|&c| dom.element_data(c).is_some());
        if let Some(first) = children.next() {
            let siblings = Siblings { parent: node, inner: host_engine.unwrap_or(engine), shadow_host: host_engine.is_some(), walk };
            if let Some(pool) = worker.pool.filter(|p| p.wants_split(walk.depth)) {
                if let Some(second) = children.next() {
                    let remaining = std::iter::once(second).chain(children.by_ref()).collect();
                    pool.share(siblings, remaining, &style, &worker.ancestors);
                }
            }
            for child in std::iter::once(first).chain(children) {
                siblings.visit(s, child, &style, worker);
            }
        }
    }
    if is_container {
        worker.ancestors.pop();
    }
    worker.styles.insert_element(node, style);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow_js::DocumentShadow;
    use makepad_web_css::parse_stylesheet;
    use makepad_web_dom::{HtmlParser, ShadowMode};

    fn assert_same_styles(serial: &Styles, parallel: &Styles) {
        assert_eq!(serial.elements, parallel.elements);
        assert_eq!(serial.before, parallel.before);
        assert_eq!(serial.after, parallel.after);
        assert_eq!(serial.marker, parallel.marker);
        assert_eq!(serial.containers, parallel.containers);
        assert_eq!(serial.max_container_depth, parallel.max_container_depth);
        assert_eq!(serial.has_auto_sizing, parallel.has_auto_sizing);
        assert_eq!(serial.has_named_counters_or_quotes, parallel.has_named_counters_or_quotes);
        assert_eq!(serial.has_extra_images, parallel.has_extra_images);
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
        let sizes = HashMap::new();
        let hints = table_hints(&dom, doc);
        let serial = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, false);
        let parallel = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, true);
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
        shadow.shadow_engines.insert(root, shadow_engine);

        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "#rso {container-type:inline-size}
             #overview {container-name:card;container-type:inline-size}
             @container card (min-width:100px) { #main #answer {display:flex} }
             #badge {display:list-item;list-style-image:url(marker.png);content-visibility:auto}
             #badge::before {content:counter(hits)} #badge::after {content:'end'} #badge::marker {content:'*'}",
        ));
        let by_id = |id| dom.get_element_by_id(doc, id).unwrap();
        let sizes = HashMap::from([(by_id("rso"), Some(Size::new(700.0, 400.0))), (by_id("overview"), Some(Size::new(300.0, 100.0)))]);
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let hints = table_hints(&dom, doc);
        let serial = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, false);
        let parallel = compute_styles_with_table_hints(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None);
        if std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
            let (splits, _workers) = LAST_PARALLEL_WORK.take();
            assert!(splits.len() > 1 && splits.contains(&by_id("rso")), "the results beneath the spine must split");
        }
        assert_eq!(serial.elements[&inside].box_style.display, Display::Grid);
        assert_eq!(serial.elements[&by_id("answer")].box_style.display, Display::Flex);
        assert_eq!(serial.containers, sizes);
        assert_eq!(serial.max_container_depth, 2);
        let badge = by_id("badge");
        assert!(serial.before.contains_key(&badge) && serial.after.contains_key(&badge) && serial.marker.contains_key(&badge));
        assert!(serial.has_auto_sizing && serial.has_named_counters_or_quotes && serial.has_extra_images);
        assert_same_styles(&serial, &parallel);
    }
}
