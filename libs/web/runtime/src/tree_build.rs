#![forbid(unsafe_code)]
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
    /// CSS Overflow 5 carousels: scroll markers, scroll buttons, scroll target groups.
    pub carousel: bool,
    /// Pictures named outside the element maps: a `list-style` image or a `::first-line` one.
    pub extra_images: bool,
    pub font_units: bool,
}

fn has_font_unit(css: &str) -> bool {
    let bytes = css.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if !b.is_ascii_digit() && b != b'.' { continue; }
        let tail = &bytes[i + 1..];
        for unit in [b"ex".as_slice(), b"ch", b"ic", b"cap"] {
            if tail.get(..unit.len()).is_some_and(|s| s.eq_ignore_ascii_case(unit))
                && tail.get(unit.len()).is_none_or(|&b| b.is_ascii() && !b.is_ascii_alphanumeric()
                    && !matches!(b, b'_' | b'-' | b'\\')) {
                return true;
            }
        }
    }
    false
}

impl CssTraits {
    pub fn scan(&mut self, css: &str) {
        if self.viewport && self.hover && self.active && self.focus && self.carousel && self.extra_images && self.font_units {
            return;
        }
        let css = css.to_ascii_lowercase();
        if !self.font_units { self.font_units = has_font_unit(&css); }
        self.carousel |= ["scroll-marker", "scroll-button", "scroll-target-group"].iter().any(|k| css.contains(k));
        self.extra_images |= (css.contains("list-style") || css.contains("first-line"))
            && ["url(", "image-set(", "image("].iter().any(|k| css.contains(k));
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

    /// An engine holding the user-agent sheet, the constant carousel UA rules,
    /// the document's dynamic presentational hints, and every sheet that has arrived.
    pub fn engine(&self, hints: &Stylesheet) -> StyleEngine {
        let mut engine = base_style_engine(hints);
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

/// Base style engine shared by document rendering, child-iframe CSSOM, and iframe a11y:
/// UA stylesheet + constant carousel UA rules + the document's presentational hints.
pub(crate) fn base_style_engine(hints: &Stylesheet) -> StyleEngine {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet_with_source(
        parse_stylesheet(carousel::CAROUSEL_UA_CSS),
        makepad_web_css::RuleOriginKind::PresentationalHint,
    );
    engine.set_presentational_hints(hints.clone());
    engine
}

fn hint_number(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && raw.parse::<f32>().is_ok_and(f32::is_finite)
}

/// Width and height hints have their own invalidation in the runtime (stored in
/// `StyleEngine::pres_hints` so updating them never rebuilds author sheets).
pub(crate) fn presentational_hints(dom: &Dom, doc: NodeId) -> Stylesheet {
    let mut rules = BTreeSet::new();
    for node in dom.descendants(doc) {
        let Some(e) = dom.element_data(node) else { continue };
        let tag = e.tag.as_str();
        if e.is_html("iframe") && e.attr("frameborder") == Some("0") {
            rules.insert(":where(iframe[frameborder=\"0\"]){border:0}".to_string());
        }
        // A `wrap="off"` text control does not wrap (the HTML rendering rules).
        if let Some(off) = e.attr("wrap").filter(|w| e.is_html("textarea") && w.eq_ignore_ascii_case("off")) {
            rules.insert(format!(":where(textarea[wrap=\"{off}\"]){{white-space:pre;overflow-wrap:normal}}"));
        }
        let is_image_input = e.ns == Namespace::Html && tag == "input" && input_type(e) == "image";
        let sized = match e.ns {
            Namespace::Html => matches!(tag, "img" | "video" | "iframe" | "embed" | "object" | "table" | "td" | "th" | "hr")
                || is_image_input,
            Namespace::Svg => tag == "svg",
            Namespace::MathMl => false,
        };
        if !sized { continue }
        for prop in ["width", "height"] {
            let Some(raw) = e.attr(prop) else { continue };
            let n = raw.strip_suffix("px").or_else(|| raw.strip_suffix('%')).unwrap_or(raw);
            if hint_number(n) {
                let unit = if raw.ends_with('%') { "%" } else { "px" };
                if is_image_input {
                    rules.insert(format!(":where(input[type=\"image\" i][{prop}=\"{raw}\"]){{{prop}:{n}{unit}}}"));
                } else {
                    rules.insert(format!(":where({tag}[{prop}=\"{raw}\"]){{{prop}:{n}{unit}}}"));
                }
            }
        }
    }
    let css = rules.into_iter().collect::<String>();
    parse_stylesheet(&css)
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
    /// True when at least one element uses `contain-intrinsic-*: auto` or `content-visibility: auto`.
    pub has_auto_sizing: bool,
    /// True when any element or pseudo-element in this style set uses a named CSS counter
    /// (other than `list-item`), a numbered list marker (which reads `list-item`), or CSS
    /// `open-quote`/`close-quote` generated content.
    pub has_named_counters_or_quotes: bool,
    /// True when at least one element has a `list-style-image` or `::first-line` style.
    pub has_extra_images: bool,
}

pub(crate) fn style_uses_named_counters_or_quotes(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    if bs.display == Display::ListItem
        && !matches!(
            style.inherited.list_style_type,
            makepad_web_css::ListStyleType::None
                | makepad_web_css::ListStyleType::Disc
                | makepad_web_css::ListStyleType::Circle
                | makepad_web_css::ListStyleType::Square
        )
    {
        return true;
    }
    if bs.counter_reset.iter().chain(&bs.counter_increment).chain(&bs.counter_set).any(|(n, _)| n != "list-item") {
        return true;
    }
    matches!(&bs.content, Content::Items(items) if items.iter().any(|it| matches!(
        it,
        makepad_web_css::ContentItem::Counter { .. }
            | makepad_web_css::ContentItem::Counters { .. }
            | makepad_web_css::ContentItem::Quote { .. }
    )))
}

impl Styles {
    /// Records whether `style` introduces named CSS counters, numbered list markers, or quotes.
    pub(crate) fn note_counters_or_quotes(&mut self, style: &ComputedStyle) {
        if !self.has_named_counters_or_quotes && style_uses_named_counters_or_quotes(style) {
            self.has_named_counters_or_quotes = true;
        }
    }

    /// Inserts an element's computed style and maintains [`Self::has_auto_sizing`],
    /// [`Self::has_named_counters_or_quotes`], and [`Self::has_extra_images`].
    pub(crate) fn insert_element(&mut self, node: NodeId, style: ComputedStyle) {
        if !self.has_auto_sizing
            && style.box_style.ext.is_some()
            && crate::observers_js::style_uses_auto_sizing(&style)
        {
            self.has_auto_sizing = true;
        }
        if !self.has_extra_images
            && ((style.box_style.display == Display::ListItem
                && style.inherited.ext.as_deref().is_some_and(|e| e.extra(makepad_web_css::PropId::ListStyleImage).is_some()))
                || style.box_style.ext.as_deref().is_some_and(|e| e.first_line.is_some()))
        {
            self.has_extra_images = true;
        }
        self.note_counters_or_quotes(&style);
        self.elements.insert(node, style);
    }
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

#[path = "tree_build_replaced.rs"]
mod replaced;

#[path = "carousel.rs"]
pub(crate) mod carousel;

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
    /// Entries whose answer was opaque (a no-CORS fetch whose redirect chain left the origin).
    pub opaque: std::collections::HashSet<usize>,
    /// The pixels of those pictures as stored, unturned, for `image-orientation: none`.
    pub unoriented: HashMap<usize, ImageHandle>,
    /// Whether some style asks for `image-orientation: none`.
    pub wants_unoriented: bool,
    /// The carousel boxes of the document (`carousel.rs`), rebuilt with each restyle; kept
    /// here because the builder reads it with the pictures.
    pub carousel: carousel::CarouselStyles,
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
        // `::first-letter` and `::first-line` keep their own styles on the block's: their
        // layers resolve the same way.
        if let Some(letter) = bs.first_letter.clone().filter(|l| has_url(&l.box_style.background_images)) {
            bs.first_letter = Some(std::sync::Arc::new(self.used_style(&letter)));
        }
        if let Some(line) = bs.ext.as_ref().and_then(|e| e.first_line.clone()).filter(|l| has_url(&l.box_style.background_images)) {
            let line = std::sync::Arc::new(self.used_style(&line));
            if let Some(ext) = bs.ext.as_mut() { ext.first_line = Some(line); }
        }
        // An `outside` marker's `list-style-image` (CSS Lists 3 §3.2), for the marker painter.
        if bs.display == Display::ListItem {
            if let Some(picture) = self.marker_picture(style) {
                bs.ext.get_or_insert_with(Default::default).marker_picture = Some(picture);
            }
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
    /// Scroll container to the `::scroll-marker` boxes built so far for its group.
    carousel_pending: HashMap<NodeId, Vec<(LayoutNodeId, LayoutInputNode)>>,
}

impl<'a> Builder<'a> {
    fn new(cx: BuildContext<'a>) -> Self {
        Builder { cx, counters: CounterState::default(), owners: HashMap::new(), generated: 0, carousel_pending: HashMap::new() }
    }
}

pub(crate) fn build_input(dom_doc: NodeId, cx: BuildContext<'_>) -> BuiltTree {
    let root = cx.dom.document_element(dom_doc);
    let mut builder = Builder::new(cx);
    let mut built = root.and_then(|root| builder.element(root, 0));
    if let (Some(root), Some(LayoutInputNode::Element { children, .. })) = (root, built.as_mut()) {
        if !builder.cx.pictures.carousel.scrollers.is_empty() {
            builder.carousel_root(root, children);
        }
    }
    BuiltTree { root: built, owners: builder.owners }
}

/// The layout input of `node`'s subtree alone, assigning generated box ids starting at
/// `start_pseudo_id` (`>= PSEUDO_ID_BASE`) and returning the next unused id so callers
/// splicing into a live `PaintableTree` never collide with existing generated box owners.
/// A document with carousel boxes (which sit outside their scroll containers) returns `None`.
pub(crate) fn build_subtree_input_from(node: NodeId, cx: BuildContext<'_>, start_pseudo_id: u32) -> (BuiltTree, u32) {
    if !cx.pictures.carousel.is_empty() {
        return (BuiltTree { root: None, owners: HashMap::new() }, start_pseudo_id);
    }
    let mut builder = Builder::new(cx);
    builder.generated = start_pseudo_id.saturating_sub(PSEUDO_ID_BASE);
    let root = builder.element(node, 0);
    let next = PSEUDO_ID_BASE.saturating_add(builder.generated);
    (BuiltTree { root, owners: builder.owners }, next)
}

#[derive(Default)]
struct Replacement {
    natural: Option<makepad_web_layout::NaturalDims>,
    intrinsic_size: Option<Size>,
    table_span: TableSpan,
    image: Option<ImageHandle>,
    svg: Option<SvgHandle>,
    canvas: Option<CanvasHandle>,
    video: Option<VideoHandle>,
    form: Option<FormControlKind>,
}

impl Replacement {
    /// The picture's natural size for `object-view-box`, excluding an SVG's default object size.
    pub(super) fn view_natural(&self) -> Option<Size> {
        let has_picture = self.image.is_some()
            || self.canvas.is_some()
            || self.video.is_some()
            || (self.svg.is_some() && self.intrinsic_size != Some(Size::new(300.0, 150.0)));
        self.intrinsic_size.filter(|_| has_picture)
    }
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
        if let Some(mut replacement) = self.content_replacement(style) {
            let mut used = self.cx.pictures.used_style(style);
            replaced::apply_used_view_box(&mut used.box_style, &mut replacement);
            return Some(element_node(id, tag, used, vec![], replacement, marker));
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
        let mut replaced = is_replaced(data) && !(data.is_html("button") && self.structured_button(node, style));
        let fix = self.replaced_content(node, data, style, &mut replaced, &mut replacement, &mut children)?;
        if !replaced {
            if let Some(content) = self.content_replacement(style) {
                replacement = Replacement { table_span: replacement.table_span, ..content };
                replaced = true;
            }
        }
        let list_item = style.box_style.display == Display::ListItem;
        self.counters.enter(depth as u32, style, list_item);
        let mut marker = if list_item { self.marker(style, styles.marker.get(&node)) } else { None };
        // `::marker { content: ... }` (`none` included) replaces any `list-style-image`.
        let custom_marker = styles.marker.get(&node).is_some_and(|m| !matches!(m.box_style.content, Content::Normal));
        if list_item && !replaced && !custom_marker {
            if let Some(image) = self.inside_marker_image(node, style) {
                children.push(image);
                marker = None;
            }
        }
        if !self.cx.pictures.carousel.marker_of.is_empty() {
            self.carousel_marker(node, depth as u32 + 1);
        }
        if !replaced {
            if let Some(before) = styles.before.get(&node) {
                children.extend(self.pseudo(node, "::before", before, depth as u32 + 1));
            }
            // A `<details>` (HTML §15.5.5) shows its first `<summary>` first, and while it is closed
            // nothing else: a generated "Details" stands in for a missing summary.
            let details = data.is_html("details");
            let summary = details.then(|| dom.children(node).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("summary")))).flatten();
            let open = !details || data.attr("open").is_some();
            if !open && summary.is_none() {
                children.push(LayoutInputNode::Text { id: self.generated_id(node), text: "Details".to_string() });
            }
            let rest = flat_kids(dom, node, data, self.cx.shadow).filter(move |&c| open && Some(c) != summary);
            for child in summary.into_iter().chain(rest) {
                match dom.node(child).map(|n| &n.data) {
                    Some(NodeData::Text(text)) => {
                        children.push(LayoutInputNode::Text { id: layout_id(child), text: text.clone() });
                    }
                    Some(NodeData::Element(_)) if depth < MAX_TREE_DEPTH => {
                        let built = self.element(child, depth + 1);
                        if self.cx.pictures.carousel.scrollers.is_empty() {
                            children.extend(built);
                        } else {
                            self.carousel_siblings(child, depth as u32 + 1, built, &mut children);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(after) = styles.after.get(&node) {
                children.extend(self.pseudo(node, "::after", after, depth as u32 + 1));
            }
        }
        self.counters.leave(depth as u32);
        let mut used = self.cx.pictures.used_style(style);
        if replaced || custom_marker {
            if let Some(ext) = used.box_style.ext.as_mut() { ext.marker_picture = None; }
        }
        self.adjust_replaced(node, data, replaced, &mut used, &mut replacement, fix);
        Some(element_node(layout_id(node), tag, used, children, replacement, marker))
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
        natural: replacement.natural,
        image: replacement.image,
        svg: replacement.svg,
        canvas: replacement.canvas,
        video: replacement.video,
        form: replacement.form,
        marker,
    }
}
