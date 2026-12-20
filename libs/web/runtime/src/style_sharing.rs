#![forbid(unsafe_code)]
//! The per-worker style sharing cache (DOD-6a): an element whose computed style must equal
//! one a recent sibling or cousin computed takes that `Arc<ComputedStyle>` (and its
//! `::marker`, `::before` and `::after` styles) instead of matching and cascading again.
//!
//! Two elements share only when every input of the cascade is provably the same:
//! - the same engine, the same parent style (`Arc::ptr_eq`: a sibling, or a cousin whose
//!   parent shared its parent's style), the same ancestor query containers (an epoch that
//!   names the container stack), and siblings only while `style()` queries or `@scope` rules
//!   read the parent element;
//! - an ordinary flat-tree child (not a shadow host, not slotted, no `part`, no `style`
//!   attribute, no `<ol start>`/`<li value>` hint), with no declaration or registered initial
//!   value reading its sibling position or identity (`sibling-index()`, `random()`), nor a
//!   parent value that does;
//! - the same namespace, tag, classes, DOM and selector state, form state, top-layer state
//!   and replaced-ness; an ID no selector, `[id]` or `:target` reads; the same values of every
//!   attribute a selector, a hint or the HTML rendering rules read (all of them while a
//!   declaration or a registered initial value calls `attr()`, and for SVG and MathML elements);
//! - the same matches of the engine's revalidation rules (positional pseudo-classes,
//!   sibling combinators, `:has()`, `:empty`, `:lang()`, `:dir()`, `@scope`, ...) for the
//!   element and its pseudo-elements, under the `style()` query answers its cascade sees
//!   ([`StyleEngine::revalidation_matches`]);
//! - no style of the element that records its sibling position (an animated element or
//!   pseudo-element).
//!
//! Every other rule's selector reads only what those checks compare, on the element and on
//! ancestors that are the same elements or themselves shared a style under these checks.

use crate::dom_adapter::DomElement;
use makepad_web_css::{
    AncestorBloom, ComputedStyle, ContainerScope, PseudoState, RevalMatch, RuleSet, SelectorElement, StyleEngine,
    StyleScratch, ViewportCtx,
};
use makepad_web_dom::{Attr, Dom, ElementData, Namespace, NodeId};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

/// The recently styled elements a worker compares against.
pub(super) const SHARE_CACHE_SIZE: usize = 32;

/// Attributes the HTML rendering rules or the style pass read whether or not a selector names
/// them. `id` and `class` have checks of their own; an element with `style` never shares.
const IMPLICIT_STYLE_ATTRS: &[&str] = &[
    "dir", "lang", "xml:lang", "hidden", "slot", "part", "exportparts", "start", "value", "open", "colspan",
    "rowspan", "disabled", "checked", "selected", "readonly", "required", "multiple", "type", "href",
    "contenteditable", "popover",
];

/// The styles one element computed, which an element that passes every check takes.
#[derive(Clone)]
pub(crate) struct SharedStyles {
    pub style: Arc<ComputedStyle>,
    pub marker: Option<Arc<ComputedStyle>>,
    pub before: Option<Arc<ComputedStyle>>,
    pub after: Option<Arc<ComputedStyle>>,
}

impl SharedStyles {
    /// True when one of the styles records the element's sibling position (an animated
    /// element or pseudo-element keeps it for `@keyframes`): the element, its `::marker`,
    /// `::before` and `::after`, and the `::first-letter` and `::first-line` its style holds.
    pub(crate) fn records_position(style: &ComputedStyle, pseudos: [Option<&ComputedStyle>; 3]) -> bool {
        let first_line = style.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref());
        [Some(style), style.box_style.first_letter.as_deref(), first_line]
            .into_iter()
            .chain(pseudos)
            .flatten()
            .any(|s| s.box_style.ext.as_ref().is_some_and(|e| e.sibling_info.is_some()))
    }
}

/// An element that may share a style, as the cache compares it.
pub(super) struct Probe<'a> {
    node: NodeId,
    parent_node: NodeId,
    data: &'a ElementData,
    element: DomElement<'a>,
    engine: &'a StyleEngine,
    parent: Arc<ComputedStyle>,
    epoch: u64,
    bloom: Option<AncestorBloom>,
    replaced: bool,
    state: PseudoState,
    top_layer: (bool, bool),
}

/// Where an element sits for [`Probe::new`].
pub(super) struct ProbeCtx<'a, 'p> {
    pub dom: &'a Dom,
    pub node: NodeId,
    pub data: &'a ElementData,
    pub element: DomElement<'a>,
    pub engine: &'a StyleEngine,
    pub hints: &'p RuleSet,
    pub parent: Option<&'p Arc<ComputedStyle>>,
    /// The flat-tree parent.
    pub parent_node: Option<NodeId>,
    pub slotted: bool,
    pub epoch: u64,
    pub bloom: Option<AncestorBloom>,
    pub replaced: bool,
}

impl<'a> Probe<'a> {
    /// The element's probe, or `None` when no other element can have its style.
    pub(super) fn new(c: ProbeCtx<'a, '_>) -> Option<Self> {
        let (data, engine, hints) = (c.data, c.engine, c.hints);
        let parent = c.parent?;
        let parent_node = c.parent_node?;
        if c.dom.parent(c.node) != Some(parent_node) || c.slotted || data.shadow_root.is_some()
            || data.attr("part").is_some() || data.attr("style").is_some()
            || engine.has_sibling_fn() || hints.has_sibling_fn() || parent.custom_properties.has_sibling_fn_value()
            || !id_is_irrelevant(data, engine, hints)
        {
            return None;
        }
        Some(Self {
            node: c.node,
            parent_node,
            data,
            element: c.element,
            engine,
            parent: Arc::clone(parent),
            epoch: c.epoch,
            bloom: c.bloom,
            replaced: c.replaced,
            state: c.element.pseudo_state(),
            top_layer: (c.element.is_modal(), c.element.is_popover_open()),
        })
    }
}

/// An ID no selector, attribute selector or `:target` reads.
fn id_is_irrelevant(data: &ElementData, engine: &StyleEngine, hints: &RuleSet) -> bool {
    let Some(id) = data.id() else { return true };
    !engine.has_id_selector(id) && !hints.has_id_selector(id) && !engine.has_attr_selector("id")
        && !hints.has_attr_selector("id") && !engine.has_target_pseudo()
}

/// True when the cascade can read attribute `name` without `attr()`.
fn relevant_attr(name: &str, engine: &StyleEngine, hints: &RuleSet) -> bool {
    let lower = if name.bytes().any(|b| b.is_ascii_uppercase()) { Cow::Owned(name.to_ascii_lowercase()) } else { Cow::Borrowed(name) };
    let read = |n: &str| IMPLICIT_STYLE_ATTRS.contains(&n) || engine.has_attr_selector(n) || hints.has_attr_selector(n);
    // A prefixed name (`xml:lang`, `xlink:href`) also answers to its local part (`[*|lang]`).
    read(&lower) || lower.rsplit_once(':').is_some_and(|(_, local)| read(local))
}

/// The same relevant attributes, in the same order, with the same values.
fn attrs_match(a: &[Attr], b: &[Attr], exact: bool, relevant: impl Fn(&str) -> bool) -> bool {
    if exact {
        return a == b;
    }
    let (mut a, mut b) = (a.iter().filter(|x| relevant(&x.name)), b.iter().filter(|x| relevant(&x.name)));
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            _ => return false,
        }
    }
}

struct ShareEntry<'a> {
    probe: Probe<'a>,
    styles: SharedStyles,
    /// The element's revalidation matches, computed on its first comparison.
    reval: Option<Vec<RevalMatch>>,
}

/// One worker's cache, most recent first. Entries borrow the DOM and engines of the pass.
#[derive(Default)]
pub(super) struct StyleSharingCache<'a> {
    entries: VecDeque<ShareEntry<'a>>,
    /// The last probed element's revalidation matches, kept for its entry.
    probed: Option<(NodeId, Vec<RevalMatch>)>,
    pub hits: usize,
    pub misses: usize,
}

impl<'a> StyleSharingCache<'a> {
    /// The styles of a cached element `p` must have, or `None` (a miss).
    pub(super) fn lookup(
        &mut self, p: &Probe<'a>, hints: &RuleSet, vp: ViewportCtx, containers: ContainerScope<'_>,
        scratch: &mut StyleScratch,
    ) -> Option<SharedStyles> {
        self.probed = None;
        let siblings_only = p.engine.has_style_queries() || p.engine.has_scopes();
        let reval = p.engine.has_revalidation_rules(Some(hints));
        let exact_attrs = p.data.ns != Namespace::Html || p.engine.has_attr_fn() || hints.has_attr_fn();
        let relevant = |name: &str| relevant_attr(name, p.engine, hints);
        let mut current: Option<Vec<RevalMatch>> = None;
        let mut hit = None;
        for i in 0..self.entries.len() {
            let e = &self.entries[i].probe;
            let quick = Arc::ptr_eq(&e.parent, &p.parent)
                && std::ptr::eq(e.engine, p.engine)
                && e.epoch == p.epoch
                && (!siblings_only || e.parent_node == p.parent_node)
                && e.data.ns == p.data.ns
                && e.data.tag == p.data.tag
                && e.data.classes == p.data.classes
                && e.data.pseudo == p.data.pseudo
                && e.state == p.state
                && e.top_layer == p.top_layer
                && e.data.custom_defined == p.data.custom_defined
                && e.data.form == p.data.form
                && e.replaced == p.replaced
                && attrs_match(&e.data.attrs, &p.data.attrs, exact_attrs, relevant);
            if !quick {
                continue;
            }
            if reval {
                let mine = current.get_or_insert_with(|| {
                    let mut out = Vec::new();
                    p.engine.revalidation_matches(
                        p.element, Some(&*p.parent), Some(hints), vp, containers, p.bloom.as_ref(), scratch, &mut out,
                    );
                    out
                });
                let entry = &mut self.entries[i];
                let theirs = entry.reval.get_or_insert_with(|| {
                    let (e, mut out) = (&entry.probe, Vec::new());
                    e.engine.revalidation_matches(
                        e.element, Some(&*e.parent), Some(hints), vp, containers, e.bloom.as_ref(), scratch, &mut out,
                    );
                    out
                });
                if theirs != mine {
                    continue;
                }
            }
            hit = Some(i);
            break;
        }
        let Some(i) = hit else {
            self.misses += 1;
            self.probed = current.map(|v| (p.node, v));
            return None;
        };
        self.hits += 1;
        let entry = self.entries.remove(i).expect("a found entry");
        let styles = entry.styles.clone();
        self.entries.push_front(entry);
        Some(styles)
    }

    /// Caches the styles `probe`'s element computed. Styles that record the element's sibling
    /// position ([`SharedStyles::records_position`]) are never shared.
    pub(super) fn insert(&mut self, probe: Probe<'a>, styles: SharedStyles) {
        if SharedStyles::records_position(&styles.style, [styles.marker.as_deref(), styles.before.as_deref(), styles.after.as_deref()]) {
            return;
        }
        let reval = self.probed.take().filter(|(n, _)| *n == probe.node).map(|(_, v)| v);
        if self.entries.len() == SHARE_CACHE_SIZE {
            self.entries.pop_back();
        }
        self.entries.push_front(ShareEntry { probe, styles, reval });
    }
}

/// Names the contents of a worker's ancestor query-container stack: two elements with the
/// same epoch see the same containers. The empty stack is epoch 0.
#[derive(Default)]
pub(super) struct ContainerEpochs {
    current: u64,
    saved: Vec<u64>,
    next: u64,
}

impl ContainerEpochs {
    pub(super) fn current(&self) -> u64 {
        self.current
    }

    /// A container was pushed: a stack no earlier element saw.
    pub(super) fn push(&mut self) {
        self.saved.push(self.current);
        self.next += 1;
        self.current = self.next;
    }

    /// The matching push was popped: the stack before it.
    pub(super) fn pop(&mut self) {
        self.current = self.saved.pop().unwrap_or(0);
    }

    /// The stack was replaced (a stolen task's containers).
    pub(super) fn reset(&mut self, empty: bool) {
        self.saved.clear();
        if empty {
            self.current = 0;
        } else {
            self.next += 1;
            self.current = self.next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{compute_styles_inner, PassOptions, ACTIVE_STYLE_WORKERS, LAST_PARALLEL_WORK, MAX_STYLE_THREADS};
    use super::*;
    use crate::shadow_js::DocumentShadow;
    use crate::tree_build::{table_hints, Styles};
    use makepad_web_css::{parse_stylesheet, tokenize, Content, Display, PropertyRule};
    use makepad_web_dom::HtmlParser;
    use crate::tree_build::ContainerState;
    use std::sync::atomic::AtomicUsize;

    /// A pass over `doc` with the sharing cache and one without (serial, or in parallel on a
    /// budget of its own), with the cache's hits.
    fn passes(dom: &Dom, doc: NodeId, engine: &StyleEngine, parallel: bool) -> (Styles, Styles, usize) {
        let (shadow, sizes, hints) = (DocumentShadow::default(), ContainerState::default(), table_hints(dom, doc));
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let budget = AtomicUsize::new(0);
        let pass = |share| {
            let opts = PassOptions { parallel, share, budget: &budget, cap: if parallel { 4 } else { MAX_STYLE_THREADS }, resize: None };
            let styles = compute_styles_inner(dom, doc, engine, &shadow, vp, &sizes, &hints, None, opts);
            (styles, LAST_PARALLEL_WORK.take().share_hits)
        };
        let ((shared, hits), (uncached, _)) = (pass(true), pass(false));
        (shared, uncached, hits)
    }

    /// The maps of both passes hold equal styles for the same nodes.
    fn assert_same(shared: &Styles, uncached: &Styles) {
        assert_eq!(shared.elements, uncached.elements, "bit-exact with the uncached cascade");
        assert_eq!((&shared.before, &shared.after, &shared.marker), (&uncached.before, &uncached.after, &uncached.marker));
        assert_eq!(shared.containers, uncached.containers);
    }

    /// The element children of the element with `id`.
    fn kids(dom: &Dom, doc: NodeId, id: &str) -> Vec<NodeId> {
        let n = dom.get_element_by_id(doc, id).expect("by id");
        dom.children(n).filter(|&c| dom.element_data(c).is_some()).collect()
    }

    #[test]
    fn style_sharing_cache_reuses_arc_for_matching_siblings_and_rejects_id_attr_nth_hover_inline_style() {
        let css = ".card{color:#123;padding:4px} .card::before{content:'>'} .card b{font-weight:bold}
            .c{color:#456} #special{color:red} [data-x]{color:green} .c:nth-child(2n){background-color:#eee}
            .c:hover{color:blue} .c:first-child{margin-top:1px} .c:empty{min-height:3px}";
        let mut html = format!("<!doctype html><html><head><style>{css}</style></head><body><div id=list>");
        html.push_str(&"<div class=card><b>x</b></div>".repeat(200));
        // By position: 1 :first-child, 2 even, 3 odd, 4 #special, 5 odd (3's twin), 6 [data-x],
        // 7 odd and hovered, 8 style=, 9 hidden, 10 even (2's twin), 11 :empty, 12 an unread id.
        html.push_str("</div><div id=mixed><p class=c>1</p><p class=c>2</p><p class=c>3</p><p class=c id=special>4</p>\
            <p class=c>5</p><p class=c data-x=1>6</p><p class=c>7</p><p class=c style='color:red'>8</p>\
            <p class=c hidden>9</p><p class=c>10</p><p class=c></p><p class=c id=unread>12</p></div></body></html>");
        let (mut dom, doc) = HtmlParser::parse_document(&html);
        let kids = |dom: &Dom, id: &str| {
            let n = dom.get_element_by_id(doc, id).expect("by id");
            dom.children(n).filter(|&c| dom.element_data(c).is_some()).collect::<Vec<_>>()
        };
        let (cards, mixed) = (kids(&dom, "list"), kids(&dom, "mixed"));
        dom.set_pseudo_state(mixed[6], makepad_web_dom::PseudoState::HOVER, true);
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(css));
        let (shadow, sizes, hints) = (DocumentShadow::default(), ContainerState::default(), table_hints(&dom, doc));
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let pass = |share| {
            let opts = PassOptions { parallel: false, share, budget: &ACTIVE_STYLE_WORKERS, cap: MAX_STYLE_THREADS, resize: None };
            let t0 = std::time::Instant::now();
            let styles = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, opts);
            (styles, LAST_PARALLEL_WORK.take(), t0.elapsed().as_secs_f64() * 1000.0)
        };
        let (shared, stats, shared_ms) = pass(true);
        let (uncached, plain, uncached_ms) = pass(false);
        eprintln!(
            "STYLE_SHARING_BENCH[200_cards] uncached_ms={uncached_ms:.3} shared_ms={shared_ms:.3} \
             hits={} misses={} hit_rate={:.1}%",
            stats.share_hits,
            stats.share_misses,
            stats.share_hits as f64 * 100.0 / (stats.share_hits + stats.share_misses).max(1) as f64,
        );
        assert_eq!(plain.share_hits + plain.share_misses, 0, "no cache without sharing");
        assert!(stats.share_hits >= 190, "hits: {}", stats.share_hits);

        // Siblings share the element and `::before` styles; their children share as cousins.
        let el = &shared.elements;
        let same = |a: &NodeId, b: &NodeId| Arc::ptr_eq(&el[a], &el[b]);
        let bolds: Vec<NodeId> =
            cards.iter().map(|&c| dom.children(c).find(|&b| dom.element_data(b).is_some()).expect("a child")).collect();
        assert!(cards.iter().all(|c| same(c, &cards[0]) && Arc::ptr_eq(&shared.before[c], &shared.before[&cards[0]])));
        assert!(bolds.iter().all(|b| same(b, &bolds[0])), "cousins under shared parents share");
        assert!(!Arc::ptr_eq(&uncached.elements[&cards[1]], &uncached.elements[&cards[0]]), "the uncached pass shares nothing");

        // Twins share; an ID a selector reads, a read attribute, a different position match,
        // hover, :first-child, :empty, an inline style and `hidden` never do.
        assert!(same(&mixed[2], &mixed[4]) && same(&mixed[1], &mixed[9]) && same(&mixed[1], &mixed[11]));
        for i in [0, 3, 5, 6, 7, 8, 10] {
            assert!(mixed.iter().enumerate().all(|(j, n)| j == i || !same(&mixed[i], n)), "child {} shared", i + 1);
        }
        assert!(!same(&mixed[1], &mixed[2]), "odd and even positions differ");
        assert_eq!(shared.elements, uncached.elements, "bit-exact with the uncached cascade");
        assert_eq!((&shared.before, &shared.after, &shared.marker), (&uncached.before, &uncached.after, &uncached.marker));
        assert_eq!(shared.containers, uncached.containers);
    }

    #[test]
    fn style_sharing_answers_container_style_queries_as_the_cascade_does() {
        let css = ".wide{--mode: wide} @container style(--mode: wide) { span:nth-child(2) { display: none } }";
        let (dom, doc) = HtmlParser::parse_document("<!doctype html><body><div id=list class=wide>\
            <span><b>1</b></span><span><b>2</b></span><span><b>3</b></span></div></body>");
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(css));
        let spans = kids(&dom, doc, "list");
        let bolds: Vec<NodeId> = spans.iter().map(|&s| dom.children(s).find(|&b| dom.element_data(b).is_some()).expect("a b")).collect();
        let (shared, uncached, hits) = passes(&dom, doc, &engine, false);
        // The second span matches the queried rule: hidden, and its subtree never styled.
        assert_eq!(uncached.elements[&spans[1]].box_style.display, Display::None);
        assert!(!uncached.elements.contains_key(&bolds[1]) && !shared.elements.contains_key(&bolds[1]));
        assert_same(&shared, &uncached);
        // The first and third still share; their children (cousins) do not, as a `style()`
        // query reads the parent element.
        assert!(hits >= 1 && Arc::ptr_eq(&shared.elements[&spans[0]], &shared.elements[&spans[2]]));
        assert!(!Arc::ptr_eq(&shared.elements[&bolds[0]], &shared.elements[&bolds[2]]));
    }

    #[test]
    fn style_sharing_compares_attributes_a_registered_initial_value_reads() {
        let html = "<!doctype html><body><div id=list><span data-caption=One>a</span><span data-caption=Two>b</span></div></body>";
        let (dom, doc) = HtmlParser::parse_document(html);
        let spans = kids(&dom, doc, "list");
        let caption = |styles: &Styles, n: &NodeId| match &styles.before[n].box_style.misc.content {
            Content::Text(t) => t.clone(),
            other => panic!("generated text, not {other:?}"),
        };
        // Registered by `@property`, and from script.
        let mut by_rule = StyleEngine::new();
        by_rule.add_author_stylesheet(parse_stylesheet(
            "@property --caption { syntax: '*'; inherits: false; initial-value: attr(data-caption) }
             span::before { content: var(--caption) }",
        ));
        let mut by_script = StyleEngine::new();
        by_script.add_author_stylesheet(parse_stylesheet("span::before { content: var(--caption) }"));
        let rule = PropertyRule::new("--caption", "*", false, Some(&tokenize("attr(data-caption)"))).expect("a valid registration");
        by_script.register_property(rule).expect("registered");
        for engine in [&by_rule, &by_script] {
            assert!(engine.has_attr_fn());
            let (shared, uncached, _) = passes(&dom, doc, engine, false);
            assert_eq!((caption(&uncached, &spans[0]), caption(&uncached, &spans[1])), ("One".into(), "Two".into()));
            assert_eq!((caption(&shared, &spans[0]), caption(&shared, &spans[1])), ("One".into(), "Two".into()));
            assert_same(&shared, &uncached);
        }
    }

    #[test]
    fn style_sharing_keeps_animated_pseudo_element_sibling_positions() {
        let css = "@keyframes vary { to { width: 10px } } span::before { content: 'x'; display: block; animation: vary 1s both }";
        let (dom, doc) = HtmlParser::parse_document("<!doctype html><body><div id=list><span>a</span><span>b</span></div></body>");
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(css));
        let spans = kids(&dom, doc, "list");
        let (shared, uncached, _) = passes(&dom, doc, &engine, false);
        let position = |styles: &Styles, n: &NodeId| styles.before[n].box_style.ext.as_ref().and_then(|e| e.sibling_info);
        for styles in [&shared, &uncached] {
            assert_eq!((position(styles, &spans[0]), position(styles, &spans[1])), (Some((1, 2)), Some((2, 2))));
        }
        assert!(shared.elements[&spans[0]].box_style.ext.as_ref().is_none_or(|e| e.sibling_info.is_none()));
        assert_same(&shared, &uncached);
    }

    #[test]
    fn style_maps_of_a_small_document_far_up_the_arena_stay_sparse() {
        // A frame's document lives in the outer document's arena, after its nodes.
        let (mut dom, _) = HtmlParser::parse_document(&format!("<!doctype html><body>{}</body>", "<p>x</p>".repeat(3_000)));
        let doc = dom.create_document();
        let [html, head, body, a, b] = ["html", "head", "body", "span", "span"].map(|t| dom.create_element(Namespace::Html, t));
        for (parent, child) in [(doc, html), (html, head), (html, body), (body, a), (body, b)] {
            dom.append_child(parent, child).expect("appended");
        }
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet("span::before { content: '>' }"));
        for parallel in [false, true] {
            let (shared, uncached, _) = passes(&dom, doc, &engine, parallel);
            for styles in [&shared, &uncached] {
                let (el, before) = (&styles.elements, &styles.before);
                assert!(el.span() > 6_000 && !el.is_dense() && el.capacity() < 64 && el.len() == 5, "parallel: {parallel}");
                assert!(!before.is_dense() && before.capacity() < 64 && before.keys().all(|n| n == a || n == b));
                let mut keys: Vec<NodeId> = el.keys().collect();
                keys.sort_unstable_by_key(|n| n.index());
                assert_eq!(keys, [html, head, body, a, b]);
            }
            assert_same(&shared, &uncached);
        }
    }

    #[test]
    fn style_sharing_parallel_serp_cards_match_uncached_with_high_hit_rate() {
        let css = "body{font-family:sans-serif;margin:0;color:#202124}.serp{max-width:720px;margin:0 auto}\
            .result{padding:12px 0;border-bottom:1px solid #eee}.title{font-size:18px;color:#1a0dab}\
            .url{font-size:13px;color:#006621}.snippet{font-size:14px;color:#4d5156;line-height:1.5}\
            .badge{display:inline-block;padding:2px 6px;border-radius:4px;background:#f1f3f4}\
            .result:hover .title{text-decoration:underline}.result:first-child{padding-top:20px}";
        let card = "<article class=result><h3 class=title><a href=#>Result heading</a></h3>\
            <div class=url>https://example.invalid/item</div>\
            <p class=snippet>Summary line <span class=badge>tag</span> with body copy.</p></article>";
        let html = format!("<!doctype html><html><body><main class=serp>{}</main></body></html>", card.repeat(260));
        let (dom, doc) = HtmlParser::parse_document(&html);
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(css));
        let (shadow, sizes, hints) = (DocumentShadow::default(), ContainerState::default(), table_hints(&dom, doc));
        let vp = ViewportCtx { width: 1280.0, height: 800.0, dpi: 1.0, dark_mode: false };
        let budget = AtomicUsize::new(0);
        let run = |parallel, share| {
            let opts = PassOptions { parallel, share, budget: &budget, cap: 4, resize: None };
            let t0 = std::time::Instant::now();
            let styles = compute_styles_inner(&dom, doc, &engine, &shadow, vp, &sizes, &hints, None, opts);
            (styles, LAST_PARALLEL_WORK.take(), t0.elapsed().as_secs_f64() * 1000.0)
        };
        // Warm UA engine once before timing.
        let _ = run(false, false);
        let (uncached_s, _, uncached_serial_ms) = run(false, false);
        let (shared_s, s_stats, shared_serial_ms) = run(false, true);
        let (uncached_p, _, uncached_parallel_ms) = run(true, false);
        let (shared_p, p_stats, shared_parallel_ms) = run(true, true);
        eprintln!(
            "STYLE_SHARING_BENCH[260_serp_cards_dom_{}] serial_uncached_ms={uncached_serial_ms:.3} \
             serial_shared_ms={shared_serial_ms:.3} parallel_uncached_ms={uncached_parallel_ms:.3} \
             parallel_shared_ms={shared_parallel_ms:.3} serial_hits={} serial_misses={} \
             parallel_hits={} parallel_misses={}",
            dom.node_count(),
            s_stats.share_hits,
            s_stats.share_misses,
            p_stats.share_hits,
            p_stats.share_misses,
        );
        assert!(s_stats.share_hits >= 1500 && p_stats.share_hits >= 1400);
        assert_same(&shared_s, &uncached_s);
        assert_same(&shared_p, &uncached_p);
        assert_same(&shared_p, &uncached_s);
    }
}
