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

use crate::form_build::{control_value, input_type};
use makepad_web_css::{Direction, PseudoState, SelectorElement, TargetRel};
use makepad_web_dom::{AttrNamespace, Dom, ElementData, Namespace, NodeData, NodeId, PseudoState as DomState};
use std::collections::HashSet;

/// Keep URL parsing, origin checks and base resolution in the document host.
pub(crate) fn bind_link_locations(engine: &mut makepad_web_css::StyleEngine, base: &makepad_web_net::Url) {
    use makepad_web_css::navigation::Location;
    use makepad_web_net::Url;
    let base = base.clone();
    engine.set_link_matcher(move |href, location| {
        let Ok(url) = Url::parse_with_base(href, &base) else { return false };
        match location {
            Location::Url(spec) => Url::parse_with_base(&spec.url, &base).is_ok_and(|target| target == url),
            Location::Pattern(p) => url.origin() == base.origin() && p.matches_path(base.path(), url.path()),
            Location::Named(_) => false,
        }
    });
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

/// An XML namespace attribute wins. A literal `xml:lang` in HTML has no
/// namespace and does not declare the element's language.
pub(crate) fn element_lang(data: &ElementData, html: bool) -> Option<&str> {
    let xml = data.attrs.iter().find(|a| a.ns == AttrNamespace::Xml && (a.name == "lang" || a.name == "xml:lang"));
    xml.or_else(|| data.attrs.iter().find(|a| html && a.ns == AttrNamespace::None && a.name == "lang"))
        .map(|a| a.value.as_str())
}

/// The directionality of `el` (HTML §3.2.6.4), which `:dir()` tests.
pub(crate) fn directionality(dom: &Dom, el: NodeId) -> Direction {
    let mut cur = el;
    loop {
        if let Some(data) = dom.element_data(cur).filter(|d| d.ns == Namespace::Html) {
            let dir = data.attr("dir").unwrap_or("");
            if dir.eq_ignore_ascii_case("ltr") { return Direction::Ltr; }
            if dir.eq_ignore_ascii_case("rtl") { return Direction::Rtl; }
            if dir.eq_ignore_ascii_case("auto") || data.tag == "bdi" {
                match auto_direction(dom, cur, data) {
                    AutoDirection::Resolved(dir) => return dir,
                    AutoDirection::Host(host) => { cur = host; continue; }
                }
            }
            // A telephone field without `dir` is left to right.
            if data.tag == "input" && input_type(data) == "tel" { return Direction::Ltr; }
        }
        let Some(parent) = dom.parent(cur).or_else(|| dom.shadow_host(cur)) else { return Direction::Ltr };
        cur = parent;
    }
}

enum AutoDirection {
    Resolved(Direction),
    Host(NodeId),
}

/// The first strong character of a control's value, else of the text below `el`
/// that has no direction of its own.
fn auto_direction(dom: &Dom, el: NodeId, data: &ElementData) -> AutoDirection {
    let textual = data.tag == "textarea" || data.tag == "input" && matches!(input_type(data).as_str(),
        "hidden" | "text" | "search" | "tel" | "url" | "email" | "password" | "submit" | "reset" | "button");
    if textual {
        return AutoDirection::Resolved(first_strong(&control_value(dom, el)).unwrap_or(Direction::Ltr));
    }
    // A slot's own direction uses its assigned nodes, then fallback content
    // only when none are assigned. Ancestors never inspect the flattened tree.
    let mut stack = if data.tag == "slot" { dom.assigned_nodes(el, false) } else { Vec::new() };
    if stack.is_empty() { stack.extend(dom.children(el)); }
    stack.reverse();
    while let Some(n) = stack.pop() {
        match dom.node(n).map(|n| &n.data) {
            Some(NodeData::Text(text)) => {
                if let Some(dir) = first_strong(text) { return AutoDirection::Resolved(dir); }
            }
            Some(NodeData::Element(e)) => {
                if e.ns == Namespace::Html {
                    let own_dir = e.attr("dir").is_some_and(|d| ["ltr", "rtl", "auto"].iter().any(|v| d.eq_ignore_ascii_case(v)));
                    if own_dir || matches!(e.tag.as_str(), "bdi" | "script" | "style" | "textarea") { continue; }
                    if e.tag == "slot" {
                        if let Some(host) = dom.shadow_host(dom.subtree_root(n)) { return AutoDirection::Host(host); }
                    }
                }
                let from = stack.len();
                stack.extend(dom.children(n));
                stack[from..].reverse();
            }
            _ => {}
        }
    }
    AutoDirection::Resolved(Direction::Ltr)
}

fn first_strong(text: &str) -> Option<Direction> {
    text.chars().find_map(|ch| match ch as u32 {
        0x200E => Some(Direction::Ltr),
        0x200F => Some(Direction::Rtl),
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x1_0800..=0x1_0FFF | 0x1_E800..=0x1_EFFF => {
            ch.is_alphabetic().then_some(Direction::Rtl)
        }
        _ => ch.is_alphabetic().then_some(Direction::Ltr),
    })
}

#[derive(Clone, Copy)]
pub(crate) struct TopLayerSet<'a> {
    pub modal: &'a HashSet<NodeId>,
    pub popovers: &'a HashSet<NodeId>,
    pub fullscreen: Option<NodeId>,
}

/// Only a host viewed from its own shadow tree matches `:host`. Navigating
/// to another element clears that role while retaining shadow-aware matching.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectorScope {
    Plain,
    ShadowAware,
    ShadowHost,
}

#[derive(Clone, Copy)]
pub struct DomElement<'a> {
    pub dom: &'a Dom,
    pub node: NodeId,
    pub(crate) top_layer: Option<TopLayerSet<'a>>,
    scope: SelectorScope,
}

impl<'a> DomElement<'a> {
    #[inline]
    pub(crate) fn with_top_layer(mut self, top_layer: Option<TopLayerSet<'a>>) -> Self {
        self.top_layer = top_layer;
        self
    }

    #[inline]
    pub fn new(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node, top_layer: None, scope: SelectorScope::Plain }
    }

    #[inline]
    pub(crate) fn scoped(dom: &'a Dom, node: NodeId) -> Self {
        Self { scope: SelectorScope::ShadowAware, ..Self::new(dom, node) }
    }

    #[inline]
    pub(crate) fn shadow_host(dom: &'a Dom, node: NodeId) -> Self {
        Self { scope: SelectorScope::ShadowHost, ..Self::new(dom, node) }
    }

    #[inline]
    fn relative(self, node: NodeId) -> Self {
        let scope = if self.matches_shadow_host() { SelectorScope::ShadowAware } else { self.scope };
        Self { node, scope, ..self }
    }

    #[inline]
    fn data(&self) -> Option<&'a ElementData> {
        self.dom.element_data(self.node)
    }

    #[inline]
    fn first_element(self, mut at: Option<NodeId>, next: fn(&Dom, NodeId) -> Option<NodeId>) -> Option<Self> {
        while let Some(node) = at {
            if !self.dom.tag_atom(node).is_none() {
                return Some(self.relative(node));
            }
            at = next(self.dom, node);
        }
        None
    }
}

/// `[*|name]`: the attribute with this local name in any namespace.
fn any_ns_attr<'a>(data: &'a ElementData, name: &str) -> Option<&'a str> {
    data.attr(name).or_else(|| data.attrs.iter()
        .find(|a| crate::attributes::dom_attr_parts(a).2 == name)
        .map(|a| a.value.as_str()))
}

/// True for `a` and `area` elements that point somewhere.
#[inline]
pub(crate) fn is_link(data: &ElementData) -> bool {
    data.ns == Namespace::Html && matches!(data.tag.as_str(), "a" | "area") && data.attr("href").is_some()
}

/// True for a control that takes no input: by its own `disabled` attribute or
/// that of a field set around it, or for an option its group or select.
pub(crate) fn is_disabled(dom: &Dom, el: NodeId) -> bool {
    let Some(data) = dom.element_data(el) else {
        return false;
    };
    let tag = data.tag.as_str();
    if data.ns != Namespace::Html
        || !(data.form_associated || matches!(tag, "button" | "input" | "select" | "textarea" | "option" | "optgroup" | "fieldset"))
    {
        return false;
    }
    // Ancestors by their tag atom: only a `fieldset` (or an option's `optgroup`) reads its data.
    let mut inside = el;
    data.attr("disabled").is_some()
        || dom.ancestors(el).any(|a| {
            let child = std::mem::replace(&mut inside, a);
            let t = dom.resolve_atom(dom.tag_atom(a));
            (t == "fieldset" || (tag == "option" && t == "optgroup") || (matches!(tag, "option" | "optgroup") && t == "select"))
                && dom.element_data(a).is_some_and(|d| d.ns == Namespace::Html && d.attr("disabled").is_some())
                // What is in the first `legend` stays enabled.
                && !(t == "fieldset" && dom.children(a).find(|&c| dom.is_element(c, Namespace::Html, "legend")) == Some(child))
        })
}

/// `(element, parent, tree generation)` keys of `node` for the selector matcher's sibling
/// position cache: the arena's `dom_id` above each `NodeId`, so no two arenas, documents or
/// shadow trees share a key (a shadow tree's top-level elements list under their shadow root,
/// the light DOM's under the host, a document's under the document). `None` without a parent.
#[inline]
fn nth_keys(dom: &Dom, node: NodeId) -> Option<(u64, u64, u64)> {
    let parent = dom.parent(node)?;
    // Every relink advances the list generation, including slot reuse.
    // An incarnation too wide for the cache key takes the uncached walk.
    let arena = u32::try_from(dom.dom_id()).ok()?;
    let mix = |id: NodeId| (u64::from(arena) << 32) | u64::from(id.0.get());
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
    fn is_modal(self) -> bool { self.top_layer.is_some_and(|t| t.modal.contains(&self.node) || t.fullscreen == Some(self.node)) }
    #[inline]
    fn is_fullscreen(self) -> bool { self.top_layer.is_some_and(|t| t.fullscreen == Some(self.node)) }
    #[inline]
    fn is_popover_open(self) -> bool { self.top_layer.is_some_and(|t| t.popovers.contains(&self.node)) }
    #[inline]
    /// Namespace of a parsed or script-created element for CSS selectors.
    fn namespace_uri(&self) -> Option<&str> { Some(self.data()?.ns.uri()) }
    #[inline]
    fn local_name(&self) -> &str {
        self.dom.resolve_atom(self.dom.tag_atom(self.node))
    }

    #[inline]
    fn id(&self) -> Option<&str> {
        self.data()?.id()
    }

    /// A featureless host matched for `:host` is outside its light-DOM sibling list.
    #[inline]
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> {
        if self.matches_shadow_host() { None } else { nth_keys(self.dom, self.node) }
    }

    #[inline]
    fn has_class(self, class: &str) -> bool {
        self.data().is_some_and(|d| d.has_class(class))
    }

    #[inline]
    fn directionality(self) -> Option<Direction> {
        Some(directionality(self.dom, self.node))
    }

    #[inline]
    fn control_value(self) -> Option<String> {
        let data = self.data()?;
        (data.is_html("input") || data.is_html("textarea")).then(|| control_value(self.dom, self.node))
    }

    #[inline]
    fn is_indeterminate_checkbox(self) -> bool {
        self.data().is_some_and(|d| d.pseudo.contains(DomState::INDETERMINATE))
    }

    #[inline]
    fn is_target(&self) -> bool {
        self.data().is_some_and(|d| d.pseudo.contains(DomState::TARGET))
    }

    #[inline]
    fn has_custom_state(self, name: &str) -> bool {
        self.dom.has_custom_state(self.node, name)
    }

    #[inline]
    fn attr_any_ns(&self, name: &str) -> Option<&str> {
        any_ns_attr(self.data()?, name)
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

    fn any_slotted(self, test: &mut dyn FnMut(Option<Self>) -> bool) -> bool {
        // A slot with nothing assigned shows its fallback, which is not slotted.
        if !self.dom.has_assigned_nodes(self.node) {
            return false;
        }
        self.dom.assigned_nodes(self.node, true).into_iter()
            .any(|node| test((!self.dom.tag_atom(node).is_none()).then_some(self.relative(node))))
    }

    #[inline]
    fn parent_element(self) -> Option<Self> {
        let parent = self.dom.parent(self.node)?;
        (!self.dom.tag_atom(parent).is_none()).then_some(self.relative(parent))
    }

    #[inline]
    fn prev_element_sibling(self) -> Option<Self> {
        if self.matches_shadow_host() { return None; }
        self.first_element(self.dom.prev_sibling(self.node), Dom::prev_sibling)
    }

    #[inline]
    fn next_element_sibling(self) -> Option<Self> {
        if self.matches_shadow_host() { return None; }
        self.first_element(self.dom.next_sibling(self.node), Dom::next_sibling)
    }

    /// A featureless host's children are its shadow tree's.
    #[inline]
    fn first_element_child(self) -> Option<Self> {
        let parent = if self.matches_shadow_host() { self.dom.shadow_root(self.node)? } else { self.node };
        self.first_element(self.dom.first_child(parent), Dom::next_sibling)
    }

    #[inline]
    fn shadow_host_above(self) -> Option<Self> {
        if self.scope != SelectorScope::ShadowAware { return None; }
        let host = self.dom.shadow_host(self.dom.parent(self.node)?)?;
        Some(Self::shadow_host(self.dom, host).with_top_layer(self.top_layer))
    }

    #[inline]
    fn shadow_host_argument(self) -> Option<Self> {
        self.matches_shadow_host().then_some(self.relative(self.node))
    }

    #[inline]
    fn matches_shadow_host(&self) -> bool {
        self.scope == SelectorScope::ShadowHost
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
        let data = self.data()?;
        element_lang(data, data.ns == Namespace::Html)
    }

    #[inline]
    fn document_language(&self) -> Option<&str> {
        self.dom.document_language_of_node(self.node)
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
            focus_visible: is_focus_visible(data),
            checked: is_checked(data),
            disabled: is_disabled(self.dom, self.node),
            link: link && !visited,
            visited: link && visited,
            undefined: is_undefined_custom(data),
        }
    }
}

/// `:focus-visible`: focused, with a ring asked for by how the focus got there
/// ([`DomState::FOCUS_VISIBLE`]) or by a control that takes typed text.
pub(crate) fn is_focus_visible(data: &ElementData) -> bool {
    data.pseudo.contains(DomState::FOCUS)
        && (data.pseudo.contains(DomState::FOCUS_VISIBLE)
            || crate::form_build::is_text_control(data) && crate::form_build::input_type(data) != "color"
            || data.attr("contenteditable").is_some_and(|v| !v.eq_ignore_ascii_case("false")))
}

/// A hyphenated HTML element no definition has upgraded: it fails `:defined`.
#[inline]
fn is_undefined_custom(data: &ElementData) -> bool {
    data.ns == Namespace::Html && !data.custom_defined && crate::custom_elements_js::is_valid_custom_element_name(&data.tag)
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
        let (key, parent, g0) = keys(&dom, first);
        assert_eq!((key >> 32, parent >> 32), (dom.dom_id(), dom.dom_id()));
        assert_eq!((key as u32, parent as u32), (first.0.get(), list.0.get()));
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
    fn shadow_scope_applies_to_the_featureless_host_only() {
        let (mut dom, doc) = HtmlParser::parse_document("<div id=a><span id=light></span></div><div id=b></div>");
        let [a, b, light] = ["a", "b", "light"].map(|id| by_id(&dom, doc, id));
        let root = dom.attach_shadow(a, ShadowMode::Open, false).unwrap();
        let child = dom.create_element(Namespace::Html, "span");
        dom.append_child(root, child).unwrap();
        assert!(DomElement::new(&dom, child).shadow_host_above().is_none());
        let host = DomElement::scoped(&dom, child).shadow_host_above().unwrap();
        assert_eq!(host.node, a);
        assert!(host.matches_shadow_host());
        assert!(host.shadow_host_above().is_none());
        assert!(host.next_element_sibling().is_none());
        assert!(!host.parent_element().unwrap().matches_shadow_host());
        let shadow_child = host.first_element_child().unwrap();
        assert_eq!(shadow_child.node, child);
        assert!(!shadow_child.matches_shadow_host());
        assert_eq!(shadow_child.shadow_host_above().unwrap().node, a);
        let argument = host.shadow_host_argument().unwrap();
        assert!(!argument.matches_shadow_host());
        assert_eq!(argument.next_element_sibling().unwrap().node, b);
        assert_eq!(argument.first_element_child().unwrap().node, light);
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
        let scoped = |n| DomElement::scoped(&dom, n).nth_cache_keys().expect("keys");
        assert_eq!(scoped(la), keys(&dom, la), "an ordinary scoped element keys as the plain one");
        let lists = [scoped(la).1, scoped(lb).1, scoped(sa).1, scoped(sb).1, scoped(a).1];
        let unique: HashSet<u64> = lists.iter().copied().collect();
        assert_eq!(unique.len(), lists.len(), "light lists under hosts, shadow lists under their roots, the body's list: {lists:?}");
        assert_ne!(scoped(sa).1, scoped(a).0, "a shadow tree's list is its root's, never its host's key");
        assert!(DomElement::shadow_host(&dom, a).nth_cache_keys().is_none(), "a featureless `:host` has no sibling list");
        let arg = DomElement::shadow_host(&dom, a).shadow_host_argument().expect("the host as an element");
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

    #[test]
    fn document_language_is_stored_per_document_on_dom_without_global_state() {
        let (mut dom, doc_a) = HtmlParser::parse_document("<div id=a></div>");
        let a = by_id(&dom, doc_a, "a");
        let doc_b = dom.create_document();
        let b = dom.create_element(Namespace::Html, "div");
        dom.append_child(doc_b, b).unwrap();
        let doc_c = dom.create_document();
        let c = dom.create_element(Namespace::Html, "div");
        dom.append_child(doc_c, c).unwrap();

        dom.set_document_language(doc_a, Some("fr"));
        dom.set_document_language(doc_b, Some("de"));

        assert_eq!(DomElement::new(&dom, a).document_language(), Some("fr"));
        assert_eq!(DomElement::new(&dom, b).document_language(), Some("de"));
        assert_eq!(DomElement::new(&dom, c).document_language(), None);
        assert_eq!(DomElement::scoped(&dom, a).document_language(), Some("fr"));
        assert_eq!(DomElement::scoped(&dom, b).document_language(), Some("de"));

        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "div:lang(fr){color:rgb(255,0,0)} div:lang(de){color:rgb(0,0,255)}",
        ));
        let vp = ViewportCtx::default();
        assert_eq!(engine.compute_style(DomElement::new(&dom, a), None, &[], vp).inherited.color.r, 255);
        assert_eq!(engine.compute_style(DomElement::new(&dom, b), None, &[], vp).inherited.color.b, 255);
        assert_eq!(engine.compute_style(DomElement::new(&dom, c), None, &[], vp).inherited.color.r, 0);

        dom.free_subtree(doc_b);
        assert_eq!(dom.document_language(doc_b), None);
        assert_eq!(dom.document_language(doc_a), Some("fr"));
    }
}
