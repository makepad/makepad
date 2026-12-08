//! The document as the selector matcher sees it.
//!
//! [`DomElement`] is a `Copy` handle on one element of a `Dom`. Hover, active,
//! focus and visited live in the element's `PseudoState` bits, which the
//! session sets; checkedness and disabledness are read from the attributes and
//! the form control state.

use makepad_web_css::{PseudoState, SelectorElement};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState as DomState};

#[derive(Clone, Copy)]
pub struct DomElement<'a> {
    pub dom: &'a Dom,
    pub node: NodeId,
}

impl<'a> DomElement<'a> {
    pub fn new(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node }
    }

    fn data(&self) -> Option<&'a ElementData> {
        self.dom.element_data(self.node)
    }

    fn first_element(self, mut at: Option<NodeId>, next: fn(&Dom, NodeId) -> Option<NodeId>) -> Option<Self> {
        while let Some(node) = at {
            if self.dom.element_data(node).is_some() {
                return Some(DomElement { dom: self.dom, node });
            }
            at = next(self.dom, node);
        }
        None
    }
}

/// True for `a` and `area` elements that point somewhere.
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
    data.attr("disabled").is_some()
        || dom.ancestors(el).any(|a| {
            dom.element_data(a).is_some_and(|d| {
                (d.is_html("fieldset") || (tag == "option" && d.is_html("optgroup")))
                    && d.attr("disabled").is_some()
            })
        })
}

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
    fn local_name(&self) -> &str {
        self.data().map_or("", |d| d.tag.as_str())
    }

    fn id(&self) -> Option<&str> {
        self.data()?.id()
    }

    fn has_class(self, class: &str) -> bool {
        self.data().is_some_and(|d| d.has_class(class))
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.data()?.attr(name)
    }

    fn parent_element(self) -> Option<Self> {
        let parent = self.dom.parent(self.node)?;
        self.dom.element_data(parent)?;
        Some(DomElement { dom: self.dom, node: parent })
    }

    fn prev_element_sibling(self) -> Option<Self> {
        self.first_element(self.dom.prev_sibling(self.node), Dom::prev_sibling)
    }

    fn next_element_sibling(self) -> Option<Self> {
        self.first_element(self.dom.next_sibling(self.node), Dom::next_sibling)
    }

    fn first_element_child(self) -> Option<Self> {
        self.first_element(self.dom.first_child(self.node), Dom::next_sibling)
    }

    fn is_empty(self) -> bool {
        self.dom.children(self.node).all(|c| match self.dom.node(c).map(|n| &n.data) {
            Some(NodeData::Element(_)) => false,
            Some(NodeData::Text(text)) => text.is_empty(),
            _ => true,
        })
    }

    fn is_root(self) -> bool {
        self.dom.parent(self.node).and_then(|p| self.dom.node(p)).is_some_and(|n| n.is_document())
    }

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
    pub is_shadow_host: bool,
}

impl<'a> ScopedElement<'a> {
    pub fn new(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node, is_shadow_host: false }
    }

    pub fn shadow_host(dom: &'a Dom, node: NodeId) -> Self {
        Self { dom, node, is_shadow_host: true }
    }

    fn plain(self) -> DomElement<'a> {
        DomElement::new(self.dom, self.node)
    }

    fn lift(e: Option<DomElement<'a>>) -> Option<Self> {
        e.map(|e| Self::new(e.dom, e.node))
    }
}

impl SelectorElement for ScopedElement<'_> {
    fn local_name(&self) -> &str {
        self.dom.element_data(self.node).map_or("", |d| d.tag.as_str())
    }
    fn id(&self) -> Option<&str> {
        self.dom.element_data(self.node)?.id()
    }
    fn has_class(self, class: &str) -> bool {
        self.plain().has_class(class)
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.dom.element_data(self.node)?.attr(name)
    }
    fn parent_element(self) -> Option<Self> {
        Self::lift(self.plain().parent_element())
    }
    fn prev_element_sibling(self) -> Option<Self> {
        Self::lift(self.plain().prev_element_sibling())
    }
    fn next_element_sibling(self) -> Option<Self> {
        Self::lift(self.plain().next_element_sibling())
    }
    fn first_element_child(self) -> Option<Self> {
        Self::lift(self.plain().first_element_child())
    }
    fn is_empty(self) -> bool {
        self.plain().is_empty()
    }
    fn is_root(self) -> bool {
        self.plain().is_root()
    }
    fn pseudo_state(self) -> PseudoState {
        self.plain().pseudo_state()
    }
    fn matches_shadow_host(&self) -> bool {
        self.is_shadow_host
    }
}
