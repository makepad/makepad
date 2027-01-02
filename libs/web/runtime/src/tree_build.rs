#![forbid(unsafe_code)]
//! From the document to layout's input: the style sheets in cascade order, the
//! computed style of every rendered element, and the `LayoutInputNode` tree
//! with its generated boxes, pictures and form controls.
//!
//! Each style pass probes before/after on non-replaced elements and markers on
//! list items. Building input is a document-order walk with counter updates on
//! the elements that use them. A scroll runs neither.

use crate::dom_adapter::{is_checked, DomElement};
pub(crate) use crate::form_build::*;
use crate::js_host::WebHost;
use makepad_web_css::{
    marker_text, parse_stylesheet, BackgroundImage, BackgroundSize, BgPicture, BoxStyle, ComputedStyle,
    ContainerEntry, Content, CounterState, CssRule, Display, FastSet, LengthOrAuto,
    LengthPercentage, MediaQueryList, MediaRule, ObjectFit, PointerEvents, RuleSet, StyleEngine,
    Stylesheet, ViewportCtx,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState};
use makepad_web_layout::{LayoutInputNode, LayoutNodeId, MarkerInput, PaintContent, PaintableTree, ReplacedInput as Replacement, TableSpan};
use makepad_web_types::{
    media::VideoHandle, CanvasHandle, FormControlKind, ImageHandle, PictureRef, Size, SvgHandle, TextMeasurer,
};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;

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
    /// `:has-slotted`, which any change to a host's children can flip.
    pub has_slotted: bool,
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

/// Whether a `text-box-edge` (or `text-box`) value names the face's `cap` or `ex` height.
fn has_font_edge(css: &str) -> bool {
    css.split("text-box").skip(1).any(|rest| {
        let value = rest.split([';', '{', '}']).next().unwrap_or("");
        value.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').any(|word| word == "cap" || word == "ex")
    })
}

impl CssTraits {
    pub fn include(&mut self, other: Self) {
        self.viewport |= other.viewport;
        self.hover |= other.hover;
        self.active |= other.active;
        self.focus |= other.focus;
        self.carousel |= other.carousel;
        self.extra_images |= other.extra_images;
        self.font_units |= other.font_units;
        self.has_slotted |= other.has_slotted;
    }

    pub fn scan(&mut self, css: &str) {
        if self.viewport && self.hover && self.active && self.focus && self.carousel && self.extra_images && self.font_units && self.has_slotted {
            return;
        }
        let css = css.to_ascii_lowercase();
        if !self.font_units { self.font_units = has_font_unit(&css) || has_font_edge(&css) || css.contains("font-size-adjust"); }
        // Only a function token can name ::scroll-button(). A class containing
        // "scroll-button" would force carousel reconciliation on every DOM edit.
        self.carousel |= ["scroll-marker", "scroll-button(", "scroll-target-group"].iter().any(|k| css.contains(k));
        self.extra_images |= (css.contains("list-style") || css.contains("first-line"))
            && ["url(", "image-set(", "image("].iter().any(|k| css.contains(k));
        self.viewport |= ["@media", "vw", "vh", "vi", "vb", "vmin", "vmax", "cq", "media("].iter().any(|k| css.contains(k));
        self.hover |= css.contains(":hover");
        self.active |= css.contains(":active");
        self.focus |= css.contains(":focus");
        self.has_slotted |= css.contains(":has-slotted");
    }
}

pub(crate) struct SheetSlot {
    pub base: makepad_web_net::Url,
    /// `None` while the sheet is on its way, or when it never came.
    pub sheet: Option<Arc<Stylesheet>>,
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
                    // Faces declared in `@container` (CSS Conditional 5 §5) and `@starting-style` always apply.
                    CssRule::Container(c) => rules(&c.rules,base,vp,out),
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

    pub fn add_to(&self, engine: &mut StyleEngine, index: usize) {
        let slot = &self.slots[index];
        for &import in &slot.imports {
            self.add_to(engine, import);
        }
        let Some(sheet) = &slot.sheet else { return };
        engine.add_author_stylesheet(match &slot.media {
            Some(query) => Stylesheet {
                rules: vec![CssRule::Media(MediaRule { query: query.clone(), rules: sheet.rules.clone() })],
            },
            None => sheet.as_ref().clone(),
        });
    }
}

/// The sheets [`base_style_engine`] gives an engine before the document's own.
pub(crate) const BASE_SHEETS: usize = 2;

/// Base style engine shared by document rendering, child-iframe CSSOM, and iframe a11y:
/// UA stylesheet + constant carousel UA rules + the document's presentational hints.
pub(crate) fn base_style_engine(hints: &Stylesheet) -> StyleEngine {
    static CAROUSEL_SHEET: std::sync::OnceLock<Stylesheet> = std::sync::OnceLock::new();
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet_with_source(
        CAROUSEL_SHEET.get_or_init(|| parse_stylesheet(carousel::CAROUSEL_UA_CSS)).clone(),
        makepad_web_css::RuleOriginKind::PresentationalHint,
    );
    crate::view_transitions_css::add_ua_rules(&mut engine);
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
    parse_stylesheet(&presentational_hint_css(dom, doc))
}

/// The text of [`presentational_hints`]: equal for trees whose elements carry equal ones.
pub(crate) fn presentational_hint_css(dom: &Dom, doc: NodeId) -> String {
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
            Namespace::Html => matches!(tag, "img" | "video" | "iframe" | "embed" | "object" | "table" | "col" | "colgroup" | "td" | "th" | "hr")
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
    rules.into_iter().collect()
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

/// The border styles of each `frame` value, top right bottom left (HTML §15.3.8).
const TABLE_FRAMES: [(&str, &str); 9] = [
    ("void", "hidden"), ("above", "outset hidden hidden hidden"), ("below", "hidden hidden outset hidden"),
    ("hsides", "outset hidden outset hidden"), ("lhs", "hidden hidden hidden outset"),
    ("rhs", "hidden outset hidden hidden"), ("vsides", "hidden outset"), ("box", "outset"), ("border", "outset"),
];

/// A table's border from its `border`, `frame` and `rules` attributes (HTML §15.3.8), as one
/// hint for that exact combination, so that no two hints set the same longhand. `border`
/// gives the width (1px where it does not parse) and, when not zero, an outset table with
/// inset cells; `frame` gives each side's style, with a 1px black frame where `border` gives
/// no width; `rules` restyles those cells. The `rules` model on its own is the UA sheet's.
fn table_border_hints(e: &ElementData, rules: &mut BTreeSet<String>) {
    let attrs = ["border", "frame", "rules"].map(|a| (a, e.attr(a)));
    let width = attrs[0].1.map(|v| crate::html_controls::parse_integer(v).filter(|&n| n >= 0).unwrap_or(1));
    let frame = attrs[1].1.and_then(|v| TABLE_FRAMES.iter().find(|(name, _)| v.eq_ignore_ascii_case(name)));
    // The values are matched as CSS strings.
    if (width.is_none() && frame.is_none())
        || attrs.iter().filter_map(|a| a.1).any(|v| v.chars().any(|c| matches!(c, '"' | '\\') || c.is_control())) {
        return;
    }
    let selector = attrs.iter().fold(String::from("table"), |s, (a, v)| match v {
        Some(v) => format!("{s}[{a}=\"{v}\"]"),
        None => format!("{s}:not([{a}])"),
    });
    let shown = width.is_some_and(|w| w > 0);
    let width = width.filter(|&w| w > 0 || frame.is_none()).or(frame.map(|_| 1));
    let style = frame.map_or(if shown { "outset" } else { "" }, |f| f.1);
    let mut table = format!("border-color:{}", if frame.is_some() && !shown { "black" } else { "gray" });
    if let Some(w) = width { table.push_str(&format!(";border-width:{w}px")) }
    if !style.is_empty() { table.push_str(&format!(";border-style:{style}")) }
    rules.insert(format!(":where({selector}){{{table}}}"));
    if shown {
        let cells = match attrs[2].1.map(str::to_ascii_lowercase).as_deref() {
            Some("all") => "border-style:solid",
            Some("none" | "rows") => "border-style:none",
            Some("cols") => "border-block-style:none;border-inline-style:solid",
            _ => "border-style:inset",
        };
        rules.insert(format!(":where({}){{border-width:1px;{cells};border-color:gray}}", direct_cells(&selector)));
    }
}

/// The table attribute hints of a document: their rule text, and those rules indexed.
pub(crate) struct TableHints {
    css: String,
    pub(crate) rules: RuleSet,
}

impl TableHints {
    pub(crate) fn of(dom: &Dom, doc: NodeId) -> Self {
        let css = table_hint_css(dom, doc);
        Self { rules: RuleSet::from_presentational_hints(parse_stylesheet(&css)), css }
    }

    /// Brings `hints` up to date with the table attributes of `doc`. Whether the rules changed:
    /// while they did not, an element matches other hints only through its own attributes.
    /// O(document), and an index of the rules only when they changed.
    pub(crate) fn refresh(hints: &mut Option<Self>, dom: &Dom, doc: NodeId) -> bool {
        let css = table_hint_css(dom, doc);
        if hints.as_ref().is_some_and(|h| h.css == css) { return false; }
        *hints = Some(Self { rules: RuleSet::from_presentational_hints(parse_stylesheet(&css)), css });
        true
    }
}

pub(crate) fn table_hints(dom: &Dom, doc: NodeId) -> RuleSet {
    TableHints::of(dom, doc).rules
}

/// Table attributes can change through generic DOM setters. On each style
/// pass, index their current, whitelisted values as zero-specificity hints.
/// Scrolling does not rebuild or match the rules.
fn table_hint_css(dom: &Dom, doc: NodeId) -> String {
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
            for attr in ["cellspacing", "cellpadding"] {
                let Some(raw) = e.attr(attr).filter(|s| hint_number(s)) else { continue };
                let selector = format!("table[{attr}=\"{raw}\"]");
                rules.insert(if attr == "cellspacing" {
                    format!(":where({selector}){{border-spacing:{raw}px}}")
                } else {
                    format!(":where({}){{padding:{raw}px}}", direct_cells(&selector))
                });
            }
            table_border_hints(e, &mut rules);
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
                let row = if tag == "tr" { "" } else { ">tr:not([valign])" };
                rules.insert(if matches!(tag, "td" | "th") { format!(":where({base}){{vertical-align:{value}}}") } else {
                    format!(":where({base},{base}{row}>td:not([valign]),{base}{row}>th:not([valign])){{vertical-align:{value}}}")
                });
            }
        }
    }
    rules.into_iter().collect()
}

fn table_span(e: &ElementData) -> TableSpan {
    let column = e.is_html("col") || e.is_html("colgroup");
    if !column && !e.is_html("td") && !e.is_html("th") { return TableSpan::ONE }
    let parse = |name, min, max| {
        let Some(value) = e.attr(name) else { return 1 };
        let digits = value.trim_start().strip_prefix('+').unwrap_or(value.trim_start());
        let mut valid = false;
        let mut result = 0u16;
        for b in digits.bytes().take_while(u8::is_ascii_digit) {
            valid = true;
            result = result.saturating_mul(10).saturating_add(u16::from(b - b'0')).min(max);
        }
        if valid { result.max(min) } else { 1 }
    };
    if column { return TableSpan { cols: parse("span", 1, 1000), rows: 1 } }
    TableSpan { cols: parse("colspan", 1, 1000), rows: parse("rowspan", 0, 65_534) }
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

/// What the last layout gave a query container.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ContainerBox {
    /// Its content box; `None` without a box, or for one that takes no size containment.
    pub size: Option<Size>,
    /// The `position-try-fallbacks` option that placed an `anchored` container.
    pub fallback: Option<Arc<str>>,
}

impl ContainerBox {
    pub(crate) fn of(tree: &PaintableTree, node: NodeId) -> Self {
        tree.find(layout_id(node)).map_or_else(Self::default, |n| Self {
            size: (n.content != PaintContent::Inline).then(|| Size::new(n.content_box.width, n.content_box.height)),
            fallback: n.style.box_style.ext.as_ref().and_then(|e| e.anchor.as_ref()?.fallback.clone()),
        })
    }

    /// The query container of `style` with this box.
    pub(crate) fn entry(&self, style: &ComputedStyle, tree: Option<makepad_web_css::TreeCountCtx>) -> ContainerEntry {
        ContainerEntry { fallback: self.fallback.clone(), ..ContainerEntry::new(style, self.size, tree) }
    }

    pub(crate) fn shared_entry(&self, style: &Arc<ComputedStyle>, tree: Option<makepad_web_css::TreeCountCtx>) -> ContainerEntry {
        ContainerEntry { fallback: self.fallback.clone(), ..ContainerEntry::from_shared(style, self.size, tree) }
    }
}

/// Inputs from the preceding layout for the next cascade. The size map alone
/// participates in the container-query convergence loop.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ContainerState {
    pub sizes: HashMap<NodeId, ContainerBox>,
    pub shown_auto: HashSet<NodeId>,
    pub has_effects: bool,
}

impl std::ops::Deref for ContainerState {
    type Target = HashMap<NodeId, ContainerBox>;
    fn deref(&self) -> &Self::Target { &self.sizes }
}

impl ContainerState {
    pub(crate) fn defer(&self, node: NodeId, style: &ComputedStyle) -> bool {
        // Live effects need their base styles even while their events are deferred.
        !self.has_effects && (skips_children(style)
            || (auto_boundary(style) && !self.shown_auto.contains(&node)))
    }
}

impl std::ops::DerefMut for ContainerState {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.sizes }
}

impl<'a> IntoIterator for &'a mut ContainerState {
    type Item = (&'a NodeId, &'a mut ContainerBox);
    type IntoIter = std::collections::hash_map::IterMut<'a, NodeId, ContainerBox>;
    fn into_iter(self) -> Self::IntoIter { self.sizes.iter_mut() }
}

#[derive(Clone, Default)]
pub(crate) struct Styles {
    pub elements: StyleMap,
    pub before: StyleMap,
    pub after: StyleMap,
    pub marker: StyleMap,
    /// What the cascade's container queries read, refreshed after layout.
    pub containers: ContainerState,
    pub max_container_depth: usize,
    /// Elements whose current style uses automatic intrinsic sizing or
    /// visibility, including overrides sampled by the animation engine.
    pub auto_sizing: BTreeSet<NodeId>,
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
    if bs.misc.counter_reset.iter().chain(&bs.misc.counter_increment).chain(&bs.misc.counter_set).any(|(n, _)| n != "list-item") {
        return true;
    }
    matches!(&bs.misc.content, Content::Items(items) if items.iter().any(|it| matches!(
        it,
        makepad_web_css::ContentItem::Counter { .. }
            | makepad_web_css::ContentItem::Counters { .. }
            | makepad_web_css::ContentItem::Quote { .. }
    )))
}

impl Styles {
    /// Drops the styles of freed nodes.
    pub(crate) fn forget(&mut self, freed: &FastSet<NodeId>) {
        for map in [&mut self.elements, &mut self.before, &mut self.after, &mut self.marker] { map.forget(freed); }
        self.containers.retain(|n, _| !freed.contains(n));
        self.containers.shown_auto.retain(|n| !freed.contains(n));
        self.auto_sizing.retain(|n| !freed.contains(n));
    }

    pub(crate) fn auto_sized_elements(&self) -> impl Iterator<Item = (NodeId, &ComputedStyle)> {
        self.auto_sizing.iter().filter_map(|&node| Some((node, self.elements.get(&node)?)))
    }

    /// Records whether `style` introduces named CSS counters, numbered list markers, or quotes.
    pub(crate) fn note_counters_or_quotes(&mut self, style: &ComputedStyle) {
        if !self.has_named_counters_or_quotes && style_uses_named_counters_or_quotes(style) {
            self.has_named_counters_or_quotes = true;
        }
    }

    /// Inserts an element's computed style and maintains [`Self::auto_sizing`],
    /// [`Self::has_named_counters_or_quotes`], and [`Self::has_extra_images`].
    pub(crate) fn insert_element(&mut self, node: NodeId, style: ComputedStyle) {
        self.insert_element_arc(node, Arc::new(style));
    }

    /// [`Self::insert_element`] for a style other holders may share.
    pub(crate) fn insert_element_arc(&mut self, node: NodeId, style: Arc<ComputedStyle>) {
        let auto = crate::observers_js::style_uses_auto_sizing(&style);
        if !self.has_extra_images
            && ((style.box_style.display == Display::ListItem
                && style.inherited.ext.as_deref().is_some_and(|e| e.extra(makepad_web_css::PropId::ListStyleImage).is_some()))
                || style.box_style.ext.as_deref().is_some_and(|e| e.first_line.is_some()))
        {
            self.has_extra_images = true;
        }
        self.note_counters_or_quotes(&style);
        let replaced = self.elements.insert_arc(node, style).is_some();
        if auto { self.auto_sizing.insert(node); }
        else if replaced { self.auto_sizing.remove(&node); }
    }

    /// Drops every style and returns the maps' storage (no animation needs base styles).
    pub(crate) fn clear_and_shrink(&mut self) {
        for map in [&mut self.elements, &mut self.before, &mut self.after, &mut self.marker] {
            map.clear_and_shrink();
        }
        self.containers = ContainerState::default();
        self.max_container_depth = 0;
        self.auto_sizing.clear();
        self.has_named_counters_or_quotes = false;
        self.has_extra_images = false;
    }

    /// Returns the spare capacity of the maps after nodes left the document.
    pub(crate) fn shrink_to_fit(&mut self) {
        for map in [&mut self.elements, &mut self.before, &mut self.after, &mut self.marker] {
            map.shrink_to_fit();
        }
        self.containers.shrink_to_fit();
    }
}

/// The query containers above `node`, outermost first, as the full pass stacks them.
pub(crate) fn container_ancestors_for(host: &WebHost, node: NodeId) -> Vec<ContainerEntry> {
    let dynamic = std::iter::once(&host.engine).chain(host.shadow.shadow_engines.values()).any(|e| e.has_dynamic_container_queries());
    container_ancestors_in(&host.styles, &host.base_styles, &host.page.dom, node, dynamic)
}

/// The query containers above node, outermost first, using their unanimated names and types.
pub(crate) fn container_ancestors_in(styles: &Styles, base: &Styles, dom: &Dom, node: NodeId, need_tree: bool) -> Vec<ContainerEntry> {
    let mut out = Vec::new();
    collect_container_ancestors(styles, base, dom, node, need_tree, &mut out);
    out
}

/// Reuse the walk's scratch storage across independent restyle roots.
pub(crate) fn collect_container_ancestors(
    styles: &Styles, base: &Styles, dom: &Dom, node: NodeId, need_tree: bool, out: &mut Vec<ContainerEntry>,
) {
    out.clear();
    if styles.containers.is_empty() { return; }
    for a in crate::shadow_js::flat_ancestors(dom, node) {
        let Some(container) = styles.containers.get(&a) else { continue };
        let Some(style) = base.elements.get_arc(&a).or_else(|| styles.elements.get_arc(&a)) else { continue };
        out.push(container.shared_entry(style,
            need_tree.then(|| makepad_web_css::TreeCountCtx::for_element(DomElement::scoped(dom, a)))));
    }
    out.reverse();
}

/// A skipped or hidden subtree loses the styles of its flat descendants,
/// including light children projected into slots. Detaching a DOM subtree
/// instead takes its shadow roots and all its children, assigned or not.
pub(crate) fn prune_cached_styles(host: &mut WebHost, root: NodeId, include_root: bool, prune_owners: bool) {
    let dom = &host.page.dom;
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if prune_owners {
            stack.extend(dom.shadow_root(n));
            stack.extend(dom.children(n));
        } else if let Some(data) = dom.element_data(n) {
            stack.extend(flat_kids(dom, n, data, &host.shadow));
        } else {
            stack.extend(dom.children(n));
        }
        if n == root && !include_root { continue; }
        host.styles.elements.remove(&n);
        host.styles.auto_sizing.remove(&n);
        host.styles.before.remove(&n);
        host.styles.after.remove(&n);
        host.styles.marker.remove(&n);
        host.styles.containers.remove(&n);
        if prune_owners { host.dirty.detached_owners.insert(n); }
    }
}

/// The text a button shows: its descendants' text, without what is never
/// rendered (`<style>`, `<script>`, `<template>` and `display: none` subtrees).
fn rendered_text<'a>(dom: &'a Dom, styles: &Styles, node: NodeId) -> Cow<'a, str> {
    let Some(first) = dom.first_child(node) else { return Cow::Borrowed("") };
    if Some(first) == dom.last_child(node) {
        if let Some(NodeData::Text(text)) = dom.node(first).map(|n| &n.data) {
            return Cow::Borrowed(text);
        }
    }
    let mut out = String::new();
    let mut path = vec![dom.children(node)];
    while let Some(kids) = path.last_mut() {
        let Some(child) = kids.next() else { path.pop(); continue };
        match dom.node(child).map(|n| &n.data) {
            Some(NodeData::Text(text)) => out.push_str(text),
            Some(NodeData::Element(e)) if !matches!(e.tag.as_str(), "style" | "script" | "template")
                && !styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::None || skips_children(s)) =>
                path.push(dom.children(child)),
            _ => {}
        }
    }
    Cow::Owned(out)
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

/// Whether the box of `e`, styled `style`, stands for content of its own, with no boxes for its
/// children or pseudo-elements: a checkbox or radio button without its native look is a plain box,
/// and a list box holds its options.
pub(crate) fn is_replaced_box(e: &ElementData, style: &ComputedStyle) -> bool {
    is_replaced(e) && !list_box::is_list_box(e) && !(style.box_style.paint.appearance_none && e.is_html("input")
        && matches!(crate::form_build::input_type(e).as_str(), "checkbox" | "radio"))
}

/// The children of `node` in the flat tree, allocating only for a shadow
/// host or a slot.
pub(crate) fn flat_kids<'a>(
    dom: &'a Dom,
    node: NodeId,
    data: &ElementData,
    _: &crate::shadow_js::DocumentShadow,
) -> FlatChildren<'a> {
    if data.is_html("slot") || data.shadow_root.is_some() {
        FlatChildren::Projected(dom.flat_children(node).into_iter())
    } else {
        FlatChildren::Direct(dom.children(node))
    }
}

pub(crate) enum FlatChildren<'a> {
    Direct(makepad_web_dom::tree::Children<'a>),
    Projected(std::vec::IntoIter<NodeId>),
}

impl Iterator for FlatChildren<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        match self {
            Self::Direct(children) => children.next(),
            Self::Projected(children) => children.next(),
        }
    }
}

pub(crate) use crate::style_parallel::compute_styles;

#[path = "style_map.rs"]
pub(crate) mod style_map;
pub(crate) use style_map::StyleMap;

#[path = "tree_build_images.rs"]
pub(crate) mod build_images;

#[path = "tree_build_replaced.rs"]
mod replaced;

#[path = "list_box.rs"]
pub(crate) mod list_box;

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

/// A video's natural size can be known before a frame is available to paint.
pub(crate) type Videos = HashMap<NodeId, (Option<VideoHandle>, Size)>;

/// The pictures of a document, by the element that shows them.
#[derive(Default)]
pub(crate) struct Pictures {
    /// Lowercase primary families still inside their font-display block period.
    pub font_blocks: HashSet<String>,
    pub states: Vec<ImageState>,
    pub background_urls: HashMap<String, usize>,
    pub canvases: HashMap<NodeId, CanvasHandle>,
    /// Canvases whose control went to an `OffscreenCanvas`, and that one's size, which the
    /// content attributes no longer set.
    pub placeholder_sizes: HashMap<NodeId, (u32, u32)>,
    /// `img` element to its entry of `states`.
    pub images: HashMap<NodeId, usize>,
    /// Decoded RGBA pixels by image index (bounded; used by `CanvasRenderingContext2D.drawImage`).
    pub raster_rgba: HashMap<usize, (u32, u32, Arc<Vec<u8>>)>,
    /// Additional samples for wide-gamut canvas and WebGL, budgeted with `raster_rgba`.
    pub raster_samples: HashMap<usize, crate::PictureSamples>,
    /// The markup of entries that decoded as SVG, for SVG sources that inline them.
    pub svg_text: HashMap<usize, String>,
    /// Inline `<svg>` elements, registered when the document was read.
    pub svgs: HashMap<NodeId, (SvgHandle, Size)>,
    pub videos: Videos,
    /// Sizes the last rendering update measured (`remembered_size.rs`): the child document's
    /// content size of a `frame-sizing` `<iframe>`, and last remembered content-box sizes.
    pub frame_natural: HashMap<NodeId, Size>,
    pub remembered: crate::content_visibility::RememberedMap,
    pub used_contents: crate::content_visibility::UsedStamp,
    pub judged_contents: crate::content_visibility::JudgedStamp,
    /// The elements a view transition runs on, with the content size each keeps while the
    /// update callback of its transition runs.
    pub transition_scopes: HashMap<NodeId, Option<Size>>,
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
    /// The inputs of paint images, named while boxes are built.
    pub paint: crate::paint_worklet::PaintImages,
    /// Whether a box follows a shape of an inline `<svg>` (`offset-path: url()`), and so moves
    /// when one of those changes.
    pub motion_shapes: std::cell::Cell<bool>,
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

    /// `sizes` (not empty) by layer, with those of SVG images without a natural size or ratio adapted;
    /// None when they stay as they are.
    fn svg_bg_sizes(&self, images: &[BackgroundImage], sizes: &[BackgroundSize]) -> Option<Vec<BackgroundSize>> {
        let mut next: Option<Vec<BackgroundSize>> = None;
        for (i, img) in images.iter().enumerate() {
            let cur = &sizes[i % sizes.len()];
            let mut fitted = None;
            if let BackgroundImage::Url(url) = img {
                if let Some(ImageState::Svg { intrinsic, .. }) = self.background_urls.get(url).map(|&idx| self.states[idx]) {
                    if intrinsic.abs_w.is_none() && intrinsic.abs_h.is_none() && intrinsic.has_viewbox {
                        if matches!(cur, BackgroundSize::Auto | BackgroundSize::Explicit(LengthOrAuto::Auto, LengthOrAuto::Auto)) {
                            fitted = Some(BackgroundSize::Contain);
                        }
                    } else if !intrinsic.has_viewbox && (intrinsic.abs_w.is_none() || intrinsic.abs_h.is_none()) {
                        let full = || LengthOrAuto::Length(LengthPercentage::Percent(100.0));
                        let side = |natural: Option<f32>| natural.map_or_else(full, LengthOrAuto::px);
                        let given = |set: &LengthOrAuto, natural| if *set == LengthOrAuto::Auto { side(natural) } else { set.clone() };
                        fitted = Some(match cur {
                            BackgroundSize::Cover | BackgroundSize::Contain => BackgroundSize::Explicit(full(), full()),
                            BackgroundSize::Auto => BackgroundSize::Explicit(side(intrinsic.abs_w), side(intrinsic.abs_h)),
                            BackgroundSize::Explicit(w, h) => BackgroundSize::Explicit(given(w, intrinsic.abs_w), given(h, intrinsic.abs_h)),
                        });
                    }
                }
            }
            if let Some(fitted) = fitted.filter(|fitted| fitted != cur) {
                next.get_or_insert_with(|| sizes.iter().cycle().take(i).cloned().collect()).push(fitted);
            } else if let Some(next) = &mut next {
                next.push(cur.clone());
            }
        }
        next
    }

    pub(crate) fn used_style(&self, style: &ComputedStyle) -> ComputedStyle {
        self.resolve_style(style).into_owned()
    }

    /// [`Self::used_style`] of a shared style, which is that style itself when nothing in it changes.
    fn shared_used_style(&self, style: &Arc<ComputedStyle>) -> Arc<ComputedStyle> {
        match self.resolve_style(style) {
            Cow::Owned(used) if used != **style => Arc::new(used),
            _ => Arc::clone(style),
        }
    }

    fn resolve_style<'a>(&self, style: &'a ComputedStyle) -> Cow<'a, ComputedStyle> {
        let bs = &style.box_style;
        // All remote references except background and mask images live in
        // the extension. Most boxes have no document-relative values at all.
        let has_url = |images: &[BackgroundImage]| images.iter().any(|img| matches!(img, BackgroundImage::Url(_)));
        let shows = |l: &ComputedStyle| has_url(&l.box_style.paint.background_images) || crate::paint_worklet_css::shown_by(&l.box_style);
        if bs.ext.is_none() && bs.first_letter.is_none() && bs.fx.mask.is_none()
            && bs.display != Display::ListItem && !crate::focus_js::is_inert_style(style) && !shows(style)
        {
            return Cow::Borrowed(style);
        }
        let mut used = style.clone();
        if crate::focus_js::is_inert_style(style) { Arc::make_mut(&mut used.inherited).pointer_events = PointerEvents::None; }
        let bs = &mut used.box_style;
        self.paint.use_in(self, style, bs);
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
        if has_url(&bs.paint.background_images) {
            let densities = build_images::background_densities(bs);
            bs.paint_mut().background_pictures = bs.paint.background_images.iter().map(picture).collect();
            for (pic, d) in bs.paint_mut().background_pictures.iter_mut().zip(densities.iter().flatten()) {
                if let Some(pic) = pic { pic.natural = build_images::scale_by_density(pic.natural, *d); }
            }
            self.resolve_image_fallbacks(bs, style);
            let paint = bs.paint_mut();
            if let Some(sizes) = self.svg_bg_sizes(&paint.background_images, &paint.background_sizes) { paint.background_sizes = sizes.into(); }
        }
        // Mask layers are images like background layers and share their table.
        let mask_urls = bs.fx.mask.as_ref().is_some_and(|mask| has_url(&mask.images));
        if let Some(mask) = if mask_urls { bs.fx_mut().mask.as_mut() } else { None } {
            let mask = std::sync::Arc::make_mut(mask);
            mask.pictures = mask.images.iter().map(picture).collect();
            if let Some(sizes) = self.svg_bg_sizes(&mask.images, &mask.sizes) { mask.sizes = sizes; }
            self.resolve_remote_svg_masks(mask);
        }
        self.resolve_remote_svg_clip(bs);
        self.resolve_remote_svg_filter(bs);
        // `::first-letter` and `::first-line` keep their own styles on the block's: their
        // layers resolve the same way.
        if let Some(letter) = bs.first_letter.as_ref().filter(|l| shows(l)) {
            bs.first_letter = Some(self.shared_used_style(letter));
        }
        let line = bs.ext.as_ref().and_then(|e| e.first_line.as_ref()).filter(|l| shows(l)).map(|l| self.shared_used_style(l));
        if let (Some(line), Some(ext)) = (line, bs.ext.as_mut()) { ext.first_line = Some(line); }
        // An `outside` marker's `list-style-image` (CSS Lists 3 §3.2), for the marker painter.
        if bs.display == Display::ListItem {
            if let Some(picture) = self.marker_picture(style, None) {
                bs.ext.get_or_insert_with(Default::default).marker_picture = Some(picture);
            }
        }
        Cow::Owned(used)
    }
}

pub(crate) struct BuildContext<'a> {
    pub dom: &'a Dom,
    pub styles: &'a Styles,
    /// The address of the document.
    pub url: &'a makepad_web_net::Url,
    pub pictures: &'a Pictures,
    pub shadow: &'a crate::shadow_js::DocumentShadow,
    /// The selectedness of the options that script or the user changed.
    pub selected: &'a HashMap<NodeId, bool>,
    /// The focused element and the caret in it, in `char`s.
    pub focus: Option<NodeId>,
    pub caret: usize,
    pub measurer: &'a mut dyn TextMeasurer,
}

pub(crate) struct BuiltTree {
    pub root: Option<LayoutInputNode>,
    /// Generated box ids to the element that owns each.
    pub owners: HashMap<LayoutNodeId, NodeId>,
    /// Each element's generated pseudo-element box ids, as built.
    pub pseudo_boxes: crate::pseudo_element_js::PseudoBoxes,
}

struct Builder<'a> {
    cx: BuildContext<'a>,
    dirty: Option<&'a mut HashSet<LayoutNodeId>>,
    previous: Option<&'a PaintableTree>,
    /// DOM invalidations not yet projected onto a layout input.
    pending: HashSet<LayoutNodeId>,
    counters: CounterState,
    owners: HashMap<LayoutNodeId, NodeId>,
    pseudo_boxes: crate::pseudo_element_js::PseudoBoxes,
    generated: u32,
    /// Scroll container to the `::scroll-marker` boxes built so far for its group.
    carousel_pending: HashMap<NodeId, Vec<(LayoutNodeId, LayoutInputNode)>>,
}

impl<'a> Builder<'a> {
    fn new(cx: BuildContext<'a>) -> Self {
        Builder { cx, dirty: None, previous: None, pending: HashSet::new(), counters: CounterState::default(), owners: HashMap::new(), pseudo_boxes: HashMap::new(), generated: 0,
            carousel_pending: HashMap::new() }
    }
}

pub(crate) fn build_input(dom_doc: NodeId, cx: BuildContext<'_>) -> BuiltTree {
    build_layout_input(dom_doc, cx, None)
}

pub(crate) fn build_layout_input<'a>(
    dom_doc: NodeId, cx: BuildContext<'a>, reuse: Option<(&'a PaintableTree, &'a mut HashSet<LayoutNodeId>)>,
) -> BuiltTree {
    let root = cx.dom.document_element(dom_doc);
    let mut builder = Builder::new(cx);
    if let Some((tree, dirty)) = reuse {
        builder.previous = Some(tree);
        builder.pending = std::mem::take(dirty);
        builder.dirty = Some(dirty);
    }
    let mut built = root.and_then(|root| builder.element(root, &mut Vec::new()));
    if let (Some(root), Some(LayoutInputNode::Element { children, .. })) = (root, built.as_mut()) {
        if !builder.cx.pictures.carousel.scrollers.is_empty() {
            builder.carousel_root(root, children);
        }
    }
    if let (Some(tree), Some(dirty)) = (builder.previous, builder.dirty) {
        // Descendants of hidden and replaced elements can change without
        // ever producing input. Preserve removals of old boxes and unknown
        // IDs. A changed parent already covers a removed child.
        dirty.extend(builder.pending.into_iter().filter(|&id| tree.index_of(id).is_some()
            || dom_node(id, &builder.owners).is_none_or(|n| builder.cx.dom.element_data(n).is_none())));
    }
    BuiltTree { root: built, owners: builder.owners, pseudo_boxes: builder.pseudo_boxes }
}

/// The layout input of `node`'s subtree alone, assigning generated box ids starting at
/// `start_pseudo_id` (`>= PSEUDO_ID_BASE`) and returning the next unused id so callers
/// splicing into a live `PaintableTree` never collide with existing generated box owners.
/// A document with carousel boxes (which sit outside their scroll containers) returns `None`.
pub(crate) fn build_subtree_input_from(node: NodeId, cx: BuildContext<'_>, start_pseudo_id: u32) -> (BuiltTree, u32) {
    if !cx.pictures.carousel.is_empty() {
        return (BuiltTree { root: None, owners: HashMap::new(), pseudo_boxes: HashMap::new() }, start_pseudo_id);
    }
    let mut builder = Builder::new(cx);
    builder.generated = start_pseudo_id.saturating_sub(PSEUDO_ID_BASE);
    let root = builder.element(node, &mut Vec::new());
    let next = PSEUDO_ID_BASE.saturating_add(builder.generated);
    (BuiltTree { root, owners: builder.owners, pseudo_boxes: builder.pseudo_boxes }, next)
}

/// One traversal stack for all the independent siblings of a block edit.
/// A generated box needs the full document's owner and counter projection.
pub(crate) fn build_sibling_inputs(nodes: &[NodeId], cx: BuildContext<'_>) -> Option<Vec<LayoutInputNode>> {
    if !cx.pictures.carousel.is_empty() { return None; }
    let mut builder = Builder::new(cx);
    let mut path = Vec::new();
    let mut inputs = Vec::with_capacity(nodes.len());
    for &node in nodes {
        inputs.push(builder.element(node, &mut path)?);
        if !builder.owners.is_empty() || !builder.pseudo_boxes.is_empty() { return None; }
    }
    Some(inputs)
}

/// Non-atomic inline boxes and display:contents have no containment boundary.
pub(crate) fn skips_children(style: &ComputedStyle) -> bool {
    !matches!(style.box_style.display, Display::Inline | Display::Contents) && style.box_style.skips_contents()
}

pub(crate) fn auto_boundary(style: &ComputedStyle) -> bool {
    crate::content_visibility::is_auto(style) && !matches!(style.box_style.display, Display::Inline | Display::Contents)
        && style.box_style.takes_layout_containment()
}

/// True when the transform properties of `a` and `b` differ.
pub(crate) fn transform_props_differ(a: &BoxStyle, b: &BoxStyle) -> bool {
    let (f, g) = (&*a.fx, &*b.fx);
    !Arc::ptr_eq(&a.fx, &b.fx)
        && (f.transform != g.transform || f.translate != g.translate || f.rotate != g.rotate || f.scale != g.scale
            || f.transform_origin != g.transform_origin)
}

#[cfg(test)]
thread_local! {
    /// DOM elements materialised for layout, excluding synthetic containing blocks.
    pub(crate) static LAYOUT_ELEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One open element. Counters and generated ids follow document order across
/// child visits, including the trailing ::after and carousel siblings.
struct OpenElement<'a> {
    node: NodeId,
    children: Vec<LayoutInputNode>,
    pending: Option<FlatChildren<'a>>,
    replacement: Replacement,
    fix: replaced::ReplacedFixups,
    replaced: bool,
    rows: Option<list_box::RowSize>,
    marker: Option<Box<MarkerInput>>,
    generate_after: bool,
}

impl<'a> Builder<'a> {
    fn allocate_id(&mut self, owner: NodeId) -> LayoutNodeId {
        let id = LayoutNodeId(PSEUDO_ID_BASE + self.generated);
        self.generated += 1;
        self.owners.insert(id, owner);
        id
    }

    fn generated_id(&mut self, owner: NodeId) -> LayoutNodeId {
        let id = self.allocate_id(owner);
        if let Some(dirty) = &mut self.dirty { dirty.insert(id); }
        id
    }

    fn content_text(&self, content: &Content) -> Option<String> {
        match content {
            Content::Text(text) => Some(text.clone()),
            Content::Items(items) => Some(self.counters.text(items)),
            Content::Normal | Content::None => None,
        }
    }

    fn marker(&self, item: &ComputedStyle, style: Option<&Arc<ComputedStyle>>) -> Option<Box<MarkerInput>> {
        let content = style.map_or(&Content::Normal, |s| &s.box_style.misc.content);
        let from_content = !matches!(content, Content::Normal);
        let text = if from_content {
            // A picture is the marker in place of a text.
            let picture = || style.and_then(|s| build_images::content_image(&s.box_style)).map(|_| String::new());
            self.content_text(content).or_else(picture)?
        } else {
            marker_text(self.counters.value("list-item"), item.inherited.list_style_type)?
        };
        // A string marker is the whole marker: like `content`, it gets no gap before the item.
        let from_content = from_content || matches!(item.inherited.list_style_type, makepad_web_css::ListStyleType::Custom(_));
        let style = style.map(|s| self.cx.pictures.shared_used_style(s));
        Some(Box::new(MarkerInput { text, style, from_content }))
    }

    /// The `::backdrop` box of an element in the top layer (CSS Position 4 §4.2). It comes just
    /// before its element, so that it paints right below it in top-layer order.
    fn backdrop(&mut self, owner: NodeId) -> Option<LayoutInputNode> {
        let styles = self.cx.styles;
        let style = styles.elements.get(&owner)?.box_style.ext.as_deref()?.backdrop.as_ref()?;
        if style.box_style.display == Display::None { return None; }
        let id = self.generated_id(owner);
        self.pseudo_boxes.entry(owner).or_default()[crate::pseudo_element_js::BACKDROP_SLOT] = Some(id);
        Some(element_node(id, "::backdrop", self.cx.pictures.shared_used_style(style), Vec::new(), Replacement::default(), None))
    }

    fn pseudo(&mut self, owner: NodeId, tag: &str, style: &ComputedStyle, depth: u32) -> Option<LayoutInputNode> {
        if style.box_style.display == Display::None { return None; }
        let list_item = style.box_style.display == Display::ListItem;
        self.counters.enter(depth, style, list_item);
        let marker = if list_item { self.marker(style, None) } else { None };
        // Layout compares leaf pseudos (including their generated IDs and text)
        // with the previous input for the same owner and side.
        let side = ["::before", "::after"].iter().position(|&t| t == tag);
        let id = if let Some(slot) = side {
            let id = self.allocate_id(owner);
            self.pseudo_boxes.entry(owner).or_default()[slot] = Some(id);
            id
        } else { self.generated_id(owner) };
        if let Some(mut replacement) = self.content_replacement(style) {
            let mut used = self.cx.pictures.used_style(style);
            replaced::apply_used_view_box(&mut used.box_style, &mut replacement);
            return Some(element_node(id, tag, used, vec![], replacement, marker));
        }
        let text = self.content_text(&style.box_style.misc.content).unwrap_or_default();
        let text = LayoutInputNode::Text { id: if side.is_some() { self.allocate_id(owner) } else { self.generated_id(owner) }, text };
        Some(element_node(id, tag, self.cx.pictures.used_style(style), vec![text], Replacement::default(), marker))
    }

    /// A box whose `content` is an image (CSS Content 3 §2) shows that picture in place of its
    /// contents, as a replaced box of the picture's size at its density.
    fn content_replacement(&self, style: &ComputedStyle) -> Option<Replacement> {
        let source = build_images::content_image(&style.box_style)?;
        let mut r = Replacement::default();
        match build_images::css_image(self.cx.pictures, &source, style)? {
            build_images::CssImage::Raster(handle, size) => (r.content, r.intrinsic_size) = (Some(PaintContent::Image(handle)), Some(size)),
            build_images::CssImage::Svg(handle, size) => (r.content, r.intrinsic_size) = (Some(PaintContent::Svg(handle)), Some(size)),
            build_images::CssImage::Pending => r.intrinsic_size = Some(Size::ZERO),
        }
        Some(r)
    }

    fn element(&mut self, node: NodeId, path: &mut Vec<OpenElement<'a>>) -> Option<LayoutInputNode> {
        debug_assert!(path.is_empty());
        path.push(self.open_element(node, 0)?);
        loop {
            let child_depth = path.len();
            let top = path.last_mut()?;
            if let Some(child) = top.pending.as_mut().and_then(Iterator::next) {
                match self.cx.dom.node(child).map(|n| &n.data) {
                    Some(NodeData::Text(text)) =>
                        top.children.push(LayoutInputNode::Text { id: layout_id(child), text: text.clone() }),
                    Some(NodeData::Element(_)) => {
                        if let Some(frame) = self.open_element(child, child_depth) {
                            path.push(frame);
                        } else {
                            // A hidden child has no layout input. Invalidate the
                            // actual parent that omitted it, including on removal
                            // of an old box or collapse through display: contents.
                            if let Some(dirty) = &mut self.dirty {
                                if self.pending.remove(&layout_id(child)) { dirty.insert(layout_id(top.node)); }
                            }
                            if !self.cx.pictures.carousel.scrollers.is_empty() {
                                self.carousel_siblings(child, child_depth as u32, None, &mut top.children);
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let frame = path.pop()?;
            let node = frame.node;
            let built = self.close_element(frame, child_depth - 1);
            let backdrop = self.backdrop(node);
            let Some(parent) = path.last_mut() else { return Some(built) };
            parent.children.extend(backdrop);
            if self.cx.pictures.carousel.scrollers.is_empty() {
                parent.children.push(built);
            } else {
                self.carousel_siblings(node, (child_depth - 1) as u32, Some(built), &mut parent.children);
            }
        }
    }

    fn open_element(&mut self, node: NodeId, depth: usize) -> Option<OpenElement<'a>> {
        let (dom, styles) = (self.cx.dom, self.cx.styles);
        let data = dom.element_data(node)?;
        let style = styles.elements.get(&node)?;
        if style.box_style.display == Display::None {
            return None;
        }
        let skip = skips_children(style) || (auto_boundary(style)
            && self.cx.pictures.remembered.get(&node).and_then(|r| r.skipped) != Some(false));
        let mut children = Vec::new();
        let mut replacement = Replacement::default();
        let mut replaced = is_replaced_box(data, style) && !(data.is_html("button") && self.structured_button(node, style));
        let fix = self.replaced_content(node, data, style, &mut replaced, &mut replacement, &mut children)?;
        let parts = style.box_style.ext.as_ref().and_then(|e| e.control_parts.as_deref());
        if let Some(makepad_web_css::ua::ControlParts::Slider { track, fill }) = parts {
            // The track replaces the meter's or progress bar's fallback text.
            replaced = true;
            let track_id = self.generated_id(node);
            let fill = element_node(self.generated_id(node), "::slider-fill", self.cx.pictures.used_style(fill),
                Vec::new(), Replacement::default(), None);
            children.push(element_node(track_id, "::slider-track", self.cx.pictures.used_style(track),
                vec![fill], Replacement::default(), None));
        } else if data.is_html("input") && style.box_style.paint.appearance_none
            && style.box_style.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::Appearance)) == Some("base")
            && data.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("color"))
        {
            if let Some(FormControlKind::TextInput { value, .. }) = replacement.content.as_ref().and_then(PaintContent::form) {
                let mut swatch = style.anonymous_block();
                swatch.box_style.width = LengthOrAuto::Stretch(None);
                swatch.box_style.height = LengthOrAuto::Stretch(None);
                swatch.box_style.paint_mut().background_color = makepad_web_css::parse_color_str(value).unwrap_or(makepad_web_types::Color::BLACK);
                replacement.content = None;
                children.push(element_node(self.generated_id(node), "::color-swatch", swatch, Vec::new(), Replacement::default(), None));
            }
        }
        if !replaced {
            if let Some(content) = self.content_replacement(style) {
                replacement = content;
                replaced = true;
            }
        }
        let list_item = style.box_style.display == Display::ListItem;
        self.counters.enter(depth as u32, style, list_item);
        let mut marker = if list_item { self.marker(style, styles.marker.get_arc(&node)) } else { None };
        // `::marker { content: ... }` (`none` included) replaces any `list-style-image`.
        let custom_marker = styles.marker.get(&node).filter(|m| list_item && !matches!(m.box_style.misc.content, Content::Normal));
        if list_item && !replaced {
            if let Some(image) = self.inside_marker_image(node, style, custom_marker) {
                children.push(image);
                marker = None;
            }
        }
        if !self.cx.pictures.carousel.marker_of.is_empty() {
            self.carousel_marker(node, depth as u32 + 1);
        }
        let rows = (!replaced && list_box::is_list_box(data)).then(|| {
            if skip { list_box::RowSize::default() } else { self.list_rows(node, &mut children) }
        });
        let generate_after = !skip && !replaced && rows.is_none();
        let mut pending = None;
        if skip && !replaced && rows.is_none() {
            // Keep the boundary's child identities for geometry and keyboard
            // navigation. Their contents and generated text stay deferred.
            for child in flat_kids(dom, node, data, self.cx.shadow) {
                let Some(e) = dom.element_data(child) else { continue };
                let placeholder = if let Some(s) = styles.elements.get(&child) {
                    if s.box_style.display == Display::None { continue; }
                    s.anonymous_block()
                } else {
                    style.anonymous_block()
                };
                children.push(element_node(layout_id(child), &e.tag, placeholder, Vec::new(), Replacement::default(), None));
            }
        }
        if generate_after {
            if let Some(before) = styles.before.get(&node) {
                children.extend(self.pseudo(node, "::before", before, depth as u32 + 1));
            }
            if let Some(makepad_web_css::ua::ControlParts::Checkmark(mark)) = parts {
                children.extend(self.pseudo(node, "::checkmark", mark, depth as u32 + 1));
            }
            // A `<details>` (HTML §15.5.5) shows its first `<summary>` first, and while it is closed
            // nothing else: a generated "Details" stands in for a missing summary.
            let details = data.is_html("details");
            let summary = details.then(|| dom.children(node).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("summary")))).flatten();
            let open = !details || data.attr("open").is_some();
            if !open && summary.is_none() {
                children.push(LayoutInputNode::Text { id: self.generated_id(node), text: "Details".to_string() });
            }
            let kids = flat_kids(dom, node, data, self.cx.shadow);
            if details {
                let rest = kids.filter(move |&c| open && Some(c) != summary);
                let ordered: Vec<_> = summary.into_iter().chain(rest).collect();
                pending = Some(FlatChildren::Projected(ordered.into_iter()));
            } else {
                // A small group can fit in less than Vec's first growth
                // step. Do not count the entire list just to size it.
                if children.is_empty() {
                    let count = match &kids {
                        FlatChildren::Direct(_) => dom.children(node).take(4).count(),
                        FlatChildren::Projected(projected) => projected.len(),
                    };
                    if count < 4 { children.reserve_exact(count); }
                }
                pending = Some(kids);
            }
        }
        Some(OpenElement { node, children, pending, replacement, fix, replaced, rows, marker, generate_after })
    }

    fn close_element(&mut self, frame: OpenElement<'_>, depth: usize) -> LayoutInputNode {
        #[cfg(test)]
        LAYOUT_ELEMENTS.set(LAYOUT_ELEMENTS.get() + 1);
        let OpenElement { node, mut children, mut replacement, fix, replaced, rows, marker, generate_after, .. } = frame;
        let (dom, styles) = (self.cx.dom, self.cx.styles);
        let data = dom.element_data(node).expect("open element");
        let style = &styles.elements[&node];
        let custom_marker = styles.marker.get(&node).filter(|m| style.box_style.display == Display::ListItem
            && !matches!(m.box_style.misc.content, Content::Normal));
        if generate_after {
            if let Some(after) = styles.after.get(&node) {
                children.extend(self.pseudo(node, "::after", after, depth as u32 + 1));
            }
        }
        self.counters.leave(depth as u32);
        let mut used = self.cx.pictures.resolve_style(style);
        if !self.cx.pictures.font_blocks.is_empty() && !matches!(replacement.content, Some(PaintContent::Form(_)))
            && style.inherited.font_family.first().is_some_and(|family| self.cx.pictures.font_blocks.contains(&family.to_lowercase()))
        {
            Arc::make_mut(&mut used.to_mut().inherited).color = makepad_web_types::Color::TRANSPARENT;
        }
        if data.is_html("html") && dom.parent(node).is_some_and(|doc| dom.quirks_mode(doc) == makepad_web_dom::QuirksMode::Quirks) {
            used.to_mut().box_style.ext.get_or_insert_with(Default::default).quirks_root = true;
        }
        if replaced || custom_marker.is_some() {
            let own = custom_marker.filter(|_| !replaced).and_then(|own| self.cx.pictures.marker_picture(style, Some(own)));
            if own.is_some() || used.box_style.ext.is_some() {
                used.to_mut().box_style.ext.get_or_insert_with(Default::default).marker_picture = own;
            }
        }
        self.adjust_replaced(node, data, replaced, &mut used, &mut replacement, fix);
        if let Some(row) = rows { self.size_list_box(node, data, row, used.to_mut()); }
        let motion = used.box_style.motion_path()
            .and_then(|css| crate::svg_geometry::named_motion_path(dom, styles, self.cx.url, self.cx.measurer, node, css));
        let follows = motion.is_some();
        if follows {
            self.cx.pictures.motion_shapes.set(true);
            used.to_mut().box_style.ext.get_or_insert_with(Default::default).set_extra(makepad_web_css::PropId::OffsetPath, motion);
        }
        // A break reads only style. A control's label, focus, selection, caret or
        // active state can change independently of its element's attributes.
        if let Some(dirty) = &mut self.dirty {
            let changed = replaced && !data.is_html("br") && (!children.is_empty()
                || replacement.natural.is_some()
                || !self.previous.and_then(|tree| tree.find(layout_id(node))).is_some_and(|old|
                    replacement.intrinsic_size == old.intrinsic_size() && replacement.content_for(&data.tag) == Some(&old.content)));
            if self.pending.remove(&layout_id(node)) || changed || follows || rows.is_some()
                || dom.dirty_bits(node) & makepad_web_dom::DIRTY_SELF != 0
            {
                dirty.insert(layout_id(node));
            }
        }
        let used = match used {
            Cow::Owned(used) if &used != style.as_ref() => Arc::new(used),
            _ => style.clone(),
        };
        LayoutInputNode::Element {
            id: layout_id(node), tag: data.tag.clone(), style: used, children, table_span: table_span(data),
            replaced: replacement, marker,
        }
    }
}

fn element_node(
    id: LayoutNodeId,
    tag: &str,
    style: impl Into<Arc<ComputedStyle>>,
    children: Vec<LayoutInputNode>,
    replacement: Replacement,
    marker: Option<Box<MarkerInput>>,
) -> LayoutInputNode {
    LayoutInputNode::Element {
        id,
        tag: tag.into(),
        style: style.into(),
        children,
        table_span: TableSpan::ONE,
        replaced: replacement,
        marker,
    }
}

#[test]
fn a_style_that_pictures_leave_alone_is_shared() {
    let mut pictures = Pictures::default();
    let mut style = ComputedStyle::default();
    let plain = Arc::new(style.clone());
    assert!(Arc::ptr_eq(&pictures.shared_used_style(&plain), &plain));

    pictures.states.push(ImageState::Raster { handle: ImageHandle(4), size: Size::new(10., 6.) });
    pictures.background_urls.insert("l.png".into(), 0);
    style.box_style.paint_mut().background_images = vec![BackgroundImage::Url("l.png".into())];
    let pictured = Arc::new(style);
    let used = pictures.shared_used_style(&pictured);
    assert!(!Arc::ptr_eq(&used, &pictured));
    assert_eq!(*used, pictures.used_style(&pictured));
}
