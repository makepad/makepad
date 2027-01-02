#![forbid(unsafe_code)]
//! Rendering-update delivery for resize and intersection observers.

use super::{client_padding, drain_records, grow_by_margin, overlap, IntersectionRecord, IntersectionState, MarginEdge};
use crate::cssom_extra::geometry;
use crate::tree_build::layout_id;
use makepad_web_layout::PaintableTree;
use crate::js_host::{arg, prop, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use makepad_web_css::FastSet;
use makepad_web_dom::NodeId;
use makepad_web_types::{Rect, TextMeasurer};
use std::collections::HashMap;

pub(crate) struct ResizeObserverState {
    pub obj: ObjId,
    pub callback: ObjId,
    pub targets: Vec<NodeId>,
    /// The `box` each target was observed with.
    boxes: HashMap<NodeId,ObservedBox>,
    /// The observed box's size at the last notification.
    last_sizes: HashMap<NodeId,Vec<(f32,f32)>>,
}

#[derive(Clone,Copy,Default,PartialEq,Eq)]
enum ObservedBox { #[default] Content, Border, DevicePixelContent }
impl ResizeObserverState {
    pub fn trace(&self,tr: &mut GcTracer) { tr.mark_obj(self.obj); tr.mark_obj(self.callback); }

    /// A detached target has no box. Its first report or the loss of a nonzero box is still due.
    pub(crate) fn awaits_zero(&self, target: NodeId) -> bool {
        self.last_sizes.get(&target).is_none_or(|sizes| sizes.as_slice() != [(0., 0.)])
    }

    pub(crate) fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.targets.retain(|n| !freed.contains(n));
        self.boxes.retain(|n, _| !freed.contains(n));
        self.last_sizes.retain(|n, _| !freed.contains(n));
    }
}

pub(crate) fn new_resize_observer(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let proto = crate::messaging_js::new_proto(cx, "ResizeObserver")?;
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Expected a resize callback")); }
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let value = h.alloc_with_proto(vm,HostClass::ResizeObserver,proto,id,vec![cb]);
    h.resize_observers.insert(id,ResizeObserverState { obj:value.as_obj().unwrap(), callback:cb.as_obj().unwrap(),
        targets:vec![],boxes:HashMap::new(),last_sizes:HashMap::new() });
    Ok(value)
}
pub(super) fn resize_target(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::ResizeObserver)?;
    if op == "disconnect" {
        let r = h.resize_observers.get_mut(&id).unwrap();
        r.targets.clear(); r.boxes.clear(); r.last_sizes.clear();
        h.bump_reap_epoch();
        return Ok(JsValue::UNDEFINED);
    }
    let n = h.node(vm,arg(a,0),HostClass::Node)?;
    if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an element")); }
    let mut observed = ObservedBox::default();
    let options = arg(a,1);
    if op == "observe" && !options.is_nullish() {
        if !options.is_object() { return Err(cx.vm.type_error("Expected a ResizeObserverOptions dictionary")); }
        let value = prop(cx,options,"box")?;
        if !value.is_undefined() {
            observed = match &*cx.to_string(value)? {
                "content-box" => ObservedBox::Content,
                "border-box" => ObservedBox::Border,
                "device-pixel-content-box" => ObservedBox::DevicePixelContent,
                _ => return Err(cx.vm.type_error("Invalid ResizeObserver box")),
            };
        }
    }
    let (_, h) = host_parts(cx)?;
    let r = h.resize_observers.get_mut(&id).unwrap();
    // Observing again with the same box keeps the observation.
    if op == "observe" && r.boxes.get(&n) == Some(&observed) { return Ok(JsValue::UNDEFINED); }
    r.targets.retain(|&t| t != n); r.boxes.remove(&n); r.last_sizes.remove(&n);
    if op == "observe" { r.targets.push(n); r.boxes.insert(n,observed); h.resize_pending = true; }
    h.bump_reap_epoch();
    Ok(JsValue::UNDEFINED)
}

/// The inline axis of a vertical box is its height.
fn logical((width,height): (f32,f32),vertical: bool) -> (f32,f32) {
    if vertical { (height,width) } else { (width,height) }
}

fn box_sizes(vm: &mut Vm,h: &WebHost,m: &ResizeMeasurement,which: ObservedBox) -> JsValue {
    let mark = vm.temp_roots.len();
    let sizes = m.observed(which).map(|(inline,block)| {
        let size = h.alloc(vm,HostClass::ResizeObserverSize,0,vec![JsValue::number(inline.into()),JsValue::number(block.into())]);
        vm.temp_roots.push(size);
        size
    }).collect();
    let list = vm.new_array(sizes);
    vm.freeze_object(list);
    vm.temp_roots.truncate(mark);
    JsValue::from_obj(list)
}

#[derive(Default)]
struct ResizeMeasurement {
    first: ResizeFragment,
    continuations: Vec<ResizeFragment>,
}

#[derive(Default)]
struct ResizeFragment {
    rect: Rect,
    content: (f32,f32),
    border: (f32,f32),
    device: (f32,f32),
}

impl ResizeMeasurement {
    fn observed(&self, which: ObservedBox) -> impl Iterator<Item=(f32,f32)> + '_ {
        std::iter::once(&self.first).chain(&self.continuations).map(move |f| match which {
            ObservedBox::Content => f.content,
            ObservedBox::Border => f.border,
            ObservedBox::DevicePixelContent => f.device,
        })
    }
}

impl ResizeFragment {
    fn measure(n: &makepad_web_layout::PaintNode, dpi: f32) -> Self {
        let vertical = n.style.inherited.writing_mode().is_vertical();
        let zoom = n.style.inherited.effective_zoom() as f32;
        let c = n.content_box;
        let b = n.border_box;
        let rect = Rect::new((c.x-n.padding_box.x)/zoom,(c.y-n.padding_box.y)/zoom,c.width/zoom,c.height/zoom);
        Self {
            rect,
            content: logical((rect.width,rect.height),vertical),
            border: logical((b.width/zoom,b.height/zoom),vertical),
            device: logical(((c.width*dpi).round(),(c.height*dpi).round()),vertical),
        }
    }
}

/// SVG descendants without CSS boxes are measured in their local user space.
fn resize_svg_boxes(h: &mut WebHost, measurer: &mut dyn makepad_web_types::TextMeasurer) -> HashMap<NodeId,Rect> {
    let svg: FastSet<_> = h.resize_observers.values().flat_map(|r| r.targets.iter().copied())
        .filter(|&n| crate::svg_geometry::outer_svg(&h.page.dom,n).is_some()).collect();
    svg.into_iter().filter_map(|n| Some((n,crate::svg_geometry::resize_box(h,n,measurer)?))).collect()
}

fn changed_sizes<'a>(h: &'a WebHost, r: &'a ResizeObserverState, svg: &'a HashMap<NodeId,Rect>) -> impl Iterator<Item=(NodeId,ResizeMeasurement)> + 'a {
    // Each target's boxes are in its own document's tree (the page's, or a frame's).
    r.targets.iter().filter_map(move |&target| {
        let tree = h.holder_tree(target).unwrap_or(&h.paint_tree);
        let index = tree.index_of(layout_id(target));
        let mut m = ResizeMeasurement::default();
        if let Some(b) = svg.get(&target) {
            let content = (b.width,b.height);
            let zoom = h.holder_styles(target).and_then(|s| s.elements.get(&target))
                .map_or(1., |s| s.inherited.effective_zoom() as f32);
            m.first = ResizeFragment { rect: Rect::new(0.,0.,b.width,b.height), content, border: content,
                device: ((b.width*zoom*h.dpi).round(),(b.height*zoom*h.dpi).round()) };
        } else if let Some(i) = index.filter(|&i| !crate::elem_bindings::is_inline_box(&tree.nodes[i])) {
            m.first = ResizeFragment::measure(&tree.nodes[i], h.dpi);
            if tree.nodes[i].fragment_count > 1 {
                crate::elem_bindings::each_continuation(tree, i, |j| {
                    if j != i { m.continuations.push(ResizeFragment::measure(&tree.nodes[j], h.dpi)); }
                });
            }
        }
        // Skipped contents are not rendered: what changed in them counts once they are.
        (r.last_sizes.get(&target).is_none_or(|last| last.iter().copied().ne(m.observed(r.boxes[&target])))
            && !index.is_some_and(|i| crate::content_visibility::in_skipped(tree,i,true)))
            .then_some((target,m))
    })
}

fn resize_entries(cx: &mut JsContext,id: u64,changed: Vec<(NodeId,ResizeMeasurement)>) -> JsResult<Option<(JsValue,JsValue,JsValue)>> {
    let (_, h) = host_parts(cx)?;
    let Some(r) = h.resize_observers.get_mut(&id) else { return Ok(None) };
    let (obj,callback) = (JsValue::from_obj(r.obj),JsValue::from_obj(r.callback));
    for (target,m) in &changed {
        if let Some(&which) = r.boxes.get(target) { r.last_sizes.insert(*target,m.observed(which).collect()); }
    }
    h.bump_reap_epoch();
    cx.root(callback);
    cx.root(obj);
    let mut entries = Vec::with_capacity(changed.len());
    for (target,m) in changed {
        let rect = geometry::readonly_rect(cx,m.first.rect)?;
        cx.root(rect);
        let (vm,h) = host_parts(cx)?;
        let target = h.wrap_node(vm,target);
        vm.temp_roots.push(target);
        let content = box_sizes(vm,h,&m,ObservedBox::Content);
        vm.temp_roots.push(content);
        let border = box_sizes(vm,h,&m,ObservedBox::Border);
        vm.temp_roots.push(border);
        let device = box_sizes(vm,h,&m,ObservedBox::DevicePixelContent);
        vm.temp_roots.push(device);
        let entry = h.alloc(vm,HostClass::ResizeObserverEntry,0,vec![target,rect,content,border,device]);
        entries.push(cx.root(entry));
    }
    Ok(Some((callback,obj,JsValue::from_obj(cx.vm.new_array(entries)))))
}

impl PageSession {
    pub(crate) fn resize_observer_layout(&mut self,measurer: &mut dyn makepad_web_types::TextMeasurer,events: &mut Events, wait_for_raf: bool) -> bool {
        let mut laid_out = self.host.flush_layout(measurer);
        super::forget_disconnected_and_non_auto(&mut self.host);
        if laid_out || self.host.dirty.paint || self.host.contents_due() { laid_out |= self.update_skipped_contents(measurer); }
        // CSS Sizing 4: remembered sizes; one more layout when a responsive frame's size changed.
        let resized = if wait_for_raf { self.host.sync_responsive_frames() } else { self.host.sync_rendered_sizes() };
        if resized { laid_out |= self.host.flush_layout(measurer); }
        let pending = std::mem::take(&mut self.host.resize_pending);
        // A forced layout may have run inside script. A paint-only change
        // or a viewport scroll leaves all observed box sizes untouched.
        let geometry = (self.host.paint_cache.geometry_gen, self.host.dpi);
        if self.host.resize_observers.is_empty() || !(laid_out || pending || geometry != self.host.resize_geometry) { return laid_out; }
        self.host.resize_geometry = geometry;
        let mut svg = resize_svg_boxes(&mut self.host, measurer);
        if wait_for_raf {
            // rAF precedes observation. Hold only frames with actual notifications.
            self.host.resize_pending = self.host.resize_observers.values().any(|r| changed_sizes(&self.host,r,&svg).next().is_some());
            return laid_out;
        }
        // Broadcast progressively deeper targets. A callback that keeps growing
        // the tree beyond this update's possible depths waits for the next one.
        let depth_limit = self.host.page.dom.node_count();
        let mut depth = 0;
        loop {
            let doc = self.document;
            let mut shallowest = usize::MAX;
            let mut skipped = false;
            let mut active = Vec::new();
            for (&id, r) in &self.host.resize_observers {
                let mut changed = Vec::new();
                for (target,m) in changed_sizes(&self.host,r,&svg) {
                    let dom = &self.host.page.dom;
                    let d = std::iter::successors(Some(target), |&n| crate::shadow_js::flat_tree_parent(dom, &self.host.shadow, n))
                        .filter(|&n| dom.element_data(n).is_some()).count();
                    if d <= depth || d > depth_limit { skipped = true; continue; }
                    shallowest = shallowest.min(d);
                    changed.push((target,m));
                }
                if !changed.is_empty() { active.push((id,changed)); }
            }
            self.host.resize_pending = skipped;
            if active.is_empty() {
                if skipped && self.run_js_task(events, |cx| {
                    crate::events_extra::report_error_message(cx, "ResizeObserver loop completed with undelivered notifications.")
                }) {
                    self.after_turn(events);
                    laid_out |= self.host.flush_layout(measurer);
                }
                return laid_out;
            }
            depth = shallowest;
            // An earlier callback can detach a later target and trigger GC before its delivery.
            let pins = self.host.pinned_nodes.len();
            self.host.pinned_nodes.extend(active.iter().flat_map(|(_, changes)| changes.iter().map(|(target,_)| *target)));
            for (id, changed) in active {
                self.set_fuel(self.config.turn_ops_budget);
                let Some(js) = &mut self.js else { self.host.pinned_nodes.truncate(pins); return laid_out };
                let result = js.with_context(Some(&mut self.host),|cx| {
                    let Some((cb,obj,entries)) = cx.with_temp_roots(|cx| resize_entries(cx,id,changed))? else { return Ok(false); };
                    let mark = cx.root_mark(); cx.root(cb); cx.root(obj); cx.root(entries);
                    let result = super::invoke_observer(cx,cb,obj,entries);
                    cx.root_reset(mark); result.map(|_| true)
                });
                match result { Ok(false) => continue, Err(e) => self.report_error(e), Ok(true) => {} }
                self.record_ops(); self.microtasks(events); self.after_turn(events);
                if self.document != doc { return self.host.flush_layout(measurer); }
            }
            self.host.pinned_nodes.truncate(pins);
            laid_out |= self.host.flush_layout(measurer);
            svg = resize_svg_boxes(&mut self.host, measurer);
        }
    }
}

/// The overflow clip edge in client coordinates. Each clipped axis uses its own overflow mode.
fn client_overflow_clip(tree: &makepad_web_layout::PaintableTree, i: usize) -> Rect {
    use makepad_web_css::{Overflow, VisualBox};
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    let mut local = n.padding_box;
    if bs.overflow_x == Overflow::Clip || bs.overflow_y == Overflow::Clip {
        let (visual, margin) = bs.overflow_clip_margin();
        let edge = match visual {
            VisualBox::BorderBox => n.border_box,
            VisualBox::PaddingBox => n.padding_box,
            VisualBox::ContentBox => n.content_box,
        };
        let margin = margin.max(0.0);
        if bs.overflow_x == Overflow::Clip {
            (local.x, local.width) = (edge.x - margin, edge.width + 2.0 * margin);
        }
        if bs.overflow_y == Overflow::Clip {
            (local.y, local.height) = (edge.y - margin, edge.height + 2.0 * margin);
        }
    }
    super::mapped_rect(tree, i, local)
}

struct RootClip {
    doc: NodeId,
    node: Option<NodeId>,
    bounds: Rect,
    scroll: [MarginEdge; 4],
    track_visibility: bool,
}

impl RootClip {
    fn limit(&self, tree: &PaintableTree, doc: NodeId, scroll: Option<[MarginEdge; 4]>) -> Rect {
        if doc == self.doc && scroll.is_some() { return self.bounds; }
        let viewport = Rect::new(0., 0., tree.viewport.width, tree.viewport.height);
        scroll.map_or(viewport, |m| grow_by_margin(viewport, m))
    }
}

/// Shared by the targets of a rendering update. Only visibility observers
/// require the paint-order list.
#[derive(Default)]
struct IntersectionPass {
    overflow: HashMap<(NodeId, usize), Rect>,
    ink: HashMap<NodeId, makepad_web_paint::OcclusionIndex>,
}

/// Text candidates for Largest Contentful Paint are grouped by their
/// containing block. Use the same transforms and clips as intersection
/// observations, without computing occlusion by unrelated paint.
pub(crate) fn largest_text_block(h: &WebHost, mut size: u64) -> Option<(NodeId, u64)> {
    use makepad_web_layout::LineItem;
    let tree = &h.paint_tree;
    let viewport = tree.viewport_rect();
    let mut pass = IntersectionPass::default();
    let mut largest = None;
    for (i, block) in tree.nodes.iter().enumerate() {
        if block.lines.is_empty() || block.style.inherited.visibility != makepad_web_css::Visibility::Visible { continue; }
        let mut bounds: Option<Rect> = None;
        for item in block.lines.iter().flat_map(|line| line.items.iter()) {
            let LineItem::Text(text) = item else { continue };
            if text.color.a == 0 || text.text.trim().is_empty() { continue; }
            let r = text.rect;
            bounds = Some(if let Some(prev) = bounds {
                let (x, y) = (prev.x.min(r.x), prev.y.min(r.y));
                Rect::new(x, y, prev.right().max(r.right()) - x, prev.bottom().max(r.bottom()) - y)
            } else { r });
        }
        let Some(bounds) = bounds else { continue };
        let ancestors = std::iter::successors(Some(i), |&k| tree.nodes[k].parent);
        if ancestors.clone().any(|k| tree.nodes[k].style.box_style.fx.opacity == 0.) { continue; }
        let rect = super::mapped_rect(tree, i, bounds);
        let Some(rect) = pass.clipped(tree, h.page.doc, i, rect, true, None, None).and_then(|r| overlap(viewport, r)) else { continue };
        let area = (rect.width * rect.height) as u64;
        if area <= size || rect == viewport { continue; }
        let Some(n) = ancestors.filter_map(|k| tree.nodes[k].id)
            .find_map(|id| crate::tree_build::dom_node(id, &h.owners)) else { continue };
        if !h.page.dom.is_connected(h.page.doc, n) || h.page.dom.element_data(n).is_none() { continue; }
        largest = Some((n, area));
        size = area;
    }
    largest
}

impl IntersectionPass {
    /// Apply clips in the document's own viewport. A fragmented root is
    /// reached through any fragment of its element.
    fn clipped(&mut self, tree: &PaintableTree, doc: NodeId, mut i: usize, mut rect: Rect,
        clip_self: bool, root: Option<NodeId>, scroll: Option<[MarginEdge; 4]>) -> Option<Rect> {
        let mut ancestor = clip_self;
        loop {
            let n = &tree.nodes[i];
            if ancestor && root.is_some() && n.id == root.map(layout_id) { return Some(rect); }
            let bs = &n.style.box_style;
            let (clip_x, clip_y) = bs.clip_axes();
            let margin = scroll.filter(|_| ancestor && bs.is_scroll_container());
            if ancestor && crate::content_visibility::skips(n, true) { return None; }
            if ancestor && i != 0 && (clip_x || clip_y) {
                let mut clip = *self.overflow.entry((doc, i)).or_insert_with(|| client_overflow_clip(tree, i));
                if let Some(m) = margin { clip = grow_by_margin(clip, m); }
                if !clip_x { (clip.x, clip.width) = (rect.x, rect.width); }
                if !clip_y { (clip.y, clip.height) = (rect.y, rect.height); }
                rect = overlap(rect, clip)?;
            }
            if let Some(path) = makepad_web_paint::clip_bounds(tree, i) {
                if path.width == 0. || path.height == 0. { return None; }
                let mut clip = geometry::bounds(&geometry::to_viewport(tree, i), path);
                if let Some(m) = margin { clip = grow_by_margin(clip, m); }
                rect = overlap(rect, clip)?;
            }
            let Some(parent) = n.parent else { return root.is_none().then_some(rect) };
            i = parent;
            ancestor = true;
        }
    }

    /// Intersect through each frame viewport, returning the result to the
    /// target's viewport. Margins do not propagate past an origin boundary.
    fn measure(&mut self, h: &WebHost, measurer: &mut dyn TextMeasurer, root: &RootClip, mut doc: NodeId, mut i: usize,
        mut rect: Rect, mut svg_child: bool) -> Option<(Rect, bool)> {
        let mut visible = root.track_visibility;
        let mut scroll = Some(root.scroll);
        let mut frames = Vec::new();
        loop {
            let tree = h.holder_tree(doc)?;
            let at_root = doc == root.doc;
            rect = overlap(rect, root.limit(tree, doc, scroll))?;
            rect = self.clipped(tree, doc, i, rect, svg_child, if at_root { root.node } else { None }, scroll)?;
            if visible { visible = self.visible(h, measurer, tree, doc, i, rect); }
            if at_root { break; }
            let frame = h.frames.frame_of_doc(doc)?;
            if h.frames.popups.contains_key(&frame) { return None; }
            if !crate::frame_proxy::contexts_same_origin_domain(h, Some(frame), h.parent_frame_of(frame)) {
                scroll = None;
            }
            let place = geometry::frame_to_parent(h, frame)?;
            // An edge-on frame has no invertible mapping from the
            // parent's viewport back into its document.
            makepad_web_paint::inv3(makepad_web_paint::homography(&place))?;
            doc = h.owner_document(frame);
            let parent = h.holder_tree(doc)?;
            i = parent.index_of(layout_id(frame))?;
            let (child_rect, parent_rect) = if place[3] == 0. && place[7] == 0. && place[15] == 1. {
                (rect, geometry::bounds(&place, rect))
            } else {
                makepad_web_paint::clipped_projection(&place, rect, root.limit(parent, doc, scroll))?
            };
            frames.push((place, child_rect, parent_rect));
            rect = parent_rect;
            svg_child = false;
        }
        for (place, child, parent) in frames.into_iter().rev() {
            if rect == parent {
                rect = child;
            } else {
                rect = makepad_web_paint::clipped_projection(&place, child, rect)?.0;
            }
        }
        Some((rect, visible))
    }

    /// Only translations and proportional upscaling preserve visibility.
    /// The target and its descendants cannot occlude one another.
    fn visible(&mut self, h: &WebHost, measurer: &mut dyn TextMeasurer,
        tree: &PaintableTree, doc: NodeId, i: usize, rect: Rect) -> bool {
        use makepad_web_css::Visibility;
        if rect.width <= 0. || rect.height <= 0. || tree.nodes[i].style.inherited.visibility != Visibility::Visible {
            return false;
        }
        let chain = |i: usize| std::iter::successors(Some(i), |&k| tree.nodes[k].parent);
        if chain(i).any(|k| {
            let bs = &tree.nodes[k].style.box_style;
            bs.fx.opacity != 1. || !bs.fx.filter.is_empty() || bs.ext.as_deref().is_some_and(|e|
                e.filter_css.as_deref().is_some_and(|v| v.contains("url(")))
        }) { return false; }
        let matrix = geometry::to_viewport(tree, i);
        if matrix[0] < 1. || matrix[0] != matrix[5] || matrix[1] != 0. || matrix[4] != 0.
            || matrix[3] != 0. || matrix[7] != 0. || matrix[15] != 1. { return false; }
        if !self.ink.contains_key(&doc) {
            let ink = makepad_web_paint::OcclusionIndex::new(tree, |k, mut r| {
                for j in chain(k) {
                    let fx = &tree.nodes[j].style.box_style.fx;
                    if fx.opacity == 0. { return None; }
                    if !fx.filter.is_empty() { r = makepad_web_paint::filtered_bounds(r, &fx.filter); }
                }
                let r = geometry::bounds(&geometry::to_viewport(tree, k), r);
                self.clipped(tree, doc, k, r, false, None, None)
            }, |k| {
                let node = tree.nodes[k].id.and_then(|id| crate::tree_build::dom_node(id, &h.owners));
                node.map_or_else(Vec::new, |svg| crate::svg_geometry::ink(h, svg, measurer))
            });
            self.ink.insert(doc, ink);
        }
        self.ink[&doc].unoccluded(tree, i, rect, |k| geometry::to_viewport(tree, k))
    }
}


impl PageSession {
    pub(crate) fn deliver_intersections(&mut self, measurer: &mut dyn TextMeasurer,
        events: &mut Events, same_geometry: bool, changed: bool) {
        use makepad_web_css::Position;
        use makepad_web_types::Point;
        let mut pass = IntersectionPass::default();
        let mut bounds = HashMap::new();
        let time = self.host.clock.now();
        let doc = self.host.page.doc;
        let mut notify = Vec::new();
        let mut due: Option<f64> = None;
        // A target in an SVG shares its outer SVG's paint node. Its own box and
        // transform still come from the same geometry reader as getBoundingClientRect.
        let svg: FastSet<_> = self.host.intersection_observers.values().flat_map(|o| &o.targets)
            .filter(|t| (changed || t.deferred) && t.next_update <= time).map(|t| t.node)
            .filter(|&n| crate::svg_geometry::outer_svg(&self.host.page.dom,n).is_some()).collect();
        let svg: HashMap<_,_> = svg.into_iter().filter_map(|n| Some((n,crate::svg_geometry::intersection(&mut self.host,n)?))).collect();
        let mut observers = std::mem::take(&mut self.host.intersection_observers);
        for (&id, o) in &mut observers {
            let stamp = crate::perf_observer_js::now_in(&self.host, o.realm);
            let root_doc = o.root.map_or(doc, |n| self.host.owner_document(n));
            let root = o.root.filter(|&n| n != root_doc);
            let Some(tree) = self.host.holder_tree(root_doc) else { continue };
            let root_index = root.and_then(|n| tree.index_of(layout_id(n)));
            let viewport = Rect::new(0., 0., tree.viewport.width, tree.viewport.height);
            let root_box = if let Some(node) = root {
                root_index.map_or(Rect::ZERO, |i| {
                    let n = &tree.nodes[i];
                    if n.style.box_style.is_scroll_container() {
                        grow_by_margin(client_padding(tree, i), o.scroll_margin)
                    } else if n.style.box_style.clip_axes() != (false,false) {
                        client_overflow_clip(tree, i)
                    } else {
                        crate::elem_bindings::client_bounds(tree, &self.host.page.dom, node)
                    }
                })
            } else {
                grow_by_margin(viewport, o.scroll_margin)
            };
            let root_bounds = grow_by_margin(root_box, o.root_margin);
            for observed in &mut o.targets {
                if !changed && !observed.deferred { continue; }
                if !same_geometry { observed.document_box = None; }
                if observed.next_update > time {
                    observed.deferred = true;
                    due = Some(due.map_or(observed.next_update, |old| old.min(observed.next_update)));
                    continue;
                }
                observed.deferred = false;
                observed.next_update = time + f64::from(o.delay);
                let target = observed.node;
                let target_doc = self.host.owner_document(target);
                // Explicit roots only observe boxes from their own document.
                // A target elsewhere gets an empty record even if inactive.
                let wrong_doc = o.root.is_some() && target_doc != root_doc;
                let target_tree = if wrong_doc { Some(tree) } else { self.host.holder_tree(target_doc) };
                let Some(tree) = target_tree else { continue };
                let placed = svg.get(&target);
                let line_break = crate::elem_bindings::line_break_rect(tree, &self.host.page.dom, target);
                let (index, bbox) = if wrong_doc {
                    (None, None)
                } else if let Some((placed, _)) = placed {
                    (Some(placed.svg), Some(placed.client_rect(tree)))
                } else if let Some((i, r)) = line_break {
                    (Some(i), Some(super::mapped_rect(tree, i, r)))
                } else if let Some(i) = observed.document_box.filter(|_| same_geometry && target_doc == doc) {
                    let mut b = tree.nodes[i].border_box;
                    b.x -= tree.viewport_scroll.x;
                    b.y -= tree.viewport_scroll.y;
                    (Some(i), Some(b))
                } else {
                    let index = tree.index_of(layout_id(target));
                    let bbox = index.map(|i| *bounds.entry((target_doc,i)).or_insert_with(||
                        crate::elem_bindings::client_bounds(tree, &self.host.page.dom, target)));
                    // Only a single unfragmented box can use the scroll-only fast path.
                    observed.document_box = index.filter(|&i| {
                        target_doc == doc && tree.nodes[i].fragment_count <= 1
                            && !crate::elem_bindings::is_inline_box(&tree.nodes[i])
                            && std::iter::successors(Some(i), |&k| tree.nodes[k].parent).all(|k| {
                                let n = &tree.nodes[k];
                                !matches!(n.style.box_style.position, Position::Sticky | Position::Fixed)
                                    && !n.style.box_style.has_transform() && n.anchor_scroll().is_none() && n.anchor_fits().is_none()
                                    && (k == i || k == 0 || n.scroll_offset == Point::ZERO)
                            })
                    });
                    (index, bbox)
                };
                let target_frame = self.host.frames.frame_of_doc(target_doc);
                // A popup is its own top-level viewport. Its opener has
                // no element through which to map its client coordinates.
                let popup = if o.root.is_none() && !self.host.frames.popups.is_empty() {
                    crate::frame_proxy::top_context_of(&self.host, target_frame)
                        .and_then(|frame| self.host.frames.by_iframe.get(&frame))
                } else { None };
                let (root_doc, root_bounds) = if let Some(window) = popup {
                    let size = window.render.paint_tree.viewport;
                    let port = Rect::new(0., 0., size.width, size.height);
                    (window.doc, grow_by_margin(grow_by_margin(port, o.scroll_margin), o.root_margin))
                } else { (root_doc, root_bounds) };
                let same_origin = target_doc == root_doc || crate::frame_proxy::contexts_same_origin_domain(
                    &self.host, target_frame, self.host.frames.frame_of_doc(root_doc));
                let measured = index.zip(bbox).and_then(|(i, mut b)| {
                    if let Some((_, clips)) = placed {
                        for &clip in clips {
                            if clip.width == 0. || clip.height == 0. { return None; }
                            b = overlap(b, clip)?;
                        }
                    }
                    let limits = RootClip { doc: root_doc, node: root, bounds: if same_origin { root_bounds } else { viewport },
                        scroll: o.scroll_margin, track_visibility: o.track_visibility };
                    pass.measure(&self.host, measurer, &limits, target_doc, i, b, placed.is_some() || line_break.is_some())
                });
                let intersection = measured.map(|(r, _)| r);
                let visible = measured.is_some_and(|(_, visible)| visible);
                let bounds = bbox.unwrap_or(Rect::ZERO);
                let area = f64::from(bounds.width) * f64::from(bounds.height);
                let ratio = if area > 0. {
                    intersection.map_or(0., |r| (f64::from(r.width) * f64::from(r.height) / area).clamp(0., 1.))
                } else if intersection.is_some() {
                    1.
                } else {
                    0.
                };
                let bucket = if intersection.is_none() { 0 } else { o.thresholds.partition_point(|&v| v <= ratio) };
                let state = IntersectionState { bucket, intersecting: intersection.is_some(), visible };
                if observed.previous.replace(state) != Some(state) {
                    o.pending_entries.push(IntersectionRecord {
                        target,
                        time: stamp,
                        bounds,
                        root_bounds: same_origin.then_some(if index.is_some() { root_bounds } else { Rect::ZERO }),
                        intersection,
                        ratio,
                        visible,
                    });
                }
            }
            if !o.pending_entries.is_empty() {
                notify.push(id);
            }
        }
        self.host.intersection_observers = observers;
        self.host.intersection_due = due;
        let document = self.document;
        for id in notify {
            if !self.run_js_task(events, |cx| {
                let args = with_host(cx, |_, h| {
                    let Some(o) = h.intersection_observers.get(&id) else { return Ok(None) };
                    if o.pending_entries.is_empty() {
                        return Ok(None);
                    }
                    let (cb, obj) = (JsValue::from_obj(o.callback), JsValue::from_obj(o.obj));
                    Ok(Some((cb, obj)))
                })?;
                let Some((cb, obj)) = args else { return Ok(()) };
                // Draining the last pending entry can end the observer's lifetime.
                cx.root(cb);
                cx.root(obj);
                let entries = drain_records(cx, id)?;
                cx.root(entries);
                super::invoke_observer(cx, cb, obj, entries)
            }) { return; }
            self.after_turn(events);
            if self.document != document {
                return;
            }
        }
    }
}
