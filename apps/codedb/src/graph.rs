//! The relationship graph around one item: a layered layout (callers left,
//! callees right, writers and readers below the callers, locks below the
//! callees) and the pan/zoom canvas that draws it.

use crate::{model::{short, Row}, theme::Palette, worker::Relations};
use makepad_widgets::*;
use std::collections::HashMap;

pub const NODE_W: f64 = 214.0;
pub const NODE_H: f64 = 38.0;
const COLUMN: f64 = 290.0;
const ROW: f64 = 50.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Center,
    Static,
    Dispatch,
    Write,
    Read,
    Lock,
    Impact,
}

impl Link {
    pub fn label(self) -> &'static str {
        match self {
            Link::Center => "selected item",
            Link::Static => "static call",
            Link::Dispatch => "trait dispatch",
            Link::Write => "field write",
            Link::Read => "field read",
            Link::Lock => "lock acquire",
            Link::Impact => "blast radius",
        }
    }

    fn call(detail: &str) -> Self {
        if detail == "static" {
            Link::Static
        } else {
            Link::Dispatch
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Filters {
    pub callers: bool,
    pub callees: bool,
    pub access: bool,
    pub locks: bool,
    pub impact: bool,
}

impl Default for Filters {
    fn default() -> Self {
        Self { callers: true, callees: true, access: true, locks: true, impact: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub path: String,
    pub link: Link,
    /// Top-left, in graph coordinates; the centre node sits at the origin.
    pub x: f64,
    pub y: f64,
    pub signature: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    /// (from, to): the arrow follows the call or the access.
    pub edges: Vec<(usize, usize, Link)>,
}

struct Builder {
    graph: Graph,
    index: HashMap<String, usize>,
    /// (column, lane) -> paths waiting for their row.
    columns: HashMap<(i32, u8), Vec<usize>>,
}

impl Builder {
    fn node(&mut self, path: &str, link: Link, column: i32, lane: u8) -> usize {
        if let Some(&i) = self.index.get(path) {
            return i;
        }
        let i = self.graph.nodes.len();
        self.graph.nodes.push(Node { path: path.into(), link, x: column as f64 * COLUMN - NODE_W * 0.5, y: 0.0, signature: String::new() });
        self.index.insert(path.into(), i);
        self.columns.entry((column, lane)).or_default().push(i);
        i
    }

    fn edge(&mut self, from: usize, to: usize, link: Link) {
        if from != to && !self.graph.edges.iter().any(|e| (e.0, e.1) == (from, to)) {
            self.graph.edges.push((from, to, link));
        }
    }

    /// Callers (`side` -1) or callees (+1), nearest first; `via` names the hop.
    fn calls(&mut self, rows: &[Row], side: i32) {
        let mut sorted: Vec<&Row> = rows.iter().filter(|r| r.depth > 0).collect();
        sorted.sort_by_key(|r| r.depth);
        for row in sorted {
            let parent = row.detail.strip_prefix("via ").and_then(|p| self.index.get(p)).copied().unwrap_or(0);
            let link = Link::call(&row.kind);
            let node = self.node(&row.path, link, side * row.depth as i32, 0);
            if side < 0 {
                self.edge(node, parent, link);
            } else {
                self.edge(parent, node, link);
            }
        }
    }
}

pub fn layout(center: &str, relations: &Relations, filters: Filters) -> Graph {
    let mut b = Builder { graph: Graph::default(), index: HashMap::new(), columns: HashMap::new() };
    b.node(center, Link::Center, 0, 0);
    if filters.callers {
        b.calls(&relations.callers, -1);
    }
    if filters.callees {
        b.calls(&relations.callees, 1);
    }
    if filters.access {
        for (rows, link) in [(&relations.writers, Link::Write), (&relations.readers, Link::Read)] {
            for row in rows.iter().filter(|r| r.kind != "omitted") {
                let node = b.node(&row.path, link, -1, 1);
                b.edge(node, 0, link);
            }
        }
    }
    if filters.locks {
        for row in relations.locks.iter().filter(|r| r.kind.starts_with("lock") || r.kind == "held") {
            // The chain ends at the holder; the detail names the lock.
            let node = b.node(&format!("{} · {}", short(row.target()), row.detail), Link::Lock, 1, 1);
            b.edge(0, node, Link::Lock);
        }
    }
    if filters.impact {
        for row in &relations.impact {
            let column = match row.kind.as_str() {
                "caller" => -1,
                "transitive" | "test" => -2,
                "crates" | "omitted" => continue,
                _ => -1,
            };
            let node = b.node(&row.path, Link::Impact, column, 2);
            b.edge(node, 0, Link::Impact);
        }
    }
    // Rows: each column centres its first lane on the item, lower lanes follow.
    let Builder { mut graph, columns, .. } = b;
    let mut keys: Vec<(i32, u8)> = columns.keys().copied().collect();
    keys.sort_unstable();
    let mut bottom: HashMap<i32, f64> = HashMap::new();
    for key in keys {
        let nodes = &columns[&key];
        let start = bottom.get(&key.0).map_or(-((nodes.len() as f64 - 1.0) * ROW) * 0.5 - NODE_H * 0.5, |b| b + ROW * 0.5);
        for (row, &i) in nodes.iter().enumerate() {
            graph.nodes[i].y = start + row as f64 * ROW;
        }
        bottom.insert(key.0, start + nodes.len() as f64 * ROW);
    }
    graph
}

/// What the canvas shows: `pan` is the graph point at its centre.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub pan: DVec2,
    pub zoom: f64,
}

impl Default for Camera {
    fn default() -> Self {
        Self { pan: dvec2(0.0, 0.0), zoom: 1.0 }
    }
}

impl Camera {
    pub fn to_screen(&self, rect: Rect, p: DVec2) -> DVec2 {
        rect.pos + rect.size * 0.5 + (p - self.pan) * self.zoom
    }

    pub fn to_graph(&self, rect: Rect, p: DVec2) -> DVec2 {
        (p - rect.pos - rect.size * 0.5) / self.zoom + self.pan
    }

    /// Zoom by `factor`, keeping the graph point under `at` still.
    pub fn zoom_about(&mut self, rect: Rect, at: DVec2, factor: f64) {
        let held = self.to_graph(rect, at);
        self.zoom = (self.zoom * factor).clamp(0.2, 3.0);
        self.pan += held - self.to_graph(rect, at);
    }
}

impl Graph {
    /// The camera that shows every column in a canvas `width` wide, never
    /// magnified; tall fans pan.
    pub fn fit(&self, width: f64) -> Camera {
        let left = self.nodes.iter().map(|n| n.x).fold(f64::MAX, f64::min);
        let right = self.nodes.iter().map(|n| n.x + NODE_W).fold(f64::MIN, f64::max);
        if self.nodes.is_empty() {
            return Camera::default();
        }
        Camera { pan: dvec2((left + right) * 0.5, 0.0), zoom: ((width - 32.0) / (right - left)).clamp(0.45, 1.0) }
    }

    pub fn hit(&self, p: DVec2) -> Option<usize> {
        self.nodes.iter().position(|n| Rect { pos: dvec2(n.x, n.y), size: dvec2(NODE_W, NODE_H) }.contains(p))
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    set_type_default() do #(DrawGraphShape::script_shader(vm)){
        ..mod.draw.DrawQuad
        color: #0000
        border_color: #0000
        a: vec2(0.0, 0.0)
        b: vec2(0.0, 0.0)
        radius: 0.0
        stroke: 1.0
        segment: 0.0
        pixel: fn() {
            let p = self.pos * self.rect_size
            let dpi = self.draw_pass.dpi_factor
            if self.segment > 0.5 {
                let pa = p - self.a
                let ba = self.b - self.a
                let h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.0001), 0.0, 1.0)
                let d = length(pa - ba * h) - self.stroke * 0.5
                let alpha = clamp(0.5 - d * dpi, 0.0, 1.0) * self.color.a
                return vec4(self.color.rgb * alpha, alpha)
            }
            let half = self.rect_size * 0.5
            let r = min(self.radius, min(half.x, half.y))
            let q = abs(p - half) - half + vec2(r, r)
            let d = length(max(q, vec2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r
            let cover = clamp(0.5 - d * dpi, 0.0, 1.0)
            let inner = clamp(0.5 - (d + self.stroke) * dpi, 0.0, 1.0)
            let color = mix(self.border_color, self.color, inner)
            let alpha = cover * color.a
            return vec4(color.rgb * alpha, alpha)
        }
    }

    mod.widgets.GraphCanvasBase = #(GraphCanvas::register_widget(vm))
    mod.widgets.GraphCanvas = set_type_default() do mod.widgets.GraphCanvasBase{
        width: Fill
        height: Fill
        draw_name +: {text_style: theme.font_bold{font_size: 9.5}}
        draw_note +: {text_style: theme.font_regular{font_size: 8.0}}
        draw_tip_text +: {text_style: theme.font_code{font_size: 9.0}}
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGraphShape {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live]
    pub border_color: Vec4f,
    #[live]
    pub a: Vec2f,
    #[live]
    pub b: Vec2f,
    #[live]
    pub radius: f32,
    #[live]
    pub stroke: f32,
    #[live]
    pub segment: f32,
}

#[derive(Clone, Debug, Default)]
pub enum GraphAction {
    #[default]
    None,
    Select(String),
}

#[derive(Script, ScriptHook, Widget)]
pub struct GraphCanvas {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_bg: DrawColor,
    #[live]
    draw_shape: DrawGraphShape,
    #[live]
    draw_name: DrawText,
    #[live]
    draw_note: DrawText,
    #[live]
    draw_tip: DrawGraphShape,
    #[live]
    draw_tip_text: DrawText,
    #[rust]
    graph: Graph,
    #[rust]
    camera: Camera,
    #[rust]
    palette: Palette,
    #[rust]
    rect: Rect,
    #[rust]
    hover: Option<usize>,
    #[rust]
    drag: Option<DVec2>,
    #[rust]
    next_frame: NextFrame,
    /// The pan still to glide off after a re-centre.
    #[rust]
    glide: DVec2,
    /// Frame the graph on the next draw, once the canvas has a width.
    #[rust]
    refit: bool,
}

fn vec2f_of(p: DVec2) -> Vec2f {
    vec2f(p.x as f32, p.y as f32)
}

impl GraphCanvas {
    /// Show `graph`. A node clicked in the old one glides to the middle.
    pub fn set_graph(&mut self, cx: &mut Cx, graph: Graph, palette: Palette) {
        let recentred = graph.nodes.first().map(|n| &n.path) != self.graph.nodes.first().map(|n| &n.path);
        if recentred {
            let from = graph.nodes.first().and_then(|c| self.graph.nodes.iter().find(|n| n.path == c.path));
            self.glide = from.map_or(dvec2(0.0, 0.0), |n| {
                self.camera.pan - dvec2(n.x + NODE_W * 0.5, n.y + NODE_H * 0.5)
            });
            self.next_frame = cx.new_next_frame();
        }
        self.refit = true;
        self.graph = graph;
        self.palette = palette;
        self.hover = None;
        self.draw_bg.redraw(cx);
    }

    fn color(&self, link: Link) -> Vec4f {
        let p = &self.palette;
        match link {
            Link::Center => p.accent,
            Link::Static => p.info,
            Link::Dispatch => p.tertiary,
            Link::Write => p.error,
            Link::Read => p.ok,
            Link::Lock => p.warning,
            Link::Impact => p.dim,
        }
    }

    fn line(&mut self, cx: &mut Cx2d, from: DVec2, to: DVec2, color: Vec4f, stroke: f64) {
        let pos = dvec2(from.x.min(to.x) - stroke, from.y.min(to.y) - stroke);
        let size = dvec2((from.x - to.x).abs() + stroke * 2.0, (from.y - to.y).abs() + stroke * 2.0);
        self.draw_shape.segment = 1.0;
        self.draw_shape.color = color;
        self.draw_shape.stroke = stroke as f32;
        self.draw_shape.a = vec2f_of(from - pos);
        self.draw_shape.b = vec2f_of(to - pos);
        self.draw_shape.draw_abs(cx, Rect { pos, size });
    }

    fn draw_graph(&mut self, cx: &mut Cx2d) {
        let rect = self.rect;
        let zoom = self.camera.zoom;
        let mut camera = self.camera;
        camera.pan += self.glide;
        let size = dvec2(NODE_W, NODE_H) * zoom;
        for i in 0..self.graph.edges.len() {
            let (from, to, link) = self.graph.edges[i];
            let (a, b) = (&self.graph.nodes[from], &self.graph.nodes[to]);
            // Leave the side facing the other node.
            let leftward = a.x <= b.x;
            let start = camera.to_screen(rect, dvec2(a.x + if leftward { NODE_W } else { 0.0 }, a.y + NODE_H * 0.5));
            let end = camera.to_screen(rect, dvec2(b.x + if leftward { 0.0 } else { NODE_W }, b.y + NODE_H * 0.5));
            if start.x.max(end.x) < rect.pos.x || start.x.min(end.x) > rect.pos.x + rect.size.x
                || start.y.max(end.y) < rect.pos.y || start.y.min(end.y) > rect.pos.y + rect.size.y
            {
                continue;
            }
            let color = self.color(link);
            let lit = self.hover.is_some_and(|h| h == from || h == to);
            let color = Vec4f { w: if lit { 1.0 } else { 0.6 }, ..color };
            let stroke = if lit { 2.4 } else { 1.4 };
            // A cubic with level ends, as short segments.
            let bend = (end.x - start.x) * 0.5;
            let (c1, c2) = (start + dvec2(bend, 0.0), end - dvec2(bend, 0.0));
            let mut last = start;
            for step in 1..=14 {
                let t = step as f64 / 14.0;
                let u = 1.0 - t;
                let p = start * (u * u * u) + c1 * (3.0 * u * u * t) + c2 * (3.0 * u * t * t) + end * (t * t * t);
                self.line(cx, last, p, color, stroke);
                last = p;
            }
            // The arrow head, pointing into the target.
            let back = if end.x >= start.x { -7.0 } else { 7.0 } * zoom;
            self.line(cx, end + dvec2(back, -4.0 * zoom), end, color, stroke);
            self.line(cx, end + dvec2(back, 4.0 * zoom), end, color, stroke);
        }
        let visible: Vec<usize> = (0..self.graph.nodes.len())
            .filter(|&i| {
                let n = &self.graph.nodes[i];
                let pos = camera.to_screen(rect, dvec2(n.x, n.y));
                pos.x < rect.pos.x + rect.size.x && pos.y < rect.pos.y + rect.size.y
                    && pos.x + size.x > rect.pos.x && pos.y + size.y > rect.pos.y
            })
            .collect();
        for &i in &visible {
            let (link, x, y) = (self.graph.nodes[i].link, self.graph.nodes[i].x, self.graph.nodes[i].y);
            let pos = camera.to_screen(rect, dvec2(x, y));
            let color = self.color(link);
            self.draw_shape.segment = 0.0;
            self.draw_shape.radius = (8.0 * zoom) as f32;
            self.draw_shape.color = if link == Link::Center {
                self.palette.select
            } else if self.hover == Some(i) {
                self.palette.hover
            } else {
                self.palette.panel
            };
            self.draw_shape.border_color = color;
            self.draw_shape.stroke = if link == Link::Center { 2.0 } else { 1.0 };
            self.draw_shape.draw_abs(cx, Rect { pos, size });
        }
        // Text too small to read is left out.
        if zoom < 0.45 {
            return;
        }
        self.draw_name.text_style.font_size = (9.5 * zoom) as f32;
        self.draw_note.text_style.font_size = (8.0 * zoom) as f32;
        self.draw_name.color = self.palette.text;
        self.draw_note.color = self.palette.dim;
        for &i in &visible {
            let node = &self.graph.nodes[i];
            let pos = camera.to_screen(rect, dvec2(node.x, node.y));
            let (name, note) = if node.link == Link::Lock {
                (clip(&node.path, 32), node.link.label().to_string())
            } else {
                let parent = node.path.rsplit_once("::").map_or("", |p| p.0);
                (clip(short(&node.path), 30), clip_front(parent, 36))
            };
            self.draw_name.draw_abs(cx, pos + dvec2(10.0, 6.0) * zoom, &name);
            self.draw_note.draw_abs(cx, pos + dvec2(10.0, 22.0) * zoom, &note);
        }
    }

    fn draw_tooltip(&mut self, cx: &mut Cx2d) {
        let Some(node) = self.hover.and_then(|i| self.graph.nodes.get(i)) else { return };
        let title = format!("{} · {}", node.link.label(), node.path);
        let signature = if node.signature.is_empty() { "(outside the indexed workspace)" } else { &node.signature };
        let width_of = |draw: &mut DrawText, cx: &mut Cx2d, s: &str| {
            draw.layout(cx, 0.0, 0.0, None, false, Align::default(), s).size_in_lpxs.width as f64
        };
        let room = ((self.rect.size.x - 40.0) / 7.0).max(20.0) as usize;
        let (title, signature) = (clip(&title, room), clip(signature, room));
        let width = width_of(&mut self.draw_tip_text, cx, &title).max(width_of(&mut self.draw_tip_text, cx, &signature)) + 20.0;
        let pos = dvec2(self.rect.pos.x + 10.0, self.rect.pos.y + self.rect.size.y - 50.0);
        // Above every node and label.
        self.draw_tip.new_draw_call(cx);
        self.draw_tip.segment = 0.0;
        self.draw_tip.radius = 7.0;
        self.draw_tip.stroke = 1.0;
        self.draw_tip.color = self.palette.panel;
        self.draw_tip.border_color = self.palette.border;
        self.draw_tip.draw_abs(cx, Rect { pos, size: dvec2(width, 40.0) });
        self.draw_tip_text.new_draw_call(cx);
        self.draw_tip_text.color = self.palette.dim;
        self.draw_tip_text.draw_abs(cx, pos + dvec2(10.0, 6.0), &title);
        self.draw_tip_text.color = self.palette.text;
        self.draw_tip_text.draw_abs(cx, pos + dvec2(10.0, 22.0), &signature);
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.into();
    }
    s.chars().take(max.saturating_sub(1)).chain(['…']).collect()
}

/// Keep the end of a path, the part that tells items apart.
fn clip_front(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.into();
    }
    ['…'].into_iter().chain(s.chars().skip(count + 1 - max)).collect()
}

impl Widget for GraphCanvas {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.next_frame.is_event(event).is_some() {
            self.glide = self.glide * 0.75;
            if self.glide.x.abs() + self.glide.y.abs() > 0.5 {
                self.next_frame = cx.new_next_frame();
            } else {
                self.glide = dvec2(0.0, 0.0);
            }
            self.draw_bg.redraw(cx);
        }
        match event.hits(cx, self.draw_bg.area()) {
            Hit::FingerDown(e) if e.is_primary_hit() => self.drag = Some(self.camera.pan),
            Hit::FingerMove(e) => {
                if let Some(start) = self.drag {
                    self.camera.pan = start - (e.abs - e.abs_start) / self.camera.zoom;
                    self.draw_bg.redraw(cx);
                }
            }
            Hit::FingerUp(e) => {
                self.drag = None;
                if e.is_over && e.was_tap() {
                    if let Some(i) = self.graph.hit(self.camera.to_graph(self.rect, e.abs)) {
                        let node = &self.graph.nodes[i];
                        if node.link != Link::Lock {
                            cx.widget_action(self.uid, GraphAction::Select(node.path.clone()));
                        }
                    }
                }
            }
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                let hover = self.graph.hit(self.camera.to_graph(self.rect, e.abs));
                cx.set_cursor(if hover.is_some() { MouseCursor::Hand } else { MouseCursor::Default });
                if hover != self.hover {
                    self.hover = hover;
                    self.draw_bg.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => {
                self.hover = None;
                self.draw_bg.redraw(cx);
            }
            Hit::FingerScroll(e) => {
                self.camera.zoom_about(self.rect, e.abs, (-e.scroll.y * 0.006).exp());
                self.draw_bg.redraw(cx);
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        self.draw_bg.color = self.palette.bg;
        self.draw_bg.begin(cx, walk, self.layout);
        self.rect = cx.turtle().rect();
        if self.refit && self.rect.size.x > 0.0 {
            self.refit = false;
            self.camera = self.graph.fit(self.rect.size.x);
        }
        self.draw_graph(cx);
        self.draw_tooltip(cx);
        self.draw_bg.end(cx);
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, path: &str, detail: &str, depth: usize) -> Row {
        Row { kind: kind.into(), path: path.into(), detail: detail.into(), depth, ..Default::default() }
    }

    #[test]
    fn layers_do_not_overlap_and_the_camera_hits_what_it_draws() {
        let relations = Relations {
            callers: (0..40).map(|i| row("static", &format!("a::c{i}"), "", 1)).chain([row("static", "a::far", "via a::c3", 2)]).collect(),
            callees: vec![row("static", "a::me", "", 0), row("trait-method", "a::t", "", 1)],
            writers: vec![row("write", "a::w", "store", 0)],
            readers: vec![row("read", "a::w", "", 0), row("read", "a::r", "", 0)],
            locks: vec![row("lock", "a::me", "self.m", 0)],
            impact: vec![row("transitive", "a::deep", "", 0)],
        };
        let graph = layout("a::me", &relations, Filters { impact: true, ..Default::default() });
        assert_eq!((graph.nodes[0].x, graph.nodes[0].y), (-NODE_W * 0.5, -NODE_H * 0.5));
        for (i, a) in graph.nodes.iter().enumerate() {
            for b in &graph.nodes[i + 1..] {
                assert!((a.x - b.x).abs() >= NODE_W || (a.y - b.y).abs() >= NODE_H, "{} on {}", a.path, b.path);
            }
        }
        let find = |path: &str| graph.nodes.iter().position(|n| n.path == path).unwrap();
        assert!(graph.edges.contains(&(find("a::far"), find("a::c3"), Link::Static)));
        assert!(graph.edges.contains(&(0, find("a::t"), Link::Dispatch)));
        assert_eq!(graph.nodes[find("a::w")].link, Link::Write, "a writer that also reads is one node");

        let rect = Rect { pos: dvec2(100.0, 50.0), size: dvec2(800.0, 600.0) };
        let mut camera = Camera::default();
        let at = dvec2(250.0, 200.0);
        let held = camera.to_graph(rect, at);
        camera.zoom_about(rect, at, 1.7);
        camera.pan += dvec2(12.0, -7.0);
        assert!((camera.to_screen(rect, held) - at).length() < 25.0);
        let target = &graph.nodes[find("a::t")];
        let screen = camera.to_screen(rect, dvec2(target.x + 4.0, target.y + 4.0));
        assert_eq!(graph.hit(camera.to_graph(rect, screen)), Some(find("a::t")));

        let fitted = graph.fit(500.0);
        for node in &graph.nodes {
            let x = fitted.to_screen(rect, dvec2(node.x, node.y)).x;
            assert!(x >= rect.pos.x + 150.0 && x + NODE_W * fitted.zoom <= rect.pos.x + 650.0, "{} off a 500 wide view", node.path);
        }

        let calls_only = layout("a::me", &relations, Filters { callers: false, access: false, locks: false, ..Default::default() });
        assert_eq!(calls_only.nodes.len(), 2);
    }
}
