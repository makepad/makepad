//! From the document to layout's input: the style sheets in cascade order, the
//! computed style of every rendered element, and the `LayoutInputNode` tree
//! with its generated boxes, pictures and form controls.
//!
//! Each style pass probes before/after on non-replaced elements and markers on
//! list items. Building input is a document-order walk with counter updates on
//! the elements that use them. A scroll runs neither.

use crate::dom_adapter::is_checked;
pub(crate) use crate::form_build::*;
use makepad_web_css::{
    marker_text, parse_stylesheet, BackgroundImage, BackgroundSize, BgPicture, ComputedStyle,
    Content, CounterState, CssRule, Display, LengthOrAuto, LengthPercentage, MediaQueryList,
    MediaRule, ObjectFit, RuleSet, StyleEngine, Stylesheet, ViewportCtx,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState, MAX_TREE_DEPTH};
use makepad_web_layout::{LayoutInputNode, LayoutNodeId, MarkerInput, TableSpan};
use makepad_web_types::{
    media::VideoHandle, CanvasHandle, FormControlKind, ImageHandle, PictureRef, Size, SvgHandle, TextMeasurer,
};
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
    /// The `<style>` or `<link>` element that introduced this root sheet.
    pub origin: Option<NodeId>,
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
    pub fn add(
        &mut self,
        parent: Option<usize>,
        media: Option<MediaQueryList>,
        base: makepad_web_net::Url,
        origin: Option<NodeId>,
    ) -> usize {
        let slot = self.slots.len();
        self.slots.push(SheetSlot { base, sheet: None, media, imports: Vec::new(), origin });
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
            Namespace::Html => matches!(tag, "img" | "video" | "iframe" | "embed" | "object" | "table" | "td" | "th" | "hr")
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
pub(crate) fn table_hints(dom: &Dom, doc: NodeId) -> RuleSet {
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
pub(crate) fn list_hint(e: &ElementData) -> Option<RuleSet> {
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
pub(crate) fn is_replaced(e: &ElementData) -> bool {
    match e.ns {
        Namespace::Html => matches!(
            e.tag.as_str(),
            "img" | "embed" | "input" | "select" | "textarea" | "button" | "canvas" | "iframe" | "video" | "audio" | "br"
        ),
        Namespace::Svg => e.tag == "svg",
        Namespace::MathMl => false,
    }
}

/// The children of `node` in the flat tree, allocating only for a shadow
/// host or a slot.
pub(crate) fn flat_kids<'a>(
    dom: &'a Dom,
    node: NodeId,
    data: &ElementData,
    shadow: &crate::shadow_js::DocumentShadow,
) -> impl Iterator<Item = NodeId> + 'a {
    let flat = if data.is_html("slot") {
        let root = dom.subtree_root(node);
        if shadow.manual_roots.contains(&root) {
            Some(shadow.manual_slot_children(dom, node))
        } else {
            Some(dom.flat_children(node))
        }
    } else if data.shadow_root.is_some() {
        Some(dom.flat_children(node))
    } else {
        None
    };
    let plain = flat.is_none().then(|| dom.children(node));
    flat.into_iter().flatten().chain(plain.into_iter().flatten())
}

pub(crate) use crate::style_parallel::compute_styles;

#[path = "tree_build_images.rs"]
pub(crate) mod build_images;

// ----- layout input -----

/// A picture an `<img>` names, by URL.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ImageState {
    Pending,
    Raster { handle: ImageHandle, size: Size },
    Svg { handle: SvgHandle, size: Size, intrinsic: crate::svg_embed::SvgIntrinsic },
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
    /// Decoded RGBA pixels by image index (bounded; used by `CanvasRenderingContext2D.drawImage`).
    pub raster_rgba: HashMap<usize, (u32, u32, Vec<u8>)>,
    /// The markup of entries that decoded as SVG, for SVG sources that inline them.
    pub svg_text: HashMap<usize, String>,
    /// Inline `<svg>` elements, registered when the document was read.
    pub svgs: HashMap<NodeId, (SvgHandle, Size)>,
    /// Live `<video>` elements with a presented frame handle and natural size.
    pub videos: HashMap<NodeId, (VideoHandle, Size)>,
    /// Sizes the last rendering update measured (`remembered_size.rs`): the child document's
    /// content size of a `frame-sizing` `<iframe>`, and last remembered content-box sizes.
    pub frame_natural: HashMap<NodeId, Size>,
    pub remembered: HashMap<NodeId, Size>,
    /// The density of the `srcset` candidate an `<img>` selected, when it is not `1x`.
    pub densities: HashMap<NodeId, f32>,
    /// The EXIF orientation (2-8) a raster picture was turned upright from, by entry.
    pub exif: HashMap<usize, u8>,
    /// The pixels of those pictures as stored, unturned, for `image-orientation: none`.
    pub unoriented: HashMap<usize, ImageHandle>,
    /// Whether some style asks for `image-orientation: none`.
    pub wants_unoriented: bool,
}

impl Pictures {
    /// Records the density of the candidate `img` selected (`1x` is not stored).
    pub(crate) fn set_density(&mut self, img: NodeId, density: f32) {
        if density > 0.0 && density.is_finite() && density != 1.0 {
            self.densities.insert(img, density);
        } else {
            self.densities.remove(&img);
        }
    }

    /// Raster entry `idx` as a box with `image-orientation: none` shows it: the handle of its
    /// unturned pixels and their size, once they are uploaded. An image document never comes
    /// here (its `<img>` has `from-image`).
    pub(crate) fn raster_for(&self, idx: usize, handle: ImageHandle, size: Size, style: &ComputedStyle) -> (ImageHandle, Size) {
        if style.inherited.image_orientation() != makepad_web_css::ImageOrientation::None {
            return (handle, size);
        }
        match (self.exif.get(&idx), self.unoriented.get(&idx)) {
            (Some(5..=8), Some(&h)) => (h, Size::new(size.height, size.width)),
            (Some(_), Some(&h)) => (h, size),
            _ => (handle, size),
        }
    }

    /// A picture's natural `size` as `img` shows it: divided by its candidate's density.
    pub(crate) fn density_scaled(&self, img: NodeId, size: Size) -> Size {
        build_images::scale_by_density(size, self.densities.get(&img).copied().unwrap_or(1.0))
    }

    fn resolve_svg_bg_sizes(&self, images: &[BackgroundImage], sizes: &mut Vec<BackgroundSize>) {
        let mut adjusted = false;
        let mut next: Vec<BackgroundSize> = Vec::new();
        for (i, img) in images.iter().enumerate() {
            let cur = sizes.get(i % sizes.len().max(1)).cloned().unwrap_or(BackgroundSize::Auto);
            let mut out = cur.clone();
            if let BackgroundImage::Url(url) = img {
                if let Some(ImageState::Svg { intrinsic, .. }) = self.background_urls.get(url).map(|&idx| self.states[idx]) {
                    if intrinsic.abs_w.is_none() && intrinsic.abs_h.is_none() && intrinsic.has_viewbox {
                        if matches!(cur, BackgroundSize::Auto | BackgroundSize::Explicit(LengthOrAuto::Auto, LengthOrAuto::Auto)) {
                            out = BackgroundSize::Contain;
                        }
                    } else if !intrinsic.has_viewbox && (intrinsic.abs_w.is_none() || intrinsic.abs_h.is_none()) {
                        let full = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
                        let iw = intrinsic.abs_w.map_or(full.clone(), LengthOrAuto::px);
                        let ih = intrinsic.abs_h.map_or(full.clone(), LengthOrAuto::px);
                        out = match cur.clone() {
                            BackgroundSize::Cover | BackgroundSize::Contain => BackgroundSize::Explicit(full.clone(), full),
                            BackgroundSize::Auto => BackgroundSize::Explicit(iw, ih),
                            BackgroundSize::Explicit(w, h) => BackgroundSize::Explicit(
                                if w == LengthOrAuto::Auto { iw } else { w },
                                if h == LengthOrAuto::Auto { ih } else { h },
                            ),
                        };
                    }
                }
            }
            if out != cur {
                if !adjusted {
                    adjusted = true;
                    next = (0..i).map(|j| sizes.get(j % sizes.len().max(1)).cloned().unwrap_or(BackgroundSize::Auto)).collect();
                }
            }
            if adjusted {
                next.push(out);
            }
        }
        if adjusted {
            *sizes = next;
        }
    }

    fn used_style(&self, style: &ComputedStyle) -> ComputedStyle {
        let mut used = style.clone();
        let bs = &mut used.box_style;
        let has_url = |images: &[BackgroundImage]| images.iter().any(|img| matches!(img, BackgroundImage::Url(_)));
        let picture = |img: &BackgroundImage| {
            let BackgroundImage::Url(url) = img else { return None };
            let idx = *self.background_urls.get(url)?;
            let (picture, natural) = match self.states[idx] {
                ImageState::Raster { handle, size } => {
                    let (handle, size) = self.raster_for(idx, handle, size, style);
                    (PictureRef::Image(handle), size)
                }
                ImageState::Svg { handle, size, .. } => (PictureRef::Svg(handle), size),
                ImageState::Pending | ImageState::Failed => return None,
            };
            Some(BgPicture { picture, natural })
        };
        if has_url(&bs.background_images) {
            let densities = build_images::background_densities(bs);
            bs.background_pictures = bs.background_images.iter().map(picture).collect();
            for (pic, d) in bs.background_pictures.iter_mut().zip(densities.iter().flatten()) {
                if let Some(pic) = pic { pic.natural = build_images::scale_by_density(pic.natural, *d); }
            }
            self.resolve_image_fallbacks(bs, style);
            self.resolve_svg_bg_sizes(&bs.background_images, &mut bs.background_sizes);
        }
        // Mask layers are images like background layers and share their table.
        if let Some(mask) = bs.mask.as_mut().filter(|mask| has_url(&mask.images)) {
            let mask = std::sync::Arc::make_mut(mask);
            mask.pictures = mask.images.iter().map(picture).collect();
            self.resolve_svg_bg_sizes(&mask.images, &mut mask.sizes);
            self.resolve_remote_svg_masks(mask);
        }
        self.resolve_remote_svg_clip(bs);
        self.resolve_remote_svg_filter(bs);
        // `::first-letter` keeps its own style on the block's: its layers resolve the same way.
        if let Some(letter) = bs.first_letter.clone().filter(|l| has_url(&l.box_style.background_images)) {
            bs.first_letter = Some(std::sync::Arc::new(self.used_style(&letter)));
        }
        used
    }
}

pub(crate) struct BuildContext<'a> {
    pub dom: &'a Dom,
    pub styles: &'a Styles,
    pub pictures: &'a Pictures,
    pub shadow: &'a crate::shadow_js::DocumentShadow,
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

/// The layout input of `node`'s subtree alone: no counters reach it from outside.
pub(crate) fn build_subtree_input(node: NodeId, cx: BuildContext<'_>) -> BuiltTree {
    let mut builder = Builder { cx, counters: CounterState::default(), owners: HashMap::new(), generated: 0 };
    BuiltTree { root: builder.element(node, 0), owners: builder.owners }
}

#[derive(Default)]
struct Replacement {
    intrinsic_size: Option<Size>,
    table_span: TableSpan,
    image: Option<ImageHandle>,
    svg: Option<SvgHandle>,
    canvas: Option<CanvasHandle>,
    video: Option<VideoHandle>,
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
        if let Some(replacement) = self.content_replacement(style) {
            return Some(element_node(id, tag, self.cx.pictures.used_style(style), vec![], replacement, marker));
        }
        let text = self.content_text(&style.box_style.content).unwrap_or_default();
        let text = LayoutInputNode::Text { id: self.generated_id(owner), text };
        Some(element_node(id, tag, self.cx.pictures.used_style(style), vec![text], Replacement::default(), marker))
    }

    /// A box whose `content` is an image (CSS Content 3 §2) shows that picture in place of its
    /// contents, as a replaced box of the picture's size at its density.
    fn content_replacement(&self, style: &ComputedStyle) -> Option<Replacement> {
        let source = build_images::content_image(&style.box_style)?;
        let mut r = Replacement::default();
        match build_images::css_image(self.cx.pictures, &source, style)? {
            build_images::CssImage::Raster(handle, size) => (r.image, r.intrinsic_size) = (Some(handle), Some(size)),
            build_images::CssImage::Svg(handle, size) => (r.svg, r.intrinsic_size) = (Some(handle), Some(size)),
            build_images::CssImage::Pending => r.intrinsic_size = Some(Size::ZERO),
        }
        Some(r)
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
        let mut replaced = is_replaced(data);
        if replaced && data.is_html("button") {
            let structured = matches!(
                style.box_style.display,
                Display::Contents | Display::Grid | Display::InlineGrid | Display::Flex | Display::InlineFlex
            ) || style.box_style.line_clamp.is_some()
                || style.box_style.std_line_clamp.is_some()
                || styles.before.contains_key(&node)
                || styles.after.contains_key(&node)
                || dom.children(node).any(|c| styles.elements.get(&c).is_some_and(|cs| {
                    !matches!(cs.box_style.display, Display::Inline | Display::None)
                        || cs.box_style.position != makepad_web_css::Position::Static
                        || !cs.box_style.transform.is_empty()
                }));
            if structured {
                replaced = false;
            }
        }
        let mut svg_intr = None;
        if !replaced && data.is_html("object") {
            match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                Some(ImageState::Raster { handle, size }) => {
                    let idx = self.cx.pictures.images[&node];
                    let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                    replacement.image = Some(handle);
                    replacement.intrinsic_size = Some(size);
                    replaced = true;
                }
                Some(ImageState::Svg { handle, size, intrinsic }) => {
                    replacement.svg = Some(handle);
                    replacement.intrinsic_size = Some(size);
                    svg_intr = Some(intrinsic);
                    replaced = true;
                }
                Some(ImageState::Pending) => {
                    replacement.intrinsic_size = Some(Size::ZERO);
                    replaced = true;
                }
                Some(ImageState::Failed) | None => {}
            }
        }
        let mut inline_svg_vb_only: Option<(f32, f32)> = None;
        if replaced && tag != "br" && !data.is_html("object") {
            match (data.ns, tag) {
                (Namespace::Svg, _) => {
                    if let Some(&(handle, _)) = self.cx.pictures.svgs.get(&node) {
                        replacement.svg = Some(handle);
                    }
                    let abs_w = data.attr("width").and_then(crate::svg_embed_props::parse_abs_svg_len);
                    let abs_h = data.attr("height").and_then(crate::svg_embed_props::parse_abs_svg_len);
                    let vb = data
                        .attr("viewBox")
                        .or_else(|| data.attr("viewbox"))
                        .and_then(crate::svg_embed_props::parse_svg_viewbox);
                    replacement.intrinsic_size = Some(match (abs_w, abs_h, vb) {
                        (Some(w), Some(h), _) if w > 0.0 && h > 0.0 => Size::new(w, h),
                        (Some(w), Some(h), Some((vw, vh))) if w > 0.0 && h == 0.0 => Size::new(w, w * vh / vw),
                        (Some(w), Some(h), Some((vw, vh))) if w == 0.0 && h > 0.0 => Size::new(h * vw / vh, h),
                        (Some(w), Some(h), _) => Size::new(w, h),
                        (Some(w), None, Some((vw, vh))) => Size::new(w, w * vh / vw),
                        (Some(w), None, None) => Size::new(w, 150.0),
                        (None, Some(h), Some((vw, vh))) => Size::new(h * vw / vh, h),
                        (None, Some(h), None) => Size::new(300.0, h),
                        (None, None, Some(ratio)) => {
                            inline_svg_vb_only = Some(ratio);
                            Size::ZERO
                        }
                        (None, None, None) if style.box_style.aspect_ratio.ratio.is_some() => Size::ZERO,
                        (None, None, None) => Size::new(300.0, 150.0),
                    });
                }
                (_, "img") => match self.cx.pictures.images.get(&node).map(|&i| (i, self.cx.pictures.states[i])) {
                    Some((idx, ImageState::Raster { handle, size })) => {
                        let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                        replacement.image = Some(handle);
                        replacement.intrinsic_size = Some(self.cx.pictures.density_scaled(node, size));
                    }
                    Some((_, ImageState::Svg { handle, size, intrinsic })) => {
                        replacement.svg = Some(handle);
                        replacement.intrinsic_size = Some(self.cx.pictures.density_scaled(node, size));
                        svg_intr = Some(intrinsic);
                    }
                    Some((_, ImageState::Pending)) => replacement.intrinsic_size = Some(Size::ZERO),
                    // A picture that never comes reads as its alternative text.
                    Some((_, ImageState::Failed)) | None => match data.attr("alt").filter(|alt| !alt.is_empty()) {
                        Some(alt) => {
                            let id = self.generated_id(node);
                            children.push(LayoutInputNode::Text { id, text: alt.to_string() });
                        }
                        None => replacement.intrinsic_size = Some(Size::ZERO),
                    },
                },
                (_, "embed") => match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                    Some(ImageState::Raster { handle, size }) => {
                        let idx = self.cx.pictures.images[&node];
                        let (handle, size) = self.cx.pictures.raster_for(idx, handle, size, style);
                        replacement.image = Some(handle);
                        replacement.intrinsic_size = Some(size);
                    }
                    Some(ImageState::Svg { handle, size, intrinsic }) => {
                        replacement.svg = Some(handle);
                        replacement.intrinsic_size = Some(size);
                        svg_intr = Some(intrinsic);
                    }
                    Some(ImageState::Pending) => replacement.intrinsic_size = Some(Size::ZERO),
                    Some(ImageState::Failed) | None => replacement.intrinsic_size = Some(Size::new(300.0, 150.0)),
                },
                (_, "video") => {
                    if let Some(&(handle, size)) = self.cx.pictures.videos.get(&node) {
                        replacement.video = Some(handle);
                        replacement.intrinsic_size = Some(size);
                    } else {
                        match self.cx.pictures.images.get(&node).map(|&i| self.cx.pictures.states[i]) {
                            Some(ImageState::Raster { handle, size }) => {
                                replacement.image = Some(handle);
                                replacement.intrinsic_size = Some(size);
                            }
                            Some(ImageState::Svg { handle, size, intrinsic }) => {
                                replacement.svg = Some(handle);
                                replacement.intrinsic_size = Some(size);
                                svg_intr = Some(intrinsic);
                            }
                            _ => replacement.intrinsic_size = Some(Size::new(300.0, 150.0)),
                        }
                    }
                }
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
                // A responsive `<iframe>` takes its child document's size on its `frame-sizing` axis.
                _ => replacement.intrinsic_size = Some(crate::observers_js::frame_natural_size(data, style,
                    self.cx.pictures.frame_natural.get(&node).copied())),
            }
        }
        let has_picture = replacement.image.is_some() || replacement.canvas.is_some() || replacement.video.is_some()
            || (replacement.svg.is_some() && replacement.intrinsic_size != Some(Size::new(300.0, 150.0)));
        let view_natural = replacement.intrinsic_size.filter(|_| has_picture);
        if !replaced {
            if let Some(content) = self.content_replacement(style) {
                replacement = Replacement { table_span: replacement.table_span, ..content };
                replaced = true;
            }
        }
        let list_item = style.box_style.display == Display::ListItem;
        self.counters.enter(depth as u32, style, list_item);
        let marker = if list_item { self.marker(style, styles.marker.get(&node)) } else { None };
        if !replaced {
            if let Some(before) = styles.before.get(&node) {
                children.extend(self.pseudo(node, "::before", before, depth as u32 + 1));
            }
            for child in flat_kids(dom, node, data, self.cx.shadow) {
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
        let mut used = self.cx.pictures.used_style(style);
        if let Some(view) = build_images::apply_view_box(&mut used.box_style, view_natural) {
            replacement.intrinsic_size = Some(view);
        }
        if let Some(&size) = self.cx.pictures.remembered.get(&node) { crate::observers_js::apply_remembered(&mut used, size); }
        if !replaced && data.is_html("button") && used.box_style.display == Display::Flex && used.box_style.width == LengthOrAuto::Auto {
            used.box_style.width = LengthOrAuto::MaxContent;
        }
        if let Some((vw, vh)) = inline_svg_vb_only {
            if used.box_style.aspect_ratio.auto {
                used.box_style.aspect_ratio = makepad_web_css::AspectRatio { auto: true, ratio: Some((vw, vh)) };
            }
            let is_auto_or_intrinsic = |l: &LengthOrAuto| {
                matches!(
                    l,
                    LengthOrAuto::Auto | LengthOrAuto::MaxContent | LengthOrAuto::MinContent | LengthOrAuto::FitContent(_)
                )
            };
            let has_height_constraint =
                !matches!(used.box_style.min_height, LengthOrAuto::Auto)
                    || !matches!(used.box_style.max_height, LengthOrAuto::Auto);
            if is_auto_or_intrinsic(&used.box_style.width) && is_auto_or_intrinsic(&used.box_style.height) {
                if has_height_constraint {
                    replacement.intrinsic_size = Some(Size::new(vw, vh));
                } else {
                    used.box_style.width = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
                }
            }
        }
        // CSS 2.1 §10.3.2 & SVG Integration: an `<object>` SVG without a viewBox has no
        // intrinsic ratio; omitted/percentage width resolves to 100% of the containing block
        // and omitted/percentage height defaults to 150px without scaling via a 2:1 fallback.
        if let Some(intr) = svg_intr {
            if data.is_html("object") && !intr.has_viewbox {
                if used.box_style.width == LengthOrAuto::Auto {
                    used.box_style.width = LengthOrAuto::Length(match intr.abs_w {
                        Some(w) => LengthPercentage::Px(w),
                        None => LengthPercentage::Percent(100.0),
                    });
                }
                if used.box_style.height == LengthOrAuto::Auto {
                    used.box_style.height = LengthOrAuto::px(intr.abs_h.unwrap_or(150.0));
                }
            }
            // CSS Images 3 §4.5 & §5.3.1: `object-fit` sizing for SVGs missing intrinsic dimensions.
            if intr.abs_w.is_none() && intr.abs_h.is_none() {
                if intr.has_viewbox {
                    if matches!(used.box_style.object_fit, ObjectFit::None | ObjectFit::ScaleDown) {
                        used.box_style.object_fit = ObjectFit::Contain;
                    }
                } else {
                    used.box_style.object_fit = ObjectFit::Fill;
                }
            } else if !intr.has_viewbox
                && (intr.abs_w.is_none() || intr.abs_h.is_none())
                && matches!(used.box_style.object_fit, ObjectFit::Contain | ObjectFit::Cover)
            {
                used.box_style.object_fit = ObjectFit::Fill;
            }
        }
        Some(element_node(layout_id(node), tag, used, children, replacement, marker))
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
        video: replacement.video,
        form: replacement.form,
        marker,
    }
}
