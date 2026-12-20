#![forbid(unsafe_code)]
//! Rendering-update delivery for resize and intersection observers.

use super::{client_padding, drain_records, overlap, IntersectionRecord};
use crate::js_host::{arg, field, prop, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use makepad_web_css::FastSet;
use makepad_web_dom::NodeId;
use makepad_web_types::Rect;
use std::collections::HashMap;

pub(crate) struct ResizeObserverState {
    pub obj: ObjId,
    pub callback: ObjId,
    pub targets: Vec<NodeId>,
    /// The `box` each target was observed with.
    boxes: HashMap<NodeId,ObservedBox>,
    /// The observed box's size at the last notification.
    last_sizes: HashMap<NodeId,(f32,f32)>,
}

#[derive(Clone,Copy,Default,PartialEq,Eq)]
enum ObservedBox { #[default] Content, Border, DevicePixelContent }
impl ResizeObserverState {
    pub fn trace(&self,tr: &mut GcTracer) { tr.mark_obj(self.obj); tr.mark_obj(self.callback); }

    /// A detached target has no box. Its first report or the loss of a nonzero box is still due.
    pub(crate) fn awaits_zero(&self, target: NodeId) -> bool {
        self.last_sizes.get(&target) != Some(&(0., 0.))
    }

    pub(crate) fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.targets.retain(|n| !freed.contains(n));
        self.boxes.retain(|n, _| !freed.contains(n));
        self.last_sizes.retain(|n, _| !freed.contains(n));
    }
}

pub(crate) fn new_resize_observer(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Expected a resize callback")); }
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let value = h.alloc(vm,HostClass::ResizeObserver,id,vec![cb]);
    h.resize_observers.insert(id,ResizeObserverState { obj:value.as_obj().unwrap(), callback:cb.as_obj().unwrap(),
        targets:vec![],boxes:HashMap::new(),last_sizes:HashMap::new() });
    Ok(value)
}
pub(super) fn resize_target(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    let mut observed = ObservedBox::default();
    let options = arg(a,1);
    if op == "observe" && options.is_object() {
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
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::ResizeObserver)?;
    if op == "disconnect" {
        let r = h.resize_observers.get_mut(&id).unwrap();
        r.targets.clear(); r.boxes.clear(); r.last_sizes.clear();
    } else {
        let n = h.node(vm,arg(a,0),HostClass::Node)?;
        if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an element")); }
        let r = h.resize_observers.get_mut(&id).unwrap();
        // As browsers do, observing again with the same box keeps the observation.
        if op == "observe" && r.boxes.get(&n) == Some(&observed) { return Ok(JsValue::UNDEFINED); }
        r.targets.retain(|&t| t != n); r.boxes.remove(&n); r.last_sizes.remove(&n);
        if op == "observe" { r.targets.push(n); r.boxes.insert(n,observed); h.resize_pending = true; }
    }
    h.bump_reap_epoch();
    Ok(JsValue::UNDEFINED)
}

/// A `ResizeObserverSize` list: the inline axis of a vertical box is its height.
fn box_size(vm: &mut Vm,width: f32,height: f32,vertical: bool) -> JsValue {
    let (inline,block) = if vertical { (height,width) } else { (width,height) };
    let size = vm.new_object();
    field(vm,size,"inlineSize",JsValue::number(inline as f64));
    field(vm,size,"blockSize",JsValue::number(block as f64));
    JsValue::from_obj(vm.new_array(vec![JsValue::from_obj(size)]))
}

struct ResizeMeasurement {
    target: NodeId,
    x: f32,
    y: f32,
    /// Content box width and height, then border box.
    sizes: (f32,f32,f32,f32),
    observed: (f32,f32),
    vertical: bool,
}

/// A content box in device pixels.
fn device_pixels(width: f32,height: f32,dpi: f32) -> (f32,f32) {
    ((width*dpi).round(), (height*dpi).round())
}

fn changed_sizes<'a>(h: &'a WebHost, r: &'a ResizeObserverState) -> impl Iterator<Item=ResizeMeasurement> + 'a {
    // Each target's boxes are in its own document's tree (the page's, or a frame's).
    r.targets.iter().filter_map(move |&target| {
        let tree = h.holder_tree(target).unwrap_or(&h.paint_tree);
        let (x,y,w,height,bw,bh,vertical) = tree.find(crate::tree_build::layout_id(target)).map_or((0.,0.,0.,0.,0.,0.,false), |n| {
            let c = n.content_box; let b = n.border_box;
            (c.x-n.padding_box.x,c.y-n.padding_box.y,c.width,c.height,b.width,b.height,n.style.inherited.writing_mode().is_vertical())
        });
        let observed = match r.boxes.get(&target).copied().unwrap_or_default() {
            ObservedBox::Content => (w,height),
            ObservedBox::Border => (bw,bh),
            ObservedBox::DevicePixelContent => device_pixels(w,height,h.dpi),
        };
        // Skipped contents are not rendered: what changed in them counts once they are.
        (r.last_sizes.get(&target) != Some(&observed)
            && !tree.index_of(crate::tree_build::layout_id(target)).is_some_and(|i| crate::content_visibility::in_skipped(tree,i,true)))
            .then_some(ResizeMeasurement { target, x, y, sizes: (w,height,bw,bh), observed, vertical })
    })
}

fn resize_entries(vm: &mut Vm,h: &mut WebHost,id: u64, changed: Vec<ResizeMeasurement>) -> Option<(JsValue,JsValue,JsValue)> {
    let r = h.resize_observers.get_mut(&id)?;
    let (obj,callback) = (JsValue::from_obj(r.obj),JsValue::from_obj(r.callback));
    for m in &changed { r.last_sizes.insert(m.target,m.observed); }
    h.bump_reap_epoch();
    let dpi = h.dpi;
    let entries = changed.into_iter().map(|ResizeMeasurement { target, x, y, sizes: (w,height,bw,bh), vertical, .. }| {
        let rect = vm.new_object();
        for (k,v) in [("x",x),("left",x),("y",y),("top",y),("width",w),("height",height),("right",x+w),("bottom",y+height)] {
            field(vm,rect,k,JsValue::number(v as f64));
        }
        let entry = vm.new_object();
        let target = h.wrap_node(vm,target);
        field(vm,entry,"target",target); field(vm,entry,"contentRect",JsValue::from_obj(rect));
        let content = box_size(vm,w,height,vertical); let border = box_size(vm,bw,bh,vertical);
        let (dw,dh) = device_pixels(w,height,dpi);
        let device = box_size(vm,dw,dh,vertical);
        field(vm,entry,"contentBoxSize",content); field(vm,entry,"borderBoxSize",border);
        field(vm,entry,"devicePixelContentBoxSize",device);
        JsValue::from_obj(entry)
    }).collect();
    Some((callback,obj,JsValue::from_obj(vm.new_array(entries))))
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
        if wait_for_raf {
            // rAF precedes observation. Hold only frames with actual notifications.
            self.host.resize_pending = self.host.resize_observers.values().any(|r| changed_sizes(&self.host,r).next().is_some());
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
                for m in changed_sizes(&self.host,r) {
                    let dom = &self.host.page.dom;
                    let d = std::iter::successors(Some(m.target), |&n| crate::shadow_js::flat_tree_parent(dom, &self.host.shadow, n))
                        .filter(|&n| dom.element_data(n).is_some()).count();
                    if d <= depth || d > depth_limit { skipped = true; continue; }
                    shallowest = shallowest.min(d);
                    changed.push(m);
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
            self.host.pinned_nodes.extend(active.iter().flat_map(|(_, changes)| changes.iter().map(|m| m.target)));
            for (id, changed) in active {
                self.set_fuel(self.config.turn_ops_budget);
                let Some(js) = &mut self.js else { self.host.pinned_nodes.truncate(pins); return laid_out };
                let result = js.with_context(Some(&mut self.host),|cx| {
                    let Some((cb,obj,entries)) = with_host(cx,|vm,h| Ok(resize_entries(vm,h,id,changed)))? else { return Ok(false); };
                    let mark = cx.root_mark(); cx.root(cb); cx.root(obj); cx.root(entries);
                    // A frame's observer runs its callback in that frame's realm.
                    let realm = with_host(cx,|vm,h| Ok(cb.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm,h,o))
                        .and_then(|(doc,_)| h.frames.frame_of_doc(doc))))?;
                    let result = crate::frames::with_frame(cx,realm.map(Some),|cx| cx.call(cb,obj,&[entries,obj]));
                    cx.root_reset(mark); result.map(|_| true)
                });
                match result { Ok(false) => continue, Err(e) => self.report_error(e), Ok(true) => {} }
                self.record_ops(); self.microtasks(events); self.after_turn(events);
                if self.document != doc { return self.host.flush_layout(measurer); }
            }
            self.host.pinned_nodes.truncate(pins);
            laid_out |= self.host.flush_layout(measurer);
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

impl PageSession {
    pub(crate) fn deliver_intersections(&mut self, events: &mut Events, same_geometry: bool) {
        use crate::tree_build::layout_id;
        use makepad_web_css::{Overflow, Position};
        use makepad_web_types::Point;
        let tree = &self.host.paint_tree;
        let mut clips = HashMap::<usize, Rect>::new();
        let mut bounds = HashMap::<usize, Rect>::new();
        let time = self.host.clock.now();
        let doc = self.host.page.doc;
        let mut notify = Vec::new();
        for (&id, o) in &mut self.host.intersection_observers {
            let root = o.root.filter(|&n| n != doc);
            let root_index = root.and_then(|n| tree.index_of(layout_id(n)));
            let root_box = if root.is_none() {
                Rect::new(0., 0., tree.viewport.width, tree.viewport.height)
            } else {
                root_index.map_or(Rect::ZERO, |i| client_padding(tree, i))
            };
            let root_bounds = super::grow_by_margin(root_box, o.root_margin);
            for observed in &mut o.targets {
                let target = observed.node;
                let (index, bbox) = if let Some(i) = observed.document_box.filter(|_| same_geometry) {
                    let mut b = tree.nodes[i].border_box;
                    b.x -= tree.viewport_scroll.x;
                    b.y -= tree.viewport_scroll.y;
                    (Some(i), Some(b))
                } else {
                    let index = tree.index_of(layout_id(target));
                    let bbox = index.map(|i| *bounds.entry(i).or_insert_with(|| tree.fragment_client_rect(i).unwrap()));
                    // A change to a transform or inner scroll advances the
                    // geometry stamp. Sticky and anchor offsets can change
                    // solely with the viewport, so always remap those paths.
                    observed.document_box = index.filter(|&i| {
                        std::iter::successors(Some(i), |&k| tree.nodes[k].parent).all(|k| {
                            let n = &tree.nodes[k];
                            !matches!(n.style.box_style.position, Position::Sticky | Position::Fixed)
                                && !n.style.box_style.has_transform() && n.anchor_scroll().is_none() && n.anchor_fits().is_none()
                                && (k == i || k == 0 || n.scroll_offset == Point::ZERO)
                        })
                    });
                    (index, bbox)
                };
                let mut intersection = bbox.and_then(|b| overlap(b, root_bounds));
                let mut ancestor = index.and_then(|i| tree.nodes[i].parent);
                while let Some(i) = ancestor {
                    if intersection.is_none() || Some(i) == root_index {
                        break;
                    }
                    let n = &tree.nodes[i];
                    if crate::content_visibility::skips(n, true) { intersection = None; }
                    let (clip_x, clip_y) = n.style.box_style.clip_axes();
                    if i != 0 && (clip_x || clip_y) {
                        intersection = intersection.and_then(|b| {
                            let mut clip = *clips.entry(i).or_insert_with(|| client_overflow_clip(tree, i));
                            let bs = &n.style.box_style;
                            if !matches!(bs.overflow_x, Overflow::Visible | Overflow::Clip) || !matches!(bs.overflow_y, Overflow::Visible | Overflow::Clip) {
                                clip = super::grow_by_margin(clip, o.scroll_margin);
                            }
                            if !clip_x { (clip.x, clip.width) = (b.x, b.width); }
                            if !clip_y { (clip.y, clip.height) = (b.y, b.height); }
                            overlap(b, clip)
                        });
                    }
                    ancestor = n.parent;
                }
                if root.is_some() && (root_index.is_none() || ancestor != root_index) {
                    intersection = None;
                }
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
                if observed.bucket.replace(bucket) != Some(bucket) {
                    o.pending_entries.push(IntersectionRecord {
                        target,
                        time,
                        bounds,
                        root_bounds,
                        intersection,
                        ratio,
                    });
                }
            }
            if !o.pending_entries.is_empty() {
                notify.push(id);
            }
        }
        let document = self.document;
        for id in notify {
            if !self.run_js_task(events, |cx| {
                let args = with_host(cx, |vm, h| {
                    let Some(o) = h.intersection_observers.get(&id) else { return Ok(None) };
                    if o.pending_entries.is_empty() {
                        return Ok(None);
                    }
                    let (cb, obj) = (JsValue::from_obj(o.callback), JsValue::from_obj(o.obj));
                    Ok(Some((cb, obj, drain_records(vm, h, id))))
                })?;
                let Some((cb, obj, entries)) = args else { return Ok(()) };
                cx.root(cb);
                cx.root(obj);
                cx.root(entries);
                cx.call(cb, obj, &[entries, obj]).map(|_| ())
            }) { return; }
            self.after_turn(events);
            if self.document != document {
                return;
            }
        }
    }
}
