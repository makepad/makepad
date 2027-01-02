//! HTML serialization, after the standard's "serializing HTML fragments".

use std::collections::HashMap;

use crate::markers::MarkerKind;
use crate::node::{
    AttrNamespace, ElementData, Namespace, NodeData, NodeId, ShadowMode, SlotAssignmentMode,
};
use crate::tree::Dom;

/// Options for HTML fragment serialization (WHATWG HTML §13.3 / `Element.getHTML`).
#[derive(Clone, Copy, Debug)]
pub struct HtmlSerializeOptions<'a> {
    /// Whether scripting is enabled (`<noscript>` text stays unescaped when `true`).
    pub scripting: bool,
    /// Emit declarative `<template shadowrootmode=...>` wrappers for shadow roots
    /// marked `serializable: true`.
    pub serializable_shadow_roots: bool,
    /// Additional shadow roots to serialize regardless of their `serializable` flag.
    pub shadow_roots: &'a [NodeId],
}

impl Default for HtmlSerializeOptions<'static> {
    fn default() -> Self {
        Self {
            scripting: true,
            serializable_shadow_roots: false,
            shadow_roots: &[],
        }
    }
}

/// HTML elements that have no end tag.
fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area" | "base" | "basefont" | "bgsound" | "br" | "col" | "embed" | "frame" | "hr" | "img" | "input"
            | "keygen" | "link" | "meta" | "param" | "source" | "track" | "wbr"
    )
}

/// HTML elements whose text children are written without escaping.
/// `noscript` is raw text only when scripting is enabled.
fn is_raw_text(e: &ElementData, scripting: bool) -> bool {
    e.ns == Namespace::Html
        && (matches!(
            e.tag.as_str(),
            "style" | "script" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext"
        ) || (scripting && e.tag == "noscript"))
}

/// XML knows no `&nbsp;`, and escapes `<` and `>` in attribute values too.
fn escape(text: &str, attribute: bool, xml: bool, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\u{A0}' if !xml => out.push_str("&nbsp;"),
            '<' if xml || !attribute => out.push_str("&lt;"),
            '>' if xml || !attribute => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

enum Item {
    Open(NodeId),
    Close(NodeId),
    OpenShadowTemplate(NodeId),
    CloseShadowTemplate,
}

impl Dom {
    /// The markup of a node: the node itself with everything below it, or
    /// just the children of a document or a fragment.
    pub fn serialize_html(&self, node: NodeId) -> String {
        self.serialize_html_with_options(node, HtmlSerializeOptions::default())
    }

    /// The markup of a node with explicit HTML serialization options.
    pub fn serialize_html_with_options(
        &self,
        node: NodeId,
        options: HtmlSerializeOptions<'_>,
    ) -> String {
        let mut out = String::new();
        self.serialize(vec![Item::Open(node)], options, None, None, &mut out);
        out
    }

    /// [`Self::serialize_html`] (or [`Self::serialize_children`] when
    /// `children_only`), writing the comment nodes named in `instructions`
    /// as processing instructions with those targets.
    pub fn serialize_with_instructions(
        &self,
        node: NodeId,
        children_only: bool,
        instructions: &HashMap<NodeId, String>,
    ) -> String {
        self.serialize_instructed(node, children_only, instructions, None)
    }

    /// [`Self::serialize_with_instructions`] as XML: an empty element closes
    /// itself (`<x/>`, or `<br />` for an HTML void element; other HTML
    /// elements keep both tags) and no text is raw. `is_html` says which
    /// elements are in the HTML namespace. A transition from a foreign
    /// element into HTML declares the HTML default namespace.
    pub fn serialize_xml(
        &self,
        node: NodeId,
        children_only: bool,
        instructions: &HashMap<NodeId, String>,
        is_html: &dyn Fn(NodeId) -> bool,
    ) -> String {
        self.serialize_instructed(node, children_only, instructions, Some(is_html))
    }

    fn serialize_instructed(
        &self,
        node: NodeId,
        children_only: bool,
        instructions: &HashMap<NodeId, String>,
        xml: Option<&dyn Fn(NodeId) -> bool>,
    ) -> String {
        let options = HtmlSerializeOptions::default();
        let mut out = String::new();
        let mut stack = Vec::new();
        if children_only {
            self.push_children(self.template_content(node).unwrap_or(node), &mut stack);
        } else {
            stack.push(Item::Open(node));
        }
        self.serialize(stack, options, Some(instructions), xml, &mut out);
        out
    }

    /// The markup of a node's children (`innerHTML`); for a `template`, of
    /// its content.
    pub fn serialize_children(&self, node: NodeId) -> String {
        self.serialize_children_with_options(node, HtmlSerializeOptions::default())
    }

    /// The markup of a node's children with explicit HTML serialization options
    /// (`Element.getHTML({ serializableShadowRoots, shadowRoots })`).
    pub fn serialize_children_with_options(
        &self,
        node: NodeId,
        options: HtmlSerializeOptions<'_>,
    ) -> String {
        let mut out = String::new();
        let mut stack = Vec::new();
        self.push_children(self.template_content(node).unwrap_or(node), &mut stack);
        self.push_serializable_shadow(node, options, &mut stack);
        self.serialize(stack, options, None, None, &mut out);
        out
    }

    fn push_children(&self, node: NodeId, stack: &mut Vec<Item>) {
        let start = stack.len();
        stack.extend(self.children(node).map(Item::Open));
        stack[start..].reverse();
    }

    fn push_serializable_shadow(
        &self,
        host: NodeId,
        options: HtmlSerializeOptions<'_>,
        stack: &mut Vec<Item>,
    ) {
        let Some(shadow) = self.shadow_root(host) else {
            return;
        };
        let include = (options.serializable_shadow_roots && self.shadow_serializable(shadow))
            || options.shadow_roots.contains(&shadow);
        if !include {
            return;
        }
        stack.push(Item::CloseShadowTemplate);
        self.push_children(shadow, stack);
        stack.push(Item::OpenShadowTemplate(shadow));
    }

    /// Walks with an explicit stack, so depth costs heap, not call stack.
    fn serialize(
        &self,
        mut stack: Vec<Item>,
        options: HtmlSerializeOptions<'_>,
        instructions: Option<&HashMap<NodeId, String>>,
        xml: Option<&dyn Fn(NodeId) -> bool>,
        out: &mut String,
    ) {
        while let Some(item) = stack.pop() {
            let id = match item {
                Item::Open(id) => id,
                Item::Close(id) => {
                    if let Some(e) = self.element_data(id) {
                        out.push_str("</");
                        out.push_str(&e.tag);
                        out.push('>');
                    }
                    continue;
                }
                Item::OpenShadowTemplate(shadow_id) => {
                    if let Some(NodeData::ShadowRoot {
                        mode,
                        delegates_focus,
                        slot_assignment,
                        clonable,
                        serializable,
                        ..
                    }) = self.node(shadow_id).map(|n| &n.data)
                    {
                        out.push_str("<template shadowrootmode=\"");
                        out.push_str(match mode {
                            ShadowMode::Open => "open",
                            ShadowMode::Closed => "closed",
                        });
                        out.push('"');
                        if *delegates_focus {
                            out.push_str(" shadowrootdelegatesfocus=\"\"");
                        }
                        if *serializable {
                            out.push_str(" shadowrootserializable=\"\"");
                        }
                        if *clonable {
                            out.push_str(" shadowrootclonable=\"\"");
                        }
                        if *slot_assignment == SlotAssignmentMode::Manual {
                            out.push_str(" shadowrootslotassignment=\"manual\"");
                        }
                        out.push('>');
                    }
                    continue;
                }
                Item::CloseShadowTemplate => {
                    out.push_str("</template>");
                    continue;
                }
            };
            let Some(node) = self.node(id) else {
                continue;
            };
            match &node.data {
                NodeData::Element(e) => {
                    out.push('<');
                    out.push_str(&e.tag);
                    if let Some(is_html) = xml {
                        if is_html(id) && self.parent(id).is_some_and(|p| self.element_data(p).is_some() && !is_html(p))
                            && !e.attrs.iter().any(|a| a.name == "xmlns") {
                            out.push_str(" xmlns=\"");
                            out.push_str(Namespace::Html.uri());
                            out.push('"');
                        }
                    }
                    for attr in &e.attrs {
                        out.push(' ');
                        match attr.ns {
                            AttrNamespace::None => out.push_str(&attr.name),
                            AttrNamespace::Xml => {
                                if !attr.name.starts_with("xml:") {
                                    out.push_str("xml:");
                                }
                                out.push_str(&attr.name);
                            }
                            AttrNamespace::Xmlns => {
                                if attr.name != "xmlns" && !attr.name.starts_with("xmlns:") {
                                    out.push_str("xmlns:");
                                }
                                out.push_str(&attr.name);
                            }
                            AttrNamespace::XLink => {
                                if !attr.name.starts_with("xlink:") {
                                    out.push_str("xlink:");
                                }
                                out.push_str(&attr.name);
                            }
                        }
                        out.push_str("=\"");
                        escape(&attr.value, true, xml.is_some(), out);
                        out.push('"');
                    }
                    if let Some(is_html) = xml {
                        if self.first_child(e.template_content.unwrap_or(id)).is_none() {
                            if !is_html(id) {
                                out.push_str("/>");
                                continue;
                            }
                            if is_void(&e.tag) {
                                out.push_str(" />");
                                continue;
                            }
                        }
                    }
                    out.push('>');
                    if xml.is_none() && e.ns == Namespace::Html && is_void(&e.tag) {
                        continue;
                    }
                    stack.push(Item::Close(id));
                    self.push_children(e.template_content.unwrap_or(id), &mut stack);
                    self.push_serializable_shadow(id, options, &mut stack);
                }
                NodeData::Text(text) => {
                    let raw = xml.is_none() && node
                        .parent
                        .and_then(|p| self.element_data(p))
                        .is_some_and(|e| is_raw_text(e, options.scripting));
                    if raw {
                        out.push_str(text);
                    } else {
                        escape(text, false, xml.is_some(), out);
                    }
                }
                NodeData::Comment(text) => match instructions
                    .and_then(|found| found.get(&id))
                    .map(String::as_str)
                    .or_else(|| self.marker_kind(id).map(MarkerKind::target))
                {
                    Some(target) => {
                        out.push_str("<?");
                        out.push_str(target);
                        out.push(' ');
                        out.push_str(text);
                        out.push_str("?>");
                    }
                    None => {
                        out.push_str("<!--");
                        out.push_str(text);
                        out.push_str("-->");
                    }
                },
                NodeData::Doctype(doctype) => {
                    out.push_str("<!DOCTYPE ");
                    out.push_str(&doctype.name);
                    out.push('>');
                }
                NodeData::Document { .. } | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => {
                    self.push_children(id, &mut stack)
                }
            }
        }
    }
}
