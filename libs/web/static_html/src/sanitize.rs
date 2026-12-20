//! From untrusted HTML to a [`SafeDoc`]: the document parsed with scripting off, then copied
//! element by element through an allowlist. Only allowed elements and attributes are copied;
//! everything else is never in the tree that styles, layout and paint read.
//!
//! * Script, embedded content, media, forms' controls, foreign content (`svg`, `math`), document
//!   metadata (`meta`, `base`, `link`, `title`) and templates go with their whole subtree.
//! * A `form` or an element of no known kind gives up its element and keeps its content.
//! * Links keep only an `http:`, `https:` or `mailto:` target; pictures only an inline raster
//!   one (a host part by `cid:`, or a `data:` PNG, JPEG, GIF or WebP).
//! * `<style>` text and every `style` attribute go through [`crate::css_sanitize`].
//!
//! Cost: one parse, then one walk over the parsed nodes with an explicit stack (no recursion,
//! whatever the nesting), within [`StaticHtmlPolicy`]'s bounds.

use crate::css_sanitize::{is_remote, sanitize_declarations, sanitize_stylesheet};
use crate::images::{data_url_bytes, decode_within, ImageBudget};
use crate::policy::{InlineResources, StaticHtmlPolicy};
use makepad_web_css::{parse_inline_style, Declaration};
use makepad_web_dom::{AttrNamespace, Dom, ElementData, HtmlParser, Namespace, NodeData, NodeId, ParseStep};
use makepad_web_renderer::image_store::DecodedImage;
use std::fmt::Write;

/// The elements a document keeps.
pub const ALLOWED_ELEMENTS: [&str; 75] = [
    "html", "head", "body", "style", "div", "span", "p", "br", "hr", "wbr",
    "h1", "h2", "h3", "h4", "h5", "h6",
    "strong", "b", "em", "i", "u", "s", "strike", "del", "ins", "small", "big", "sub", "sup", "mark",
    "abbr", "cite", "code", "pre", "kbd", "samp", "var", "q", "blockquote", "address",
    "ul", "ol", "li", "dl", "dt", "dd",
    "table", "thead", "tbody", "tfoot", "tr", "td", "th", "caption", "colgroup", "col",
    "a", "img", "center", "font",
    "article", "section", "header", "footer", "nav", "aside", "main", "figure", "figcaption",
    "details", "summary", "time", "bdi", "bdo", "noscript",
];

/// The elements that go with everything inside them.
pub const DROPPED_ELEMENTS: [&str; 33] = [
    "script", "iframe", "frame", "frameset", "object", "embed", "applet", "audio", "video", "source",
    "track", "canvas", "svg", "math", "meta", "base", "link", "template", "portal", "slot", "title",
    "dialog", "input", "button", "select", "textarea", "option", "optgroup", "fieldset", "datalist",
    "output", "progress", "meter",
];

/// The attributes an allowed element keeps as they are; `href` (on `a`), `src` (on `img`) and
/// `style` are kept only once checked.
pub const ALLOWED_ATTRIBUTES: [&str; 22] = [
    "id", "class", "dir", "lang", "title", "alt",
    "align", "valign", "bgcolor", "color", "face", "size", "width", "height", "border",
    "cellpadding", "cellspacing", "colspan", "rowspan", "scope", "headers", "start",
];

/// Attributes that load something; a dropped one that points off the machine is counted.
const RESOURCE_ATTRIBUTES: [&str; 9] = ["src", "href", "srcset", "background", "poster", "data", "lowsrc", "dynsrc", "formaction"];

/// Longest kept attribute value and `style` attribute, in bytes.
const MAX_ATTRIBUTE: usize = 2048;
const MAX_STYLE_ATTRIBUTE: usize = 16 * 1024;
/// Longest kept link.
const MAX_HREF: usize = 8192;

/// A node of the sanitized tree. Links are indices into the document's `nodes`.
#[derive(Clone, Debug)]
pub(crate) struct SafeNode {
    pub parent: Option<u32>,
    pub first_child: Option<u32>,
    pub last_child: Option<u32>,
    pub prev: Option<u32>,
    pub next: Option<u32>,
    pub data: SafeData,
}

#[derive(Clone, Debug)]
pub(crate) enum SafeData {
    Element(SafeElement),
    Text(String),
}

#[derive(Clone, Debug)]
pub(crate) struct SafeElement {
    /// One of [`ALLOWED_ELEMENTS`].
    pub tag: &'static str,
    /// Each name one of [`ALLOWED_ATTRIBUTES`], `href`, `style` or `src`, with its checked value.
    pub attrs: Vec<(&'static str, String)>,
    pub classes: Vec<String>,
    /// The element's own decoded picture (an index into the document's images).
    pub image: Option<u32>,
    /// The link the element itself names (an index into the document's links).
    pub link: Option<u32>,
    /// The kept `style` attribute, parsed.
    pub inline: Vec<Declaration>,
}

impl SafeElement {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }
}

/// A document after sanitizing: the kept tree, its kept CSS, its decoded inline pictures and
/// links, and what was taken out.
#[derive(Clone, Debug, Default)]
pub struct SafeDoc {
    pub(crate) nodes: Vec<SafeNode>,
    pub(crate) css: String,
    pub(crate) images: Vec<DecodedImage>,
    pub(crate) links: Vec<String>,
    /// Remote or disallowed resources taken out: pictures, style sheets, fonts, frames, CSS
    /// `url()`s.
    pub blocked_remote_resources: usize,
    /// A bound of the policy cut the document short.
    pub truncated: bool,
}

impl SafeDoc {
    /// The kept CSS of the document's `<style>` blocks.
    pub fn css(&self) -> &str {
        &self.css
    }

    /// Every validated link target, in document order.
    pub fn links(&self) -> &[String] {
        &self.links
    }

    /// The decoded inline pictures; `ImageHandle(n + 1)` names the `n`th.
    pub fn images(&self) -> &[DecodedImage] {
        &self.images
    }

    /// Nodes kept, elements and text runs together.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// The deepest element nesting kept (`html` is one).
    pub fn depth(&self) -> usize {
        let mut depths = vec![0usize; self.nodes.len()];
        let mut deepest = 0;
        for (i, node) in self.nodes.iter().enumerate() {
            if let SafeData::Element(_) = node.data {
                depths[i] = node.parent.map_or(0, |p| depths[p as usize]) + 1;
                deepest = deepest.max(depths[i]);
            }
        }
        deepest
    }

    /// The kept tree as HTML text (pictures as `src="inline:<n>"`), with the kept CSS in one
    /// `<style>` in `head`: what the document is, for tests and diagnostics.
    pub fn to_html(&self) -> String {
        let mut out = String::new();
        if self.nodes.is_empty() { return out; }
        // (node, closing): an explicit stack, as the tree may be as deep as the policy allows.
        let mut stack = vec![(0u32, false)];
        while let Some((index, closing)) = stack.pop() {
            let node = &self.nodes[index as usize];
            match &node.data {
                SafeData::Text(text) => escape(&mut out, text, false),
                SafeData::Element(e) if closing => {
                    out.push_str("</");
                    out.push_str(e.tag);
                    out.push('>');
                }
                SafeData::Element(e) => {
                    out.push('<');
                    out.push_str(e.tag);
                    for (name, value) in &e.attrs {
                        write!(out, " {name}=\"").unwrap();
                        escape(&mut out, value, true);
                        out.push('"');
                    }
                    if let Some(image) = e.image {
                        write!(out, " src=\"inline:{image}\"").unwrap();
                    }
                    out.push('>');
                    if e.tag == "head" && !self.css.is_empty() {
                        out.push_str("<style>");
                        out.push_str(&self.css.replace("</", "<\\/"));
                        out.push_str("</style>");
                    }
                    if matches!(e.tag, "br" | "hr" | "wbr" | "img" | "col") {
                        continue;
                    }
                    stack.push((index, true));
                    let mut child = node.last_child;
                    while let Some(c) = child {
                        stack.push((c, false));
                        child = self.nodes[c as usize].prev;
                    }
                }
            }
        }
        out
    }

    pub(crate) fn children(&self, parent: u32) -> impl Iterator<Item = u32> + '_ {
        let first = self.nodes[parent as usize].first_child;
        std::iter::successors(first, move |&i| self.nodes[i as usize].next)
    }

    fn push(&mut self, parent: Option<u32>, data: SafeData) -> u32 {
        let index = self.nodes.len() as u32;
        let prev = parent.and_then(|p| self.nodes[p as usize].last_child);
        self.nodes.push(SafeNode { parent, first_child: None, last_child: None, prev, next: None, data });
        if let Some(prev) = prev {
            self.nodes[prev as usize].next = Some(index);
        }
        if let Some(p) = parent {
            let parent = &mut self.nodes[p as usize];
            parent.first_child.get_or_insert(index);
            parent.last_child = Some(index);
        }
        index
    }

    /// Text at the end of `parent`, joined to a text run already there.
    fn push_text(&mut self, parent: u32, text: &str) {
        if let Some(last) = self.nodes[parent as usize].last_child {
            if let SafeData::Text(run) = &mut self.nodes[last as usize].data {
                run.push_str(text);
                return;
            }
        }
        self.push(Some(parent), SafeData::Text(text.to_string()));
    }
}

fn escape(out: &mut String, text: &str, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

/// `text` cut to at most `max` bytes at a character boundary, and whether it was cut.
pub(crate) fn bounded(text: &str, max: usize) -> (&str, bool) {
    (&text[..text.floor_char_boundary(max)], text.len() > max)
}

/// A link target the document may keep: `https:`, `http:` (with a host and no user info or
/// backslash) or `mailto:`, trimmed, with spaces percent-encoded. `None` for every other
/// scheme (`javascript:`, `data:`, `file:`, `blob:`, ...), a scheme-relative `//` link, a
/// relative link, and any text with control or invisible formatting characters, which could
/// make the shown address differ from the one opened.
pub fn safe_href(raw: &str) -> Option<String> {
    let url = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    let invisible = |c: char| matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
    if url.is_empty() || url.len() > MAX_HREF || url.chars().any(|c| c.is_control() || invisible(c)) {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")) {
        let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        let host = authority.rsplit_once(':').map_or(authority, |(host, port)| {
            if port.bytes().all(|b| b.is_ascii_digit()) { host } else { authority }
        });
        if host.is_empty() || authority.contains(['@', ' ']) || url.contains('\\') {
            return None;
        }
    } else if !(lower.starts_with("mailto:") && lower.len() > "mailto:".len()) {
        return None;
    }
    Some(url.replace(' ', "%20"))
}

/// The document `html` sanitized under `policy`, its `cid:` pictures found in `inline`.
pub fn sanitize(html: &str, inline: &InlineResources, policy: &StaticHtmlPolicy) -> SafeDoc {
    let mut doc = SafeDoc::default();
    let (source, cut) = bounded(html, policy.max_html_bytes);
    doc.truncated = cut;
    let (dom, root, exceeded) = parse(source, policy);
    doc.truncated |= exceeded;
    let mut walk = Walk { doc, inline, policy, budget: ImageBudget::default(), css: String::new(), css_full: false };
    let html = dom.document_element(root);
    let html_out = walk.push_element(None, "html", html.and_then(|node| dom.element_data(node)));
    if let Some(html) = html {
        walk.run(&dom, html, html_out);
    }
    let Walk { mut doc, css, .. } = walk;
    doc.css = sanitize_stylesheet(&css, &mut doc.blocked_remote_resources);
    doc
}

/// `source` parsed as a whole document with scripting off (`<noscript>` is markup, `<script>`
/// text is never run), within a node bound well above what the walk keeps.
fn parse(source: &str, policy: &StaticHtmlPolicy) -> (Dom, NodeId, bool) {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.set_scripting(false);
    parser.set_max_nodes(Some(policy.max_dom_nodes.saturating_mul(4).max(4096)));
    'feed: for chunk in source.as_bytes().chunks(16 * 1024) {
        parser.push_bytes(chunk);
        loop {
            match parser.step(&mut dom) {
                ParseStep::ExecuteScript(_) => {}
                ParseStep::NeedInput => break,
                ParseStep::Done => break 'feed,
            }
        }
    }
    parser.finish();
    while parser.step(&mut dom) != ParseStep::Done {}
    let exceeded = parser.node_limit_exceeded();
    (dom, doc, exceeded)
}

struct Walk<'a> {
    doc: SafeDoc,
    inline: &'a InlineResources,
    policy: &'a StaticHtmlPolicy,
    budget: ImageBudget,
    css: String,
    css_full: bool,
}

impl Walk<'_> {
    /// Copies what is kept under the parsed `from` into the kept `into`.
    fn run(&mut self, dom: &Dom, from: NodeId, into: u32) {
        // (parsed node, kept parent, element depth of that parent)
        let children = |node, parent, depth| {
            dom.children_rev(node).map(move |child| (child, parent, depth))
        };
        let mut stack: Vec<_> = children(from, into, 1).collect();
        while let Some((node, parent, depth)) = stack.pop() {
            if self.doc.nodes.len() >= self.policy.max_dom_nodes {
                self.doc.truncated = true;
                break;
            }
            let Some(data) = dom.node(node).map(|n| &n.data) else { continue };
            match data {
                NodeData::Text(text) => self.doc.push_text(parent, text),
                NodeData::Element(e) => {
                    let tag = e.tag.as_str();
                    if e.ns != Namespace::Html || DROPPED_ELEMENTS.contains(&tag) {
                        let refresh = e.attr("http-equiv").is_some_and(|v| v.eq_ignore_ascii_case("refresh"));
                        self.count_stripped(e, refresh);
                    } else if tag == "style" {
                        self.take_css(dom, node);
                    } else if let Some(&kept) = ALLOWED_ELEMENTS.iter().find(|t| **t == tag).filter(|_| depth < self.policy.max_dom_depth) {
                        let out = self.push_element(Some(parent), kept, Some(e));
                        stack.extend(children(node, out, depth + 1));
                    } else {
                        // A form, an unknown or custom element, or one past the depth bound:
                        // its content stays where it is, without it.
                        self.count_stripped(e, false);
                        stack.extend(children(node, parent, depth));
                    }
                }
                _ => {}
            }
        }
    }

    fn take_css(&mut self, dom: &Dom, node: NodeId) {
        if self.css_full {
            return;
        }
        for child in dom.descendants(node) {
            let Some(NodeData::Text(text)) = dom.node(child).map(|n| &n.data) else { continue };
            let room = self.policy.max_css_bytes.saturating_sub(self.css.len());
            let (kept, cut) = bounded(text, room);
            self.css.push_str(kept);
            if cut {
                self.css_full = true;
                self.doc.truncated = true;
                break;
            }
        }
        self.css.push('\n');
    }

    /// Count a removed element once, including a refresh target when applicable.
    fn count_stripped(&mut self, e: &ElementData, refresh: bool) {
        if e.attrs.iter().any(|a| {
            let named = RESOURCE_ATTRIBUTES.contains(&a.name.as_str()) || (refresh && a.name == "content");
            named && is_remote(&a.value.to_ascii_lowercase())
        }) {
            self.doc.blocked_remote_resources += 1;
        }
    }

    fn push_element(&mut self, parent: Option<u32>, tag: &'static str, source: Option<&ElementData>) -> u32 {
        let mut element = SafeElement { tag, attrs: Vec::new(), classes: Vec::new(), image: None, link: None, inline: Vec::new() };
        let mut stripped_remote = false;
        for attr in source.into_iter().flat_map(|e| e.attrs.iter()) {
            let (name, value) = (attr.name.as_str(), attr.value.as_str());
            if attr.ns != AttrNamespace::None {
                stripped_remote |= is_remote(&value.to_ascii_lowercase());
                continue;
            }
            match name {
                "href" if tag == "a" => {
                    if let Some(url) = safe_href(value) {
                        element.link = Some(self.doc.links.len() as u32);
                        self.doc.links.push(url.clone());
                        element.attrs.push(("href", url));
                    }
                }
                "src" if tag == "img" => match self.picture(value) {
                    Some(image) => element.image = Some(image),
                    None if !value.trim().is_empty() => self.doc.blocked_remote_resources += 1,
                    None => {}
                },
                "style" => {
                    if value.len() <= MAX_STYLE_ATTRIBUTE {
                        let kept = sanitize_declarations(value, &mut self.doc.blocked_remote_resources);
                        if !kept.is_empty() {
                            element.inline = parse_inline_style(&kept);
                            element.attrs.push(("style", kept));
                        }
                    }
                }
                _ => match ALLOWED_ATTRIBUTES.iter().find(|n| **n == name) {
                    Some(&kept) => {
                        let value = bounded(value, MAX_ATTRIBUTE).0;
                        if kept == "class" {
                            element.classes = value.split_ascii_whitespace().map(str::to_string).collect();
                            element.classes.dedup();
                        }
                        element.attrs.push((kept, value.to_string()));
                    }
                    None => stripped_remote |= RESOURCE_ATTRIBUTES.contains(&name) && is_remote(&value.to_ascii_lowercase()),
                },
            }
        }
        if stripped_remote {
            self.doc.blocked_remote_resources += 1;
        }
        self.doc.push(parent, SafeData::Element(element))
    }

    /// The decoded picture of an `img`'s `src`, when it is an inline raster one inside the
    /// budget: its index in the document's images.
    fn picture(&mut self, src: &str) -> Option<u32> {
        let src = src.trim();
        let decoded;
        let bytes = if src.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("cid:")) {
            self.inline.get_cid(&src[4..])?
        } else {
            decoded = data_url_bytes(src, self.policy.max_image_bytes)?;
            &decoded
        };
        let image = decode_within(bytes, self.policy, &mut self.budget)?;
        self.doc.images.push(image);
        Some(self.doc.images.len() as u32 - 1)
    }
}
