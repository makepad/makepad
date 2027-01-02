#![forbid(unsafe_code)]
//! Inline `<svg>` stylesheet forwarding and `<embed>` / `<object>` / `<video poster>`
//! picture-resource wiring.
//!
//! Inline `<svg>` elements get a stable `SvgHandle` per DOM `NodeId` (updated in place
//! on restyle/animation, and reclaimed via `ResourceOp::RemoveSvg` on disconnect).
//! Stylesheet `RulePool`s are built once per sync pass (per document / shadow root),
//! and animation ticks skip unchanged SVGs whose subtrees have no animated nodes.

use crate::anim_custom_interp::set_custom_layered;
use crate::dom_adapter::DomElement;
use crate::fetch_worker::measure_inline_svg;
use crate::js_host::WebHost;
pub use crate::svg_embed_props::SvgIntrinsic;
pub(crate) use crate::svg_embed_props::{
    embed_image_url, is_image_button, is_picture_element, is_svg_presentation_prop, validate_svg_presentation_prop,
};
use crate::tree_build::Sheets;
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_css::selector::{Combinator, PseudoClass, SimpleSelector};
use makepad_web_css::tokenizer::{block_end, serialize, tokenize};
use makepad_web_css::{
    extract_subject_keys, parse_inline_style, parse_stylesheet, AncestorBloom, ComplexSelector, CssRule,
    CustomProperties, Declaration, Display, MediaQueryList, SelectorElement, SelectorList, Specificity, Stylesheet,
    SubjectKey, Token, ViewportCtx, Visibility,
};
use makepad_compact_str::CompactStr;
use makepad_svg::xml::{parse_xml_arena, XmlArena, MAX_XML_NODES};
use makepad_web_dom::{Dom, Namespace, NodeData, NodeId};
use makepad_web_net::Url;
use makepad_web_types::{Size, SvgHandle};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

const INLINE_SVG_HANDLE_BIT: u64 = 1 << 63;

/// Cached fingerprint of the inputs that determined an inline `<svg>`'s serialized source.
pub(crate) struct SvgSyncFingerprint {
    rules_gen: u64,
    media_hash: u64,
    dom_gen: u64,
    inherited_color: Option<makepad_web_types::Color>,
    inherited_svg_hash: u64,
    ancestor_fp: u64,
    subtree_fp: u64,
    used_vars: Vec<(String, u64)>,
}

/// The inline-`<svg>` render cache of one document: the rule indices its sources are styled
/// with, and the fingerprints that let an unchanged `<svg>` skip rule matching and serialization.
pub(crate) struct SvgRenderCache {
    doc_index: Option<SvgRuleIndex>,
    shadow_indices: HashMap<NodeId, SvgRuleIndex>,
    /// Bumped whenever stylesheets or shadow style engines change (invalidates `fingerprints`).
    rules_gen: u64,
    /// Per-inline-`<svg>` sync fingerprint cache so unchanged SVGs skip rule matching and serialization.
    fingerprints: HashMap<NodeId, SvgSyncFingerprint>,
}

impl Default for SvgRenderCache {
    fn default() -> Self {
        Self { doc_index: None, shadow_indices: HashMap::new(), rules_gen: 1, fingerprints: HashMap::new() }
    }
}

impl SvgRenderCache {
    /// Call when stylesheets or shadow style engines change.
    pub(crate) fn invalidate_rules(&mut self) {
        self.doc_index = None;
        self.shadow_indices.clear();
        self.rules_gen = self.rules_gen.wrapping_add(1);
    }
}

/// An external SVG document that `<use>` elements name (SVG 2 §5.6.3): the picture entry that
/// fetches it once for all of them, and its tree once it arrived.
pub(crate) struct UseDocument {
    picture: usize,
    tree: Option<UseTree>,
}

struct UseTree {
    arena: XmlArena,
    /// Element by `id`, the first in tree order as `getElementById`.
    ids: HashMap<String, usize>,
}

/// The URL without fragment and the element id that SVG `<use>` element `n` names in another
/// document. As in browsers, only a document of the page's origin is used, never a `data:` URL.
fn external_use_target(host: &WebHost, n: NodeId) -> Option<(String, String)> {
    let e = host.page.dom.element_data(n)?;
    if e.ns != Namespace::Svg || e.tag != "use" { return None; }
    let href = host.svg_href(n)?.trim();
    if href.is_empty() || href.starts_with('#') { return None; }
    let url = Url::parse_with_base(href, &host.page.base).ok()?;
    let id = url.fragment().filter(|id| !id.is_empty())?.to_owned();
    if url.eq_excluding_fragment(&host.page.url) || url.origin() != host.document_origin(host.page.doc) { return None; }
    Some((url.without_fragment(), id))
}

/// Requests the external documents that the `<use>` elements of `svg_node` name, one fetch per
/// URL for the whole page, and reads those that arrived.
fn request_use_documents(host: &mut WebHost, svg_node: NodeId) {
    let dom = &host.page.dom;
    let docs: Vec<String> = dom.descendants(svg_node).filter_map(|n| external_use_target(host, n)).map(|(doc, _)| doc).collect();
    for doc in docs {
        if !host.page.svg_use_docs.contains_key(&doc) {
            let Ok(url) = Url::parse(&doc) else { continue };
            let picture = host.request_image_with(host.page.doc, url, crate::session_ext::CorsSetting::NoCors, Default::default());
            host.page.svg_use_docs.insert(doc.clone(), UseDocument { picture, tree: None });
        }
        let pictures = &host.page.pictures;
        let Some(entry) = host.page.svg_use_docs.get_mut(&doc) else { continue };
        if entry.tree.is_some() { continue; }
        let Some(text) = pictures.svg_text.get(&entry.picture) else { continue };
        let arena = parse_xml_arena(text, MAX_XML_NODES);
        let mut ids = HashMap::new();
        for (i, node) in arena.nodes.iter().enumerate() {
            if let Some(id) = node.attr("id") { ids.entry(id.to_owned()).or_insert(i); }
        }
        entry.tree = Some(UseTree { arena, ids });
    }
}

/// Serializes again the inline SVGs whose `<use>` elements name the external document of
/// `picture`, now that it arrived. Unchanged SVGs keep their fingerprints and are skipped.
pub(crate) fn use_document_arrived(host: &mut WebHost, picture: usize) {
    if !host.page.svg_use_docs.values().any(|d| d.picture == picture) { return; }
    let svgs = host.page.inline_svg_nodes.clone();
    sync_inline_svgs_incremental(host, &svgs);
}

/// Copies the element that external `<use>` `el` names, and what it names in its own document,
/// into this source's definitions under fresh ids, and points `el` at the copy. The copy takes
/// `var()` values from `el`, which its instance inherits from (SVG 2 §5.6.2).
fn instantiate_external_use(ctx: &mut SvgWalkCtx<'_>, el: NodeId, custom: &CustomProperties) {
    let host = ctx.host;
    let Some((doc, id)) = external_use_target(host, el) else { return };
    let Some(tree) = host.page.svg_use_docs.get(&doc).and_then(|d| d.tree.as_ref()) else { return };
    let Some(&root) = tree.ids.get(&id) else { return };
    let prefix = format!("__mpu{}_{}_", ctx.svg_node.0, ctx.use_hrefs.len());
    let (mut queue, mut copied) = (vec![root], Vec::new());
    while let Some(top) = queue.pop() {
        let inside = |c: usize| std::iter::successors(Some(top), |&i| tree.arena.nodes[i].parent).any(|i| i == c);
        if copied.iter().any(|&c| inside(c)) { continue; }
        copied.push(top);
        let mut stack = vec![(top, false)];
        while let Some((i, close)) = stack.pop() {
            let node = &tree.arena.nodes[i];
            if close { ctx.use_defs.push_str("</"); ctx.use_defs.push_str(&node.tag); ctx.use_defs.push('>'); continue; }
            if !node.raw_markup.is_empty() { ctx.use_defs.push_str(&node.raw_markup); continue; }
            ctx.use_defs.push('<'); ctx.use_defs.push_str(&node.tag);
            for (name, value) in &node.attrs {
                let value = external_attr(tree, name, value, &prefix, custom, &mut ctx.used_vars, &mut queue);
                ctx.use_defs.push(' '); ctx.use_defs.push_str(name); ctx.use_defs.push_str("=\"");
                push_escaped(&mut ctx.use_defs, &value, true); ctx.use_defs.push('"');
            }
            ctx.use_defs.push('>');
            push_escaped(&mut ctx.use_defs, &node.text, false);
            stack.push((i, true));
            stack.extend(node.children.iter().rev().map(|&c| (c, false)));
        }
    }
    ctx.use_hrefs.insert(el, format!("#{prefix}{id}"));
}

/// An attribute of a copied external element: its id under `prefix`, its `var()`s resolved
/// with `custom`, and its local references (`#id`, `url(#id)`) to copies it queues.
fn external_attr(
    tree: &UseTree, name: &str, value: &str, prefix: &str, custom: &CustomProperties,
    used_vars: &mut HashSet<String>, queue: &mut Vec<usize>,
) -> String {
    if name == "id" { return format!("{prefix}{value}"); }
    let mut value = value.to_owned();
    if value.to_ascii_lowercase().contains("var(") {
        value = serialize(&resolve_var_tokens(&tokenize(&value), custom, used_vars, 0)).trim().to_owned();
    }
    let mut reference = |id: &str, out: &mut String| {
        if let Some(&i) = tree.ids.get(id) { queue.push(i); }
        out.push('#'); out.push_str(prefix); out.push_str(id);
    };
    if matches!(name, "href" | "xlink:href") {
        let Some(id) = value.trim().strip_prefix('#') else { return value };
        let mut out = String::new();
        reference(id, &mut out);
        return out;
    }
    let (mut out, mut rest) = (String::new(), value.as_str());
    while let Some(at) = rest.find("url(") {
        let (head, tail) = rest.split_at(at + 4);
        out.push_str(head);
        let quote = tail.chars().next().filter(|&c| c == '"' || c == '\'');
        let body = &tail[quote.map_or(0, char::len_utf8)..];
        let Some(id) = body.strip_prefix('#') else { rest = tail; continue };
        let end = id.find(|c: char| c == ')' || Some(c) == quote || c.is_whitespace()).unwrap_or(id.len());
        out.extend(quote);
        reference(&id[..end], &mut out);
        rest = &id[end..];
    }
    out.push_str(rest);
    out
}

fn fnv_start() -> u64 { 0xcbf2_9ce4_8422_2325 }
fn fnv_mix(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}
fn fnv_u64(h: &mut u64, v: u64) { fnv_mix(h, &v.to_le_bytes()); }

fn hash_media_active(media: &[bool]) -> u64 {
    let mut h = fnv_start();
    fnv_u64(&mut h, media.len() as u64);
    for &b in media { fnv_mix(&mut h, &[u8::from(b)]); }
    h
}

fn hash_tokens(tokens: &[Token]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for t in tokens {
        std::mem::discriminant(t).hash(&mut hasher);
        match t {
            Token::Ident(s) | Token::Function(s) | Token::AtKeyword(s)
            | Token::String(s) | Token::Url(s) => s.hash(&mut hasher),
            Token::Hash { value, .. } => value.hash(&mut hasher),
            Token::Delim(c) => c.hash(&mut hasher),
            Token::Number { value, .. } => value.to_bits().hash(&mut hasher),
            Token::Percentage(n) => n.to_bits().hash(&mut hasher),
            Token::Dimension { value, unit, .. } => { value.to_bits().hash(&mut hasher); unit.hash(&mut hasher); }
            _ => {}
        }
    }
    hasher.finish()
}

fn hash_custom_var(props: &CustomProperties, name: &str) -> u64 {
    match props.get(name) {
        Some(tokens) => hash_tokens(tokens) | 1,
        None => 0,
    }
}

fn hash_element_attrs(h: &mut u64, data: &makepad_web_dom::ElementData) {
    fnv_mix(h, data.tag.as_bytes());
    fnv_mix(h, &[0xff]);
    fnv_u64(h, u64::from(data.pseudo.0));
    fnv_u64(h, data.attrs.len() as u64);
    for a in &data.attrs {
        fnv_u64(h, a.ns as u8 as u64);
        fnv_mix(h, a.name.as_bytes());
        fnv_mix(h, &[0xfe]);
        fnv_mix(h, a.value.as_bytes());
        fnv_mix(h, &[0xff]);
    }
}

fn ancestor_fingerprint(dom: &Dom, svg_node: NodeId) -> u64 {
    let mut h = fnv_start();
    for anc in dom.ancestors(svg_node) {
        if let Some(data) = dom.element_data(anc) {
            hash_element_attrs(&mut h, data);
        }
    }
    h
}

/// Only the renderer-facing source uses a handle. The DOM keeps its original
/// href, and image selection, CORS and decoding remain with the page loader.
fn svg_image_state(host: &WebHost, node: NodeId) -> Option<(usize, crate::tree_build::ImageState)> {
    let pictures = &host.page.pictures;
    let index = *pictures.images.get(&node)?;
    Some((index, *pictures.states.get(index)?))
}

fn subtree_fingerprint(host: &WebHost, svg_node: NodeId) -> u64 {
    let dom = &host.page.dom;
    let mut h = fnv_start();
    let mut stack = vec![svg_node];
    while let Some(n) = stack.pop() {
        let Some(nd) = dom.node(n) else { continue };
        match &nd.data {
            NodeData::Element(data) => {
                fnv_mix(&mut h, &[1]);
                hash_element_attrs(&mut h, data);
                if crate::media_js::is_svg_image_element(data) {
                    let generation = match svg_image_state(host, n) {
                        Some((_, crate::tree_build::ImageState::Raster { handle, .. })) => handle.0,
                        Some((_, crate::tree_build::ImageState::Svg { handle, .. })) => handle.0,
                        _ => 0,
                    };
                    fnv_u64(&mut h, generation);
                }
                if let Some((doc, _)) = external_use_target(host, n) {
                    let state = host.page.svg_use_docs.get(&doc).map_or(0, |d| ((d.picture as u64) << 1) | u64::from(d.tree.is_some()));
                    fnv_u64(&mut h, state);
                }
                if let Some(ns_attrs) = host.attrs.ns_attrs.get(&n) {
                    fnv_u64(&mut h, ns_attrs.len() as u64);
                    for a in ns_attrs {
                        if let Some(p) = &a.prefix {
                            fnv_mix(&mut h, p.as_bytes());
                            fnv_mix(&mut h, b":");
                        }
                        fnv_mix(&mut h, a.local_name.as_bytes());
                        fnv_mix(&mut h, &[0xfe]);
                        fnv_mix(&mut h, a.value.as_bytes());
                        fnv_mix(&mut h, &[0xff]);
                    }
                }
                stack.extend(dom.children_rev(n));
            }
            NodeData::Text(t) => {
                fnv_mix(&mut h, &[2]);
                fnv_mix(&mut h, t.as_bytes());
                fnv_mix(&mut h, &[0xff]);
            }
            NodeData::Comment(c) => {
                fnv_mix(&mut h, &[3]);
                fnv_mix(&mut h, c.as_bytes());
                fnv_mix(&mut h, &[0xff]);
            }
            _ => {}
        }
    }
    h
}

fn svg_dom_has_referable_defs(dom: &Dom, svg_node: NodeId) -> bool {
    dom.descendants(svg_node).any(|n| {
        dom.element_data(n).is_some_and(|e| {
            e.tag.eq_ignore_ascii_case("filter")
                || e.tag.eq_ignore_ascii_case("clippath")
                || e.tag.eq_ignore_ascii_case("mask")
        })
    })
}

fn svg_dom_has_foreign_object(dom: &Dom, svg_node: NodeId) -> bool {
    dom.descendants(svg_node)
        .any(|n| dom.element_data(n).is_some_and(|e| e.tag.eq_ignore_ascii_case("foreignobject")))
}

fn svg_is_active(host: &WebHost, svg_node: NodeId) -> bool {
    host.styles.elements.get(&svg_node).is_some_and(|s| s.box_style.display != Display::None)
        || svg_dom_has_referable_defs(&host.page.dom, svg_node)
}

fn is_svg_tag(tag: &str) -> bool {
    if tag.len() >= 3 && tag.as_bytes()[..2].eq_ignore_ascii_case(b"fe") {
        return true;
    }
    let lower = if tag.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(tag.to_ascii_lowercase())
    } else {
        Cow::Borrowed(tag)
    };
    matches!(
        lower.as_ref(),
        "svg" | "g" | "defs" | "symbol" | "use" | "switch"
            | "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon"
            | "text" | "tspan" | "textpath" | "tref" | "image" | "a"
            | "style" | "title" | "desc" | "metadata" | "script" | "view"
            | "marker" | "mask" | "clippath" | "pattern"
            | "lineargradient" | "radialgradient" | "stop" | "filter" | "foreignobject"
            | "set" | "animate" | "animatemotion" | "animatetransform" | "mpath" | "discard"
            | "cursor" | "solidcolor" | "hatch" | "hatchpath" | "mesh" | "meshgradient" | "meshpatch" | "meshrow"
    )
}

fn selector_can_match_svg(sel: &ComplexSelector) -> bool {
    !sel.compounds[0].simples.iter().any(|s| matches!(s, SimpleSelector::Type(_, t) if !is_svg_tag(t)))
}

fn selector_uses_sibling_or_has(sel: &ComplexSelector) -> bool {
    fn simple_nonlocal(s: &SimpleSelector) -> bool {
        let (SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p)) = s else { return false };
        match p {
            PseudoClass::Has(_)
            | PseudoClass::FirstChild | PseudoClass::LastChild | PseudoClass::OnlyChild
            | PseudoClass::FirstOfType | PseudoClass::LastOfType | PseudoClass::OnlyOfType
            | PseudoClass::NthChild { .. } | PseudoClass::NthLastChild { .. }
            | PseudoClass::NthOfType { .. } | PseudoClass::NthLastOfType { .. }
            | PseudoClass::Empty => true,
            PseudoClass::Is(l) | PseudoClass::Where(l) | PseudoClass::Not(l) => {
                l.selectors.iter().any(selector_uses_sibling_or_has)
            }
            _ => false,
        }
    }
    sel.compounds.iter().enumerate().any(|(i, c)| {
        (i + 1 < sel.compounds.len() && matches!(c.combinator, Combinator::NextSibling | Combinator::SubsequentSibling))
            || c.simples.iter().any(simple_nonlocal)
    })
}

fn is_svg_forwarded_prop(name: &str) -> bool {
    name.starts_with("--")
        || matches!(
            name,
            "color" | "display" | "visibility" | "opacity" | "overflow" | "overflow-x" | "overflow-y"
                | "fill" | "fill-opacity" | "fill-rule" | "clip-rule"
                | "stroke" | "stroke-width" | "stroke-opacity" | "stroke-linecap" | "stroke-linejoin"
                | "stroke-miterlimit" | "stroke-dasharray" | "stroke-dashoffset" | "vector-effect"
                | "paint-order" | "shape-rendering" | "image-rendering" | "text-rendering"
                | "color-interpolation" | "color-interpolation-filters"
                | "stop-color" | "stop-opacity" | "flood-color" | "flood-opacity" | "lighting-color"
                | "clip-path" | "mask" | "mask-type" | "mask-image" | "mask-mode" | "mask-repeat" | "mask-position"
                | "mask-position-x" | "mask-position-y" | "mask-size" | "mask-origin" | "mask-clip" | "mask-composite"
                | "filter" | "backdrop-filter"
                | "mix-blend-mode" | "isolation"
                | "transform" | "transform-origin" | "transform-box" | "translate" | "rotate" | "scale"
                | "perspective" | "perspective-origin"
                | "font" | "font-family" | "font-size" | "font-weight" | "font-style" | "font-variant"
                | "font-stretch" | "text-anchor" | "dominant-baseline" | "alignment-baseline"
                | "baseline-shift" | "letter-spacing" | "word-spacing" | "text-decoration"
                | "direction" | "unicode-bidi" | "writing-mode" | "white-space"
                | "marker" | "marker-start" | "marker-mid" | "marker-end"
                | "d" | "x" | "y" | "cx" | "cy" | "r" | "rx" | "ry" | "width" | "height"
                | "data-shader-id" | "all"
        )
}

fn is_root_svg_prop(name: &str) -> bool {
    matches!(
        name,
        "color" | "visibility" | "overflow" | "overflow-x" | "overflow-y"
            | "fill" | "fill-opacity" | "fill-rule" | "clip-rule"
            | "stroke" | "stroke-width" | "stroke-opacity" | "stroke-linecap"
            | "stroke-linejoin" | "stroke-miterlimit" | "stroke-dasharray" | "stroke-dashoffset"
            | "paint-order" | "text-anchor" | "dominant-baseline"
            | "marker-start" | "marker-mid" | "marker-end"
    )
}

#[derive(Clone, Copy)]
enum RuleOrigin { DocNode(NodeId), Adopted, AlwaysBefore }

struct ScopeCond { start: Option<SelectorList>, end: Option<SelectorList> }

struct FlatRule {
    selector: ComplexSelector,
    decls: Arc<[Declaration]>,
    layer_name: Option<String>,
    layer_rank: usize,
    order: usize,
    origin: RuleOrigin,
    scopes: Vec<usize>,
    media_chain: Option<usize>,
    ancestor_bloom: AncestorBloom,
}

/// Cached, subject-bucketed & ancestor-bloom-filtered rule index for inline `<svg>` style forwarding.
/// Viewport media queries are evaluated lazily at sync time so the index survives viewport resizes
/// and only rebuilds when stylesheets change.
pub(crate) struct SvgRuleIndex {
    includes_html: bool,
    has_sibling_or_has: bool,
    rules: Vec<FlatRule>,
    scopes: Vec<ScopeCond>,
    layer_order: Vec<String>,
    media_chains: Vec<Vec<MediaQueryList>>,
    anon_counter: usize,
    by_id: HashMap<CompactStr, Vec<usize>>,
    by_class: HashMap<CompactStr, Vec<usize>>,
    by_tag: HashMap<CompactStr, Vec<usize>>,
    by_attr_tag: HashMap<CompactStr, Vec<(CompactStr, usize)>>,
    by_attr_any_map: HashMap<CompactStr, Vec<usize>>,
    root: Vec<usize>,
    universal: Vec<usize>,
}

impl SvgRuleIndex {
    fn new(includes_html: bool) -> Self {
        Self {
            includes_html,
            has_sibling_or_has: false,
            rules: Vec::new(),
            scopes: Vec::new(),
            layer_order: Vec::new(),
            media_chains: Vec::new(),
            anon_counter: 0,
            by_id: HashMap::new(),
            by_class: HashMap::new(),
            by_tag: HashMap::new(),
            by_attr_tag: HashMap::new(),
            by_attr_any_map: HashMap::new(),
            root: Vec::new(),
            universal: Vec::new(),
        }
    }

    fn record_layer(&mut self, name: &str) {
        if !self.layer_order.iter().any(|l| l == name) { self.layer_order.push(name.to_owned()); }
    }

    fn finalize(&mut self) {
        let ranks: HashMap<&str, usize> = self.layer_order.iter().enumerate().map(|(i, s)| (s.as_str(), i)).collect();
        for rule in &mut self.rules {
            rule.layer_rank = rule.layer_name.as_deref().and_then(|n| ranks.get(n).copied()).unwrap_or(usize::MAX);
        }
        let mut keys = Vec::new();
        for (idx, rule) in self.rules.iter().enumerate() {
            keys.clear();
            let subject = &rule.selector.compounds[0].simples;
            if !extract_subject_keys(subject, &mut keys) {
                self.universal.push(idx);
                continue;
            }
            for key in keys.drain(..) {
                match key {
                    SubjectKey::Id(id) => self.by_id.entry(id.to_ascii_lowercase().into()).or_default().push(idx),
                    SubjectKey::Class(cls) => self.by_class.entry(cls.to_ascii_lowercase().into()).or_default().push(idx),
                    SubjectKey::Attr(attr, Some(tag)) => self.by_attr_tag.entry(tag).or_default().push((attr, idx)),
                    SubjectKey::Attr(attr, None) => self.by_attr_any_map.entry(attr).or_default().push(idx),
                    SubjectKey::Tag(tag) => self.by_tag.entry(tag).or_default().push(idx),
                    SubjectKey::Root => self.root.push(idx),
                }
            }
        }
    }

    fn eval_media(&self, vp: &ViewportCtx) -> Vec<bool> {
        self.media_chains.iter().map(|chain| chain.iter().all(|q| q.matches(vp))).collect()
    }

    fn candidates_for(&self, scoped: DomElement<'_>, data: &makepad_web_dom::ElementData, out: &mut Vec<usize>) {
        out.clear();
        if !self.by_id.is_empty() {
            if let Some(id) = data.id() {
                let key = if id.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(id.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(id)
                };
                if let Some(indices) = self.by_id.get(key.as_ref()) {
                    out.extend_from_slice(indices);
                }
            }
        }
        if !self.by_class.is_empty() {
            for cls in &data.classes {
                let key = if cls.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(cls.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(cls.as_str())
                };
                if let Some(indices) = self.by_class.get(key.as_ref()) {
                    out.extend_from_slice(indices);
                }
            }
        }
        let tag = if data.tag.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(data.tag.to_ascii_lowercase())
        } else {
            Cow::Borrowed(data.tag.as_str())
        };
        if let Some(indices) = self.by_tag.get(tag.as_ref()) {
            out.extend_from_slice(indices);
        }
        if let Some(tagged) = self.by_attr_tag.get(tag.as_ref()) {
            for group in tagged.chunk_by(|a, b| a.0 == b.0) {
                if scoped.attr_any_ns(&group[0].0).is_some() {
                    for &(_, idx) in group { out.push(idx); }
                }
            }
        }
        if !self.by_attr_any_map.is_empty() {
            for attr in &data.attrs {
                let name = if attr.name.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(attr.name.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(attr.name.as_str())
                };
                if let Some(indices) = self.by_attr_any_map.get(name.as_ref()) {
                    out.extend_from_slice(indices);
                }
            }
        }
        if !self.root.is_empty() && scoped.is_root() {
            out.extend_from_slice(&self.root);
        }
        if !self.universal.is_empty() {
            out.extend_from_slice(&self.universal);
        }
        // Sort by original rule order (rule.order == index) and deduplicate before resolving
        // custom properties (`var()`) so declaration order matches linear scanning exactly.
        out.sort_unstable();
        out.dedup();
    }

    fn intern_media(&mut self, stack: &[MediaQueryList]) -> Option<usize> {
        if stack.is_empty() {
            return None;
        }
        let idx = self.media_chains.len();
        self.media_chains.push(stack.to_vec());
        Some(idx)
    }

    fn collect(
        &mut self,
        rules: &[CssRule],
        layer_prefix: Option<&str>,
        scopes: &mut Vec<usize>,
        media_stack: &mut Vec<MediaQueryList>,
        media_chain: Option<usize>,
        origin: RuleOrigin,
    ) {
        for rule in rules {
            match rule {
                CssRule::Style(st) if !st.declarations.is_empty() => {
                    let decls: Arc<[Declaration]> = if self.includes_html {
                        Arc::from(st.declarations.as_slice())
                    } else {
                        let filtered: Vec<Declaration> = st.declarations.iter()
                            .filter(|d| is_svg_forwarded_prop(&d.name))
                            .cloned()
                            .collect();
                        if filtered.is_empty() { continue; }
                        Arc::from(filtered)
                    };
                    for sel in &st.selectors.selectors {
                        if sel.pseudo_element.is_some() || sel.slotted.is_some() { continue; }
                        if !self.includes_html && !selector_can_match_svg(sel) { continue; }
                        self.has_sibling_or_has |= !scopes.is_empty() || selector_uses_sibling_or_has(sel);
                        let order = self.rules.len();
                        let ancestor_bloom = AncestorBloom::for_selector(sel);
                        self.rules.push(FlatRule {
                            selector: sel.clone(),
                            decls: Arc::clone(&decls),
                            layer_name: layer_prefix.map(str::to_owned),
                            layer_rank: usize::MAX,
                            order,
                            origin,
                            scopes: scopes.clone(),
                            media_chain,
                            ancestor_bloom,
                        });
                    }
                }
                CssRule::Media(m) => {
                    media_stack.push(m.query.clone());
                    let next_media = self.intern_media(media_stack);
                    self.collect(&m.rules, layer_prefix, scopes, media_stack, next_media, origin);
                    media_stack.pop();
                }
                CssRule::Supports(s) if s.supported => {
                    self.collect(&s.rules, layer_prefix, scopes, media_stack, media_chain, origin);
                }
                CssRule::LayerStatement(ls) => {
                    for segs in &ls.names {
                        if let Some(full) = join_layer(layer_prefix, segs) { self.record_layer(&full); }
                    }
                }
                CssRule::LayerBlock(lb) => {
                    let next_layer = if lb.name.is_empty() {
                        self.anon_counter += 1;
                        let anon = format!("__anon_{}", self.anon_counter);
                        layer_prefix.map_or(anon.clone(), |p| format!("{p}.{anon}"))
                    } else { join_layer(layer_prefix, &lb.name).unwrap_or_default() };
                    self.record_layer(&next_layer);
                    self.collect(&lb.rules, Some(&next_layer), scopes, media_stack, media_chain, origin);
                }
                CssRule::Scope(sc) => {
                    let idx = self.scopes.len();
                    self.scopes.push(ScopeCond { start: sc.start.clone(), end: sc.end.clone() });
                    scopes.push(idx);
                    self.collect(&sc.rules, layer_prefix, scopes, media_stack, media_chain, origin);
                    scopes.pop();
                }
                _ => {}
            }
        }
    }
}

fn join_layer(prefix: Option<&str>, segs: &[String]) -> Option<String> {
    if segs.is_empty() { return None; }
    let joined = segs.join(".");
    Some(prefix.map_or(joined.clone(), |p| format!("{p}.{joined}")))
}

fn matches_scopes(index: &SvgRuleIndex, scope_ids: &[usize], el: DomElement<'_>) -> bool {
    for &sid in scope_ids {
        let sc = &index.scopes[sid];
        let (mut cur, mut found) = (Some(el), false);
        while let Some(cand) = cur {
            if sc.start.as_ref().is_none_or(|s| s.matches(cand)) { found = true; break; }
            if sc.end.as_ref().is_some_and(|e| e.matches(cand)) { return false; }
            cur = cand.parent_element();
        }
        if !found { return false; }
    }
    true
}

fn collect_doc_sheets<'a>(sheets: &'a Sheets, out: &mut Vec<(&'a Stylesheet, Option<&'a MediaQueryList>, RuleOrigin)>) {
    fn visit<'a>(
        sheets: &'a Sheets,
        idx: usize,
        origin: RuleOrigin,
        out: &mut Vec<(&'a Stylesheet, Option<&'a MediaQueryList>, RuleOrigin)>,
    ) {
        let slot = &sheets.slots[idx];
        let media = slot.media.as_ref();
        for &child in &slot.imports { visit(sheets, child, origin, out); }
        if let Some(sheet) = &slot.sheet { out.push((sheet, media, origin)); }
    }
    for &root in &sheets.roots {
        let origin = sheets.slots[root].origin.map_or(RuleOrigin::AlwaysBefore, RuleOrigin::DocNode);
        visit(sheets, root, origin, out);
    }
}

fn build_doc_svg_index(host: &WebHost, includes_html: bool) -> SvgRuleIndex {
    let mut index = SvgRuleIndex::new(includes_html);
    let mut sheets = Vec::new();
    collect_doc_sheets(&host.page.sheets, &mut sheets);
    for &(_, id) in &host.shadow.document_adopted {
        if let Some(sheet) = host.shadow.active_sheet(id) {
            sheets.push((&sheet.parsed, None, RuleOrigin::Adopted));
        }
    }
    let (mut scopes, mut media_stack) = (Vec::new(), Vec::new());
    for (sheet, slot_media, origin) in sheets {
        let media_chain = if let Some(q) = slot_media {
            media_stack.push(q.clone());
            index.intern_media(&media_stack)
        } else {
            None
        };
        index.collect(&sheet.rules, None, &mut scopes, &mut media_stack, media_chain, origin);
        if slot_media.is_some() {
            media_stack.pop();
        }
    }
    index.finalize();
    index
}

fn build_shadow_svg_index(host: &WebHost, root: NodeId, includes_html: bool) -> SvgRuleIndex {
    let mut index = SvgRuleIndex::new(includes_html);
    let owned: Vec<Stylesheet> = host.shadow.style_texts(root).iter().map(|css| parse_stylesheet(css)).collect();
    let (mut scopes, mut media_stack) = (Vec::new(), Vec::new());
    for sheet in &owned {
        index.collect(&sheet.rules, None, &mut scopes, &mut media_stack, None, RuleOrigin::AlwaysBefore);
    }
    if let Some(adopted) = host.shadow.shadow_adopted.get(&root) {
        for &(_, id) in adopted {
            if let Some(sheet) = host.shadow.active_sheet(id) {
                index.collect(&sheet.parsed.rules, None, &mut scopes, &mut media_stack, None, RuleOrigin::Adopted);
            }
        }
    }
    index.finalize();
    index
}

fn resolve_var_tokens(
    tokens: &[Token],
    props: &CustomProperties,
    used_vars: &mut HashSet<String>,
    depth: u8,
) -> Vec<Token> {
    if depth >= 8 || !tokens.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("var"))) {
        return tokens.to_vec();
    }
    let (mut out, mut i) = (Vec::with_capacity(tokens.len()), 0);
    while i < tokens.len() {
        if let Token::Function(name) = &tokens[i] {
            if name.eq_ignore_ascii_case("var") {
                let end = block_end(tokens, i);
                let inner = &tokens[i + 1..end];
                let mut pos = 0;
                while pos < inner.len() && inner[pos] == Token::Whitespace { pos += 1; }
                if let Some(Token::Ident(var_name)) = inner.get(pos) {
                    if var_name.starts_with("--") {
                        used_vars.insert(var_name.to_string());
                        let fb = inner[pos + 1..].iter().position(|t| *t == Token::Comma).map(|c| &inner[pos + 2 + c..]);
                        if let Some(val) = props.get(var_name) { out.extend(resolve_var_tokens(val, props, used_vars, depth + 1)); }
                        else if let Some(fb) = fb { out.extend(resolve_var_tokens(fb, props, used_vars, depth + 1)); }
                        i = (end + 1).min(tokens.len());
                        continue;
                    }
                }
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

struct MatchedDecl {
    important: bool, layer_rank: usize, spec: Specificity, rule_order: usize,
    decl_order: usize, after_svg: bool, name: String, value: String,
}

struct ElemStylePatch {
    synth_class: Option<String>,
    animated_decls: Vec<(String, String)>,
    important_decls: Vec<(String, String)>,
}

fn remove_disconnected_svgs(host: &mut WebHost) -> bool {
    if host.page.pictures.svgs.is_empty() && host.page.svg_sources.is_empty() { return false; }
    let live: HashSet<NodeId> = host.page.inline_svg_nodes.iter().copied().collect();
    let mut removed = Vec::new();
    host.page.pictures.svgs.retain(|n, (handle, _)| if live.contains(n) { true } else { removed.push(*handle); false });
    host.page.svg_sources.retain(|n, _| live.contains(n));
    host.paint_cache.svg.fingerprints.retain(|n, _| live.contains(n));
    removed.sort_unstable_by_key(|h| h.0);
    for &handle in &removed { host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle })); }
    !removed.is_empty()
}

/// Synchronizes every connected inline `<svg>` element's `PutSvg` payload, reusing its
/// stable `SvgHandle` on updates and emitting `ResourceOp::RemoveSvg` on disconnect.
pub(crate) fn sync_inline_svgs(host: &mut WebHost) {
    crate::tree_build::carousel::restyle_carousels(host);
    crate::tree_build::carousel::request_list_style_images(host);
    let removed = remove_disconnected_svgs(host);
    let nodes = host.page.inline_svg_nodes.clone();
    let (changed, defs) = sync_svg_node_list(host, &nodes);
    sync_doc_defs(host, defs);
    if changed || removed { (host.dirty.layout, host.dirty.paint) = (true, true); }
}

/// Synchronizes only SVGs touched by a local structural restyle and reclaims
/// disconnected handles. Motion paths and shared definitions can affect layout.
pub(crate) fn sync_inline_svgs_incremental(host: &mut WebHost, svgs: &[NodeId]) {
    if host.frame_view.is_some() { return; }
    let published = host.events_out.len();
    remove_disconnected_svgs(host);
    let mut to_sync: Vec<NodeId> = svgs.to_vec();
    for &n in &host.page.inline_svg_nodes {
        if !host.page.svg_sources.contains_key(&n) && svg_is_active(host, n) && !to_sync.contains(&n) {
            to_sync.push(n);
        }
    }
    let (changed, defs) = sync_svg_node_list(host, &to_sync);
    sync_doc_defs(host, defs);
    crate::page::fe_image::publish_fe_images(host, published);
    if changed {
        host.dirty.paint = true;
        host.dirty.layout |= host.page.pictures.motion_shapes.get();
        // An SVG descendant's bounds can move without changing its outer CSS box.
        host.resize_pending |= !host.resize_observers.is_empty();
        host.intersection_pending |= !host.intersection_observers.is_empty();
    }
}

/// True when an inline `<svg>` holds a resource that an HTML element can name with `url(#id)`.
fn has_referable_defs(source: &str) -> bool {
    let b = source.as_bytes();
    ["<filter", "<clippath", "<mask"].iter().any(|tag| b.windows(tag.len()).any(|w| w.eq_ignore_ascii_case(tag.as_bytes())))
}

/// Publishes the document's `<defs>` picture (`SvgHandle::DOC_DEFS`): the inline SVGs that hold
/// filters, clip paths or masks, in one document, so `filter`, `clip-path` and `mask` on HTML
/// boxes resolve `url(#id)` in it. The SVG parser keeps the last of two equal ids, so the
/// sources go in reverse tree order and the first in the document wins, as `getElementById`.
/// Runs only when such a source changed. Cost: one concatenation and one parse of those SVGs.
fn sync_doc_defs(host: &mut WebHost, changed: bool) {
    // Source updates flag any gained, lost or edited definitions. For moves
    // and disconnects, check the published order without rescanning SVG text.
    if !changed {
        let mut nodes = host.page.inline_svg_nodes.iter();
        if host.paint_cache.doc_defs_order.iter().all(|n| nodes.any(|item| item == n)) {
            return;
        }
    }
    let mut source = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">");
    let mut order = Vec::new();
    for &node in host.page.inline_svg_nodes.iter().rev() {
        if let Some(s) = host.page.svg_sources.get(&node).filter(|s| has_referable_defs(s)) {
            source.push_str(s);
            order.push(node);
        }
    }
    order.reverse();
    let any = !order.is_empty();
    host.paint_cache.doc_defs_order = order;
    source.push_str("</svg>");
    let handle = SvgHandle::DOC_DEFS;
    host.events_out.push(RuntimeEvent::Resource(if any { ResourceOp::PutSvg { handle, source } } else { ResourceOp::RemoveSvg { handle } }));
    (host.dirty.layout, host.dirty.paint) = (true, true);
}

/// Fast-path inline SVG sync for animation ticks: skips SVGs whose subtrees have no
/// currently or previously animated nodes (including propagated `color`/`font-size`/`--*`).
pub(crate) fn sync_inline_svgs_for_animations(host: &mut WebHost, prev_animated: &HashSet<NodeId>) {
    let cur = &host.animations.animated_nodes;
    if cur.is_empty() && prev_animated.is_empty() { return; }
    let dom = &host.page.dom;
    let affected: Vec<NodeId> = host.page.inline_svg_nodes.iter().copied().filter(|&svg_node| {
        std::iter::once(svg_node).chain(dom.descendants(svg_node)).any(|n| cur.contains(&n) || prev_animated.contains(&n))
    }).collect();
    if affected.is_empty() { return; }
    let (changed, defs) = sync_svg_node_list(host, &affected);
    if defs { sync_doc_defs(host, true); }
    if changed { (host.dirty.layout, host.dirty.paint) = (true, true); }
}

/// Returns whether any source changed, and whether a changed one held referable `<defs>`.
fn sync_svg_node_list(host: &mut WebHost, targets: &[NodeId]) -> (bool, bool) {
    if targets.is_empty() { return (false, false); }
    let (mut updated, mut defs) = (false, false);
    let vp = host.media_ctx();
    let (mut doc_targets, mut shadow_groups): (Vec<NodeId>, HashMap<NodeId, Vec<NodeId>>) = (Vec::new(), HashMap::new());
    for &svg_node in targets {
        if !svg_is_active(host, svg_node) {
            if let Some((old_handle, _)) = host.page.pictures.svgs.remove(&svg_node) {
                host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle: old_handle }));
                updated = true;
            }
            if let Some(old_src) = host.page.svg_sources.remove(&svg_node) {
                defs |= has_referable_defs(&old_src);
                updated = true;
            }
            host.paint_cache.svg.fingerprints.remove(&svg_node);
            continue;
        }
        request_use_documents(host, svg_node);
        let root = host.page.dom.subtree_root(svg_node);
        if host.page.dom.shadow_host(root).is_some() { shadow_groups.entry(root).or_default().push(svg_node); }
        else { doc_targets.push(svg_node); }
    }
    if doc_targets.is_empty() && shadow_groups.is_empty() {
        return (updated, defs);
    }
    let mut built: Vec<(NodeId, String, Option<SvgSyncFingerprint>)> = Vec::new();
    let mut candidates = Vec::new();
    let dom_gen = host.page.dom.generation();
    if !doc_targets.is_empty() {
        let needs_html = doc_targets.iter().any(|&n| svg_dom_has_foreign_object(&host.page.dom, n));
        if host.paint_cache.svg.doc_index.as_ref().is_none_or(|idx| needs_html && !idx.includes_html) {
            if needs_html && host.paint_cache.svg.doc_index.is_some() {
                host.paint_cache.svg.rules_gen = host.paint_cache.svg.rules_gen.wrapping_add(1);
            }
            host.paint_cache.svg.doc_index = Some(build_doc_svg_index(host, needs_html));
        }
        let rules_gen = host.paint_cache.svg.rules_gen;
        let index = host.paint_cache.svg.doc_index.as_ref().expect("doc svg index built");
        let media_active = index.eval_media(&vp);
        let media_hash = hash_media_active(&media_active);
        for svg_node in doc_targets {
            if let Some((src, fp)) = maybe_build_inline_svg(
                host, svg_node, index, &media_active, rules_gen, media_hash, dom_gen, &mut candidates,
            ) {
                built.push((svg_node, src, fp));
            }
        }
    }
    for (root, group) in shadow_groups {
        let needs_html = group.iter().any(|&n| svg_dom_has_foreign_object(&host.page.dom, n));
        if host.paint_cache.svg.shadow_indices.get(&root).is_none_or(|idx| needs_html && !idx.includes_html) {
            if needs_html && host.paint_cache.svg.shadow_indices.contains_key(&root) {
                host.paint_cache.svg.rules_gen = host.paint_cache.svg.rules_gen.wrapping_add(1);
            }
            let built_idx = build_shadow_svg_index(host, root, needs_html);
            host.paint_cache.svg.shadow_indices.insert(root, built_idx);
        }
        let rules_gen = host.paint_cache.svg.rules_gen;
        let index = host.paint_cache.svg.shadow_indices.get(&root).expect("shadow svg index built");
        let media_active = index.eval_media(&vp);
        let media_hash = hash_media_active(&media_active);
        for svg_node in group {
            if let Some((src, fp)) = maybe_build_inline_svg(
                host, svg_node, index, &media_active, rules_gen, media_hash, dom_gen, &mut candidates,
            ) {
                built.push((svg_node, src, fp));
            }
        }
    }
    for (svg_node, source, fp) in built {
        if let Some(fp) = fp {
            host.paint_cache.svg.fingerprints.insert(svg_node, fp);
        } else {
            host.paint_cache.svg.fingerprints.remove(&svg_node);
        }
        let old = host.page.svg_sources.get(&svg_node);
        if old != Some(&source) {
            defs |= has_referable_defs(&source) || old.is_some_and(|s| has_referable_defs(s));
            if let Ok((w, h)) = measure_inline_svg(&source) {
                let handle = match host.page.pictures.svgs.get(&svg_node) {
                    Some(&(existing, _)) => existing,
                    None => { host.next_id += 1; SvgHandle(INLINE_SVG_HANDLE_BIT | host.next_id) }
                };
                host.events_out.push(RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source: source.clone() }));
                host.page.pictures.svgs.insert(svg_node, (handle, Size::new(w, h)));
            } else if let Some((old_handle, _)) = host.page.pictures.svgs.remove(&svg_node) {
                host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle: old_handle }));
            }
            host.page.svg_sources.insert(svg_node, source);
            updated = true;
        }
    }
    (updated, defs)
}

#[allow(clippy::too_many_arguments)]
fn maybe_build_inline_svg(
    host: &WebHost,
    svg_node: NodeId,
    index: &SvgRuleIndex,
    media_active: &[bool],
    rules_gen: u64,
    media_hash: u64,
    dom_gen: u64,
    candidates: &mut Vec<usize>,
) -> Option<(String, Option<SvgSyncFingerprint>)> {
    let dom = &host.page.dom;
    let animated = !host.animations.animated_nodes.is_empty()
        && std::iter::once(svg_node)
            .chain(dom.descendants(svg_node))
            .any(|n| host.animations.animated_nodes.contains(&n));
    let inherited_color = host.styles.elements.get(&svg_node)
        .map(|s| s.inherited.color)
        .filter(|c| *c != makepad_web_types::Color::BLACK);
    let mut inherited_svg_props: Vec<(&'static str, String)> = host.styles.elements.get(&svg_node)
        .and_then(|s| s.inherited.ext.as_ref())
        .map(|ext| ext.extra_props.iter()
            .filter(|(id, _)| is_root_svg_prop(id.name()))
            .map(|(id, val)| (id.name(), val.clone()))
            .collect())
        .unwrap_or_default();
    if let Some(vis) = host.styles.elements.get(&svg_node).and_then(|s| match s.inherited.visibility {
        Visibility::Hidden => Some("hidden"),
        Visibility::Collapse => Some("collapse"),
        Visibility::Visible => None,
    }) {
        inherited_svg_props.push(("visibility", vis.to_owned()));
    }
    let mut inherited_svg_hash = fnv_start();
    for (name, val) in &inherited_svg_props {
        fnv_mix(&mut inherited_svg_hash, name.as_bytes());
        fnv_mix(&mut inherited_svg_hash, &[0xfe]);
        fnv_mix(&mut inherited_svg_hash, val.as_bytes());
        fnv_mix(&mut inherited_svg_hash, &[0xff]);
    }
    let base_custom = host.styles.elements.get(&svg_node)
        .map(|s| Arc::clone(&s.custom_properties))
        .unwrap_or_else(|| Arc::new(CustomProperties::default()));
    let ancestor_fp = ancestor_fingerprint(dom, svg_node);
    let subtree_fp = subtree_fingerprint(host, svg_node);
    if !animated && host.page.svg_sources.contains_key(&svg_node) {
        if let Some(prev) = host.paint_cache.svg.fingerprints.get(&svg_node) {
            if prev.rules_gen == rules_gen
                && prev.media_hash == media_hash
                && (!index.has_sibling_or_has || prev.dom_gen == dom_gen)
                && prev.inherited_color == inherited_color
                && prev.inherited_svg_hash == inherited_svg_hash
                && prev.ancestor_fp == ancestor_fp
                && prev.subtree_fp == subtree_fp
                && prev.used_vars.iter().all(|(name, h)| hash_custom_var(&base_custom, name) == *h)
            {
                return None;
            }
        }
    }
    let (source, used_var_names) = build_inline_svg_source_with_index(
        host, svg_node, index, media_active, inherited_color, inherited_svg_props, &base_custom, candidates,
    );
    let fp = (!animated).then(|| {
        let used_vars = used_var_names.into_iter()
            .map(|name| {
                let h = hash_custom_var(&base_custom, &name);
                (name, h)
            })
            .collect();
        SvgSyncFingerprint {
            rules_gen,
            media_hash,
            dom_gen,
            inherited_color,
            inherited_svg_hash,
            ancestor_fp,
            subtree_fp,
            used_vars,
        }
    });
    Some((source, fp))
}

struct SvgWalkCtx<'a> {
    host: &'a WebHost,
    svg_node: NodeId,
    index: &'a SvgRuleIndex,
    media_active: &'a [bool],
    inherited_color: Option<makepad_web_types::Color>,
    inherited_svg_props: Vec<(&'static str, String)>,
    patches: HashMap<NodeId, ElemStylePatch>,
    before_css: String,
    after_css: String,
    synth_idx: usize,
    origin_after: HashMap<NodeId, bool>,
    any_needs_walk: bool,
    used_vars: HashSet<String>,
    candidates: &'a mut Vec<usize>,
    /// The local `#id` each external `<use>` names instead, and the copies those ids name.
    use_hrefs: HashMap<NodeId, String>,
    use_defs: String,
}

fn node_needs_xml_walk(host: &WebHost, n: NodeId) -> bool {
    host.attrs.ns_attrs.contains_key(&n)
        || !host.animations.animated_props_for(n).is_empty()
        || host.page.dom.element_data(n).is_some_and(|e| {
            crate::media_js::is_svg_image_element(e) || e.ns == Namespace::Html
                && matches!(
                    e.tag.as_str(),
                    "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta"
                        | "source" | "track" | "wbr"
                )
        })
}

fn visit_svg_subtree(
    ctx: &mut SvgWalkCtx<'_>,
    el: NodeId,
    bloom: AncestorBloom,
    parent_custom: &Arc<CustomProperties>,
) {
    let dom = &ctx.host.page.dom;
    let Some(data) = dom.element_data(el) else { return };
    if node_needs_xml_walk(ctx.host, el) {
        ctx.any_needs_walk = true;
    }
    if data.tag.eq_ignore_ascii_case("style") {
        return;
    }
    let is_root = el == ctx.svg_node;
    let scoped = DomElement::scoped(dom, el);
    let mut custom = Arc::clone(parent_custom);
    let mut matched: Vec<MatchedDecl> = Vec::new();
    if !ctx.index.rules.is_empty() {
        ctx.index.candidates_for(scoped, data, ctx.candidates);
        for &idx in ctx.candidates.iter() {
            let rule = &ctx.index.rules[idx];
            if rule.media_chain.is_some_and(|m| !ctx.media_active[m]) {
                continue;
            }
            if !rule.ancestor_bloom.is_empty() && !bloom.might_contain(rule.ancestor_bloom) {
                continue;
            }
            if !rule.selector.matches(scoped)
                || (!rule.scopes.is_empty() && !matches_scopes(ctx.index, &rule.scopes, scoped))
            {
                continue;
            }
            let after_svg = match rule.origin {
                RuleOrigin::Adopted => true,
                RuleOrigin::AlwaysBefore => false,
                RuleOrigin::DocNode(o) => *ctx.origin_after.entry(o).or_insert_with(|| dom.precedes(ctx.svg_node, o)),
            };
            for (decl_order, d) in rule.decls.iter().enumerate() {
                if d.name.starts_with("--") {
                    set_custom_layered(&mut custom, &d.name, Some(Arc::new(d.value.clone())));
                    continue;
                }
                if is_root && !is_root_svg_prop(&d.name) { continue; }
                let resolved = resolve_var_tokens(&d.value, &custom, &mut ctx.used_vars, 0);
                matched.push(MatchedDecl {
                    important: d.important, layer_rank: rule.layer_rank, spec: rule.selector.specificity,
                    rule_order: rule.order, decl_order, after_svg,
                    name: d.name.to_string(), value: serialize(&resolved).trim().to_owned(),
                });
            }
        }
    }
    if let Some(inline) = data.attr("style") {
        if inline.contains("--") {
            for d in parse_inline_style(inline) {
                if d.name.starts_with("--") {
                    set_custom_layered(&mut custom, &d.name, Some(Arc::new(d.value)));
                }
            }
        }
    }
    instantiate_external_use(ctx, el, &custom);

    let (mut normal_before, mut normal_after, mut important_list) = (Vec::new(), Vec::new(), Vec::new());
    for m in &matched {
        if m.value.is_empty() { continue; }
        if m.important { important_list.push(m); } else if m.after_svg { normal_after.push(m); } else { normal_before.push(m); }
    }
    normal_before.sort_by_key(|m| (m.layer_rank, m.spec, m.rule_order, m.decl_order));
    normal_after.sort_by_key(|m| (m.layer_rank, m.spec, m.rule_order, m.decl_order));
    important_list.sort_by_key(|m| (std::cmp::Reverse(m.layer_rank), m.spec, m.rule_order, m.decl_order));

    let inline_decls = is_root.then(|| data.attr("style").map(parse_inline_style)).flatten();
    let has_explicit = |name: &str| {
        matched.iter().any(|m| m.name == name)
            || data.attr(name).is_some()
            || inline_decls.as_ref().is_some_and(|ds| ds.iter().any(|d| d.name == name))
    };
    let seed_color = if is_root {
        ctx.inherited_color.and_then(|c| {
            (!has_explicit("color")).then(|| format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, f32::from(c.a) / 255.0))
        })
    } else { None };
    let seed_inherited: Vec<(&'static str, &str)> = if is_root {
        ctx.inherited_svg_props.iter()
            .filter(|(name, _)| !has_explicit(name))
            .map(|(name, val)| (*name, val.as_str()))
            .collect()
    } else { Vec::new() };

    let synth_class = if !normal_before.is_empty() || !normal_after.is_empty() || seed_color.is_some() || !seed_inherited.is_empty() {
        let cls = format!("__ms{}_{}", ctx.svg_node.0, ctx.synth_idx);
        ctx.synth_idx += 1;
        if seed_color.is_some() || !seed_inherited.is_empty() || !normal_before.is_empty() {
            ctx.before_css.push('.'); ctx.before_css.push_str(&cls); ctx.before_css.push('{');
            if let Some(c) = seed_color { ctx.before_css.push_str("color:"); ctx.before_css.push_str(&c); ctx.before_css.push(';'); }
            for (name, val) in &seed_inherited { ctx.before_css.push_str(name); ctx.before_css.push(':'); ctx.before_css.push_str(val); ctx.before_css.push(';'); }
            for m in &normal_before { ctx.before_css.push_str(&m.name); ctx.before_css.push(':'); ctx.before_css.push_str(&m.value); ctx.before_css.push(';'); }
            ctx.before_css.push('}');
        }
        if !normal_after.is_empty() {
            ctx.after_css.push('.'); ctx.after_css.push_str(&cls); ctx.after_css.push('{');
            for m in &normal_after { ctx.after_css.push_str(&m.name); ctx.after_css.push(':'); ctx.after_css.push_str(&m.value); ctx.after_css.push(';'); }
            ctx.after_css.push('}');
        }
        Some(cls)
    } else { None };

    let mut animated_decls: Vec<(String, String)> = Vec::new();
    let anim_props = ctx.host.animations.animated_props_for(el);
    if !anim_props.is_empty() {
        if let Some(st) = ctx.host.styles.elements.get(&el) {
            for prop in anim_props {
                if is_root && !is_root_svg_prop(prop) { continue; }
                let val = makepad_web_css::serialize_computed_property(st, None, None, ctx.host.viewport, prop);
                if !val.is_empty() { animated_decls.push((prop.to_owned(), val)); }
            }
        }
    }
    if !is_root {
        if let Some(m) = crate::svg_geometry::motion_transform(ctx.host, el) {
            let [a, b, c, d, e, f] = m.to_array();
            let set = |name: &str, value: &str| (name.to_owned(), value.to_owned());
            animated_decls.extend([set("transform", &format!("matrix({a}, {b}, {c}, {d}, {e}, {f})")), set("transform-origin", "0px 0px"), set("transform-box", "view-box")]);
            animated_decls.extend(["translate", "rotate", "scale"].map(|name| set(name, "none")));
        }
    }
    let important_decls: Vec<(String, String)> = important_list.into_iter().map(|m| (m.name.clone(), m.value.clone())).collect();
    if synth_class.is_some() || !animated_decls.is_empty() || !important_decls.is_empty() {
        ctx.patches.insert(el, ElemStylePatch { synth_class, animated_decls, important_decls });
    }

    let child_bloom = bloom.with_element(scoped);
    let mut child = dom.first_child(el);
    while let Some(c) = child {
        if dom.element_data(c).is_some() {
            visit_svg_subtree(ctx, c, child_bloom, &custom);
        }
        child = dom.next_sibling(c);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_inline_svg_source_with_index(
    host: &WebHost,
    svg_node: NodeId,
    index: &SvgRuleIndex,
    media_active: &[bool],
    inherited_color: Option<makepad_web_types::Color>,
    inherited_svg_props: Vec<(&'static str, String)>,
    base_custom: &Arc<CustomProperties>,
    candidates: &mut Vec<usize>,
) -> (String, HashSet<String>) {
    let dom = &host.page.dom;
    let root_bloom = AncestorBloom::from_ancestors(DomElement::scoped(dom, svg_node));
    let mut ctx = SvgWalkCtx {
        host,
        svg_node,
        index,
        media_active,
        inherited_color,
        inherited_svg_props,
        patches: HashMap::new(),
        before_css: String::new(),
        after_css: String::new(),
        synth_idx: 0,
        origin_after: HashMap::new(),
        any_needs_walk: false,
        used_vars: HashSet::new(),
        candidates,
        use_hrefs: HashMap::new(),
        use_defs: String::new(),
    };
    visit_svg_subtree(&mut ctx, svg_node, root_bloom, base_custom);
    let used_vars = ctx.used_vars;
    if ctx.patches.is_empty() && ctx.before_css.is_empty() && ctx.after_css.is_empty() && !ctx.any_needs_walk && ctx.use_hrefs.is_empty() {
        return (dom.serialize_html(svg_node), used_vars);
    }
    let mut out = String::new();
    let uses = (&ctx.use_hrefs, ctx.use_defs.as_str());
    serialize_svg_node(host, svg_node, svg_node, &ctx.patches, (&ctx.before_css, &ctx.after_css), uses, &mut out);
    (out, used_vars)
}

/// Writes `node` with its style patches; `css` is the synthesized style sheet before and after
/// the content, and `uses` the local hrefs of external `<use>` elements and their copies.
fn serialize_svg_node(
    host: &WebHost, node: NodeId, svg_root: NodeId, patches: &HashMap<NodeId, ElemStylePatch>,
    css: (&str, &str), uses: (&HashMap<NodeId, String>, &str), out: &mut String,
) {
    let (before_css, after_css) = css;
    let dom = &host.page.dom;
    let Some(nd) = dom.node(node) else { return };
    match &nd.data {
        NodeData::Text(t) => {
            let in_style = dom.parent(node).and_then(|p| dom.element_data(p)).is_some_and(|e| e.tag.eq_ignore_ascii_case("style"));
            if in_style { out.push_str(t); } else { push_escaped(out, t, false); }
        }
        NodeData::Comment(c) => { out.push_str("<!--"); out.push_str(c); out.push_str("-->"); }
        NodeData::Element(el) => {
            out.push('<'); out.push_str(&el.tag);
            let patch = patches.get(&node);
            let image = crate::media_js::is_svg_image_element(el);
            let (mut wrote_class, mut wrote_style) = (false, false);
            for attr in host.attrs.iter(dom, node) {
                let name = attr.qualified_name();
                let (qname, val) = (name.as_ref(), attr.value);
                out.push(' '); out.push_str(qname); out.push_str("=\"");
                let local_href = uses.0.get(&node).filter(|_| matches!(qname, "href" | "xlink:href"));
                if let Some(href) = local_href {
                    push_escaped(out, href, true);
                } else if image && matches!(qname, "href" | "xlink:href") {
                    match svg_image_state(host, node) {
                        Some((_, crate::tree_build::ImageState::Raster { handle, .. })) => {
                            out.push_str(crate::page::fe_image::IMAGE_HANDLE_HREF);
                            out.push_str(&handle.0.to_string());
                        }
                        Some((index, crate::tree_build::ImageState::Svg { .. })) => {
                            if let Some(text) = host.page.pictures.svg_text.get(&index) {
                                out.push_str("data:image/svg+xml,");
                                out.push_str(&crate::tree_build::build_images::percent_encode(text));
                            }
                        }
                        _ => push_escaped(out, val, true),
                    }
                } else if qname.eq_ignore_ascii_case("class") {
                    wrote_class = true;
                    push_escaped(out, val, true);
                    if let Some(cls) = patch.and_then(|p| p.synth_class.as_deref()) {
                        if !val.is_empty() { out.push(' '); }
                        out.push_str(cls);
                    }
                } else if qname.eq_ignore_ascii_case("style") {
                    wrote_style = true;
                    let merged = merge_inline_with_overrides(val, patch.map_or(&[], |p| &p.animated_decls), patch.map_or(&[], |p| &p.important_decls));
                    push_escaped(out, &merged, true);
                } else { push_escaped(out, val, true); }
                out.push('"');
            }
            if !wrote_class {
                if let Some(cls) = patch.and_then(|p| p.synth_class.as_deref()) {
                    out.push_str(" class=\""); out.push_str(cls); out.push('"');
                }
            }
            if !wrote_style {
                if let Some(p) = patch.filter(|p| !p.animated_decls.is_empty() || !p.important_decls.is_empty()) {
                    let merged = merge_inline_with_overrides("", &p.animated_decls, &p.important_decls);
                    out.push_str(" style=\""); push_escaped(out, &merged, true); out.push('"');
                }
            }
            out.push('>');
            if node == svg_root && !before_css.is_empty() {
                out.push_str("<style>"); push_safe_style_text(out, before_css); out.push_str("</style>");
            }
            for child in dom.children(node) { serialize_svg_node(host, child, svg_root, patches, css, uses, out); }
            if node == svg_root && !after_css.is_empty() {
                out.push_str("<style>"); push_safe_style_text(out, after_css); out.push_str("</style>");
            }
            if node == svg_root && !uses.1.is_empty() {
                out.push_str("<defs>"); out.push_str(uses.1); out.push_str("</defs>");
            }
            out.push_str("</"); out.push_str(&el.tag); out.push('>');
        }
        _ => {}
    }
}

fn merge_inline_with_overrides(inline: &str, animated_decls: &[(String, String)], important_decls: &[(String, String)]) -> String {
    if animated_decls.is_empty() && important_decls.is_empty() { return inline.to_owned(); }
    let (mut normal, mut important) = (Vec::new(), Vec::new());
    for d in parse_inline_style(inline) {
        let s = format!("{}: {}", d.name, serialize(&d.value).trim());
        if d.important { important.push(s); } else { normal.push(s); }
    }
    for (k, v) in animated_decls { normal.push(format!("{k}: {v}")); }
    for (k, v) in important_decls { normal.push(format!("{k}: {v}")); }
    normal.extend(important);
    normal.join("; ")
}

fn push_safe_style_text(out: &mut String, css: &str) {
    let bytes = css.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i + 7 <= bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' && bytes[i + 2..i + 7].eq_ignore_ascii_case(b"style") {
            out.push_str(&css[start..i]); out.push_str("<\\/style"); i += 7; start = i;
        } else { i += 1; }
    }
    out.push_str(&css[start..]);
}

fn push_escaped(out: &mut String, s: &str, attr: bool) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"), '<' => out.push_str("&lt;"), '>' => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"), _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};

    #[test]
    fn inline_svg_image_publishes_the_decoded_picture_without_mutating_href() {
        let html = r#"<svg id="s" width="8" height="8"><image id="i" width="8" height="8" href="icon.png"/></svg>"#;
        let mut p = PageSession::new(Size::new(200., 200.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let page = &mut p.host.page;
        let svg = page.dom.get_element_by_id(page.doc, "s").unwrap();
        let image = page.dom.get_element_by_id(page.doc, "i").unwrap();
        let idx = page.pictures.images[&image];
        page.pictures.states[idx] = crate::tree_build::ImageState::Raster {
            handle: makepad_web_types::ImageHandle(7), size: Size::new(8., 8.),
        };
        super::sync_inline_svgs_incremental(&mut p.host, &[svg]);
        assert!(p.host.page.svg_sources[&svg].contains("makepad-image-handle:7"));
        assert_eq!(p.host.page.dom.get_attr(image, "href"), Some("icon.png"));
    }

    #[test]
    fn inline_svg_definitions_follow_tree_order_without_source_changes() {
        let html = r#"<body id="b">
            <svg id="a"><filter id="f"><feGaussianBlur stdDeviation="1"/></filter></svg>
            <svg id="icon"><rect width="1" height="1"/></svg>
            <svg id="z"><filter id="f"><feGaussianBlur stdDeviation="2"/></filter></svg>
        </body>"#;
        let mut p = PageSession::new(Size::new(200., 200.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let page = &mut p.host.page;
        let [b, a, z] = ["b", "a", "z"].map(|id| page.dom.get_element_by_id(page.doc, id).unwrap());
        assert_eq!(p.host.paint_cache.doc_defs_order, [a, z]);
        page.dom.insert_before(b, z, Some(a)).unwrap();
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(p.host.paint_cache.doc_defs_order, [z, a]);
        p.host.page.dom.remove_child(b, a).unwrap();
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(p.host.paint_cache.doc_defs_order, [z]);
        p.host.page.dom.remove_child(b, z).unwrap();
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert!(p.host.paint_cache.doc_defs_order.is_empty());
    }

    #[test]
    fn svg_rule_index_preserves_var_order_and_ancestor_bloom() {
        let html = r#"<!doctype html><style>
            .tone { --ink: #123456; }
            .theme svg #p { fill: var(--ink); }
        </style><body class="theme"><svg id="s" width="16" height="16"><path id="p" class="tone" d="M0 0h10v10z"/></svg></body>"#;
        let mut p = PageSession::new(Size::new(200., 200.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let svg_node = p.host.page.dom.get_element_by_id(p.host.page.doc, "s").expect("svg");
        let src = p.host.page.svg_sources.get(&svg_node).expect("synced svg source");
        assert!(src.contains("#123456"), "bucketed SvgRuleIndex resolves earlier --ink var() before #p fill: {src}");
    }

    #[test]
    fn hidden_svg_spritesheet_skipped_while_doc_defs_and_var_cache_stay_exact() {
        let html = r#"<!doctype html><style>
            .theme { --ink: #112233; }
            .theme.alt { --ink: #abcdef; }
            svg #p { fill: var(--ink); }
            #sprite { display: none; }
            #sprite.show { display: block; }
            #defs { display: none; }
        </style><body id="b" class="theme">
            <svg id="vis" width="16" height="16"><path id="p" d="M0 0h10v10z"/></svg>
            <svg id="sprite" width="24" height="24"><g id="ic"><path d="M0 0h24v24z"/></g></svg>
            <svg id="defs" width="0" height="0"><defs><filter id="blur"><feGaussianBlur stdDeviation="2"/></filter></defs></svg>
        </body>"#;
        let mut p = PageSession::new(Size::new(200., 200.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let dom = &p.host.page.dom;
        let doc = p.host.page.doc;
        let [body, vis, sprite, defs] = ["b", "vis", "sprite", "defs"].map(|id| dom.get_element_by_id(doc, id).unwrap());
        assert!(p.host.page.svg_sources[&vis].contains("#112233"));
        assert!(!p.host.page.svg_sources.contains_key(&sprite), "display:none spritesheet without filter/clip/mask is skipped");
        assert!(!p.host.page.pictures.svgs.contains_key(&sprite));
        assert!(p.host.page.svg_sources.contains_key(&defs), "display:none SVG with <filter> stays synced for DOC_DEFS");
        assert!(p.host.paint_cache.doc_defs_order.contains(&defs));

        // Changing custom property `--ink` on an ancestor invalidates the per-SVG fingerprint cache.
        p.host.page.dom.set_attr(body, "class", "theme alt");
        p.host.dirty.style = true;
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert!(p.host.page.svg_sources[&vis].contains("#abcdef"), "var(--ink) change invalidates cached SVG source");

        // Making the spritesheet visible syncs it immediately.
        p.host.page.dom.set_attr(sprite, "class", "show");
        p.host.dirty.style = true;
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert!(p.host.page.svg_sources.contains_key(&sprite), "unhidden SVG syncs immediately");
        assert!(p.host.page.pictures.svgs.contains_key(&sprite));
    }
}
