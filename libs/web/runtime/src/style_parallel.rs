//! Safe multi-threaded CSS style resolution (`#![forbid(unsafe_code)]`, `std::thread::scope`).
//!
//! Each element's computed style depends only on its DOM subtree, immutable `StyleEngine`s,
//! its parent's already-computed `ComputedStyle`, and the ancestor container-query stack.
//! Sibling subtrees are therefore completely data-independent and can be resolved in
//! parallel across CPU cores with zero `unsafe` and zero external crates.
//!
//! The workers borrow the live `Dom` and engines for one pass, which only scoped threads
//! can do in safe Rust: a persistent pool would need `'static` work, i.e. owned or `Arc`
//! snapshots of the document. The calling thread therefore resolves the first chunk itself
//! and spawns one scoped thread per further chunk.
#![forbid(unsafe_code)]

use crate::dom_adapter::ScopedElement;
use crate::tree_build::{flat_kids, is_replaced, list_hint, table_hints, Styles};
use makepad_web_css::{
    parse_inline_style, AncestorBloom, ComputedStyle, ContainerEntry, ContainerScope, Content, Display,
    PseudoElement, RuleSet, ShadowStyleCtx, StyleEngine, StyleScratch, ViewportCtx,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_types::Size;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Minimum total DOM node count before parallel style fan-out is considered.
const PARALLEL_MIN_DOM_NODES: usize = 1024;
/// Minimum element children on a container to fan out across worker threads.
const PARALLEL_MIN_CHILDREN: usize = 32;
/// Maximum concurrent worker threads for style resolution.
const MAX_STYLE_THREADS: usize = 8;

/// The engine whose rules an element is matched in: its shadow tree's, or
/// the bare user-agent engine for a shadow tree without one, never the
/// document's for an element inside a shadow tree.
fn engine_for_node<'a>(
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
    hints: &'a RuleSet,
    sizes: &'a HashMap<NodeId, Option<Size>>,
    vp: ViewportCtx,
    allow_parallel: bool,
}

impl StyleScope<'_> {
    fn ua(&self) -> &StyleEngine {
        self.ua.get_or_init(StyleEngine::new)
    }
}

fn merge_styles(dst: &mut Styles, src: Styles) {
    dst.elements.reserve(src.elements.len());
    dst.elements.extend(src.elements);
    dst.before.extend(src.before);
    dst.after.extend(src.after);
    dst.marker.extend(src.marker);
    dst.containers.extend(src.containers);
    dst.max_container_depth = dst.max_container_depth.max(src.max_container_depth);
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
    compute_styles_with_table_hints(dom, doc, engine, shadow, vp, sizes, &table_hints(dom, doc))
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
) -> Styles {
    compute_styles_inner(dom, doc, engine, shadow, vp, sizes, hints, dom.node_count() >= PARALLEL_MIN_DOM_NODES)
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
    allow_parallel: bool,
) -> Styles {
    let mut styles = Styles::default();
    if let Some(root) = dom.document_element(doc) {
        let scope = StyleScope { dom, doc_engine: engine, shadow, ua: OnceLock::new(), hints, sizes, vp, allow_parallel };
        let walk = Walk { depth: 0, can_parallel: allow_parallel, bloom: ROOT_ANCESTOR_BLOOM };
        let mut scratch = StyleScratch::default();
        style_element(&scope, engine, root, None, &mut styles, &mut Vec::new(), &mut scratch, walk);
    }
    styles
}

/// Where an element sits in the walk.
#[derive(Clone, Copy)]
struct Walk {
    depth: usize,
    can_parallel: bool,
    /// The filter of the element's strict ancestors, when the pass keeps one.
    bloom: Option<AncestorBloom>,
}

/// The engine a flat-tree child of `node` is matched in.
fn child_engine<'a>(s: &'a StyleScope<'_>, node: NodeId, child: NodeId, inner: &'a StyleEngine) -> &'a StyleEngine {
    if s.dom.parent(child) == Some(node) {
        inner
    } else {
        engine_for_node(s.dom, child, s.doc_engine, &s.shadow.shadow_engines, s.ua())
    }
}

/// Resolves one chunk of sibling subtrees into a fresh style map.
fn style_chunk(s: &StyleScope<'_>, node: NodeId, inner: &StyleEngine, parent: &ComputedStyle,
    chunk: &[NodeId], ancestors: &[ContainerEntry], walk: Walk) -> Styles {
    let mut local = Styles::default();
    let mut local_anc = ancestors.to_vec();
    let mut scratch = StyleScratch::default();
    for &child in chunk {
        let w = Walk { depth: walk.depth + 1, can_parallel: false, bloom: child_bloom(s.dom, node, child, walk.bloom) };
        style_element(s, child_engine(s, node, child, inner), child, Some(parent), &mut local, &mut local_anc, &mut scratch, w);
    }
    local
}

#[allow(clippy::too_many_arguments)]
fn style_element(
    s: &StyleScope<'_>,
    engine: &StyleEngine,
    node: NodeId,
    parent: Option<&ComputedStyle>,
    styles: &mut Styles,
    ancestors: &mut Vec<ContainerEntry>,
    scratch: &mut StyleScratch,
    walk: Walk,
) {
    let Walk { depth, can_parallel, .. } = walk;
    let dom = s.dom;
    let Some(data) = dom.element_data(node) else { return };
    let element = ScopedElement::new(dom, node);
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
    let ctx = || ShadowStyleCtx {
        host_engine: host_engine.map(|e| (e, ScopedElement::shadow_host(dom, node))),
        slotted_engine: slot_engine.map(|(e, slot)| (e, ScopedElement::new(dom, slot))),
    };
    let inline = data.attr("style").map(parse_inline_style).unwrap_or_default();
    let list_hint = list_hint(data);
    let hints = list_hint.as_ref().unwrap_or(s.hints);
    let containers = ContainerScope { ancestors };
    let style = engine.compute_style_scoped_cq_bloom_with_scratch(
        element, parent, &inline, s.vp, Some(hints), ctx(), containers, walk.bloom.as_ref(), scratch,
    );
    if style.box_style.display == Display::ListItem {
        if let Some(marker) = engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
            element, PseudoElement::Marker, &style, s.vp, ctx(), containers, walk.bloom.as_ref(), scratch,
        ) {
            styles.marker.insert(node, marker);
        }
    }
    let has_children = style.box_style.display != Display::None && !is_replaced(data);
    if has_children {
        for (pseudo, into) in [(PseudoElement::Before, &mut styles.before), (PseudoElement::After, &mut styles.after)] {
            if let Some(generated) = engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(
                element, pseudo, &style, s.vp, ctx(), containers, walk.bloom.as_ref(), scratch,
            ) {
                if matches!(generated.box_style.content, Content::Text(_) | Content::Items(_)) {
                    into.insert(node, generated);
                }
            }
        }
    }
    let bs = &style.box_style;
    let is_container = bs.display != Display::None && bs.is_query_container();
    if is_container {
        let size = s.sizes.get(&node).copied().flatten();
        styles.containers.insert(node, size);
        ancestors.push(ContainerEntry { names: bs.container_names.clone(), kind: bs.container_type, size });
        styles.max_container_depth = styles.max_container_depth.max(ancestors.len());
    }
    let style_label = data.is_html("button") && style.box_style.display != Display::None;
    let style_svg = data.ns == Namespace::Svg && style.box_style.display != Display::None;
    if (has_children || style_label || style_svg) && depth < MAX_TREE_DEPTH {
        let inner = host_engine.unwrap_or(engine);
        if can_parallel && s.allow_parallel && host_engine.is_none() {
            let elem_children: Vec<NodeId> = flat_kids(dom, node, data, s.shadow)
                .filter(|&c| dom.element_data(c).is_some())
                .collect();
            let threads = if elem_children.len() >= PARALLEL_MIN_CHILDREN {
                std::thread::available_parallelism()
                    .map_or(1, |n| n.get())
                    .min(MAX_STYLE_THREADS)
                    .min(elem_children.len() / 16)
            } else {
                1
            };
            if threads > 1 {
                let chunk_size = elem_children.len().div_ceil(threads);
                let mut chunks = elem_children.chunks(chunk_size);
                let first = chunks.next().unwrap_or(&[]);
                let anc_slice = ancestors.as_slice();
                let style_ref = &style;
                let partials: Vec<Styles> = std::thread::scope(|sc| {
                    let handles: Vec<_> = chunks
                        .map(|chunk| sc.spawn(move || style_chunk(s, node, inner, style_ref, chunk, anc_slice, walk)))
                        .collect();
                    // The calling thread resolves the first chunk instead of waiting idle.
                    let mut partials = vec![style_chunk(s, node, inner, style_ref, first, anc_slice, walk)];
                    partials.extend(handles.into_iter().map(|h| h.join().expect("style worker thread panicked")));
                    partials
                });
                for part in partials {
                    merge_styles(styles, part);
                }
            } else {
                for child in elem_children {
                    let w = Walk { depth: depth + 1, can_parallel, bloom: child_bloom(dom, node, child, walk.bloom) };
                    style_element(s, child_engine(s, node, child, inner), child, Some(&style), styles, ancestors, scratch, w);
                }
            }
        } else {
            for child in flat_kids(dom, node, data, s.shadow) {
                let child_engine = if host_engine.is_some() { inner } else { child_engine(s, node, child, inner) };
                let w = Walk { depth: depth + 1, can_parallel, bloom: child_bloom(dom, node, child, walk.bloom) };
                style_element(s, child_engine, child, Some(&style), styles, ancestors, scratch, w);
            }
        }
    }
    if is_container {
        ancestors.pop();
    }
    styles.elements.insert(node, style);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow_js::DocumentShadow;
    use makepad_web_css::parse_stylesheet;
    use makepad_web_dom::HtmlParser;

    #[test]
    fn parallel_style_resolution_matches_serial_exactly() {
        let mut html = String::from("<!doctype html><html><head><style>.card{color:#222;padding:8px;margin:4px}.card:nth-child(2n){background:#eee}p{font-size:14px}</style></head><body><div class=wrap>");
        for i in 0..160 {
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
        let serial = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, false);
        let parallel = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, true);
        assert_eq!(serial.elements, parallel.elements);
        assert_eq!(serial.before, parallel.before);
        assert_eq!(serial.after, parallel.after);
        assert_eq!(serial.marker, parallel.marker);
        assert_eq!(serial.containers, parallel.containers);
        assert_eq!(serial.max_container_depth, parallel.max_container_depth);
    }
}
