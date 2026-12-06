//! From the document to layout's input: the style sheets in cascade order, the
//! computed style of every rendered element, and the `LayoutInputNode` tree
//! with its generated boxes, pictures and form controls.
//!
//! Each style pass probes before/after on non-replaced elements and markers on
//! list items. Building input is a document-order walk with counter updates on
//! the elements that use them. A scroll runs neither.

use crate::dom_adapter::{is_checked, ScopedElement};
pub(crate) use crate::form_build::*;
use makepad_web_css::{
    marker_text, parse_inline_style, parse_stylesheet, BackgroundImage, BgPicture, ComputedStyle, ContainerEntry, ContainerScope,
    Content, CounterState, CssRule, Display, MediaQueryList,
    MediaRule, PseudoElement, RuleSet, ShadowStyleCtx, StyleEngine, Stylesheet, ViewportCtx,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState, MAX_TREE_DEPTH};
use makepad_web_layout::{LayoutInputNode, LayoutNodeId, MarkerInput, TableSpan};
use makepad_web_types::{CanvasHandle, FormControlKind, ImageHandle, PictureRef, Size, SvgHandle, TextMeasurer};
use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU32;

/// Layout ids from here up belong to generated boxes; below, an id is a DOM
/// node's.
pub(crate) const PSEUDO_ID_BASE: u32 = 0x8000_0000;

pub(crate) fn layout_id(node: NodeId) -> LayoutNodeId {
    LayoutNodeId(node.0.get())
}

/// The DOM node behind a layout id, or the owner of a generated box.
pub(crate) fn dom_node(id: LayoutNodeId, owners: &HashMap<LayoutNodeId, NodeId>) -> Option<NodeId> {
    if id.0 >= PSEUDO_ID_BASE {
        owners.get(&id).copied()
    } else {
        NonZeroU32::new(id.0).map(NodeId)
    }
}

// ----- style sheets -----

/// What the page's CSS depends on, so a change that cannot matter restyles
/// nothing. Read off the source text: a false positive costs one restyle.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CssTraits {
    pub viewport: bool,
    pub hover: bool,
    pub active: bool,
    pub focus: bool,
}

impl CssTraits {
    pub fn scan(&mut self, css: &str) {
        let css = css.to_ascii_lowercase();
        self.viewport |= ["@media", "vw", "vh", "vmin", "vmax"].iter().any(|k| css.contains(k));
        self.hover |= css.contains(":hover");
        self.active |= css.contains(":active");
        self.focus |= css.contains(":focus");
    }
}

pub(crate) struct SheetSlot {
    pub base: makepad_web_net::Url,
    /// `None` while the sheet is on its way, or when it never came.
    pub sheet: Option<Stylesheet>,
    /// The condition of the `@import` that asked for it.
    pub media: Option<MediaQueryList>,
    /// The sheets this one imports, in its order.
    pub imports: Vec<usize>,
}

/// The author sheets of a document, in cascade order whatever order they
/// arrive in: `roots` follows the document, and each slot's imports come before
/// the slot's own rules.
#[derive(Default)]
pub(crate) struct Sheets {
    pub slots: Vec<SheetSlot>,
    pub roots: Vec<usize>,
}

impl Sheets {
    pub fn add(&mut self, parent: Option<usize>, media: Option<MediaQueryList>, base: makepad_web_net::Url) -> usize {
        let slot = self.slots.len();
        self.slots.push(SheetSlot { base, sheet: None, media, imports: Vec::new() });
        match parent {
            Some(parent) => self.slots[parent].imports.push(slot),
            None => self.roots.push(slot),
        }
        slot
    }

    pub fn font_faces(&self, vp: &ViewportCtx) -> Vec<(makepad_web_css::ParsedFontFace, makepad_web_net::Url)> {
        use makepad_web_css::{ParsedFontFace, parse_font_face_rule};
        use makepad_web_net::Url;
        fn rules(list: &[CssRule], base: &Url, vp: &ViewportCtx, out: &mut Vec<(ParsedFontFace, Url)>) {
            for rule in list {
                match rule {
                    CssRule::Media(m) if m.query.matches(vp) => rules(&m.rules,base,vp,out),
                    CssRule::Supports(s) if s.supported => rules(&s.rules,base,vp,out),
                    CssRule::LayerBlock(l) => rules(&l.rules,base,vp,out),
                    CssRule::FontFace(f) => if let Some(face) = parse_font_face_rule(f) { out.push((face,base.clone())); },
                    _ => {}
                }
            }
        }
        fn visit(sheets: &Sheets, i: usize, vp: &ViewportCtx, out: &mut Vec<(ParsedFontFace,Url)>) {
            let slot = &sheets.slots[i];
            if slot.media.as_ref().is_some_and(|q| !q.matches(vp)) { return; }
            for &child in &slot.imports { visit(sheets,child,vp,out); }
            if let Some(sheet) = &slot.sheet { rules(&sheet.rules,&slot.base,vp,out); }
        }
        let mut out = Vec::new();
        for &root in &self.roots { visit(self,root,vp,&mut out); }
        out
    }

    /// An engine holding the user-agent sheet, the document's presentational
    /// hints and every sheet that has arrived.
    pub fn engine(&self, hints: &Stylesheet) -> StyleEngine {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(hints.clone());
        for &root in &self.roots {
            self.add_to(&mut engine, root);
        }
        engine
    }

    fn add_to(&self, engine: &mut StyleEngine, index: usize) {
        let slot = &self.slots[index];
        for &import in &slot.imports {
            self.add_to(engine, import);
        }
        let Some(sheet) = &slot.sheet else { return };
        engine.add_author_stylesheet(match &slot.media {
            Some(query) => Stylesheet {
                rules: vec![CssRule::Media(MediaRule { query: query.clone(), rules: sheet.rules.clone() })],
            },
            None => sheet.clone(),
        });
    }
}

fn hint_number(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && raw.parse::<f32>().is_ok_and(f32::is_finite)
}

/// Width and height hints have their own invalidation in the runtime.
pub(crate) fn presentational_hints(dom: &Dom, doc: NodeId) -> Stylesheet {
    let mut rules = BTreeSet::new();
    for node in dom.descendants(doc) {
        let Some(e) = dom.element_data(node) else { continue };
        let tag = e.tag.as_str();
        let sized = match e.ns {
            Namespace::Html => matches!(tag, "img" | "video" | "iframe" | "table" | "td" | "th" | "hr")
                || (tag == "input" && input_type(e) == "image"),
            Namespace::Svg => tag == "svg",
            Namespace::MathMl => false,
        };
        if !sized { continue }
        for prop in ["width", "height"] {
            let Some(raw) = e.attr(prop) else { continue };
            let n = raw.strip_suffix("px").or_else(|| raw.strip_suffix('%')).unwrap_or(raw);
            if hint_number(n) {
                let unit = if raw.ends_with('%') { "%" } else { "px" };
                rules.insert(format!(":where({tag}[{prop}=\"{raw}\"]){{{prop}:{n}{unit}}}"));
            }
        }
    }
    parse_stylesheet(&rules.into_iter().collect::<String>())
}

fn direct_cells(table: &str) -> String {
    let mut selectors = Vec::new();
    for group in ["", "thead>", "tbody>", "tfoot>"] {
        for cell in ["td", "th"] {
            selectors.push(format!("{table}>{group}tr>{cell}"));
        }
    }
    selectors.join(",")
}

/// Table attributes can change through generic DOM setters. On each style
/// pass, index their current, whitelisted values as zero-specificity hints.
/// Scrolling does not rebuild or match the rules.
fn table_hints(dom: &Dom, doc: NodeId) -> RuleSet {
    let mut rules = BTreeSet::new();
    for node in dom.descendants(doc) {
        let Some(e) = dom.element_data(node) else { continue };
        if e.ns != Namespace::Html { continue }
        let tag = e.tag.as_str();
        if matches!(tag, "body" | "table" | "tr" | "td" | "th") {
            if let Some(raw) = e.attr("bgcolor") {
                if raw.strip_prefix('#').is_some_and(|s| matches!(s.len(), 3 | 4 | 6 | 8) &&
                        s.bytes().all(|b| b.is_ascii_hexdigit()))
                    || (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_alphabetic())) {
                    rules.insert(format!(":where({tag}[bgcolor=\"{raw}\"]){{background-color:{raw}}}"));
                }
            }
        }
        if tag == "table" {
            for attr in ["cellspacing", "cellpadding", "border"] {
                let Some(raw) = e.attr(attr).filter(|s| hint_number(s) || (attr == "border" && s.is_empty())) else { continue };
                let selector = format!("table[{attr}=\"{raw}\"]");
                let raw = if raw.is_empty() { "1" } else { raw };
                match attr {
                    "cellspacing" => rules.insert(format!(":where({selector}){{border-spacing:{raw}px}}")),
                    "cellpadding" => rules.insert(format!(":where({}){{padding:{raw}px}}", direct_cells(&selector))),
                    _ => {
                        let visible = raw.parse::<f32>().is_ok_and(|w| w > 0.0);
                        if visible {
                            rules.insert(format!(":where({}){{border:1px solid gray}}", direct_cells(&selector)));
                        }
                        rules.insert(format!(":where({selector}){{border:{raw}px solid gray}}"))
                    }
                };
            }
        }
        if let Some(raw) = e.attr("align") {
            let align = raw.to_ascii_lowercase();
            if matches!(align.as_str(), "left" | "center" | "right") {
                let declaration = match tag {
                    "table" if align == "center" => Some("margin-left:auto;margin-right:auto".into()),
                    "table" => Some(format!("float:{align}")),
                    "td" | "th" | "tr" | "div" | "p" => Some(format!("text-align:{align}")),
                    _ => None,
                };
                if let Some(d) = declaration { rules.insert(format!(":where({tag}[align=\"{raw}\"]){{{d}}}")); }
            }
        }
        if let Some(raw) = e.attr("valign") {
            let value = raw.to_ascii_lowercase();
            if matches!(value.as_str(), "top" | "middle" | "bottom" | "baseline") &&
                matches!(tag, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot") {
                let base = format!("{tag}[valign=\"{raw}\"]");
                let mut selectors = vec![base.clone()];
                if !matches!(tag, "td" | "th") {
                    let row = if tag == "tr" { base } else { format!("{base}>tr:not([valign])") };
                    for cell in ["td", "th"] { selectors.push(format!("{row}>{cell}:not([valign])")) }
                }
                rules.insert(format!(":where({}){{vertical-align:{value}}}", selectors.join(",")));
            }
        }
    }
    RuleSet::from_presentational_hints(parse_stylesheet(&rules.into_iter().collect::<String>()))
}

fn table_span(e: &ElementData) -> TableSpan {
    if !e.is_html("td") && !e.is_html("th") { return TableSpan::ONE }
    let parse = |name, min| {
        let Some(value) = e.attr(name) else { return 1 };
        let digits = value.trim_start().strip_prefix('+').unwrap_or(value.trim_start());
        let mut valid = false;
        let mut result = 0u16;
        for b in digits.bytes().take_while(u8::is_ascii_digit) {
            valid = true;
            result = (result * 10 + u16::from(b - b'0')).min(1000);
        }
        if valid { result.max(min) } else { 1 }
    };
    TableSpan { cols: parse("colspan", 1), rows: parse("rowspan", 0) }
}

/// List attributes are hints on the element itself. Only their parsed integer
/// enters the cascade, including when script changes an attribute in a shadow tree.
fn list_hint(e: &ElementData) -> Option<RuleSet> {
    let (attr, property) = if e.is_html("ol") {
        ("start", "counter-reset")
    } else if e.is_html("li") {
        ("value", "counter-set")
    } else {
        return None;
    };
    let raw = e.attr(attr)?.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let end = raw.len() - digits.len() + digits.bytes().take_while(u8::is_ascii_digit).count();
    let value = raw[..end].parse::<i32>().ok()?;
    let value = if attr == "start" { value.saturating_sub(1) } else { value };
    Some(RuleSet::from_presentational_hints(parse_stylesheet(&format!("*{{{property}:list-item {value}}}"))))
}

// ----- computed styles -----

#[derive(Default)]
pub(crate) struct Styles {
    pub elements: HashMap<NodeId, ComputedStyle>,
    pub before: HashMap<NodeId, ComputedStyle>,
    pub after: HashMap<NodeId, ComputedStyle>,
    pub marker: HashMap<NodeId, ComputedStyle>,
    /// Sizes used by the cascade, refreshed from the content boxes after layout.
    pub containers: HashMap<NodeId, Option<Size>>,
    pub max_container_depth: usize,
}

/// The text a button shows: its descendants' text, without what is never
/// rendered (`<style>`, `<script>`, `<template>` and `display: none` subtrees).
fn rendered_text(dom: &Dom, styles: &Styles, node: NodeId) -> String {
    fn walk(dom: &Dom, styles: &Styles, node: NodeId, out: &mut String) {
        for child in dom.children(node) {
            match dom.node(child).map(|n| &n.data) {
                Some(NodeData::Text(text)) => out.push_str(text),
                Some(NodeData::Element(e)) => {
                    let hidden = matches!(e.tag.as_str(), "style" | "script" | "template")
                        || styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::None);
                    if !hidden {
                        walk(dom, styles, child, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = String::new();
    walk(dom, styles, node, &mut out);
    out
}

/// Elements whose children are not boxes of their own.
fn is_replaced(e: &ElementData) -> bool {
    match e.ns {
        Namespace::Html => matches!(
            e.tag.as_str(),
            "img" | "input" | "select" | "textarea" | "button" | "canvas" | "iframe" | "video" | "audio" | "br"
        ),
        Namespace::Svg => e.tag == "svg",
        Namespace::MathMl => false,
    }
}

/// The children of `node` in the flat tree, allocating only for a shadow
/// host or a slot.
fn flat_kids<'a>(dom: &'a Dom, node: NodeId, data: &ElementData) -> impl Iterator<Item = NodeId> + 'a {
    let flat = (data.shadow_root.is_some() || data.is_html("slot")).then(|| dom.flat_children(node));
    let plain = flat.is_none().then(|| dom.children(node));
    flat.into_iter().flatten().chain(plain.into_iter().flatten())
}

/// The engine whose rules an element is matched in: its shadow tree's, or
/// the bare user-agent engine for a shadow tree without one, never the
/// document's for an element inside a shadow tree.
fn engine_for_node<'a>(
    dom: &Dom, node: NodeId, doc_engine: &'a StyleEngine, shadow_engines: &'a HashMap<NodeId, StyleEngine>,
    ua_engine: &'a StyleEngine,
) -> &'a StyleEngine {
    let root = dom.subtree_root(node);
    if dom.shadow_host(root).is_some() { shadow_engines.get(&root).unwrap_or(ua_engine) } else { doc_engine }
}

/// What one style pass shares across the flat tree.
struct StyleScope<'a> {
    dom: &'a Dom,
    doc_engine: &'a StyleEngine,
    shadows: &'a HashMap<NodeId, StyleEngine>,
    ua: std::cell::OnceCell<StyleEngine>,
    hints: RuleSet,
    sizes: &'a HashMap<NodeId, Option<Size>>,
    vp: ViewportCtx,
}

impl StyleScope<'_> {
    fn ua(&self) -> &StyleEngine { self.ua.get_or_init(StyleEngine::new) }
}

/// The styles of the elements that are rendered, walking the flat tree:
/// nothing under `display: none` is computed. A shadow tree's elements are
/// matched in its own engine, with `:host` and `::slotted()` rules from the
/// trees around them (CSS Scoping).
pub(crate) fn compute_styles(
    dom: &Dom, doc: NodeId, engine: &StyleEngine, shadows: &HashMap<NodeId, StyleEngine>, vp: ViewportCtx,
    sizes: &HashMap<NodeId, Option<Size>>,
) -> Styles {
    let mut styles = Styles::default();
    if let Some(root) = dom.document_element(doc) {
        let scope = StyleScope { dom, doc_engine: engine, shadows, ua: Default::default(), hints: table_hints(dom, doc), sizes, vp };
        style_element(&scope, engine, root, None, &mut styles, &mut Vec::new(), 0);
    }
    styles
}

fn style_element(
    s: &StyleScope<'_>,
    engine: &StyleEngine,
    node: NodeId,
    parent: Option<&ComputedStyle>,
    styles: &mut Styles,
    ancestors: &mut Vec<ContainerEntry>,
    depth: usize,
) {
    let dom = s.dom;
    let Some(data) = dom.element_data(node) else { return };
    let element = ScopedElement::new(dom, node);
    let host_engine = data.shadow_root.map(|sr| s.shadows.get(&sr).unwrap_or_else(|| s.ua()));
    let slot = dom.assigned_slot(node);
    let slot_engine = slot.and_then(|slot| s.shadows.get(&dom.subtree_root(slot)).zip(Some(slot)));
    let ctx = || ShadowStyleCtx {
        host_engine: host_engine.map(|e| (e, ScopedElement::shadow_host(dom, node))),
        slotted_engine: slot_engine.map(|(e, slot)| (e, ScopedElement::new(dom, slot))),
    };
    let inline = data.attr("style").map(parse_inline_style).unwrap_or_default();
    // Table hints and list hints apply to disjoint sets of elements.
    let list_hint = list_hint(data);
    let hints = list_hint.as_ref().unwrap_or(&s.hints);
    let containers = ContainerScope { ancestors };
    let style = engine.compute_style_scoped_cq(element, parent, &inline, s.vp, Some(hints), ctx(), containers);
    let pseudo_style = |pseudo| engine.compute_pseudo_style_scoped_cq(element, pseudo, &style, s.vp, ctx(), containers);
    if style.box_style.display == Display::ListItem {
        if let Some(marker) = pseudo_style(PseudoElement::Marker) {
            styles.marker.insert(node, marker);
        }
    }
    let has_children = style.box_style.display != Display::None && !is_replaced(data);
    if has_children {
        for (pseudo, into) in [(PseudoElement::Before, &mut styles.before), (PseudoElement::After, &mut styles.after)] {
            if let Some(generated) = pseudo_style(pseudo) {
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
    // A native button is one layout box, but its label still depends on
    // computed display values inside the button (including author CSS).
    let style_label = data.is_html("button") && style.box_style.display != Display::None;
    if (has_children || style_label) && depth < MAX_TREE_DEPTH {
        // A host's shadow children use its tree's engine; a slot's
        // assigned nodes keep the engine of the tree they live in.
        let inner = host_engine.unwrap_or(engine);
        for child in flat_kids(dom, node, data) {
            let child_engine = if dom.parent(child) == Some(node) || host_engine.is_some() { inner }
                else { engine_for_node(dom, child, s.doc_engine, s.shadows, s.ua()) };
            style_element(s, child_engine, child, Some(&style), styles, ancestors, depth + 1);
        }
    }
    if is_container { ancestors.pop(); }
    styles.elements.insert(node, style);
}

// ----- layout input -----

/// A picture an `<img>` names, by URL.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ImageState {
    Pending,
    Raster { handle: ImageHandle, size: Size },
    Svg { handle: SvgHandle, size: Size },
    Failed,
}

/// The pictures of a document, by the element that shows them.
#[derive(Default)]
pub(crate) struct Pictures {
    pub states: Vec<ImageState>,
    pub background_urls: HashMap<String, usize>,
    pub canvases: HashMap<NodeId, CanvasHandle>,
    /// `img` element to its entry of `states`.
    pub images: HashMap<NodeId, usize>,
    /// Inline `<svg>` elements, registered when the document was read.
    pub svgs: HashMap<NodeId, (SvgHandle, Size)>,
}

impl Pictures {
    fn used_style(&self, style: &ComputedStyle) -> ComputedStyle {
        let mut used = style.clone();
        let bs = &mut used.box_style;
        let has_url = |images: &[BackgroundImage]| images.iter().any(|img| matches!(img, BackgroundImage::Url(_)));
        let picture = |img: &BackgroundImage| {
            let BackgroundImage::Url(url) = img else { return None };
            let (picture, natural) = match self.states[*self.background_urls.get(url)?] {
                ImageState::Raster { handle, size } => (PictureRef::Image(handle), size),
                ImageState::Svg { handle, size } => (PictureRef::Svg(handle), size),
                ImageState::Pending | ImageState::Failed => return None,
            };
            Some(BgPicture { picture, natural })
        };
        if has_url(&bs.background_images) {
            bs.background_pictures = bs.background_images.iter().map(picture).collect();
        }
        // Mask layers are images like background layers and share their table.
        if let Some(mask) = bs.mask.as_mut().filter(|mask| has_url(&mask.images)) {
            let mask = std::sync::Arc::make_mut(mask);
            mask.pictures = mask.images.iter().map(picture).collect();
        }
        used
    }
}

pub(crate) struct BuildContext<'a> {
    pub dom: &'a Dom,
    pub styles: &'a Styles,
    pub pictures: &'a Pictures,
    /// The focused element and the caret in it, in `char`s.
    pub focus: Option<NodeId>,
    pub caret: usize,
    pub measurer: &'a mut dyn TextMeasurer,
}

pub(crate) struct BuiltTree {
    pub root: Option<LayoutInputNode>,
    /// Generated box ids to the element that owns each.
    pub owners: HashMap<LayoutNodeId, NodeId>,
}

struct Builder<'a> {
    cx: BuildContext<'a>,
    counters: CounterState,
    owners: HashMap<LayoutNodeId, NodeId>,
    generated: u32,
}

pub(crate) fn build_input(dom_doc: NodeId, cx: BuildContext<'_>) -> BuiltTree {
    let root = cx.dom.document_element(dom_doc);
    let mut builder = Builder { cx, counters: CounterState::default(), owners: HashMap::new(), generated: 0 };
    let root = root.and_then(|root| builder.element(root, 0));
    BuiltTree { root, owners: builder.owners }
}

#[derive(Default)]
struct Replacement {
    intrinsic_size: Option<Size>,
    table_span: TableSpan,
    image: Option<ImageHandle>,
    svg: Option<SvgHandle>,
    canvas: Option<CanvasHandle>,
    form: Option<FormControlKind>,
}

impl Builder<'_> {
    fn generated_id(&mut self, owner: NodeId) -> LayoutNodeId {
        let id = LayoutNodeId(PSEUDO_ID_BASE + self.generated);
        self.generated += 1;
        self.owners.insert(id, owner);
        id
    }

    fn content_text(&self, content: &Content) -> Option<String> {
        match content {
            Content::Text(text) => Some(text.clone()),
            Content::Items(items) => Some(self.counters.text(items)),
            Content::Normal | Content::None => None,
        }
    }

    fn marker(&self, item: &ComputedStyle, style: Option<&ComputedStyle>) -> Option<MarkerInput> {
        let content = style.map_or(&Content::Normal, |s| &s.box_style.content);
        let from_content = !matches!(content, Content::Normal);
        let text = if from_content {
            self.content_text(content)?
        } else {
            marker_text(self.counters.value("list-item"), item.inherited.list_style_type)?
        };
        Some(MarkerInput { text, style: style.map(|s| self.cx.pictures.used_style(s)), from_content })
    }

    fn pseudo(&mut self, owner: NodeId, tag: &str, style: &ComputedStyle, depth: u32) -> Option<LayoutInputNode> {
        if style.box_style.display == Display::None { return None; }
        let list_item = style.box_style.display == Display::ListItem;
        self.counters.enter(depth, style, list_item);
        let marker = if list_item { self.marker(style, None) } else { None };
        let id = self.generated_id(owner);
        let text = self.content_text(&style.box_style.content).unwrap_or_default();
        let text = LayoutInputNode::Text { id: self.generated_id(owner), text };
        Some(element_node(id, tag, self.cx.pictures.used_style(style), vec![text], Replacement::default(), marker))
    }

    fn element(&mut self, node: NodeId, depth: usize) -> Option<LayoutInputNode> {
        let (dom, styles) = (self.cx.dom, self.cx.styles);
        let data = dom.element_data(node)?;
        let style = styles.elements.get(&node)?;
        if style.box_style.display == Display::None {
            return None;
        }
        let tag = data.tag.as_str();
        let mut children = Vec::new();
        let mut replacement = Replacement { table_span: table_span(data), ..Replacement::default() };
        let replaced = is_replaced(data);
        if replaced && tag != "br" {
            match (data.ns, tag) {
                (Namespace::Svg, _) => match self.cx.pictures.svgs.get(&node) {
                    Some(&(handle, size)) => {
                        replacement.svg = Some(handle);
                        replacement.intrinsic_size = Some(size);
                    }
                    None => replacement.intrinsic_size = Some(Size::ZERO),
                },
                (_, "img") => match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                    Some(ImageState::Raster { handle, size }) => {
                        replacement.image = Some(handle);
                        replacement.intrinsic_size = Some(size);
                    }
                    Some(ImageState::Svg { handle, size }) => {
                        replacement.svg = Some(handle);
                        replacement.intrinsic_size = Some(size);
                    }
                    Some(ImageState::Pending) => replacement.intrinsic_size = Some(Size::ZERO),
                    // A picture that never comes reads as its alternative text.
                    Some(ImageState::Failed) | None => match data.attr("alt").filter(|alt| !alt.is_empty()) {
                        Some(alt) => {
                            let id = self.generated_id(node);
                            children.push(LayoutInputNode::Text { id, text: alt.to_string() });
                        }
                        None => replacement.intrinsic_size = Some(Size::ZERO),
                    },
                },
                (_, "canvas") => {
                    let (w,h) = crate::canvas2d::canvas_dimensions(data);
                    replacement.intrinsic_size = Some(Size::new(w as f32,h as f32));
                    replacement.canvas = self.cx.pictures.canvases.get(&node).copied();
                }
                (_, "input") => replacement.form = Some(self.input(node, data)?),
                (_, "button") => {
                    replacement.form = Some(FormControlKind::Button {
                        label: collapsed(&rendered_text(dom, styles, node)),
                        pressed: data.pseudo.contains(PseudoState::ACTIVE),
                    });
                }
                (_, "textarea") => {
                    let font = style.inherited.font();
                    let side = |name: &str, default: f32| {
                        data.attr(name).and_then(|v| v.trim().parse::<u16>().ok()).map_or(default, f32::from)
                    };
                    let advance = self.cx.measurer.measure_width(&font, "0");
                    let line = style.inherited.line_height_px(self.cx.measurer.font_metrics(&font).line_height);
                    replacement.intrinsic_size = Some(Size::new(side("cols", 20.0) * advance, side("rows", 2.0) * line));
                    replacement.form = Some(self.text_field(node, data, false));
                }
                (_, "select") => {
                    let options = options(dom, node);
                    let label = selected_option(dom, node, &options).map(|i| options[i].label.clone());
                    replacement.form = Some(FormControlKind::Select { selected_label: label.unwrap_or_default() });
                }
                (_, "audio") => return None,
                _ => replacement.intrinsic_size = Some(Size::new(300.0, 150.0)),
            }
        }
        let list_item = style.box_style.display == Display::ListItem;
        self.counters.enter(depth as u32, style, list_item);
        let marker = if list_item { self.marker(style, styles.marker.get(&node)) } else { None };
        if !replaced {
            if let Some(before) = styles.before.get(&node) {
                children.extend(self.pseudo(node, "::before", before, depth as u32 + 1));
            }
            for child in flat_kids(dom, node, data) {
                match dom.node(child).map(|n| &n.data) {
                    Some(NodeData::Text(text)) => {
                        children.push(LayoutInputNode::Text { id: layout_id(child), text: text.clone() });
                    }
                    Some(NodeData::Element(_)) if depth < MAX_TREE_DEPTH => children.extend(self.element(child, depth + 1)),
                    _ => {}
                }
            }
            if let Some(after) = styles.after.get(&node) {
                children.extend(self.pseudo(node, "::after", after, depth as u32 + 1));
            }
        }
        self.counters.leave(depth as u32);
        Some(element_node(layout_id(node), tag, self.cx.pictures.used_style(style), children, replacement, marker))
    }

    fn input(&mut self, node: NodeId, data: &ElementData) -> Option<FormControlKind> {
        let kind = input_type(data);
        let label = |fallback: &str| data.attr("value").unwrap_or(fallback).to_string();
        let button = |label: String| FormControlKind::Button { label, pressed: data.pseudo.contains(PseudoState::ACTIVE) };
        Some(match kind.as_str() {
            "range" => {
                let params = range_params(data);
                FormControlKind::Range { value: params.progress(params.value(data)), focused: self.cx.focus == Some(node),
                    active: data.pseudo.contains(PseudoState::ACTIVE) }
            }
            "hidden" => return None,
            "checkbox" => FormControlKind::Checkbox { checked: is_checked(data) },
            "radio" => FormControlKind::Radio { checked: is_checked(data) },
            "submit" => button(label("Submit")),
            "reset" => button(label("Reset")),
            "button" => button(label("")),
            "image" => button(data.attr("alt").unwrap_or("Submit").to_string()),
            "file" => button("Choose File".to_string()),
            _ => self.text_field(node, data, kind == "password"),
        })
    }

    fn text_field(&mut self, node: NodeId, data: &ElementData, password: bool) -> FormControlKind {
        let value = control_value(self.cx.dom, node);
        let focused = self.cx.focus == Some(node);
        let caret = if focused { self.cx.caret.min(value.chars().count()) } else { 0 };
        FormControlKind::TextInput {
            value,
            placeholder: data.attr("placeholder").unwrap_or("").to_string(),
            password,
            focused,
            caret,
        }
    }
}

fn element_node(
    id: LayoutNodeId,
    tag: &str,
    style: ComputedStyle,
    children: Vec<LayoutInputNode>,
    replacement: Replacement,
    marker: Option<MarkerInput>,
) -> LayoutInputNode {
    LayoutInputNode::Element {
        id,
        tag: tag.to_string(),
        style,
        children,
        table_span: replacement.table_span,
        intrinsic_size: replacement.intrinsic_size,
        image: replacement.image,
        svg: replacement.svg,
        canvas: replacement.canvas,
        form: replacement.form,
        marker,
    }
}
