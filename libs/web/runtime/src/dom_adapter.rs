#![forbid(unsafe_code)]
//! The document as the selector matcher sees it.
//!
//! [`DomElement`] is a `Copy` handle on one element of a `Dom`. Hover, active,
//! focus and visited live in the element's `PseudoState` bits, which the
//! session sets; checkedness and disabledness are read from the attributes and
//! the form control state.
//!
//! Local names and element tests read the dense `tag_atoms` array (4 B per slot)
//! instead of the node's `NodeData`. [`SelectorElement::nth_cache_keys`] names each
//! element and its sibling list across every `Dom` (its `dom_id` above the `NodeId`)
//! under the arena's `tree_generation`, so a `StyleScratch` answers `:nth-*()` from
//! one recorded list instead of walking the siblings of every element.

use makepad_web_css::{PseudoState, SelectorElement, TargetRel};
use makepad_web_dom::{AttrNamespace, Dom, ElementData, Namespace, NodeData, NodeId, PseudoState as DomState};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, RwLock};

/// The document language (HTML §3.2.6.2) of each `Dom` being styled, by its address, while a
/// [`DocLangScope`] holds it. Style workers on other threads read it through
/// `SelectorElement::document_language`.
static DOC_LANGS: OnceLock<RwLock<HashMap<usize, &'static str>>> = OnceLock::new();
/// Interned language tags: a page names a handful, so the set stays small.
static LANG_TAGS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
/// Interned tags at most: BCP 47 tags past these bounds are not well-formed languages.
const MAX_LANG_TAGS: usize = 256;
const MAX_LANG_TAG_LEN: usize = 64;

fn intern_lang(tag: &str) -> Option<&'static str> {
    if tag.len() > MAX_LANG_TAG_LEN {
        return None;
    }
    let mut tags = LANG_TAGS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&t) = tags.get(tag) {
        return Some(t);
    }
    if tags.len() >= MAX_LANG_TAGS {
        return None;
    }
    let t: &'static str = Box::leak(tag.to_owned().into_boxed_str());
    tags.insert(t);
    Some(t)
}

/// A `Content-Language` value (HTTP header or `<meta http-equiv>` pragma, HTML §4.2.5.3) as
/// the document language: trimmed of ASCII whitespace; empty or a list of several sets none.
pub(crate) fn single_language(value: &str) -> Option<String> {
    let v = value.trim_matches(|c: char| c.is_ascii_whitespace());
    (!v.is_empty() && !v.contains(',')).then(|| v.to_owned())
}

/// The language the first `<meta http-equiv="content-language">` of `doc` that sets one gives
/// (HTML §4.2.5.3): an empty or comma-separated value sets nothing, so a later one may.
pub(crate) fn pragma_language(dom: &Dom, doc: NodeId) -> Option<String> {
    // `<meta>` by its tag atom: no other element's data is read.
    dom.descendants(doc).filter(|&n| dom.resolve_atom(dom.tag_atom(n)) == "meta").find_map(|n| {
        let e = dom.element_data(n)?;
        let pragma = e.ns == Namespace::Html && e.tag == "meta"
            && e.attr("http-equiv").is_some_and(|a| a.trim().eq_ignore_ascii_case("content-language"));
        if pragma { e.attr("content").and_then(single_language) } else { None }
    })
}

fn dom_key(dom: &Dom) -> usize {
    std::ptr::from_ref(dom) as usize
}

/// Publishes `dom`'s document language for the selector matcher and the cascade while it
/// lives; scopes nest, each restoring the language it replaced. Cost: one map write each way.
pub(crate) struct DocLangScope {
    key: usize,
    prev: Option<&'static str>,
}

impl DocLangScope {
    pub(crate) fn new(dom: &Dom, lang: Option<&str>) -> Self {
        let key = dom_key(dom);
        let mut langs = DOC_LANGS.get_or_init(Default::default).write().unwrap_or_else(|e| e.into_inner());
        let prev = match lang.and_then(intern_lang) {
            Some(tag) => langs.insert(key, tag),
            None => langs.remove(&key),
        };
        DocLangScope { key, prev }
    }
}

impl Drop for DocLangScope {
    fn drop(&mut self) {
        let mut langs = DOC_LANGS.get_or_init(Default::default).write().unwrap_or_else(|e| e.into_inner());
        match self.prev {
            Some(tag) => langs.insert(self.key, tag),
            None => langs.remove(&self.key),
        };
    }
}

fn document_language_of(dom: &Dom) -> Option<&'static str> {
    let langs = DOC_LANGS.get()?.read().unwrap_or_else(|e| e.into_inner());
    langs.get(&dom_key(dom)).copied()
}

/// The element's own language attribute (HTML §3.2.6.2): `lang` in the XML namespace first
/// (`xml:lang`, however script set it), then an `xml:lang` the parser kept unnamespaced, then `lang`.
fn element_lang(data: &ElementData) -> Option<&str> {
    let xml = data.attrs.iter().find(|a| a.ns == AttrNamespace::Xml && (a.name == "lang" || a.name == "xml:lang"));
    xml.or_else(|| data.attrs.iter().find(|a| a.name == "xml:lang"))
        .or_else(|| data.attrs.iter().find(|a| a.ns == AttrNamespace::None && a.name == "lang"))
        .map(|a| a.value.as_str())
}

#[derive(Clone, Copy)]
pub(crate) struct TopLayerSet<'a> {
    pub modal: &'a HashSet<NodeId>,
    pub popovers: &'a HashSet<NodeId>,
}

#[derive(Clone, Copy)]
pub struct DomElement<'a> {
    pub dom: &'a Dom,
    pub node: NodeId,
    pub(crate) top_layer: Option<TopLayerSet<'a>>,
}

impl<'a> DomElement<'a> {
    #[inline]
    pub(crate) fn with_top_layer(mut self, top_layer: Option<TopLayerSet<'a>>) -> Self {
        self.top_layer = top_layer;
        self
    }

    #[inline]
    pub fn new(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node, top_layer: None }
    }

    #[inline]
    fn data(&self) -> Option<&'a ElementData> {
        self.dom.element_data(self.node)
    }

    #[inline]
    fn first_element(self, mut at: Option<NodeId>, next: fn(&Dom, NodeId) -> Option<NodeId>) -> Option<Self> {
        while let Some(node) = at {
            if !self.dom.tag_atom(node).is_none() {
                return Some(DomElement { node, ..self });
            }
            at = next(self.dom, node);
        }
        None
    }
}

/// True for `a` and `area` elements that point somewhere.
#[inline]
pub(crate) fn is_link(data: &ElementData) -> bool {
    data.ns == Namespace::Html && matches!(data.tag.as_str(), "a" | "area") && data.attr("href").is_some()
}

/// True for a control that takes no input: by its own `disabled` attribute or
/// that of a field set or option group around it.
pub(crate) fn is_disabled(dom: &Dom, el: NodeId) -> bool {
    let Some(data) = dom.element_data(el) else {
        return false;
    };
    let tag = data.tag.as_str();
    if data.ns != Namespace::Html
        || !matches!(tag, "button" | "input" | "select" | "textarea" | "option" | "optgroup" | "fieldset")
    {
        return false;
    }
    // Ancestors by their tag atom: only a `fieldset` (or an option's `optgroup`) reads its data.
    data.attr("disabled").is_some()
        || dom.ancestors(el).any(|a| {
            let t = dom.resolve_atom(dom.tag_atom(a));
            (t == "fieldset" || (tag == "option" && t == "optgroup"))
                && dom.element_data(a).is_some_and(|d| d.ns == Namespace::Html && d.attr("disabled").is_some())
        })
}

/// `(element, parent, tree generation)` keys of `node` for the selector matcher's sibling
/// position cache: the arena's `dom_id` above each `NodeId`, so no two arenas, documents or
/// shadow trees share a key (a shadow tree's top-level elements list under their shadow root,
/// the light DOM's under the host, a document's under the document). `None` without a parent.
#[inline]
fn nth_keys(dom: &Dom, node: NodeId) -> Option<(u64, u64, u64)> {
    let parent = dom.parent(node)?;
    let mix = |id: NodeId| (dom.dom_id() << 32) | u64::from(id.0.get());
    Some((mix(node), mix(parent), dom.tree_generation()))
}

#[inline]
pub(crate) fn is_checked(data: &ElementData) -> bool {
    if data.is_html("option") {
        return data.attr("selected").is_some();
    }
    let checkable = data.is_html("input")
        && data.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("checkbox") || t.eq_ignore_ascii_case("radio"));
    checkable
        && data.form.as_ref().and_then(|f| f.checked).unwrap_or_else(|| data.attr("checked").is_some())
}

impl SelectorElement for DomElement<'_> {
    #[inline]
    fn is_modal(self) -> bool { self.top_layer.is_some_and(|t| t.modal.contains(&self.node)) }
    #[inline]
    fn is_popover_open(self) -> bool { self.top_layer.is_some_and(|t| t.popovers.contains(&self.node)) }
    #[inline]
    fn local_name(&self) -> &str {
        self.dom.resolve_atom(self.dom.tag_atom(self.node))
    }

    #[inline]
    fn id(&self) -> Option<&str> {
        self.data()?.id()
    }

    #[inline]
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> {
        nth_keys(self.dom, self.node)
    }

    #[inline]
    fn has_class(self, class: &str) -> bool {
        self.data().is_some_and(|d| d.has_class(class))
    }

    #[inline]
    fn attr(&self, name: &str) -> Option<&str> {
        self.data()?.attr(name)
    }

    #[inline]
    fn each_attr_name(&self, mut f: impl FnMut(&str)) -> bool {
        if let Some(data) = self.data() {
            for attr in &data.attrs {
                f(&attr.name);
            }
        }
        true
    }

    #[inline]
    fn focus_within_hint(self) -> Option<bool> {
        if !self.dom.is_focus_within_tracked() {
            return None;
        }
        let data = self.data()?;
        Some(data.pseudo.contains(DomState::FOCUS_WITHIN) || data.pseudo.contains(DomState::FOCUS))
    }

    #[inline]
    fn parent_element(self) -> Option<Self> {
        let parent = self.dom.parent(self.node)?;
        (!self.dom.tag_atom(parent).is_none()).then_some(DomElement { node: parent, ..self })
    }

    #[inline]
    fn prev_element_sibling(self) -> Option<Self> {
        self.first_element(self.dom.prev_sibling(self.node), Dom::prev_sibling)
    }

    #[inline]
    fn next_element_sibling(self) -> Option<Self> {
        self.first_element(self.dom.next_sibling(self.node), Dom::next_sibling)
    }

    #[inline]
    fn first_element_child(self) -> Option<Self> {
        self.first_element(self.dom.first_child(self.node), Dom::next_sibling)
    }

    #[inline]
    fn is_empty(self) -> bool {
        self.dom.children(self.node).all(|c| match self.dom.node(c).map(|n| &n.data) {
            Some(NodeData::Element(_)) => false,
            Some(NodeData::Text(text)) => text.is_empty(),
            _ => true,
        })
    }

    #[inline]
    fn is_root(self) -> bool {
        self.dom.parent(self.node).and_then(|p| self.dom.node(p)).is_some_and(|n| n.is_document())
    }

    #[inline]
    fn lang(&self) -> Option<&str> {
        element_lang(self.data()?)
    }

    #[inline]
    fn document_language(&self) -> Option<&str> {
        document_language_of(self.dom)
    }

    #[inline]
    fn scroll_target_rel(&self) -> Option<TargetRel> {
        let bits = self.data()?.pseudo;
        if bits.contains(DomState::TARGET_CURRENT) { Some(TargetRel::Current) }
        else if bits.contains(DomState::TARGET_BEFORE) { Some(TargetRel::Before) }
        else if bits.contains(DomState::TARGET_AFTER) { Some(TargetRel::After) }
        else { None }
    }

    #[inline]
    fn pseudo_state(self) -> PseudoState {
        let Some(data) = self.data() else {
            return PseudoState::default();
        };
        let visited = data.pseudo.contains(DomState::VISITED);
        let link = is_link(data);
        PseudoState {
            hover: data.pseudo.contains(DomState::HOVER),
            active: data.pseudo.contains(DomState::ACTIVE),
            focus: data.pseudo.contains(DomState::FOCUS),
            checked: is_checked(data),
            disabled: is_disabled(self.dom, self.node),
            link: link && !visited,
            visited: link && visited,
            undefined: is_undefined_custom(data),
        }
    }
}

/// A hyphenated HTML element no definition has upgraded: it fails `:defined`.
#[inline]
fn is_undefined_custom(data: &ElementData) -> bool {
    data.ns == Namespace::Html && !data.custom_defined && crate::custom_elements_js::is_valid_custom_element_name(&data.tag)
}

/// An element as a shadow-aware cascade sees it: a host seen from its own
/// shadow tree (`is_shadow_host`) matches `:host`. Everything reached from it
/// through the tree is an ordinary element.
#[derive(Clone, Copy)]
pub(crate) struct ScopedElement<'a> {
    pub dom: &'a Dom,
    pub node: NodeId,
    pub(crate) top_layer: Option<TopLayerSet<'a>>,
    pub is_shadow_host: bool,
}

impl<'a> ScopedElement<'a> {
    #[inline]
    pub(crate) fn with_top_layer(mut self, top_layer: Option<TopLayerSet<'a>>) -> Self {
        self.top_layer = top_layer;
        self
    }

    #[inline]
    pub fn new(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node, top_layer: None, is_shadow_host: false }
    }

    #[inline]
    pub fn shadow_host(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node, top_layer: None, is_shadow_host: true }
    }

    #[inline]
    fn plain(self) -> DomElement<'a> {
        DomElement::new(self.dom, self.node).with_top_layer(self.top_layer)
    }

    #[inline]
    fn lift(e: Option<DomElement<'a>>) -> Option<Self> {
        e.map(|e| Self::new(e.dom, e.node).with_top_layer(e.top_layer))
    }
}

impl SelectorElement for ScopedElement<'_> {
    #[inline]
    fn is_modal(self) -> bool { self.top_layer.is_some_and(|t| t.modal.contains(&self.node)) }
    #[inline]
    fn is_popover_open(self) -> bool { self.top_layer.is_some_and(|t| t.popovers.contains(&self.node)) }
    #[inline]
    fn local_name(&self) -> &str {
        self.dom.resolve_atom(self.dom.tag_atom(self.node))
    }
    #[inline]
    fn id(&self) -> Option<&str> {
        self.dom.element_data(self.node)?.id()
    }
    /// A featureless host matched for `:host` is outside its light-DOM sibling list.
    #[inline]
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> {
        if self.is_shadow_host { None } else { nth_keys(self.dom, self.node) }
    }
    #[inline]
    fn has_class(self, class: &str) -> bool {
        self.dom.element_data(self.node).is_some_and(|d| d.has_class(class))
    }
    #[inline]
    fn attr(&self, name: &str) -> Option<&str> {
        self.dom.element_data(self.node)?.attr(name)
    }
    #[inline]
    fn each_attr_name(&self, f: impl FnMut(&str)) -> bool {
        self.plain().each_attr_name(f)
    }
    #[inline]
    fn focus_within_hint(self) -> Option<bool> {
        self.plain().focus_within_hint()
    }
    #[inline]
    fn parent_element(self) -> Option<Self> {
        Self::lift(self.plain().parent_element())
    }
    #[inline]
    fn prev_element_sibling(self) -> Option<Self> {
        Self::lift(self.plain().prev_element_sibling())
    }
    #[inline]
    fn next_element_sibling(self) -> Option<Self> {
        Self::lift(self.plain().next_element_sibling())
    }
    #[inline]
    fn first_element_child(self) -> Option<Self> {
        Self::lift(self.plain().first_element_child())
    }
    #[inline]
    fn is_empty(self) -> bool {
        self.plain().is_empty()
    }
    #[inline]
    fn is_root(self) -> bool {
        self.plain().is_root()
    }
    #[inline]
    fn lang(&self) -> Option<&str> {
        element_lang(self.dom.element_data(self.node)?)
    }
    #[inline]
    fn document_language(&self) -> Option<&str> {
        document_language_of(self.dom)
    }
    #[inline]
    fn pseudo_state(self) -> PseudoState {
        self.plain().pseudo_state()
    }
    #[inline]
    fn scroll_target_rel(&self) -> Option<TargetRel> { self.plain().scroll_target_rel() }
    #[inline]
    fn shadow_host_above(self) -> Option<Self> {
        if self.is_shadow_host { return None; }
        let host = self.dom.shadow_host(self.dom.parent(self.node)?)?;
        Some(Self::shadow_host(self.dom, host).with_top_layer(self.top_layer))
    }
    #[inline]
    fn shadow_host_argument(self) -> Option<Self> {
        self.is_shadow_host.then_some(Self { is_shadow_host: false, ..self })
    }
    #[inline]
    fn matches_shadow_host(&self) -> bool {
        self.is_shadow_host
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{parse_stylesheet, ComputedStyle, ContainerScope, ShadowStyleCtx, StyleEngine, StyleScratch, ViewportCtx};
    use makepad_web_dom::{HtmlParser, ShadowMode};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    /// A [`DomElement`] that counts the sibling steps matching takes.
    #[derive(Clone, Copy)]
    struct Counted<'a> {
        el: DomElement<'a>,
        steps: &'a AtomicUsize,
    }

    impl<'a> Counted<'a> {
        fn wrap(self, el: Option<DomElement<'a>>) -> Option<Self> {
            el.map(|el| Counted { el, ..self })
        }
        fn step(self, el: Option<DomElement<'a>>) -> Option<Self> {
            self.steps.fetch_add(1, Relaxed);
            self.wrap(el)
        }
    }

    impl SelectorElement for Counted<'_> {
        fn local_name(&self) -> &str { self.el.local_name() }
        fn id(&self) -> Option<&str> { self.el.id() }
        fn has_class(self, class: &str) -> bool { self.el.has_class(class) }
        fn attr(&self, name: &str) -> Option<&str> { self.el.attr(name) }
        fn parent_element(self) -> Option<Self> { self.wrap(self.el.parent_element()) }
        fn prev_element_sibling(self) -> Option<Self> { self.step(self.el.prev_element_sibling()) }
        fn next_element_sibling(self) -> Option<Self> { self.step(self.el.next_element_sibling()) }
        fn first_element_child(self) -> Option<Self> { self.wrap(self.el.first_element_child()) }
        fn is_empty(self) -> bool { self.el.is_empty() }
        fn is_root(self) -> bool { self.el.is_root() }
        fn pseudo_state(self) -> PseudoState { self.el.pseudo_state() }
        fn nth_cache_keys(self) -> Option<(u64, u64, u64)> { self.el.nth_cache_keys() }
    }

    const NTH_SHEET: &str = "li:nth-child(2n){color:rgb(255,0,0)} li:nth-of-type(3){color:rgb(0,0,255)}
        #i31:nth-child(1){background-color:rgb(0,255,0)}";

    /// The styles of `list`'s element children, through `scratch` when given.
    fn styles(engine: &StyleEngine, dom: &Dom, list: NodeId, steps: &AtomicUsize, mut scratch: Option<&mut StyleScratch>) -> Vec<ComputedStyle> {
        let vp = ViewportCtx::default();
        let items: Vec<NodeId> = dom.children(list).filter(|&c| dom.element_data(c).is_some()).collect();
        items.into_iter().map(|c| {
            let el = Counted { el: DomElement::new(dom, c), steps };
            match scratch.as_deref_mut() {
                Some(s) => engine.compute_style_scoped_cq_bloom_with_scratch(el, None, &[], vp, None,
                    ShadowStyleCtx::default(), ContainerScope::EMPTY, None, s),
                None => engine.compute_style(el, None, &[], vp),
            }
        }).collect()
    }

    fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
        dom.get_element_by_id(doc, id).expect(id)
    }

    fn keys(dom: &Dom, n: NodeId) -> (u64, u64, u64) {
        DomElement::new(dom, n).nth_cache_keys().expect("an element with a parent has keys")
    }

    #[test]
    fn dom_element_nth_cache_keys_enables_zero_warm_sibling_walks_and_invalidates_on_tree_edit() {
        let items: String = (0..32).map(|i| format!("<li id=i{i}>{i}</li>")).collect();
        let (mut dom, doc) = HtmlParser::parse_document(&format!("<ul id=list>{items}</ul><p id=p>t</p>"));
        let (list, first, p) = (by_id(&dom, doc, "list"), by_id(&dom, doc, "i0"), by_id(&dom, doc, "p"));
        let mix = |id: NodeId| (dom.dom_id() << 32) | u64::from(id.0.get());
        let (key, parent, g0) = keys(&dom, first);
        assert_eq!((key, parent), (mix(first), mix(list)), "dom_id above the NodeId");
        assert_eq!(DomElement::new(&dom, first).local_name(), "li", "the local name from the tag atom");
        assert!(DomElement::new(&dom, doc).nth_cache_keys().is_none(), "no parent, no list");

        // Attribute, state and text edits keep the generation; every link and unlink moves it.
        dom.set_attr(first, "class", "x");
        dom.set_pseudo_state(first, DomState::HOVER, true);
        let text = dom.first_child(first).expect("text");
        dom.set_character_data(text, "zero");
        assert_eq!(keys(&dom, first).2, g0, "attribute, state and text edits leave the generation");
        let extra = dom.create_element(Namespace::Html, "li");
        let mut seen = vec![g0];
        dom.append_child(list, extra).unwrap();
        seen.push(keys(&dom, first).2);
        dom.remove_child(list, extra).unwrap();
        seen.push(keys(&dom, first).2);
        dom.append_child(p, extra).unwrap();
        seen.push(keys(&dom, first).2);
        dom.append_child(list, extra).unwrap();
        seen.push(keys(&dom, first).2);
        assert!(seen.windows(2).all(|w| w[1] > w[0]), "insert, remove, insert and reparent each grow it: {seen:?}");
        dom.remove_child(list, extra).unwrap();

        // Through the cascade with one scratch: the cold pass records the list, the warm one
        // walks no sibling, and both style as the uncached matcher.
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(NTH_SHEET));
        let steps = AtomicUsize::new(0);
        let uncached = styles(&engine, &dom, list, &steps, None);
        let uncached_steps = steps.swap(0, Relaxed);
        let mut scratch = StyleScratch::new();
        let cold = styles(&engine, &dom, list, &steps, Some(&mut scratch));
        let cold_steps = steps.swap(0, Relaxed);
        let warm = styles(&engine, &dom, list, &steps, Some(&mut scratch));
        assert_eq!(steps.swap(0, Relaxed), 0, "warm: every position from the recorded list");
        assert!(cold == uncached && warm == uncached, "cached positions style as walked ones");
        assert!(cold_steps * 4 < uncached_steps, "cold pass is O(n), not O(n²): {cold_steps} vs {uncached_steps}");

        // Moving the last item to the front moves the generation: the stale list never answers.
        let last = dom.children(list).filter(|&c| dom.element_data(c).is_some()).last().unwrap();
        dom.insert_before(list, last, dom.first_child(list)).unwrap();
        let moved = styles(&engine, &dom, list, &steps, Some(&mut scratch));
        assert!(steps.swap(0, Relaxed) > 0, "a tree edit re-reads the list");
        assert!(moved == styles(&engine, &dom, list, &steps, None), "after the move as the uncached matcher");
        assert!(moved != warm, "`#i31` moved to the front matches `:nth-child(1)`");
        steps.swap(0, Relaxed);
        styles(&engine, &dom, list, &steps, Some(&mut scratch));
        assert_eq!(steps.swap(0, Relaxed), 0, "warm again under the new generation");
    }

    #[test]
    fn scoped_element_nth_cache_keys_isolates_shadow_roots_from_light_dom() {
        let html = "<div id=a><span id=la></span></div><div id=b><span id=lb></span></div>";
        let (mut dom, doc) = HtmlParser::parse_document(html);
        let [a, b, la, lb] = ["a", "b", "la", "lb"].map(|id| by_id(&dom, doc, id));
        let (ra, rb) = (dom.attach_shadow(a, ShadowMode::Open, false).unwrap(), dom.attach_shadow(b, ShadowMode::Open, false).unwrap());
        let (sa, sb) = (dom.create_element(Namespace::Html, "span"), dom.create_element(Namespace::Html, "span"));
        dom.append_child(ra, sa).unwrap();
        dom.append_child(rb, sb).unwrap();
        let scoped = |n| ScopedElement::new(&dom, n).nth_cache_keys().expect("keys");
        assert_eq!(scoped(la), keys(&dom, la), "an ordinary scoped element keys as the plain one");
        let lists = [scoped(la).1, scoped(lb).1, scoped(sa).1, scoped(sb).1, scoped(a).1];
        let unique: HashSet<u64> = lists.iter().copied().collect();
        assert_eq!(unique.len(), lists.len(), "light lists under hosts, shadow lists under their roots, the body's list: {lists:?}");
        assert_ne!(scoped(sa).1, scoped(a).0, "a shadow tree's list is its root's, never its host's key");
        assert!(ScopedElement::shadow_host(&dom, a).nth_cache_keys().is_none(), "a featureless `:host` has no sibling list");
        let arg = ScopedElement::shadow_host(&dom, a).shadow_host_argument().expect("the host as an element");
        assert_eq!(arg.nth_cache_keys(), Some(keys(&dom, a)), "`:host(...)` arguments use the host's light-DOM list");

        // Two arenas with one shape share NodeIds and tree generations; the dom_id keeps a shared
        // scratch from answering one document's `:nth-of-type` from the other's list.
        let list = |tags: &[&str]| -> String { tags.iter().map(|t| format!("<{t}></{t}>")).collect() };
        let mut tags = vec!["li"; 32];
        let (dom1, doc1) = HtmlParser::parse_document(&format!("<ul id=list>{}</ul>", list(&tags)));
        tags[0] = "p";
        let (dom2, doc2) = HtmlParser::parse_document(&format!("<ul id=list>{}</ul>", list(&tags)));
        let (l1, l2) = (by_id(&dom1, doc1, "list"), by_id(&dom2, doc2, "list"));
        assert_eq!((l1, dom1.tree_generation()), (l2, dom2.tree_generation()), "one shape, one NodeId and generation");
        assert_ne!(keys(&dom1, dom1.first_child(l1).unwrap()), keys(&dom2, dom2.first_child(l2).unwrap()));
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(NTH_SHEET));
        let (steps, mut scratch) = (AtomicUsize::new(0), StyleScratch::new());
        let first = styles(&engine, &dom1, l1, &steps, Some(&mut scratch));
        let second = styles(&engine, &dom2, l2, &steps, Some(&mut scratch));
        assert!(first == styles(&engine, &dom1, l1, &steps, None) && second == styles(&engine, &dom2, l2, &steps, None),
            "each arena styles as uncached with one scratch");
        assert!(first != second, "the `<p>` shifts the second list's `li:nth-of-type(3)`");
    }
}
