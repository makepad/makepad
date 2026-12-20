#![forbid(unsafe_code)]
//! Paints the highlights of a document over its laid-out text (CSS Pseudo-Elements 4 §3.6).
//!
//! Highlights change no box, so the laid-out tree does not know them. While a display list is
//! built, the fragments they cover stand split in their lines: each piece in the colour of its
//! topmost highlight, after the shadows of every layer and before what it strikes through. A
//! background is a fragment of white space as no page has it, which the finished list shows as the
//! rectangle it stands for; the pieces whose decorations take another colour stand between two
//! more. When the list is built the tree is as layout left it.
//!
//! Cost: nothing for a page without highlights but the check for one in each turn. With them, a
//! hash lookup for each live range in a turn, and for each list that is built one pass over the
//! items of the lines, the text nodes the ranges cover, and their fragments and styles.
use crate::cssom_js::element_style;
use crate::highlight_css::{Cascade, Kind};
use crate::js_host::WebHost;
use crate::form_build::control_value;
use crate::ranges::{common, compare, length, LiveRange, Point};
use crate::text_runs::{self, OnLine, TextRun};
use crate::tree_build::layout_id;
use makepad_web_css::{PropId, TextShadow, WritingMode};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintNode, PaintableTree, TextFragment};
use makepad_web_paint::WindowedDisplayList;
use makepad_web_types::{Color, DisplayItem, DisplayList, FontSpec, Rect, Size, TextDecoration, TextMeasurer};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Where one range of a registered highlight is read from.
#[derive(Clone, Copy)]
pub(crate) enum Source {
    /// The live range of this id.
    Live(u64),
    Static(LiveRange),
}

/// The highlights a document's registry holds, in paint order.
pub(crate) type Registered = Vec<(Kind, Vec<Source>)>;

/// One highlight over the ranges it has now.
#[derive(Clone, PartialEq)]
pub(crate) struct Layer {
    /// `None` for the caret, where it is a block over a character.
    pub kind: Option<Kind>,
    pub ranges: Vec<LiveRange>,
    /// The ranges are of the value of a `<textarea>`, not of the document.
    pub value: bool,
}

/// The highlights of the page and its frames.
#[derive(Default)]
pub(crate) struct Highlights {
    /// The named highlights `getComputedStyle()` was asked for.
    pub asked: Vec<Kind>,
    /// Script changed a registry or a highlight since `registered` was read.
    pub stale: bool,
    pub registered: Vec<(NodeId, Registered)>,
    /// The live ranges of the text each document's address points at.
    pub target_text: HashMap<NodeId, Vec<u64>>,
    /// What the last list was built with, for each document from the bottom up.
    layers: Vec<(NodeId, Vec<Layer>)>,
    /// The DOM the styles of those were computed for.
    generation: u64,
}

impl Highlights {
    pub(crate) fn is_empty(&self) -> bool { self.layers.is_empty() }
}

impl WebHost {
    /// What each document has highlighted.
    fn highlight_layers(&self) -> Vec<(NodeId, Vec<Layer>)> {
        let st = &self.sub.highlights;
        let mut by_doc: BTreeMap<NodeId, Vec<Layer>> = BTreeMap::new();
        for (doc, highlights) in &st.registered {
            for (kind, sources) in highlights {
                let ranges = sources.iter().filter_map(|source| match source {
                    Source::Live(id) => self.ranges.get(id).copied(),
                    Source::Static(range) => Some(*range),
                }).filter(|r| r.start != r.end).collect();
                by_doc.entry(*doc).or_default().push(Layer { kind: Some(kind.clone()), ranges, value: false });
            }
        }
        for (&doc, ids) in &st.target_text {
            let ranges = ids.iter().filter_map(|id| self.ranges.get(id).copied()).filter(|r| r.start != r.end).collect();
            by_doc.entry(doc).or_default().push(Layer { kind: Some(Kind::TargetText), ranges, value: false });
        }
        for (doc, range) in crate::ranges::selected(self).filter(|(_, range)| range.start != range.end) {
            by_doc.entry(doc).or_default().push(Layer { kind: Some(Kind::Selection), ranges: vec![range], value: false });
        }
        let field = self.input.focus.filter(|&n| self.page.dom.element_data(n).is_some_and(|e| e.is_html("textarea")));
        if let Some((n, &(start, end, _))) = field.and_then(|n| Some((n, self.attrs.text_selection.get(&n)?))).filter(|(_, s)| s.0 < s.1) {
            let range = LiveRange { start: Point::new(n, start), end: Point::new(n, end) };
            by_doc.entry(self.owner_document(n)).or_default().push(Layer { kind: Some(Kind::Selection), ranges: vec![range], value: true });
        } else if let Some(caret) = self.block_caret(field) {
            by_doc.entry(self.owner_document(caret.start.node)).or_default().push(Layer { kind: None, ranges: vec![caret], value: field.is_some() });
        }
        for layers in by_doc.values_mut() { layers.retain(|layer| !layer.ranges.is_empty()); }
        by_doc.retain(|_, layers| !layers.is_empty());
        by_doc.into_iter().collect()
    }

    /// The character after the caret of the `field` or the editing host in focus, where
    /// `caret-shape` makes that a block (CSS UI 4 §6.2).
    fn block_caret(&self, field: Option<NodeId>) -> Option<LiveRange> {
        let dom = &self.page.dom;
        let block = |n| element_style(self, n).is_some_and(|s| s.inherited.ext.as_deref().and_then(|e| e.extra(PropId::CaretShape)) == Some("block"));
        let start = match field {
            Some(n) => {
                if !block(n) { return None; }
                Point::new(n, control_value(dom, n).chars().take(self.input.caret).map(char::len_utf16).sum())
            }
            None => {
                let (host, _) = crate::editable::editing_host(self, self.input.focus?)?;
                let doc = self.owner_document(host);
                let at = match crate::ranges::selected(self).find(|of| of.0 == doc) {
                    Some((_, range)) if range.start != range.end => return None,
                    Some((_, range)) if dom.contains(host, range.start.node) => range.start,
                    _ => Point::new(host, 0),
                };
                let at = crate::editable::text_point(dom, at);
                if !crate::shadow_js::flat_parent_element(dom, at.node).is_some_and(block) { return None; }
                at
            }
        };
        Some(LiveRange { start, end: Point::new(start.node, start.offset + 1) })
    }

    /// Asks for a frame when the highlights no longer are those the list shows. A change of the
    /// DOM may change their styles without changing that of any element.
    pub(crate) fn follow_highlights(&mut self) {
        // A document that is gone takes its highlights with it.
        let (page, frames, st) = (self.page.doc, &self.frames, &mut self.sub.highlights);
        let kept = |doc| doc == page || frames.by_doc.contains_key(&doc);
        st.registered.retain(|of| kept(of.0));
        for (_, ids) in st.target_text.extract_if(|&doc, _| !kept(doc)) { for id in ids { self.ranges.remove(&id); } }
        let layers = self.highlight_layers();
        if layers.is_empty() && self.sub.highlights.layers.is_empty() { return; }
        let generation = self.page.dom.generation();
        let st = &mut self.sub.highlights;
        if layers == st.layers && generation == st.generation { return; }
        (st.layers, st.generation) = (layers, generation);
        self.paint_cache.invalidate_paint();
        self.dirty.paint = true;
    }

    /// What the highlights change in the laid-out trees while a list is built.
    pub(crate) fn highlight_paint(&mut self) -> HighlightPaint {
        let mut paint = HighlightPaint::default();
        if self.sub.highlights.layers.is_empty() { return paint; }
        let layers = std::mem::take(&mut self.sub.highlights.layers);
        for (doc, layers) in &layers {
            let mut path = Vec::new();
            let mut at = *doc;
            while at != self.page.doc {
                let Some(iframe) = self.frames.frame_of_doc(at) else { break };
                path.push(layout_id(iframe));
                at = self.owner_document(iframe);
            }
            if at != self.page.doc { continue; }
            path.reverse();
            let inks = &mut paint.inks;
            let edits = self.vt_in(*doc, |h| h.with_measurer(|h, measurer| Painter::new(h, measurer, inks).document(*doc, layers)));
            paint.documents.extend(edits.filter(|e| !e.lines.is_empty()).map(|edits| (path, edits)));
        }
        self.sub.highlights.layers = layers;
        paint
    }
}

// ----- what a list is built with -----

/// The lines that stand changed in one tree, and the boxes that hold the styles of their pieces.
#[derive(Default)]
struct Edits { nodes: Vec<PaintNode>, lines: Vec<(usize, usize, Vec<LineItem>)> }

impl Edits {
    /// Puts the lines in and answers with those they replace.
    fn swap(self, tree: &mut PaintableTree) -> Vec<(usize, usize, Vec<LineItem>)> {
        tree.nodes.extend(self.nodes);
        // A document of pictures alone has no font to name.
        if tree.font_table.is_empty() { tree.font_table.push(FontSpec::default()); }
        put(tree, self.lines)
    }
}

fn put(tree: &mut PaintableTree, lines: Vec<(usize, usize, Vec<LineItem>)>) -> Vec<(usize, usize, Vec<LineItem>)> {
    lines.into_iter().map(|(block, line, items)| {
        (block, line, std::mem::replace(&mut tree.nodes[block].lines[line].items, items))
    }).collect()
}

/// What a fragment of [`INK`] stands for; its colour is the number of one.
enum Ink { Fill(Size, Color), Recolor(Color), Restore }

/// White space no page has in a fragment of its own. The painter looks past white space for
/// the ends of what a line shows.
const INK: &str = "\u{2029}\u{2028}\u{2029}";

/// What highlights change in the laid-out trees while a list is built.
#[derive(Default)]
pub(crate) struct HighlightPaint {
    /// By the frames that lead to the document, none for the page.
    documents: Vec<(Vec<LayoutNodeId>, Edits)>,
    inks: Vec<Ink>,
}

impl HighlightPaint {
    /// The list `build` makes of `tree` with its highlights. The tree is the same afterwards.
    pub(crate) fn show(self, tree: &mut PaintableTree, build: impl FnOnce(&PaintableTree) -> WindowedDisplayList) -> WindowedDisplayList {
        if self.documents.is_empty() { return build(tree); }
        let (boxes, fonts) = (tree.nodes.len(), tree.font_table.len());
        let mut lines = Vec::new();
        let mut held: Vec<(LayoutNodeId, Arc<PaintableTree>)> = Vec::new();
        for (path, edits) in self.documents {
            let Some((top, inner)) = path.split_first() else { lines = edits.swap(tree); continue };
            let Some(frame) = tree.subframes.get_mut(top) else { continue };
            if !held.iter().any(|(id, _)| id == top) { held.push((*top, Arc::clone(frame))); }
            let mut at = Some(Arc::make_mut(frame));
            for id in inner { at = at.and_then(|tree| tree.subframes.get_mut(id)).map(Arc::make_mut); }
            if let Some(at) = at { edits.swap(at); }
        }
        let mut window = build(tree);
        tree.subframes.extend(held);
        put(tree, lines);
        tree.nodes.truncate(boxes);
        tree.font_table.truncate(fonts);
        show_inks(&mut window.list, &self.inks);
        window
    }
}

/// Shows what the fragments of [`INK`] in `list` stand for. Every item keeps its place.
fn show_inks(list: &mut DisplayList, inks: &[Ink]) {
    let mut items = std::mem::take(&mut list.items);
    let mut recolor = None;
    for item in &mut items {
        let DisplayItem::TextRun { pos, span, color, decoration, .. } = item else { continue };
        let at = usize::from(color.r) << 16 | usize::from(color.g) << 8 | usize::from(color.b);
        let Some(ink) = inks.get(at).filter(|_| list.text(*span) == INK) else {
            if let (Some(color), Some(decoration)) = (recolor, decoration) { decoration.color = color; }
            continue;
        };
        let (size, color) = match ink {
            Ink::Fill(size, color) => (*size, *color),
            Ink::Recolor(color) => { recolor = Some(*color); (Size::ZERO, Color::TRANSPARENT) }
            Ink::Restore => { recolor = None; (Size::ZERO, Color::TRANSPARENT) }
        };
        *item = DisplayItem::FillRect { rect: Rect::new(pos.x, pos.y, size.width, size.height), color, radii: Default::default() };
    }
    list.items = items;
}

// ----- what the ranges cover -----

/// The part of a node's text one layer covers, in UTF-16 units of its data.
struct Span { layer: usize, start: usize, end: usize }

#[derive(Default)]
struct Covered {
    text: HashMap<LayoutNodeId, (NodeId, Vec<Span>)>,
    boxes: HashMap<LayoutNodeId, (NodeId, Vec<usize>)>,
    /// The control whose value is among the text.
    value: Option<NodeId>,
}

impl Covered {
    fn of(h: &WebHost, doc: NodeId, layers: &[Layer]) -> Self {
        let dom = &h.page.dom;
        let mut out = Self::default();
        for (layer, highlight) in layers.iter().enumerate() {
            for range in &highlight.ranges {
                if highlight.value {
                    let n = range.start.node;
                    out.value = Some(n);
                    out.text.entry(layout_id(n)).or_insert_with(|| (n, Vec::new())).1
                        .push(Span { layer, start: range.start.offset, end: range.end.offset });
                    continue;
                }
                let valid = |p: Point| dom.composed_root(p.node) == doc && p.offset <= length(dom, p.node);
                if valid(range.start) && valid(range.end) && dom.subtree_root(range.start.node) == dom.subtree_root(range.end.node)
                    && compare(dom, range.start, range.end).is_lt() { out.range(dom, layer, range); }
            }
        }
        out
    }

    /// Adds what is in `range`, which is in order. O(nodes in it).
    fn range(&mut self, dom: &Dom, layer: usize, range: &LiveRange) {
        let LiveRange { start, end } = *range;
        let is_text = |n: NodeId| dom.node(n).is_some_and(|d| d.is_text());
        let after = |n: NodeId| std::iter::successors(Some(n), |&n| dom.parent(n)).find_map(|n| dom.next_sibling(n));
        // The node a boundary between children is before.
        let at = |p: Point| if dom.character_data(p.node).is_some() { Some(p.node) } else {
            dom.children(p.node).nth(p.offset).or_else(|| after(p.node))
        };
        let stop = at(end).filter(|_| !is_text(end.node));
        let mut next = at(start);
        while let Some(n) = next.filter(|&n| Some(n) != stop) {
            let id = layout_id(n);
            if is_text(n) {
                let from = if n == start.node { start.offset } else { 0 };
                let to = if n == end.node { end.offset } else { usize::MAX };
                if from < to { self.text.entry(id).or_insert_with(|| (n, Vec::new())).1.push(Span { layer, start: from, end: to }); }
            } else if dom.element_data(n).is_some() {
                let layers = &mut self.boxes.entry(id).or_insert_with(|| (n, Vec::new())).1;
                if layers.last() != Some(&layer) { layers.push(layer); }
            }
            if n == end.node && is_text(n) { break; }
            next = dom.first_child(n).or_else(|| after(n));
        }
    }
}

// ----- painting -----

/// What one layer gives the text it covers.
#[derive(Clone)]
struct Look {
    background: Color,
    /// `currentcolor` of the layer, and the colour of what it covers when `colored`.
    color: Color,
    colored: bool,
    shadows: Arc<[TextShadow]>,
    decoration: TextDecoration,
}

/// What a box that stands for another while a list is built keeps of how that paints text.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Dress {
    /// `-webkit-text-fill-color`, over the colour of the fragment.
    fill: bool,
    shadows: bool,
    emphasis: bool,
    /// The underline, overline and line-through it originates; `None` for those of the box.
    lines: Option<[bool; 3]>,
    /// The lines go over the white space at its ends, which `text-decoration-skip-spaces` would
    /// take for the ends of the line.
    spaces: bool,
}

const PLAIN: Dress = Dress { fill: true, shadows: true, emphasis: true, lines: None, spaces: false };
const BARE: Dress = Dress { fill: false, shadows: false, emphasis: false, lines: Some([false; 3]), spaces: false };

/// A part of a fragment between two edges of highlights, under the layers `under`.
struct Piece { from: usize, to: usize, under: Vec<usize>, lines: Lines }

/// How the decorating lines go over a piece: as over any text, over its white space too, or not
/// at all over the white space at an end of the line.
#[derive(Clone, Copy, PartialEq)]
enum Lines { Plain, Spaces, None }

struct Painter<'a, 'm> {
    h: &'a WebHost,
    tree: &'a PaintableTree,
    cascade: Cascade<'a>,
    measurer: &'m mut dyn TextMeasurer,
    edits: Edits,
    inks: &'m mut Vec<Ink>,
    dressed: HashMap<(usize, Dress), usize>,
    /// By the box and the line, then by the item.
    changed: BTreeMap<(usize, usize), BTreeMap<usize, Changed>>,
    ends: BTreeMap<(usize, usize), Vec<Ends>>,
    /// The first and the last item of a line that shows more than white space.
    inked: HashMap<(usize, usize), Option<(usize, usize)>>,
}

/// What one item of a line becomes.
#[derive(Default)]
struct Changed {
    /// What lies under the text it stands with, and at which level.
    grounds: Vec<(usize, LineItem)>,
    instead: Option<Vec<LineItem>>,
}

/// The levels of what lies under highlighted text: the shadows of the text, the text beside the
/// highlights, then the background and the shadows of each layer.
const SHADOWS: usize = 0;
const BESIDE: usize = 1;
fn background_of(layer: usize) -> usize { 2 + 2 * layer }
fn shadows_of(layer: usize) -> usize { 3 + 2 * layer }

/// The layers at the two ends of a fragment along its line.
struct Ends { item: usize, owner: usize, element: NodeId, vertical: bool, rect: Rect, first: Vec<usize>, last: Vec<usize> }

impl<'a, 'm> Painter<'a, 'm> {
    fn new(h: &'a WebHost, measurer: &'m mut dyn TextMeasurer, inks: &'m mut Vec<Ink>) -> Self {
        Self { h, tree: &h.paint_tree, cascade: Cascade::new(h), measurer, edits: Edits::default(), inks, dressed: HashMap::new(),
            changed: BTreeMap::new(), ends: BTreeMap::new(), inked: HashMap::new() }
    }

    fn document(mut self, doc: NodeId, layers: &[Layer]) -> Edits {
        let covered = Covered::of(self.h, doc, layers);
        let tree = self.tree;
        // The lines of each text node.
        let mut lines: HashMap<LayoutNodeId, Vec<OnLine>> = HashMap::new();
        for (block, node) in tree.nodes.iter().enumerate() {
            for (line, row) in node.lines.iter().enumerate() {
                for (item, it) in row.items.iter().enumerate() {
                    match it {
                        LineItem::Text(t) => {
                            // A value stands in texts made for its control.
                            let of_value = covered.value.filter(|&n| t.node.is_some_and(|id| self.h.owners.get(&id) == Some(&n)));
                            let Some(id) = of_value.map(layout_id).or(t.node).filter(|id| covered.text.contains_key(id)) else { continue };
                            let of = lines.entry(id).or_default();
                            if of.last().is_none_or(|l| l.0 != (block, line)) { of.push(((block, line), Vec::new())); }
                            of.last_mut().expect("pushed above").1.push((item, t));
                        }
                        LineItem::Atomic { node } => {
                            let Some((element, under)) = tree.nodes[*node].id.and_then(|id| covered.boxes.get(&id)) else { continue };
                            let wash = self.wash(*node, *element, layers, under);
                            if !wash.is_empty() {
                                let mut items = vec![it.clone()];
                                items.extend(wash);
                                self.changed.entry((block, line)).or_default().insert(item, Changed { instead: Some(items), ..Default::default() });
                            }
                        }
                        LineItem::InlineBox { .. } => {}
                    }
                }
            }
        }
        for (id, (node, spans)) in &covered.text {
            let Some(lines) = lines.remove(id) else { continue };
            self.text(*node, spans, layers, lines);
        }
        self.spacing(layers);
        for ((block, line), mut items) in std::mem::take(&mut self.changed) {
            let row = &tree.nodes[block].lines[line].items;
            let (mut new, mut at) = (Vec::new(), 0);
            while at < row.len() {
                // Text side by side is painted as one: what is under a part is under all of it.
                let end = at + row[at..].iter().take_while(|item| matches!(item, LineItem::Text(_))).count().max(1);
                let mut parts: Vec<Changed> = (at..end).map(|i| items.remove(&i).unwrap_or_default()).collect();
                let mut grounds: Vec<(usize, LineItem)> = parts.iter_mut().flat_map(|part| std::mem::take(&mut part.grounds)).collect();
                grounds.sort_by_key(|ground| ground.0);
                new.extend(grounds.into_iter().map(|ground| ground.1));
                for (item, part) in row[at..end].iter().zip(parts) { new.extend(part.instead.unwrap_or_else(|| vec![item.clone()])); }
                at = end;
            }
            self.edits.lines.push((block, line, new));
        }
        self.edits
    }

    /// Paints the letter-spacing between two highlighted fragments, which belongs to the
    /// innermost element that holds both (§3.6).
    fn spacing(&mut self, layers: &[Layer]) {
        for ((block, line), mut ends) in std::mem::take(&mut self.ends) {
            let along = |e: &Ends| if e.vertical { (e.rect.y, e.rect.bottom()) } else { (e.rect.x, e.rect.right()) };
            ends.sort_by(|a, b| along(a).0.total_cmp(&along(b).0));
            for (a, b) in ends.iter().zip(ends.iter().skip(1)) {
                let (from, to) = (along(a).1, along(b).0);
                let both: Vec<usize> = a.last.iter().copied().filter(|layer| b.first.contains(layer)).collect();
                if both.is_empty() || to - from < 0.01 { continue; }
                let dom = &self.h.page.dom;
                let shared = std::iter::successors(Some(common(dom, a.element, b.element)), |&n| dom.parent(n)).find(|&n| dom.element_data(n).is_some());
                let Some((shared, style)) = shared.and_then(|n| Some((n, element_style(self.h, n)?))) else { continue };
                if (to - from - style.inherited.letter_spacing).abs() > 0.5 { continue; }
                let looks = self.looks(shared, layers, &both, style.inherited.color);
                for (&layer, look) in both.iter().zip(&looks).filter(|(_, look)| look.background.a > 0) {
                    let mut rect = if b.vertical { Rect { y: from, height: to - from, ..b.rect } } else { Rect { x: from, width: to - from, ..b.rect } };
                    if layers[layer].kind == Some(Kind::Selection) { rect = across(self.tree.nodes[block].lines[line].rect, b.vertical, rect); }
                    let fill = self.ink(b.owner, rect, Ink::Fill(Size::new(rect.width, rect.height), look.background));
                    self.changed.entry((block, line)).or_default().entry(a.item.max(b.item)).or_default().grounds.push((background_of(layer), fill));
                }
            }
        }
    }

    /// What the block caret gives the character under it: `caret-color`, through which that
    /// shows in its own colour or in the second one there, and without one a veil of its own.
    fn caret(&self, el: NodeId, below: Color) -> Look {
        let inherited = element_style(self.h, el).unwrap_or_default().inherited;
        let ink = inherited.ext.as_deref().and_then(|e| e.extra(PropId::CaretColor)).and_then(makepad_web_css::parse_color_str);
        let veil = Color { a: inherited.color.a.div_ceil(2), ..inherited.color };
        Look {
            background: inherited.caret_color.unwrap_or(veil), color: ink.unwrap_or(below), colored: ink.is_some(),
            shadows: Arc::default(), decoration: TextDecoration::default(),
        }
    }

    /// What layer `layer` of element `el` gives text of colour `below`.
    fn look(&mut self, el: NodeId, layer: &Layer, below: Color) -> Look {
        let Some(kind) = &layer.kind else { return self.caret(el, below) };
        let found = self.cascade.style(el, kind, below);
        let (inherited, paint) = (&found.style.inherited, &found.style.box_style.paint);
        let system = |name| inherited.color_scheme.system_color(name).unwrap_or(below);
        // The user agent's colours stand together or not at all (§3.5).
        let (background, color, colored) = match kind {
            Kind::Selection if !found.paired => (system("highlight"), system("highlighttext"), true),
            Kind::TargetText if !found.paired => (system("mark"), system("marktext"), true),
            _ => (found.background(), inherited.color, found.colored),
        };
        let shadows = inherited.text_shadow.iter().map(|s| TextShadow { color: Some(s.color.unwrap_or(color)), ..s.clone() }).collect();
        let line = paint.text_decoration_line;
        let decoration = TextDecoration {
            underline: line.underline, overline: line.overline, line_through: line.line_through,
            color: paint.text_decoration_color.unwrap_or(color),
            style: paint.text_decoration_style,
            thickness: paint.text_decoration_thickness.as_ref().map(|t| t.resolve(inherited.font_size)),
            underline_offset: paint.text_underline_offset,
        };
        Look { background, color, colored, shadows, decoration }
    }

    /// The looks of `under` for `el`, from the bottom up: what one calls `currentcolor` is the
    /// colour of those below it.
    fn looks(&mut self, el: NodeId, layers: &[Layer], under: &[usize], mut below: Color) -> Vec<Look> {
        under.iter().map(|&layer| {
            let look = self.look(el, &layers[layer], below);
            if look.colored { below = look.color; }
            look
        }).collect()
    }

    /// The colours over the replaced box `node`, through which a selection lets it show.
    fn wash(&mut self, node: usize, element: NodeId, layers: &[Layer], under: &[usize]) -> Vec<LineItem> {
        let n = &self.tree.nodes[node];
        let replaced = !matches!(n.content, PaintContent::Box | PaintContent::Inline | PaintContent::Form(_));
        if !replaced || n.content_box.width <= 0.0 { return Vec::new(); }
        let Some(style) = element_style(self.h, element) else { return Vec::new() };
        let under: Vec<usize> = under.iter().copied().filter(|&l| self.takes(element, &layers[l])).collect();
        let looks = self.looks(element, layers, &under, style.inherited.color);
        let rect = n.content_box;
        under.iter().zip(looks).filter(|(_, look)| look.background.a > 0).map(|(&layer, look)| {
            let mut color = look.background;
            if layers[layer].kind == Some(Kind::Selection) { color.a = (f32::from(color.a) * 0.6).round() as u8; }
            self.ink(node, rect, Ink::Fill(Size::new(rect.width, rect.height), color))
        }).collect()
    }

    /// Whether `layer` shows on the text of `element`: a selection does where it can be selected.
    fn takes(&self, element: NodeId, layer: &Layer) -> bool {
        if layer.kind != Some(Kind::Selection) { return true; }
        let dom = &self.h.page.dom;
        let up = |&n: &NodeId| crate::shadow_js::flat_parent_element(dom, n);
        std::iter::successors(Some(element), up)
            .find_map(|n| {
                let style = self.h.styles.elements.get(&n)?;
                match style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::UserSelect)).unwrap_or("auto") {
                    "auto" => None,
                    value => Some(value != "none"),
                }
            }).unwrap_or(true)
    }

    /// Splits the fragments of text node `node` where `spans` begin and end.
    fn text(&mut self, node: NodeId, spans: &[Span], layers: &[Layer], lines: Vec<OnLine>) {
        let dom = &self.h.page.dom;
        let (element, source) = match dom.character_data(node) {
            Some(text) => (crate::shadow_js::flat_parent_element(dom, node), Cow::Borrowed(text)),
            None => (Some(node), Cow::Owned(control_value(dom, node))),
        };
        let Some(element) = element else { return };
        let spans: Vec<&Span> = spans.iter().filter(|s| self.takes(element, &layers[s.layer])).collect();
        if spans.is_empty() { return; }
        let runs = text_runs::on_lines(self.tree, lines.iter().cloned(), &source);
        let shown = match &runs {
            Some((runs, _)) => runs.iter().map(|run| (run.index, run.place, Some(run))).collect::<Vec<_>>(),
            // What is shown instead of the text, as under `-webkit-text-security`, is covered whole.
            None => lines.iter().flat_map(|((block, line), items)| items.iter().map(move |(item, _)| (*block, (*line, *item), None))).collect(),
        };
        for (block, (line, item), run) in shown {
            let LineItem::Text(t) = &self.tree.nodes[block].lines[line].items[item] else { continue };
            if self.tree.nodes[t.owner].style.inherited.visibility != makepad_web_css::Visibility::Visible { continue; }
            // One glyph across fragments takes the colours of each, but no cut.
            let joined = t.shaping_advance > 0.0 || t.shaping_text.as_deref() == Some("");
            let whole = run.map_or(1, TextRun::clusters);
            let covers: Vec<(usize, usize, usize)> = spans.iter().filter_map(|s| {
                let (from, to) = match run { Some(run) => run.cover(s.start, s.end)?, None => (0, 1) };
                (from < to).then_some(if joined { (s.layer, 0, whole) } else { (s.layer, from, to) })
            }).collect();
            if covers.is_empty() { continue; }
            let lines = if joined { None } else { run.and_then(|run| self.lined((block, line, item), t, run)) };
            let trimmed = lines.filter(|l| l.0 < l.1).map_or([0, whole], |l| [l.0, l.1]);
            let mut cuts: Vec<usize> = covers.iter().flat_map(|c| [c.1, c.2]).chain([0, whole]).chain(trimmed).collect();
            cuts.sort_unstable();
            cuts.dedup();
            let pieces: Vec<Piece> = cuts.windows(2).map(|w| {
                let mut under: Vec<usize> = covers.iter().filter(|c| c.1 <= w[0] && w[1] <= c.2).map(|c| c.0).collect();
                under.sort_unstable();
                under.dedup();
                let space = |k: usize| run.is_some_and(|run| run.shown(k, k + 1).chars().all(char::is_whitespace));
                let lines = match lines {
                    Some((from, to)) if w[1] <= from || to <= w[0] => Lines::None,
                    Some(_) if space(w[0]) || space(w[1] - 1) => Lines::Spaces,
                    _ => Lines::Plain,
                };
                Piece { from: w[0], to: w[1], under, lines }
            }).collect();
            let vertical = vertical(t);
            let length = if vertical { t.rect.height } else { t.rect.width };
            let edges = match run {
                Some(run) if cuts.len() > 2 => {
                    let measurer = &mut *self.measurer;
                    run.edges_in(length, &cuts, &mut |font, texts| {
                        texts.iter().map(|text| if text.is_empty() { 0.0 } else { measurer.measure_width(font, text) }).collect()
                    })
                }
                _ if run.is_some_and(|run| run.rtl) => vec![length, 0.0],
                _ => vec![0.0, length],
            };
            let mut ends = [&pieces[0].under, &pieces[pieces.len() - 1].under];
            if edges[0] > edges[edges.len() - 1] { ends.swap(0, 1); }
            self.ends.entry((block, line)).or_default().push(Ends {
                item, owner: t.owner, element, vertical, rect: t.rect, first: ends[0].clone(), last: ends[1].clone(),
            });
            let cut = Cut { t, run, cuts, edges, line: self.tree.nodes[block].lines[line].rect };
            let changed = self.fragment(element, layers, &cut, &pieces);
            self.changed.entry((block, line)).or_default().insert(item, changed);
        }
    }

    /// The pieces of a fragment: what is painted under its highlighted text, and the text.
    fn fragment(&mut self, element: NodeId, layers: &[Layer], cut: &Cut, pieces: &[Piece]) -> Changed {
        let t = cut.t;
        let looks: Vec<Vec<Look>> = pieces.iter().map(|p| self.looks(element, layers, &p.under, t.color)).collect();
        let (mut grounds, mut items, mut owners) = (Vec::new(), Vec::new(), Vec::new());
        let own = &self.tree.nodes[t.owner].style.inherited.text_shadow;
        // `currentcolor` of a shadow of the text itself stays that of the text.
        let lifted = looks.iter().flatten().any(|look| look.colored) && own.iter().any(|s| s.color.is_none());
        if lifted {
            let shadows = own.iter().map(|s| TextShadow { color: Some(s.color.unwrap_or(t.color)), ..s.clone() }).collect();
            grounds.push((SHADOWS, self.shadow(t.clone(), shadows)));
        }
        let mut owner = |painter: &mut Self, recolored: bool, lines: Lines| {
            let dress = Dress { fill: !recolored, shadows: !lifted, spaces: lines == Lines::Spaces, ..PLAIN };
            let owner = if dress == PLAIN { t.owner } else { painter.dress(t.owner, dress) };
            if !owners.contains(&owner) { owners.push(owner); }
            owner
        };
        for piece in pieces.iter().filter(|p| p.under.is_empty()) {
            let owner = owner(self, false, piece.lines);
            grounds.push((BESIDE, LineItem::Text(TextFragment { owner, ..cut.lined(piece) })));
        }
        let mut present: Vec<usize> = pieces.iter().flat_map(|p| p.under.iter().copied()).collect();
        present.sort_unstable();
        present.dedup();
        for layer in present {
            let look = |k: usize| pieces[k].under.iter().position(|&l| l == layer).map(|at| &looks[k][at]);
            // Neighbours that look alike are painted as one, so no seam and no shadow shows between.
            let spread = |same: &dyn Fn(&Look, &Look) -> bool| {
                let mut spans: Vec<(usize, usize)> = Vec::new();
                for k in 0..pieces.len() {
                    let Some(this) = look(k) else { continue };
                    match spans.last_mut() {
                        Some(last) if last.1 == k && look(k - 1).is_some_and(|before| same(before, this)) => last.1 = k + 1,
                        _ => spans.push((k, k + 1)),
                    }
                }
                spans
            };
            for (from, to) in spread(&|a, b| a.background == b.background) {
                let color = look(from).expect("a span of the layer").background;
                if color.a == 0 { continue; }
                let mut rect = cut.ground(pieces[from].from, pieces[to - 1].to);
                // A selection reaches to the edges of its line.
                if layers[layer].kind == Some(Kind::Selection) { rect = across(cut.line, vertical(t), rect); }
                grounds.push((background_of(layer), self.ink(t.owner, rect, Ink::Fill(Size::new(rect.width, rect.height), color))));
            }
            for (from, to) in spread(&|a, b| a.shadows == b.shadows) {
                let shadows = &look(from).expect("a span of the layer").shadows;
                if shadows.is_empty() { continue; }
                let piece = cut.piece(pieces[from].from, pieces[to - 1].to);
                grounds.push((shadows_of(layer), self.shadow(piece, Arc::clone(shadows))));
            }
        }
        for (piece, looks) in pieces.iter().zip(&looks).filter(|(p, _)| !p.under.is_empty()) {
            let top = looks.iter().rev().find(|look| look.colored).map(|look| look.color);
            let owner = owner(self, top.is_some(), piece.lines);
            let text = cut.lined(piece);
            let text = TextFragment { owner, color: top.unwrap_or(text.color), ..text };
            if piece.lines == Lines::None { items.push(LineItem::Text(text)); continue; }
            self.decorated(text, t.owner, looks, top, piece.lines == Lines::Spaces, &mut items);
        }
        if !lifted && !own.is_empty() {
            // The shadows of a box go out with its first text, here under every highlight.
            let rect = Rect { width: 0.0, ..t.rect };
            grounds.extend(owners.into_iter().map(|owner| (SHADOWS, LineItem::Text(TextFragment {
                owner, text: " ".to_owned(), rect, color: Color::TRANSPARENT, ..unadorned(t)
            }))));
        }
        Changed { grounds, instead: Some(items) }
    }

    /// The clusters of `run` that decorating lines go over, all but the white space at the ends
    /// of the line; `None` where `text-decoration-skip-spaces` asks for something else.
    fn lined(&mut self, (block, line, item): (usize, usize, usize), t: &TextFragment, run: &TextRun) -> Option<(usize, usize)> {
        let (tree, whole) = (self.tree, run.clusters());
        let extra = |id| tree.nodes[t.owner].style.inherited.ext.as_deref().and_then(|e| e.extra(id));
        let skips = extra(PropId::TextDecorationSkipSpaces).unwrap_or("start end");
        if skips == "all" || extra(PropId::TextDecorationSkip).is_some() { return None; }
        let space = |&k: &usize| run.shown(k, k + 1).chars().all(char::is_whitespace);
        if whole == 0 || !(space(&0) || space(&(whole - 1))) { return Some((0, whole)); }
        let items = &tree.nodes[block].lines[line].items;
        let inked = *self.inked.entry((block, line)).or_insert_with(|| {
            let shows = |it: &LineItem| match it {
                LineItem::Text(t) => !t.text.trim().is_empty(),
                LineItem::InlineBox { .. } => false,
                LineItem::Atomic { .. } => true,
            };
            Some((items.iter().position(shows)?, items.iter().rposition(shows)?))
        });
        let parent = &tree.nodes[block].style.inherited;
        let (left, right) = if parent.writing_mode().is_inline_reversed(parent.direction) { ("end", "start") } else { ("start", "end") };
        let mut ends = [(left, inked.is_none_or(|i| item <= i.0)), (right, inked.is_none_or(|i| item >= i.1))]
            .map(|(side, at_end)| at_end && skips.contains(side));
        if run.rtl { ends.swap(0, 1); }
        let from = if ends[0] { (0..whole).take_while(space).count() } else { 0 };
        let to = if ends[1] { whole - (from..whole).rev().take_while(space).count() } else { whole };
        Some((from, to))
    }

    /// `text` with its own decorations in the colour `top` and those of the layers: the lines
    /// under it, the text, the lines through it, each from the bottom up.
    fn decorated(&mut self, text: TextFragment, owner: usize, looks: &[Look], top: Option<Color>, spaces: bool, out: &mut Vec<LineItem>) {
        let own = text.decoration;
        let recolor = top.filter(|_| has_lines(&own));
        if let Some(color) = recolor { out.push(self.ink(owner, text.rect, Ink::Recolor(color))); }
        if looks.iter().any(|look| has_lines(&look.decoration)) {
            let originated = self.tree.nodes[owner].style.box_style.paint.text_decoration_line;
            let originated = Dress { lines: Some([originated.underline, originated.overline, originated.line_through]), spaces, ..BARE };
            // The part of `d` that is under the text, or the part through it.
            let part = |d: TextDecoration, through: bool| TextDecoration {
                underline: d.underline && !through, overline: d.overline && !through, line_through: d.line_through && through, ..d
            };
            for through in [false, true] {
                let decoration = part(own, through);
                if has_lines(&decoration) {
                    let owner = self.dress(owner, originated);
                    out.push(LineItem::Text(TextFragment { decoration, owner, color: Color::TRANSPARENT, ..text.clone() }));
                }
                // The layers' lines keep their colours.
                if recolor.is_some() { out.push(self.ink(owner, text.rect, Ink::Restore)); }
                for decoration in looks.iter().map(|look| part(look.decoration, through)).filter(has_lines) {
                    let owner = self.dress(owner, Dress { lines: Some([decoration.underline, decoration.overline, decoration.line_through]), spaces, ..BARE });
                    out.push(LineItem::Text(TextFragment { decoration, owner, color: Color::TRANSPARENT, ..unadorned(&text) }));
                }
                if !through {
                    out.push(LineItem::Text(TextFragment { decoration: TextDecoration::default(), ..text.clone() }));
                    if let Some(color) = recolor { out.push(self.ink(owner, text.rect, Ink::Recolor(color))); }
                }
            }
        } else {
            let rect = text.rect;
            out.push(LineItem::Text(text));
            if recolor.is_some() { out.push(self.ink(owner, rect, Ink::Restore)); }
        }
    }

    /// A fragment of no ink that stands for `ink` at `rect`.
    fn ink(&mut self, owner: usize, rect: Rect, ink: Ink) -> LineItem {
        let at = self.inks.len();
        self.inks.push(ink);
        LineItem::Text(TextFragment {
            node: None, owner: self.dress(owner, BARE), rect, text: INK.to_owned(), font_id: 0,
            local_y: rect.y - self.tree.nodes[owner].border_box.y,
            color: Color { r: (at >> 16) as u8, g: (at >> 8) as u8, b: at as u8, a: 255 },
            decoration: TextDecoration::default(), shaping_text: None, projected_mode: None, combined: false, trimmed: false,
            baseline_from_over: 0.0, natural_horizontal_advance: rect.width, shaping_offset: 0.0, shaping_advance: 0.0,
        })
    }

    /// `shadows` of `text` alone. They have an owner of their own, as those of one owner in a
    /// block are painted together.
    fn shadow(&mut self, text: TextFragment, shadows: Arc<[TextShadow]>) -> LineItem {
        let mut node = dressed(&self.tree.nodes[text.owner], BARE);
        Arc::make_mut(&mut Arc::make_mut(&mut node.style).inherited).text_shadow = shadows;
        let owner = self.add(node);
        LineItem::Text(TextFragment { owner, color: Color::TRANSPARENT, ..unadorned(&text) })
    }

    fn add(&mut self, node: PaintNode) -> usize {
        self.edits.nodes.push(node);
        self.tree.nodes.len() + self.edits.nodes.len() - 1
    }

    /// The box that stands for `owner` in `dress`.
    fn dress(&mut self, owner: usize, dress: Dress) -> usize {
        if let Some(&known) = self.dressed.get(&(owner, dress)) { return known; }
        let at = self.add(dressed(&self.tree.nodes[owner], dress));
        self.dressed.insert((owner, dress), at);
        at
    }
}

/// A fragment with the cluster boundaries it is cut at.
struct Cut<'a> {
    t: &'a TextFragment,
    run: Option<&'a TextRun>,
    cuts: Vec<usize>,
    /// Where each stands along the line, from the left end of the fragment or the top of a vertical one.
    edges: Vec<f32>,
    /// The box of the line.
    line: Rect,
}

fn has_lines(d: &TextDecoration) -> bool { d.underline || d.overline || d.line_through }

fn vertical(t: &TextFragment) -> bool { !matches!(t.projected_mode, None | Some(WritingMode::HorizontalTb)) }

/// `rect` grown to hold all the height of its line.
fn across(line: Rect, vertical: bool, rect: Rect) -> Rect {
    let grown = |a: f32, b: f32, from: f32, to: f32| (a.min(from), b.max(to) - a.min(from));
    if vertical {
        let (x, width) = grown(rect.x, rect.right(), line.x, line.right());
        Rect { x, width, ..rect }
    } else {
        let (y, height) = grown(rect.y, rect.bottom(), line.y, line.bottom());
        Rect { y, height, ..rect }
    }
}

impl Cut<'_> {
    fn edge(&self, cluster: usize) -> f32 { self.edges[self.cuts.binary_search(&cluster).expect("a cut")] }

    /// The box of clusters `from..to`.
    fn rect(&self, from: usize, to: usize) -> Rect { self.stretch(self.edge(from).min(self.edge(to)), self.edge(from).max(self.edge(to))) }

    /// [`Self::rect`] without the letter-spacing to a cluster that is not under the highlight.
    fn ground(&self, from: usize, to: usize) -> Rect {
        let spacing = self.run.filter(|run| !run.rtl && to < run.clusters()).map_or(0.0, |run| run.font.letter_spacing.max(0.0));
        self.stretch(self.edge(from).min(self.edge(to)), (self.edge(from).max(self.edge(to)) - spacing).max(0.0))
    }

    /// The part of the fragment between `a` and `b` along the line.
    fn stretch(&self, a: f32, b: f32) -> Rect {
        let r = self.t.rect;
        match self.t.projected_mode {
            _ if !vertical(self.t) => Rect::new(r.x + a, r.y, b - a, r.height),
            Some(WritingMode::SidewaysLr) => Rect::new(r.x, r.bottom() - b, r.width, b - a),
            _ => Rect::new(r.x, r.y + a, r.width, b - a),
        }
    }

    /// The fragment of `piece` with the lines that go over it.
    fn lined(&self, piece: &Piece) -> TextFragment {
        let text = self.piece(piece.from, piece.to);
        if piece.lines == Lines::None { TextFragment { decoration: TextDecoration::default(), ..text } } else { text }
    }

    /// The fragment of clusters `from..to`, which still joins the letters beside it.
    fn piece(&self, from: usize, to: usize) -> TextFragment {
        let t = self.t;
        let Some(run) = self.run.filter(|run| from > 0 || to < run.clusters()) else { return t.clone() };
        let rect = self.rect(from, to);
        let shaping_text = t.shaping_text.as_deref().and_then(|_| {
            let (mut before, mut after) = (None, false);
            let part = run.cuts[from].0..run.cuts[to].0;
            TextFragment::visit_arabic_joins(&run.text, |at, c, joins_before, joins_after| {
                if part.contains(&at) && !TextFragment::joins_transparently(c) {
                    before.get_or_insert(joins_before);
                    after = joins_after;
                }
            });
            let joiner = |joins: bool| if joins { "\u{200D}" } else { "" };
            let text = format!("{}{}{}", joiner(before == Some(true)), run.shown(from, to), joiner(after));
            Some(Arc::from(text))
        });
        let (part, all) = if vertical(t) { (rect.height, t.rect.height) } else { (rect.width, t.rect.width) };
        let advance = if all > 0.0 { t.natural_horizontal_advance * part / all } else { 0.0 };
        TextFragment { rect, text: run.drawn(from, to), shaping_text, natural_horizontal_advance: advance, ..t.clone() }
    }
}

/// `t` without its decorations, and out of reach of those `::first-line` gives a text node.
fn unadorned(t: &TextFragment) -> TextFragment { TextFragment { node: None, decoration: TextDecoration::default(), ..t.clone() } }

/// A box that stands for `of` in `dress`.
fn dressed(of: &PaintNode, dress: Dress) -> PaintNode {
    let mut node = PaintNode::blank();
    // Lines nest their items by these.
    (node.id, node.content, node.parent, node.inline_parent_id) = (of.id, of.content.clone(), of.parent, of.inline_parent_id);
    node.style = Arc::clone(&of.style);
    let style = Arc::make_mut(&mut node.style);
    let inherited = Arc::make_mut(&mut style.inherited);
    if dress.spaces || inherited.ext.is_some() {
        let ext = Arc::make_mut(inherited.ext.get_or_insert_with(Default::default));
        if !dress.fill { ext.set_extra(PropId::WebkitTextFillColor, None); }
        if !dress.emphasis { ext.set_extra(PropId::TextEmphasisStyle, None); }
        if dress.spaces { ext.set_extra(PropId::TextDecorationSkipSpaces, Some("none".to_owned())); }
    }
    if !dress.shadows { inherited.text_shadow = Default::default(); }
    if let Some(lines) = dress.lines {
        let line = &mut style.box_style.paint_mut().text_decoration_line;
        [line.underline, line.overline, line.line_through] = lines;
    }
    node
}
