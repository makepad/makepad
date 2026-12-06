//! HTML serialization, after the standard's "serializing HTML fragments".

use crate::node::{ElementData, Namespace, NodeData, NodeId};
use crate::tree::Dom;

/// HTML elements that have no end tag.
fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area" | "base" | "basefont" | "bgsound" | "br" | "col" | "embed" | "frame" | "hr" | "img" | "input"
            | "keygen" | "link" | "meta" | "param" | "source" | "track" | "wbr"
    )
}

/// HTML elements whose text children are written without escaping.
/// `noscript` is one of them because the parser, with scripting on, reads its
/// content as text.
fn is_raw_text(e: &ElementData) -> bool {
    e.ns == Namespace::Html
        && matches!(
            e.tag.as_str(),
            "style" | "script" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext" | "noscript"
        )
}

fn escape(text: &str, attribute: bool, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\u{A0}' => out.push_str("&nbsp;"),
            '<' if !attribute => out.push_str("&lt;"),
            '>' if !attribute => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

enum Item {
    Open(NodeId),
    Close(NodeId),
}

impl Dom {
    /// The markup of a node: the node itself with everything below it, or
    /// just the children of a document or a fragment.
    pub fn serialize_html(&self, node: NodeId) -> String {
        let mut out = String::new();
        self.serialize(vec![Item::Open(node)], &mut out);
        out
    }

    /// The markup of a node's children (`innerHTML`); for a `template`, of
    /// its content.
    pub fn serialize_children(&self, node: NodeId) -> String {
        let mut out = String::new();
        let mut stack = Vec::new();
        self.push_children(self.template_content(node).unwrap_or(node), &mut stack);
        self.serialize(stack, &mut out);
        out
    }

    fn push_children(&self, node: NodeId, stack: &mut Vec<Item>) {
        let start = stack.len();
        stack.extend(self.children(node).map(Item::Open));
        stack[start..].reverse();
    }

    /// Walks with an explicit stack, so depth costs heap, not call stack.
    fn serialize(&self, mut stack: Vec<Item>, out: &mut String) {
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
            };
            let Some(node) = self.node(id) else {
                continue;
            };
            match &node.data {
                NodeData::Element(e) => {
                    out.push('<');
                    out.push_str(&e.tag);
                    for attr in &e.attrs {
                        out.push(' ');
                        out.push_str(&attr.name);
                        out.push_str("=\"");
                        escape(&attr.value, true, out);
                        out.push('"');
                    }
                    out.push('>');
                    if e.ns == Namespace::Html && is_void(&e.tag) {
                        continue;
                    }
                    stack.push(Item::Close(id));
                    self.push_children(e.template_content.unwrap_or(id), &mut stack);
                }
                NodeData::Text(text) => {
                    let raw = node.parent.and_then(|p| self.element_data(p)).is_some_and(is_raw_text);
                    if raw {
                        out.push_str(text);
                    } else {
                        escape(text, false, out);
                    }
                }
                NodeData::Comment(text) => {
                    out.push_str("<!--");
                    out.push_str(text);
                    out.push_str("-->");
                }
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
