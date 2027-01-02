//! Node types of the arena DOM.
#![forbid(unsafe_code)]

use makepad_compact_str::CompactStr;
use std::fmt;
use std::num::NonZeroU32;

/// Compact arena slot. `Option<NodeId>` is 4 bytes. A slot can be reused
/// after `free_subtree`; retain a [`NodeHandle`] across reclamation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub NonZeroU32);

/// One lifetime of a node, including time spent detached from the tree.
/// Resolve in the originating arena with [`crate::Dom::resolve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeHandle {
    pub doc_incarnation: u64,
    pub id: NodeId,
    pub gen: u32,
}

impl NodeId {
    /// Slot index in the arena.
    #[inline]
    pub fn index(self) -> usize {
        self.0.get() as usize
    }

    pub(crate) fn from_index(index: usize) -> Option<NodeId> {
        u32::try_from(index).ok().and_then(NonZeroU32::new).map(NodeId)
    }
}

pub const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";
pub const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
pub const MATHML_NAMESPACE: &str = "http://www.w3.org/1998/Math/MathML";
pub const XLINK_NAMESPACE: &str = "http://www.w3.org/1999/xlink";

/// Element namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Namespace {
    Html,
    Svg,
    MathMl,
}

impl Namespace {
    pub fn uri(self) -> &'static str {
        match self {
            Self::Html => HTML_NAMESPACE,
            Self::Svg => SVG_NAMESPACE,
            Self::MathMl => MATHML_NAMESPACE,
        }
    }
}

/// Whether script outside a shadow tree sees into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowMode {
    Open,
    Closed,
}

/// How slottables are assigned to `<slot>` elements in a shadow tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SlotAssignmentMode {
    #[default]
    Named,
    Manual,
}

/// Options for attaching a shadow root (WHATWG DOM §4.8 `ShadowRootInit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShadowRootOptions {
    pub mode: ShadowMode,
    pub delegates_focus: bool,
    pub slot_assignment: SlotAssignmentMode,
    pub clonable: bool,
    pub serializable: bool,
}

impl ShadowRootOptions {
    pub fn new(mode: ShadowMode) -> Self {
        Self {
            mode,
            delegates_focus: false,
            slot_assignment: SlotAssignmentMode::Named,
            clonable: false,
            serializable: false,
        }
    }
}

/// Document mode chosen from the DOCTYPE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuirksMode {
    NoQuirks,
    LimitedQuirks,
    Quirks,
}

/// Namespace of an attribute. Only foreign-content attributes the parser
/// adjusts (`xlink:href`, `xml:lang`, `xmlns`, ...) carry one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttrNamespace {
    None,
    XLink,
    Xml,
    Xmlns,
}

impl AttrNamespace {
    pub fn uri(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::XLink => Some(XLINK_NAMESPACE),
            Self::Xml => Some(crate::XML_NAMESPACE),
            Self::Xmlns => Some(crate::XMLNS_NAMESPACE),
        }
    }
}

/// One attribute. `name` is the qualified name (`viewBox`, `xlink:href`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr {
    pub ns: AttrNamespace,
    pub name: CompactStr,
    pub value: CompactStr,
}

const _: () = assert!(std::mem::size_of::<Attr>() <= 56);

/// Error of a tree mutation, after the DOM standard's exception names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DomError {
    /// The insertion would break the tree's shape: a cycle, a child under a
    /// node that takes none, or a document with a second root element.
    HierarchyRequest,
    /// A node named as child or reference is not a child of the parent.
    NotFound,
    /// A node id that names no live node.
    InvalidNode,
}

impl fmt::Display for DomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DomError::HierarchyRequest => "HierarchyRequestError",
            DomError::NotFound => "NotFoundError",
            DomError::InvalidNode => "invalid node id",
        })
    }
}

impl std::error::Error for DomError {}

/// Dynamic pseudo-class state of an element, a bit set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PseudoState(pub u16);

impl PseudoState {
    pub const HOVER: PseudoState = PseudoState(1 << 0);
    pub const ACTIVE: PseudoState = PseudoState(1 << 1);
    pub const FOCUS: PseudoState = PseudoState(1 << 2);
    pub const FOCUS_VISIBLE: PseudoState = PseudoState(1 << 3);
    pub const FOCUS_WITHIN: PseudoState = PseudoState(1 << 4);
    pub const VISITED: PseudoState = PseudoState(1 << 5);
    pub const TARGET: PseudoState = PseudoState(1 << 6);
    pub const CHECKED: PseudoState = PseudoState(1 << 7);
    pub const DISABLED: PseudoState = PseudoState(1 << 8);
    pub const INDETERMINATE: PseudoState = PseudoState(1 << 9);
    pub const TARGET_CURRENT: PseudoState = PseudoState(1 << 10);
    pub const TARGET_BEFORE: PseudoState = PseudoState(1 << 11);
    pub const TARGET_AFTER: PseudoState = PseudoState(1 << 12);

    #[inline]
    pub fn contains(self, other: PseudoState) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    pub fn insert(&mut self, other: PseudoState) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: PseudoState) {
        self.0 &= !other.0;
    }

    #[inline]
    pub fn set(&mut self, other: PseudoState, on: bool) {
        if on {
            self.insert(other);
        } else {
            self.remove(other);
        }
    }
}

/// Live state of a form control, apart from its content attributes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormControlState {
    /// The form owner the parser or a script associated.
    pub owner: Option<NodeId>,
    /// Current value once it differs from the `value` attribute.
    pub value: Option<String>,
    /// Current checkedness once it differs from the `checked` attribute.
    pub checked: Option<bool>,
}

/// Data of an element node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementData {
    pub ns: Namespace,
    /// Local name: lowercase for HTML, case-adjusted for SVG (`linearGradient`).
    pub tag: CompactStr,
    pub attrs: Vec<Attr>,
    /// The `class` attribute split on ASCII whitespace, without duplicates.
    pub classes: Vec<CompactStr>,
    pub pseudo: PseudoState,
    /// Present on form-associated HTML elements.
    pub form: Option<FormControlState>,
    /// The content fragment of an HTML `template` element.
    pub template_content: Option<NodeId>,
    /// A `script` element the HTML parser inserted.
    pub parser_inserted: bool,
    /// One-based line of the start of an inline script's text.
    pub script_line: u32,
    /// A `script` element that has started or must never run.
    pub already_started: bool,
    /// A `textarea` or `select` the document's end closed: it may have taken in markup that
    /// was never meant as its value, so its form is not submitted (dangling markup).
    pub closed_by_eof: bool,
    /// The shadow root attached to this element.
    pub shadow_root: Option<NodeId>,
    /// A custom element whose definition has run (`:defined`).
    pub custom_defined: bool,
    /// A custom element that takes part in forms as a control (`formAssociated`).
    pub form_associated: bool,
}

const _: () = assert!(std::mem::size_of::<ElementData>() <= 128);

impl ElementData {
    /// The attribute whose qualified name is `name`. A plain name (`class`,
    /// `id`, `href`) names the no-namespace attribute only, as [`Self::id`]
    /// and [`Self::has_class`] read it; a prefixed name (`xlink:href`,
    /// `xml:lang`) and `xmlns`, qualified names of namespaced attributes
    /// only, match in any namespace.
    #[inline]
    pub fn attr(&self, name: &str) -> Option<&str> {
        if name.contains(':') || name == "xmlns" {
            return self.attr_any_ns(name);
        }
        self.attr_ns(AttrNamespace::None, name)
    }

    /// The first attribute whose qualified name is `name`, in any namespace.
    #[inline]
    pub fn attr_any_ns(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.name == name).map(|a| a.value.as_str())
    }

    #[inline]
    pub fn attr_ns(&self, ns: AttrNamespace, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.ns == ns && a.name == name).map(|a| a.value.as_str())
    }

    #[inline]
    pub fn id(&self) -> Option<&str> {
        self.attr_ns(AttrNamespace::None, "id")
    }

    #[inline]
    pub fn has_class(&self, class: &str) -> bool {
        if self.classes.is_empty() {
            return false;
        }
        self.classes.iter().any(|c| c == class)
    }

    #[inline]
    pub fn is_html(&self, tag: &str) -> bool {
        self.ns == Namespace::Html && self.tag == tag
    }
}

/// Data of a doctype node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoctypeData {
    pub name: CompactStr,
    pub public_id: CompactStr,
    pub system_id: CompactStr,
}

/// What a node is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeData {
    Document { quirks_mode: QuirksMode },
    Doctype(DoctypeData),
    Element(ElementData),
    Text(String),
    Comment(String),
    /// A document fragment; `host` is the `template` element whose content it is.
    Fragment { host: Option<NodeId> },
    /// The root of a shadow tree. It has no parent; `host` is the element it
    /// is attached to.
    ShadowRoot {
        host: NodeId,
        mode: ShadowMode,
        delegates_focus: bool,
        slot_assignment: SlotAssignmentMode,
        clonable: bool,
        serializable: bool,
    },
}

/// One arena slot: the intrusive tree links and the node's data.
#[derive(Clone, Debug)]
pub struct Node {
    pub parent: Option<NodeId>,
    pub first_child: Option<NodeId>,
    pub last_child: Option<NodeId>,
    pub prev_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    pub data: NodeData,
}

const _: () = assert!(std::mem::size_of::<Node>() <= 152);

impl Node {
    pub(crate) fn new(data: NodeData) -> Node {
        Node {
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
            data,
        }
    }

    #[inline]
    pub fn is_element(&self) -> bool {
        matches!(self.data, NodeData::Element(_))
    }

    #[inline]
    pub fn is_text(&self) -> bool {
        matches!(self.data, NodeData::Text(_))
    }

    #[inline]
    pub fn is_document(&self) -> bool {
        matches!(self.data, NodeData::Document { .. })
    }

    #[inline]
    pub fn is_fragment(&self) -> bool {
        matches!(self.data, NodeData::Fragment { .. })
    }

    #[inline]
    pub fn is_shadow_root(&self) -> bool {
        matches!(self.data, NodeData::ShadowRoot { .. })
    }

    /// True for a `DocumentFragment` or `ShadowRoot` (which inherits from
    /// `DocumentFragment` in WHATWG DOM §4.8).
    pub fn is_fragment_like(&self) -> bool {
        matches!(self.data, NodeData::Fragment { .. } | NodeData::ShadowRoot { .. })
    }

    #[inline]
    pub fn as_element(&self) -> Option<&ElementData> {
        match &self.data {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    /// The data of a text or comment node.
    #[inline]
    pub fn character_data(&self) -> Option<&str> {
        match &self.data {
            NodeData::Text(s) | NodeData::Comment(s) => Some(s),
            _ => None,
        }
    }
}

/// HTML form-associated elements, which carry a [`FormControlState`].
pub(crate) fn is_form_associated(tag: &str) -> bool {
    matches!(
        tag,
        "button" | "fieldset" | "input" | "object" | "output" | "select" | "textarea" | "img"
    )
}

#[cfg(test)]
mod tests {
    use crate::{Dom, Namespace};

    #[test]
    fn element_has_class_bloom_or_fast_path_matches_exact_classes() {
        let (mut dom, _) = Dom::new_document();
        let el = dom.create_element(Namespace::Html, "div");
        assert!(!dom.element_data(el).unwrap().has_class("foo"));
        dom.set_attr(el, "class", "  foo\tcafé\nfoo  ");
        let clone = dom.clone_node(el, false, dom.node_count() + 1).unwrap();
        for node in [el, clone] {
            let data = dom.element_data(node).unwrap();
            assert_eq!(data.classes, ["foo", "café"]);
            for class in ["foo", "café"] {
                assert!(data.has_class(class), "missing {class:?}");
            }
            for class in ["Foo", "cafe", "CAFÉ", "", "foo café"] {
                assert!(!data.has_class(class), "unexpected {class:?}");
            }
        }
        dom.set_attr(el, "class", "café new");
        let data = dom.element_data(el).unwrap();
        assert!(data.has_class("new") && !data.has_class("foo"));
        dom.remove_attr(el, "class");
        assert!(!dom.element_data(el).unwrap().has_class("café"));
        assert!(dom.element_data(clone).unwrap().has_class("foo"));
        dom.set_attr(clone, "class", "");
        let data = dom.element_data(clone).unwrap();
        assert!(!data.has_class("foo") && !data.has_class(""));
    }
}
