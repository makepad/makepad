#![forbid(unsafe_code)]
//! From a sanitized document to what the GPU draws, offline: the cascade over the kept tree,
//! layout's input with presentational hints, list markers and inline pictures, then
//! `compute_layout` and `build_display_list`, and over the result the link under a point and
//! text selection.
//!
//! Cost: [`PreparedHtml::new`] sanitizes and builds the style engine once per document; each
//! [`PreparedHtml::layout`] (a new width) restyles and lays out the whole kept tree, which is
//! at most the policy's node bound. Both run on a worker thread in [`crate::StaticHtmlView`].

use crate::css_sanitize::sanitize_stylesheet;
use crate::policy::{ColorSchemeMode, InlineResources, StaticHtmlPolicy};
use crate::sanitize::{sanitize, SafeData, SafeDoc, SafeElement, SafeNode};
use makepad_web_css::{
    marker_text, parse_stylesheet, ComputedStyle, Display, Overflow, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{compute_layout, HighlightRange, LayoutInputNode, LayoutNodeId, LineItem, MarkerInput, PaintableTree, TableSpan, TextFragment};
use makepad_web_paint::{build_display_list, hit_test, shift_display_list_root_scroll, ScrollShiftPlan};
use makepad_web_types::{Color, CursorKind, DisplayList, ImageHandle, Point, Size, TextMeasurer};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Layout ids from here up name the alt text of a picture that is not shown; below, an id is a
/// kept node's index plus one.
const ALT_TEXT_ID: u32 = 0x8000_0000;

/// A sanitized document with its style engine: what each layout of it starts from. Shared
/// between the UI and layout threads.
pub struct PreparedHtml {
    doc: SafeDoc,
    engine: StyleEngine,
    color_scheme: ColorSchemeMode,
}

impl PreparedHtml {
    /// Sanitizes `html` under `policy` and builds its cascade: the user agent sheet, then
    /// `base_css` (the host's paper and type, sanitized as well), then the document's own kept
    /// CSS, with the kept presentational attributes as hints below them.
    pub fn new(html: &str, base_css: &str, inline: &InlineResources, policy: &StaticHtmlPolicy) -> Self {
        let doc = sanitize(html, inline, policy);
        let mut engine = StyleEngine::new();
        let mut host_blocked = 0;
        for sheet in [sanitize_stylesheet(base_css, &mut host_blocked), doc.css.clone()] {
            if !sheet.is_empty() {
                engine.add_author_stylesheet(parse_stylesheet(&sheet));
            }
        }
        engine.set_presentational_hints(parse_stylesheet(&presentational_hints(&doc)));
        Self { doc, engine, color_scheme: policy.color_scheme }
    }

    pub fn doc(&self) -> &SafeDoc {
        &self.doc
    }

    /// Lays the document out `viewport.width` wide. The viewport's height is what `vh` and a
    /// root `height: 100%` see; with `fit`, the result's viewport is then the whole document's
    /// height, for a view as tall as its content.
    pub fn layout(&self, viewport: Size, dpi: f32, fit: bool, measurer: &mut dyn TextMeasurer) -> (PaintableTree, DisplayList) {
        self.layout_with_scheme(viewport, dpi, fit, measurer, self.color_scheme)
    }

    fn layout_with_scheme(&self, viewport: Size, dpi: f32, fit: bool, measurer: &mut dyn TextMeasurer, scheme: ColorSchemeMode) -> (PaintableTree, DisplayList) {
        let vp = ViewportCtx { width: viewport.width, height: viewport.height, dpi, dark_mode: scheme != ColorSchemeMode::Original };
        let mut builder = Builder { doc: &self.doc, engine: &self.engine, vp, counters: Vec::new() };
        let mut root = builder.node(0, None).unwrap_or_else(|| LayoutInputNode::element(1, "html", ComputedStyle::default(), Vec::new()));
        crate::colors::adapt(&mut root, scheme);
        let mut tree = compute_layout(&root, viewport, measurer);
        if fit {
            tree.viewport = Size::new(viewport.width, tree.content_size.height.max(1.0).ceil());
        }
        let list = build_display_list(&tree, tree.viewport);
        (tree, list)
    }

    pub(crate) fn into_document(
        self: Arc<Self>, viewport: Size, dpi: f32, fit: bool, measurer: &mut dyn TextMeasurer, color_scheme: ColorSchemeMode,
    ) -> StaticHtmlDocument {
        let (tree, display_list) = self.layout_with_scheme(viewport, dpi, fit, measurer, color_scheme);
        StaticHtmlDocument { prepared: self, tree, display_list, color_scheme }
    }

    /// The kept node behind a layout id.
    fn index_of(&self, id: LayoutNodeId) -> Option<u32> {
        let index = if id.0 >= ALT_TEXT_ID { id.0 - ALT_TEXT_ID } else { id.0.checked_sub(1)? };
        ((index as usize) < self.doc.nodes.len()).then_some(index)
    }

    /// The link of the kept node behind `id` or of its nearest ancestor that has one.
    pub fn link_of(&self, id: LayoutNodeId) -> Option<&str> {
        let mut index = self.index_of(id)?;
        loop {
            let node = &self.doc.nodes[index as usize];
            if let SafeData::Element(SafeElement { link: Some(link), .. }) = &node.data {
                return self.doc.links.get(*link as usize).map(String::as_str);
            }
            index = node.parent?;
        }
    }
}

/// A laid-out document: its tree for hit tests and selection, the display list drawn from it,
/// and the prepared document it came from (pictures, links, what was blocked).
pub struct StaticHtmlDocument {
    pub color_scheme: ColorSchemeMode,
    pub prepared: Arc<PreparedHtml>,
    pub tree: PaintableTree,
    pub display_list: DisplayList,
}

/// A place in the document's text: the run `(block, line, item)` of the laid-out tree and a
/// character offset in it. Ordered as the text reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPos {
    pub block: u32,
    pub line: u32,
    pub item: u32,
    pub offset: u32,
}

impl StaticHtmlDocument {
    /// The whole pipeline at once, for hosts that draw the list themselves (and for tests).
    pub fn render(html: &str, base_css: &str, inline: &InlineResources, policy: &StaticHtmlPolicy,
        viewport: Size, measurer: &mut dyn TextMeasurer) -> Self {
        let prepared = Arc::new(PreparedHtml::new(html, base_css, inline, policy));
        prepared.into_document(viewport, 1.0, false, measurer, policy.color_scheme)
    }

    pub fn blocked_remote_resources(&self) -> usize {
        self.prepared.doc.blocked_remote_resources
    }

    pub fn truncated(&self) -> bool {
        self.prepared.doc.truncated
    }

    /// The document's size: what scrolls inside the viewport.
    pub fn content_size(&self) -> Size {
        self.tree.content_size
    }

    /// The largest scroll offset on each axis.
    pub fn max_scroll(&self) -> Point {
        let (content, view) = (self.tree.content_size, self.tree.viewport);
        Point::new((content.width - view.width).max(0.0), (content.height - view.height).max(0.0))
    }

    /// Moves the viewport to `scroll`, held inside the document, in the tree and in `list` (the
    /// list drawn from it): the root scroll offset is patched in place, with nothing rebuilt.
    /// Returns where it went.
    pub fn scroll_to(&mut self, list: &mut DisplayList, scroll: Point) -> Point {
        let max = self.max_scroll();
        let scroll = Point::new(scroll.x.clamp(0.0, max.x), scroll.y.clamp(0.0, max.y));
        self.tree.viewport_scroll = scroll;
        // The sanitizer leaves no fixed or sticky boxes: only the root offset moves.
        if !shift_display_list_root_scroll(list, &ScrollShiftPlan::default(), 0, scroll, 1.0) {
            *list = build_display_list(&self.tree, self.tree.viewport);
        }
        scroll
    }

    /// The display list of the tree as it is now (its scroll and selection).
    pub fn repaint(&self) -> DisplayList {
        build_display_list(&self.tree, self.tree.viewport)
    }

    /// The validated link under `point` (in viewport px), whole and as the document gave it.
    pub fn link_at(&self, point: Point) -> Option<&str> {
        self.hover_at(point).0
    }

    /// What is under `point` (viewport px): its link, and the pointer it shows (a hand on a
    /// link, a text beam on text, else the arrow). One hit test.
    pub fn hover_at(&self, point: Point) -> (Option<&str>, CursorKind) {
        let Some(hit) = hit_test(&self.tree, point) else { return (None, CursorKind::Default) };
        let link = hit.text_node.and_then(|id| self.prepared.link_of(id)).or_else(|| self.prepared.link_of(hit.node));
        let cursor = match (link, hit.text_node) {
            (Some(_), _) => CursorKind::Pointer,
            (None, Some(_)) => CursorKind::Text,
            (None, None) => CursorKind::Default,
        };
        (link, cursor)
    }

    /// The word around `pos`: the run's characters on either side up to whitespace or
    /// punctuation (what a double click selects).
    pub fn word_at(&self, pos: TextPos) -> (TextPos, TextPos) {
        let run = self.tree.nodes.get(pos.block as usize)
            .and_then(|n| n.lines.get(pos.line as usize))
            .and_then(|l| l.items.get(pos.item as usize));
        let Some(LineItem::Text(run)) = run else { return (pos, pos) };
        let chars: Vec<char> = run.text.chars().collect();
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '\'';
        let at = (pos.offset as usize).min(chars.len());
        let start = chars[..at].iter().rposition(|&c| !word(c)).map_or(0, |i| i + 1);
        let end = chars[at..].iter().position(|&c| !word(c)).map_or(chars.len(), |i| at + i);
        (TextPos { offset: start as u32, ..pos }, TextPos { offset: end as u32, ..pos })
    }

    /// Every text run of the tree in reading order, with its key.
    fn runs(&self) -> impl Iterator<Item = ((u32, u32, u32), &TextFragment)> {
        self.tree.nodes.iter().enumerate().flat_map(|(block, node)| {
            node.lines.iter().enumerate().flat_map(move |(line, lb)| {
                lb.items.iter().enumerate().filter_map(move |(item, it)| match it {
                    LineItem::Text(t) => Some(((block as u32, line as u32, item as u32), t)),
                    _ => None,
                })
            })
        })
    }

    /// The text place nearest `point` (viewport px).
    pub fn text_position(&self, point: Point, measurer: &mut dyn TextMeasurer) -> Option<TextPos> {
        let p = Point::new(point.x + self.tree.viewport_scroll.x, point.y + self.tree.viewport_scroll.y);
        let outside = |lo: f32, hi: f32, v: f32| if v < lo { lo - v } else if v > hi { v - hi } else { 0.0 };
        let (key, run) = self.runs().min_by(|(ka, a), (kb, b)| {
            let line_a = &self.tree.nodes[ka.0 as usize].lines[ka.1 as usize].rect;
            let line_b = &self.tree.nodes[kb.0 as usize].lines[kb.1 as usize].rect;
            let da = (outside(line_a.y, line_a.bottom(), p.y), outside(a.rect.x, a.rect.right(), p.x));
            let db = (outside(line_b.y, line_b.bottom(), p.y), outside(b.rect.x, b.rect.right(), p.x));
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })?;
        let offset = self.offset_at(run, p.x, measurer);
        Some(TextPos { block: key.0, line: key.1, item: key.2, offset })
    }

    /// The character boundary of `run` nearest the document x `x`.
    fn offset_at(&self, run: &TextFragment, x: f32, measurer: &mut dyn TextMeasurer) -> u32 {
        let count = run.text.chars().count() as u32;
        let (mut lo, mut hi) = (0, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let (left, right) = (self.x_at(run, mid, measurer), self.x_at(run, mid + 1, measurer));
            if x < (left + right) * 0.5 { hi = mid } else { lo = mid + 1 }
        }
        lo
    }

    /// The document x of character boundary `offset` in `run`: its measured prefix, scaled to
    /// the width layout gave the run.
    fn x_at(&self, run: &TextFragment, offset: u32, measurer: &mut dyn TextMeasurer) -> f32 {
        let font = self.tree.fragment_font(run);
        let full = measurer.measure_width(font, &run.text);
        let end = run.text.char_indices().nth(offset as usize).map_or(run.text.len(), |(at, _)| at);
        let prefix = measurer.measure_width(font, &run.text[..end]);
        let scale = if full > 0.0 { run.rect.width / full } else { 0.0 };
        run.rect.x + prefix * scale
    }

    /// The first and last text places of the document.
    pub fn whole_text(&self) -> Option<(TextPos, TextPos)> {
        let first = self.runs().next()?.0;
        let (last, run) = self.runs().last()?;
        let end = run.text.chars().count() as u32;
        Some((TextPos { block: first.0, line: first.1, item: first.2, offset: 0 },
            TextPos { block: last.0, line: last.1, item: last.2, offset: end }))
    }

    /// Marks the text from `a` to `b` (either order) as selected in the tree, or nothing with
    /// `None`. Repaint to see it.
    pub fn set_selection(&mut self, range: Option<(TextPos, TextPos)>, measurer: &mut dyn TextMeasurer) {
        let mut ranges = Vec::new();
        if let Some((a, b)) = range {
            let (start, end) = (a.min(b), a.max(b));
            let style = Arc::new(selection_style(self.color_scheme));
            for (key, run) in self.runs() {
                let Some((from, to)) = span_of(key, run, start, end) else { continue };
                let lo = if from == 0 { run.rect.x } else { self.x_at(run, from, measurer) };
                let hi = self.x_at(run, to, measurer);
                if hi > lo {
                    ranges.push(((key.0 as usize, key.1 as usize, key.2 as usize),
                        HighlightRange { start: lo, end: hi, priority: 0, registration_order: 0, style: style.clone() }));
                }
            }
        }
        self.tree.set_highlights(ranges);
    }

    /// The text from `a` to `b` (either order): runs on one line joined, lines of one block
    /// joined by a space, blocks by a line break.
    pub fn selected_text(&self, a: TextPos, b: TextPos) -> String {
        let (start, end) = (a.min(b), a.max(b));
        let mut out = String::new();
        let mut last: Option<(u32, u32)> = None;
        for (key, run) in self.runs() {
            let Some((from, to)) = span_of(key, run, start, end) else { continue };
            match last {
                Some((block, _)) if block != key.0 => out.push('\n'),
                Some((_, line)) if line != key.1 && !out.ends_with(char::is_whitespace) => out.push(' '),
                _ => {}
            }
            out.extend(run.text.chars().skip(from as usize).take((to - from) as usize));
            last = Some((key.0, key.1));
        }
        out
    }
}

/// The selected character range of the run at `key`, between `start` and `end`.
fn span_of(key: (u32, u32, u32), run: &TextFragment, start: TextPos, end: TextPos) -> Option<(u32, u32)> {
    let k = |p: TextPos| (p.block, p.line, p.item);
    if key < k(start) || key > k(end) {
        return None;
    }
    let count = run.text.chars().count() as u32;
    let from = if key == k(start) { start.offset.min(count) } else { 0 };
    let to = if key == k(end) { end.offset.min(count) } else { count };
    (to > from).then_some((from, to))
}

/// Tint the ground under selected text, keeping the text's own colour.
fn selection_style(scheme: ColorSchemeMode) -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.inherits_color = true;
    style.box_style.paint_mut().background_color = match scheme {
        ColorSchemeMode::Original => Color::rgba(0x9e, 0xc8, 0xfb, 0xb0),
        ColorSchemeMode::AutoDark { accent: [r, g, b], .. } => Color::rgba(r, g, b, 0x55),
    };
    style
}

/// A kept element as the selector matcher sees it.
#[derive(Clone, Copy)]
struct SafeEl<'a> {
    doc: &'a SafeDoc,
    index: u32,
}

impl<'a> SafeEl<'a> {
    fn node(&self) -> &'a SafeNode {
        &self.doc.nodes[self.index as usize]
    }

    fn element(&self) -> &'a SafeElement {
        match &self.node().data {
            SafeData::Element(e) => e,
            SafeData::Text(_) => unreachable!("a SafeEl names an element"),
        }
    }

    /// Skip intervening text nodes while following sibling or parent links.
    fn walk(self, mut at: Option<u32>, step: impl Fn(&SafeNode) -> Option<u32>) -> Option<Self> {
        while let Some(index) = at {
            let node = &self.doc.nodes[index as usize];
            if let SafeData::Element(_) = node.data {
                return Some(Self { index, ..self });
            }
            at = step(node);
        }
        None
    }
}

impl SelectorElement for SafeEl<'_> {
    fn local_name(&self) -> &str {
        self.element().tag
    }
    fn id(&self) -> Option<&str> {
        self.element().attr("id")
    }
    fn has_class(self, class: &str) -> bool {
        self.element().classes.iter().any(|c| c == class)
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.element().attr(name)
    }
    fn parent_element(self) -> Option<Self> {
        self.walk(self.node().parent, |_| None)
    }
    fn prev_element_sibling(self) -> Option<Self> {
        self.walk(self.node().prev, |n| n.prev)
    }
    fn next_element_sibling(self) -> Option<Self> {
        self.walk(self.node().next, |n| n.next)
    }
    fn first_element_child(self) -> Option<Self> {
        self.walk(self.node().first_child, |n| n.next)
    }
    fn is_empty(self) -> bool {
        self.doc.children(self.index).all(|i| {
            matches!(&self.doc.nodes[i as usize].data, SafeData::Text(text) if text.is_empty())
        })
    }
    fn is_root(self) -> bool {
        self.index == 0
    }
    fn pseudo_state(self) -> PseudoState {
        PseudoState { link: self.element().link.is_some(), ..PseudoState::default() }
    }
    fn each_attr_name(&self, mut f: impl FnMut(&str)) -> bool {
        for (name, _) in &self.element().attrs {
            f(name);
        }
        true
    }
}

/// Builds layout's input from the kept tree, one computed style per rendered element.
struct Builder<'a> {
    doc: &'a SafeDoc,
    engine: &'a StyleEngine,
    vp: ViewportCtx,
    /// The `list-item` counter of each list open around the node being built.
    counters: Vec<i64>,
}

impl Builder<'_> {
    fn node(&mut self, index: u32, parent: Option<&ComputedStyle>) -> Option<LayoutInputNode> {
        let doc = self.doc;
        let node = &doc.nodes[index as usize];
        let e = match &node.data {
            SafeData::Text(text) => return Some(LayoutInputNode::text(index + 1, text)),
            SafeData::Element(e) => e,
        };
        if e.tag == "wbr" {
            return Some(LayoutInputNode::text(index + 1, "\u{200b}"));
        }
        let mut style = self.engine.compute_style(SafeEl { doc, index }, parent, &e.inline, self.vp);
        if style.box_style.display == Display::None {
            return None;
        }
        let list = matches!(e.tag, "ol" | "ul");
        if list {
            let start = (e.tag == "ol").then(|| e.attr("start").and_then(|s| s.trim().parse::<i64>().ok())).flatten();
            self.counters.push(start.map_or(0, |s| s.saturating_sub(1)));
        }
        let marker = (style.box_style.display == Display::ListItem).then(|| {
            if self.counters.is_empty() {
                self.counters.push(0);
            }
            let counter = self.counters.last_mut().expect("a counter was pushed");
            *counter = counter.saturating_add(1);
            marker_text(*counter, style.inherited.list_style_type).map(|text| MarkerInput { text, style: None, from_content: false })
        }).flatten();
        let picture = (e.tag == "img").then(|| e.image.and_then(|i| doc.images.get(i as usize).map(|img| (i, img))));
        let mut children = Vec::new();
        match picture {
            // A picture that is not shown keeps its CSS box, with its alt text in it.
            Some(None) => {
                if style.box_style.display == Display::Inline {
                    style.box_style.display = Display::InlineBlock;
                }
                style.box_style.overflow_x = Overflow::Hidden;
                style.box_style.overflow_y = Overflow::Hidden;
                if let Some(alt) = e.attr("alt").filter(|alt| !alt.trim().is_empty()) {
                    children.push(LayoutInputNode::text(ALT_TEXT_ID + index, alt));
                }
            }
            Some(Some(_)) => {}
            None => {
                children.extend(doc.children(index).filter_map(|child| self.node(child, Some(&style))));
            }
        }
        if list {
            self.counters.pop();
        }
        let tag = if matches!(picture, Some(None)) { "span" } else { e.tag };
        let mut built = LayoutInputNode::element(index + 1, tag, style, children);
        if let LayoutInputNode::Element { table_span, replaced, marker: slot, .. } = &mut built {
            *table_span = cell_span(e);
            *slot = marker.map(Box::new);
            if let Some(Some((i, img))) = picture {
                replaced.intrinsic_size = Some(Size::new(img.width as f32, img.height as f32));
                replaced.content = Some(makepad_web_layout::PaintContent::Image(ImageHandle(i as u64 + 1)));
            }
        }
        Some(built)
    }
}

/// A cell's `colspan` and `rowspan` (HTML §4.9.11: digits, capped at 1000 and 65534).
fn cell_span(e: &SafeElement) -> TableSpan {
    if !matches!(e.tag, "td" | "th") {
        return TableSpan::ONE;
    }
    let parse = |name: &str, min: u16, max: u16| {
        let Some(value) = e.attr(name) else { return 1 };
        let digits = value.trim_start().strip_prefix('+').unwrap_or(value.trim_start());
        let mut result: Option<u16> = None;
        for b in digits.bytes().take_while(u8::is_ascii_digit) {
            result = Some(result.unwrap_or(0).saturating_mul(10).saturating_add(u16::from(b - b'0')).min(max));
        }
        result.map_or(1, |n| n.max(min))
    };
    TableSpan { cols: parse("colspan", 1, 1000), rows: parse("rowspan", 0, 65_534) }
}

/// A size attribute's number: digits with at most one dot, then `px`, `%` or nothing.
fn hint_length(raw: &str) -> Option<(&str, &str)> {
    let (number, unit) = match raw.strip_suffix('%') {
        Some(n) => (n, "%"),
        None => (raw.strip_suffix("px").unwrap_or(raw), "px"),
    };
    let valid = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && number.bytes().filter(|&b| b == b'.').count() <= 1 && number.parse::<f32>().is_ok_and(f32::is_finite);
    valid.then_some((number, unit))
}

fn hint_color(raw: &str) -> bool {
    raw.strip_prefix('#').is_some_and(|hex| matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        || (!raw.is_empty() && raw.len() <= 32 && raw.bytes().all(|b| b.is_ascii_alphabetic()))
}

/// The legacy `<font size>` scale in CSS px.
const FONT_SIZES: [u32; 7] = [10, 13, 16, 18, 24, 32, 48];

/// The kept presentational attributes as zero-specificity rules, each for its exact attribute
/// value, which is checked first: only digits, colours, keywords and plain family names ever
/// reach the CSS text.
fn presentational_hints(doc: &SafeDoc) -> String {
    let mut rules = BTreeSet::new();
    let cells = |table: &str| {
        ["", "thead>", "tbody>", "tfoot>"].iter()
            .flat_map(|group| ["td", "th"].map(|cell| format!("{table}>{group}tr>{cell}")))
            .collect::<Vec<_>>().join(",")
    };
    for node in &doc.nodes {
        let SafeData::Element(e) = &node.data else { continue };
        let tag = e.tag;
        for (name, raw) in &e.attrs {
            let raw = raw.as_str();
            // Most attributes have no hint. Form the selector only after validating its value.
            let selector = || format!("{tag}[{name}=\"{raw}\"]");
            let mut emit = |decl: std::fmt::Arguments<'_>| {
                rules.insert(format!(":where({}){{{decl}}}", selector()));
            };
            match *name {
                "width" | "height" if matches!(tag, "img" | "table" | "td" | "th" | "col" | "colgroup" | "hr") => {
                    if let Some((n, unit)) = hint_length(raw) {
                        emit(format_args!("{name}:{n}{unit}"));
                    }
                }
                "bgcolor" if matches!(tag, "body" | "table" | "tr" | "td" | "th") && hint_color(raw) => {
                    emit(format_args!("background-color:{raw}"));
                }
                "color" if tag == "font" && hint_color(raw) => {
                    emit(format_args!("color:{raw}"));
                }
                "face" if tag == "font" && !raw.trim().is_empty() && raw.len() <= 200
                    && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b',' | b'-')) =>
                {
                    emit(format_args!("font-family:{raw}"));
                }
                "size" if tag == "font" => {
                    let t = raw.trim();
                    let (sign, digits) = match t.as_bytes().first() {
                        Some(b'+') => (1, &t[1..]),
                        Some(b'-') => (-1, &t[1..]),
                        _ => (0, t),
                    };
                    if let Ok(n) = digits.parse::<i32>() {
                        let size = if sign == 0 { n } else { 3 + sign * n };
                        emit(format_args!("font-size:{}px", FONT_SIZES[(size.clamp(1, 7) - 1) as usize]));
                    }
                }
                "align" => {
                    let align = raw.to_ascii_lowercase();
                    match (tag, align.as_str()) {
                        ("table", "center") => emit(format_args!("margin-left:auto;margin-right:auto")),
                        ("table" | "img", "left" | "right") => emit(format_args!("float:{align}")),
                        ("img", "middle" | "top" | "bottom") => emit(format_args!("vertical-align:{align}")),
                        ("td" | "th" | "tr" | "thead" | "tbody" | "tfoot" | "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6",
                            "left" | "center" | "right" | "justify") => emit(format_args!("text-align:{align}")),
                        _ => {}
                    }
                }
                "valign" if matches!(tag, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot") => {
                    let value = raw.to_ascii_lowercase();
                    if matches!(value.as_str(), "top" | "middle" | "bottom" | "baseline") {
                        let sel = selector();
                        let targets = match tag {
                            "td" | "th" => sel,
                            _ => {
                                let row = if tag == "tr" { "" } else { ">tr:not([valign])" };
                                format!("{sel},{sel}{row}>td:not([valign]),{sel}{row}>th:not([valign])")
                            }
                        };
                        rules.insert(format!(":where({targets}){{vertical-align:{value}}}"));
                    }
                }
                "cellspacing" | "cellpadding" | "border" if tag == "table" => {
                    let Some((n, "px")) = hint_length(raw) else { continue };
                    match *name {
                        "cellspacing" => emit(format_args!("border-spacing:{n}px")),
                        "cellpadding" => {
                            rules.insert(format!(":where({}){{padding:{n}px}}", cells(&selector())));
                        }
                        _ if n.parse::<f32>().is_ok_and(|w| w > 0.0) => {
                            let sel = selector();
                            rules.insert(format!(":where({sel}){{border:{n}px outset gray}}"));
                            rules.insert(format!(":where({}){{border:1px inset gray}}", cells(&sel)));
                        }
                        _ => emit(format_args!("border-width:0")),
                    }
                }
                _ => {}
            }
        }
    }
    rules.into_iter().collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
#[test]
fn table_hints_target_only_cells_without_overrides() {
    let html = r#"<table align="Center" cellspacing="3px" cellpadding="4%">
        <tbody valign="top"><tr valign="Middle"><td valign="bottom">cell</td>
        <th align="right">label</th></tr></tbody></table>"#;
    let doc = sanitize(html, &InlineResources::new(), &StaticHtmlPolicy::strict());
    let hints = presentational_hints(&doc);
    assert_eq!(hints.lines().collect::<Vec<_>>(), [
        r#":where(table[align="Center"]){margin-left:auto;margin-right:auto}"#,
        r#":where(table[cellspacing="3px"]){border-spacing:3px}"#,
        r#":where(tbody[valign="top"],tbody[valign="top"]>tr:not([valign])>td:not([valign]),tbody[valign="top"]>tr:not([valign])>th:not([valign])){vertical-align:top}"#,
        r#":where(td[valign="bottom"]){vertical-align:bottom}"#,
        r#":where(th[align="right"]){text-align:right}"#,
        r#":where(tr[valign="Middle"],tr[valign="Middle"]>td:not([valign]),tr[valign="Middle"]>th:not([valign])){vertical-align:middle}"#,
    ]);
}
