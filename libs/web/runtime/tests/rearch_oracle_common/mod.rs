#![forbid(unsafe_code)]
//! Shared parts of the rearchitecture oracle and the 19k baseline: deterministic documents and a
//! canonical form of what a document shows. The canonical form names DOM nodes by their tree path
//! and resources by their first use, so two documents that show the same thing compare equal
//! whatever their arenas, handles and font tables hold.

use makepad_web_dom::{Dom, NodeData, NodeId};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintableTree};
use makepad_web_net::MockTransport;
use makepad_web_paint::{build_display_list, hit_test, rasterize_display_list, root_scroll_bounds, RgbaFramebuffer, SoftwareResources};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{DisplayItem, DisplayList, FixedTextMeasurer, PageCommand, PageEvent, Point, Size, WebInputEvent};
use std::collections::HashMap;
use std::fmt::Write;
use std::num::NonZeroU32;
use std::time::Duration;

/// Layout ids from here up name generated boxes (the runtime's `PSEUDO_ID_BASE`).
const GENERATED_ID: u32 = 0x8000_0000;

/// A deterministic page session and the pictures it sent, so its frames rasterize in full.
pub struct Doc {
    pub page: PageSession,
    res: SoftwareResources,
}

impl Doc {
    pub fn load(html: &str, view: Size) -> Self {
        let config = RuntimeConfig { deterministic_clock: true, ..RuntimeConfig::default() };
        let page = PageSession::with_transport(view, config, MockTransport::default());
        let mut doc = Self { page, res: SoftwareResources::default() };
        doc.send(PageCommand::LoadHtml { base_url: "https://oracle.test/".into(), html: html.into() });
        let events = doc.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(500));
        doc.keep(events);
        assert!(!doc.page.is_loading(), "the document loads without network");
        doc.advance(0);
        doc
    }

    fn keep(&mut self, events: Vec<RuntimeEvent>) -> Option<(bool, String)> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => result = Some((ok, value)),
                RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source }) => self.res.put_svg(handle, &source),
                RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle }) => { self.res.svgs.remove(&handle); }
                _ => {}
            }
        }
        result
    }

    pub fn send(&mut self, command: PageCommand) -> Option<(bool, String)> {
        let events = self.page.handle_command(command, &mut FixedTextMeasurer);
        self.keep(events)
    }

    /// Runs `source` as one task and returns its value; a script error fails the test.
    pub fn eval(&mut self, source: &str) -> String {
        match self.send(PageCommand::EvalJs { id: 1, source: source.into() }) {
            Some((true, value)) => value,
            other => panic!("script failed: {other:?}\n{source}"),
        }
    }

    pub fn input(&mut self, event: WebInputEvent) {
        self.send(PageCommand::Input(event));
    }

    /// Advances the page clock by `ms` and runs a rendering update with animation frames.
    pub fn advance(&mut self, ms: u64) {
        let events = self.page.advance_time(Duration::from_millis(ms), true, &mut FixedTextMeasurer);
        self.keep(events);
    }

    /// Restyles, lays out and paints every document from scratch at the next update.
    pub fn rebuild(&mut self) {
        self.page.invalidate_render_tree();
        let events = self.page.poll(&mut FixedTextMeasurer);
        self.keep(events);
    }

    /// The frame on screen, rasterized with this document's own pictures.
    pub fn pixels(&self) -> RgbaFramebuffer {
        rasterize_display_list(self.page.display_list().expect("a presented frame"), &self.res)
    }

    pub fn canon(&self, hit_points: &[Point]) -> Canon {
        let dom = self.page.dom();
        let tree = self.page.paint_tree();
        let (dom_lines, keys) = canonical_dom(dom, document_of(dom, tree));
        let key = |id: LayoutNodeId| layout_key(&keys, id);
        let (boxes, order) = canonical_boxes(tree, &key);
        let paint = canonical_display_list(&build_display_list(tree, tree.viewport));
        let hits = hit_points.iter().map(|&p| match hit_test(tree, p) {
            Some(h) => format!("{p:?} -> {} text={} local={:?} cursor={:?}", key(h.node),
                h.text_node.map_or("-".into(), key), h.local, h.cursor),
            None => format!("{p:?} -> none"),
        }).collect();
        let scroll = format!("viewport_scroll={:?} content={:?} bounds={:?} canvas={:?} body_overflow={:?} boxes={}",
            tree.viewport_scroll, tree.content_size, root_scroll_bounds(tree), tree.canvas_background,
            tree.body_overflow, order.len());
        Canon { dom: dom_lines, boxes, paint, hits, scroll, pixels: self.pixels() }
    }
}

/// What a document shows, in a form free of arena ids and allocation order.
pub struct Canon {
    pub dom: Vec<String>,
    pub boxes: Vec<String>,
    pub paint: Vec<String>,
    pub hits: Vec<String>,
    pub scroll: String,
    pub pixels: RgbaFramebuffer,
}

impl Canon {
    /// Fails with the first difference of each part, `self` (live) against the reference.
    /// Returns how many lines matched only at 1/64 px (see [`same_lines`]).
    pub fn assert_same(&self, reference: &Canon, label: &str) -> usize {
        let drift = same_lines(&self.dom, &reference.dom, label, "DOM tree")
            + same_lines(&self.boxes, &reference.boxes, label, "boxes, lines and baselines")
            + same_lines(std::slice::from_ref(&self.scroll), std::slice::from_ref(&reference.scroll), label, "viewport scroll and extent")
            + same_lines(&self.paint, &reference.paint, label, "canonical paint order")
            + same_lines(&self.hits, &reference.hits, label, "hit-test targets");
        let (a, b) = (&self.pixels, &reference.pixels);
        assert_eq!((a.width, a.height), (b.width, b.height), "{label}: framebuffer size");
        if let Some(i) = a.rgba.chunks(4).zip(b.rgba.chunks(4)).position(|(p, q)| p != q) {
            let (x, y) = (i % a.width as usize, i / a.width as usize);
            panic!("{label}: presented pixel {x},{y} is {:?}, the reference shows {:?}",
                &a.rgba[i * 4..i * 4 + 4], &b.rgba[i * 4..i * 4 + 4]);
        }
        drift
    }
}

/// `line` with every decimal fraction rounded to 1/64 px, the precision layout units carry.
/// Integers, identifiers and tree paths stay as they are.
fn quantize(line: &str) -> String {
    let bytes = line.as_bytes();
    let (mut out, mut i) = (String::with_capacity(line.len()), 0);
    while i < bytes.len() {
        let starts = bytes[i].is_ascii_digit() || bytes[i] == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
        if !starts || i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_' || bytes[i - 1] == b'.') {
            let c = line[i..].chars().next().expect("a char");
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        let mut end = i + 1;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.'
            || bytes[end] == b'e' && bytes.get(end + 1).is_some_and(|b| b.is_ascii_digit() || *b == b'-')
            || bytes[end] == b'-' && bytes[end - 1] == b'e') { end += 1; }
        let token = &line[i..end];
        match token.parse::<f64>() {
            Ok(v) if token.contains(['.', 'e']) => {
                let q = (v * 64.).round() / 64.;
                out.push_str(&format!("{}", if q == 0. { 0. } else { q }));
            }
            _ => out.push_str(token),
        }
        i = end;
    }
    out
}

/// Fails with the first line where `live` and `reference` differ at 1/64 px, and the line before
/// it. Returns how many lines differ only below that: bit-level drift of the incremental path.
pub fn same_lines(live: &[String], reference: &[String], label: &str, what: &str) -> usize {
    let mut drift = 0;
    for i in 0..live.len().max(reference.len()) {
        let (a, b) = (live.get(i), reference.get(i));
        if a == b { continue; }
        if let (Some(a), Some(b)) = (a, b) {
            if quantize(a) == quantize(b) {
                eprintln!("{label}: subpixel difference in {what} at line {i}\n  live:      {a}\n  reference: {b}");
                drift += 1;
                continue;
            }
        }
        let at = |v: &[String], i: usize| v.get(i).cloned().unwrap_or_else(|| "<end>".into());
        let before = if i > 0 { at(live, i - 1) } else { "<start>".into() };
        panic!("{label}: {what} differ at line {i} of {}/{}\n  after:     {before}\n  live:      {}\n  reference: {}",
            live.len(), reference.len(), at(live, i), at(reference, i));
    }
    drift
}

fn document_of(dom: &Dom, tree: &PaintableTree) -> NodeId {
    let id = tree.nodes.iter().find_map(|n| n.id.filter(|id| id.0 < GENERATED_ID)).expect("a box of a DOM node");
    let mut node = NodeId(NonZeroU32::new(id.0).expect("a DOM node id"));
    while let Some(parent) = dom.parent(node) { node = parent; }
    node
}

/// The document's nodes in tree order, shadow trees after their host's children, and the path
/// that names each node.
fn canonical_dom(dom: &Dom, doc: NodeId) -> (Vec<String>, HashMap<u32, String>) {
    let (mut lines, mut keys) = (Vec::new(), HashMap::new());
    let mut stack = vec![(doc, String::from("doc"))];
    while let Some((node, key)) = stack.pop() {
        let Some(n) = dom.node(node) else { continue };
        let mut line = key.clone();
        match &n.data {
            NodeData::Element(e) => {
                let mut attrs: Vec<String> = e.attrs.iter().map(|a| match a.name.as_str() {
                    "class" => { let mut c = e.classes.clone(); c.sort(); format!("class={}", c.join(" ")) }
                    "style" => format!("style={}", a.value.split(';').map(|d| d.split_whitespace().collect::<String>())
                        .filter(|d| !d.is_empty()).collect::<Vec<_>>().join(";")),
                    _ => format!("{}={}", a.name, a.value),
                }).collect();
                attrs.sort();
                let _ = write!(line, " <{} {}>", e.tag, attrs.join(" "));
            }
            NodeData::Text(t) => { let _ = write!(line, " {t:?}"); }
            NodeData::Comment(t) => { let _ = write!(line, " <!--{t}-->"); }
            NodeData::ShadowRoot { mode, .. } => { let _ = write!(line, " #shadow-root {mode:?}"); }
            other => { let _ = write!(line, " {}", format!("{other:?}").split([' ', '(', '{']).next().unwrap_or("")); }
        }
        lines.push(line);
        let mut children: Vec<(NodeId, String)> = dom.children(node).enumerate()
            .map(|(i, c)| (c, format!("{key}/{i}"))).collect();
        if let Some(root) = dom.element_data(node).and_then(|e| e.shadow_root) {
            children.push((root, format!("{key}/#shadow")));
        }
        keys.insert(node.0.get(), key);
        stack.extend(children.into_iter().rev());
    }
    (lines, keys)
}

fn layout_key(keys: &HashMap<u32, String>, id: LayoutNodeId) -> String {
    if id.0 >= GENERATED_ID { return "generated".into(); }
    keys.get(&id.0).cloned().unwrap_or_else(|| format!("detached-node#{}", id.0))
}

/// Every box in pre-order of the box tree, with its rectangles, lines, baselines and the boxes it
/// refers to by canonical index; returns the lines and the canonical order of box indices.
fn canonical_boxes(tree: &PaintableTree, key: &dyn Fn(LayoutNodeId) -> String) -> (Vec<String>, Vec<usize>) {
    let mut order = Vec::with_capacity(tree.nodes.len());
    let mut depth = vec![0usize; tree.nodes.len()];
    let mut seen = vec![false; tree.nodes.len()];
    let mut stack = if tree.nodes.is_empty() { vec![] } else { vec![0usize] };
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) { continue; }
        order.push(i);
        for &c in tree.nodes[i].children.iter().rev() {
            if c < depth.len() { depth[c] = depth[i] + 1; stack.push(c); }
        }
    }
    // Slots no child list reaches are dead: local relayout orphans replaced boxes in place until
    // a full layout compacts the arena. A live box that still names one shows as `usize::MAX`.
    let mut canon = vec![usize::MAX; tree.nodes.len()];
    for (at, &i) in order.iter().enumerate() { canon[i] = at; }
    let c = |i: usize| canon.get(i).copied().unwrap_or(usize::MAX);
    let font = |id: u32| tree.font_table.get(id as usize).map_or_else(|| "?".into(), |f| format!("{f:?}"));
    let lines = order.iter().map(|&i| {
        let n = &tree.nodes[i];
        let mut s = format!("{:width$}{} f{}/{} {:?} parent={:?} sp={:?} vf={} ib={} bb={:?} pb={:?} cb={:?} ov={:?} so={:?}",
            "", n.id.map_or("anon".into(), key), n.fragment_index, n.fragment_count,
            std::mem::discriminant(&n.content), n.parent.map(c), n.stacking_parent().map(c), n.non_viewport_fixed(),
            n.is_ib_wrapper(), n.border_box, n.padding_box, n.content_box, n.overflow_rect, n.scroll_offset,
            width = depth[i].min(40));
        for line in n.lines.iter() {
            let _ = write!(s, "\n    line {:?} baseline={}", line.rect, line.baseline);
            for item in &line.items {
                let _ = match item {
                    LineItem::Text(t) => write!(s, " [text {} owner={} {:?} {:?} {} {:?} {:?}]", t.node.map_or("marker".into(), key),
                        c(t.owner), t.rect, t.text, font(t.font_id), t.color, t.decoration),
                    LineItem::InlineBox { node, rect } => write!(s, " [inline {} {rect:?}]", c(*node)),
                    LineItem::Atomic { node } => write!(s, " [atomic {}]", c(*node)),
                };
            }
        }
        s
    }).collect();
    (lines, order)
}

/// The display list item by item, with text runs resolved and resource handles and scroll ids
/// replaced by the order of their first use.
fn canonical_display_list(list: &DisplayList) -> Vec<String> {
    let mut ids: HashMap<String, usize> = HashMap::new();
    let mut ordinal = |raw: String| { let next = ids.len(); format!("#{}", *ids.entry(raw).or_insert(next)) };
    let mut out = vec![format!("viewport={:?} content={:?} background={:?}", list.viewport, list.content_size, list.background)];
    for item in &list.items {
        out.push(match item {
            DisplayItem::TextRun { .. } => {
                let t = list.text_run_of(item).expect("a text run");
                format!("Text {:?} max={} {:?} {:?} {:?} {:?}", t.pos, t.max_width, t.text, t.font, t.color, t.decoration)
            }
            DisplayItem::PushScroll { id, offset } => format!("PushScroll {} {offset:?}", ordinal(format!("scroll{id:?}"))),
            DisplayItem::DrawSvg { rect, svg } => format!("DrawSvg {rect:?} {}", ordinal(format!("{svg:?}"))),
            DisplayItem::DrawImage { rect, image } => format!("DrawImage {rect:?} {}", ordinal(format!("{image:?}"))),
            DisplayItem::DrawCanvas { rect, canvas } => format!("DrawCanvas {rect:?} {}", ordinal(format!("{canvas:?}"))),
            DisplayItem::DrawVideo { rect, video } => format!("DrawVideo {rect:?} {}", ordinal(format!("{video:?}"))),
            DisplayItem::PushSvgFilter(f) => format!("PushSvgFilter {:?} {:?} {} {:?} {:?}", f.bounds, f.bbox,
                ordinal(format!("{:?}", f.svg)), f.filter, f.current_color),
            DisplayItem::PushSvgClipPath(c) => format!("PushSvgClipPath {:?} {} {:?}", c.bbox, ordinal(format!("{:?}", c.svg)), c.clip_id),
            DisplayItem::PushSvgMask(m) => format!("PushSvgMask {:?} {:?} {} {:?} {:?}", m.bounds, m.bbox,
                ordinal(format!("{:?}", m.svg)), m.mask_id, m.luminance),
            other => format!("{other:?}"),
        });
    }
    out
}
