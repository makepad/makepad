#![forbid(unsafe_code)]
//! Rendering-update delivery for resize and intersection observers.

use super::{client_padding, drain_records, overlap, IntersectionRecord};
use crate::js_host::{arg, field, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_types::Rect;
use std::collections::HashMap;

pub(crate) struct ResizeObserverState {
    pub obj: ObjId,
    pub callback: ObjId,
    pub targets: Vec<NodeId>,
    last_sizes: HashMap<NodeId,(f32,f32,f32,f32)>,
}
impl ResizeObserverState {
    pub fn trace(&self,tr: &mut GcTracer) { tr.mark_obj(self.obj); tr.mark_obj(self.callback); }
}

pub(super) fn new_resize_observer(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Expected a resize callback")); }
    with_host(cx,|vm,h| {
        let id = h.fresh_id();
        let value = h.alloc(vm,HostClass::ResizeObserver,id,vec![cb]);
        h.resize_observers.insert(id,ResizeObserverState { obj:value.as_obj().unwrap(), callback:cb.as_obj().unwrap(),
            targets:vec![],last_sizes:HashMap::new() });
        Ok(value)
    })
}
pub(super) fn resize_target(cx: &mut JsContext,t: JsValue,a: &[JsValue],op: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::ResizeObserver)?;
        if op == "disconnect" {
            let r = h.resize_observers.get_mut(&id).unwrap();
            r.targets.clear(); r.last_sizes.clear();
        } else {
            let n = h.node(vm,arg(a,0),HostClass::Node)?;
            if h.page.dom.element_data(n).is_none() { return Err(vm.type_error("Expected an element")); }
            let r = h.resize_observers.get_mut(&id).unwrap();
            if op == "unobserve" { r.targets.retain(|&t| t != n); r.last_sizes.remove(&n); }
            else if !r.targets.contains(&n) { r.targets.push(n); h.resize_pending = true; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn box_size(vm: &mut Vm,width: f32,height: f32) -> JsValue {
    let size = vm.new_object();
    field(vm,size,"inlineSize",JsValue::number(width as f64));
    field(vm,size,"blockSize",JsValue::number(height as f64));
    JsValue::from_obj(vm.new_array(vec![JsValue::from_obj(size)]))
}

fn resize_entries(vm: &mut Vm,h: &mut WebHost,id: u64) -> Option<(JsValue,JsValue,JsValue)> {
    // Each target's boxes are in its own document's tree (the page's, or a frame's).
    let measured: Vec<_> = h.resize_observers.get(&id)?.targets.iter().map(|&target| {
        let tree = h.holder_tree(target).unwrap_or(&h.paint_tree);
        (target, tree.find(crate::tree_build::layout_id(target)).map_or((0.,0.,0.,0.,0.,0.), |n| {
            let c = n.content_box; let b = n.border_box;
            (c.x-n.padding_box.x,c.y-n.padding_box.y,c.width,c.height,b.width,b.height)
        }))
    }).collect();
    let r = h.resize_observers.get_mut(&id)?;
    let (obj,callback) = (JsValue::from_obj(r.obj),JsValue::from_obj(r.callback));
    let mut changed = Vec::new();
    for (target,(x,y,w,height,bw,bh)) in measured {
        let sizes = (w,height,bw,bh);
        if r.last_sizes.get(&target) == Some(&sizes) { continue; }
        r.last_sizes.insert(target,sizes);
        changed.push((target,x,y,sizes));
    }
    if changed.is_empty() { return None; }
    let entries = changed.into_iter().map(|(target,x,y,(w,height,bw,bh))| {
        let rect = vm.new_object();
        for (k,v) in [("x",x),("left",x),("y",y),("top",y),("width",w),("height",height),("right",x+w),("bottom",y+height)] {
            field(vm,rect,k,JsValue::number(v as f64));
        }
        let entry = vm.new_object();
        let target = h.wrap_node(vm,target);
        field(vm,entry,"target",target); field(vm,entry,"contentRect",JsValue::from_obj(rect));
        let content = box_size(vm,w,height); let border = box_size(vm,bw,bh);
        field(vm,entry,"contentBoxSize",content); field(vm,entry,"borderBoxSize",border);
        JsValue::from_obj(entry)
    }).collect();
    Some((callback,obj,JsValue::from_obj(vm.new_array(entries))))
}

impl PageSession {
    pub(crate) fn resize_observer_layout(&mut self,measurer: &mut dyn makepad_web_types::TextMeasurer,events: &mut Events, ran_raf: bool) -> bool {
        let mut laid_out = self.host.flush_layout(measurer);
        super::forget_disconnected_and_non_auto(&mut self.host);
        if !ran_raf && !self.host.raf_queue.is_empty() {
            if self.host.sync_responsive_frames() { laid_out |= self.host.flush_layout(measurer); }
            if laid_out && !self.host.resize_observers.is_empty() {
                self.host.resize_pending = true;
            }
            return laid_out;
        }
        // CSS Sizing 4: remembered sizes; one more layout when a responsive frame's size changed.
        if self.host.sync_rendered_sizes() { laid_out |= self.host.flush_layout(measurer); }
        let pending = std::mem::take(&mut self.host.resize_pending);
        if self.host.resize_observers.is_empty() || !(laid_out || pending || self.host.dirty.paint) { return laid_out; }
        for _ in 0..8 {
            let doc = self.document;
            let ids: Vec<_> = self.host.resize_observers.keys().copied().collect();
            let mut delivered = false;
            for id in ids {
                self.set_fuel(self.config.turn_ops_budget);
                let Some(js) = &mut self.js else { return laid_out };
                let result = js.with_context(Some(&mut self.host),|cx| {
                    let Some((cb,obj,entries)) = with_host(cx,|vm,h| Ok(resize_entries(vm,h,id)))? else { return Ok(false); };
                    let mark = cx.root_mark(); cx.root(cb); cx.root(obj); cx.root(entries);
                    // A frame's observer runs its callback in that frame's realm.
                    let realm = with_host(cx,|vm,h| Ok(cb.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm,h,o))
                        .and_then(|(doc,_)| h.frames.frame_of_doc(doc))))?;
                    let result = crate::frames::with_frame(cx,realm.map(Some),|cx| cx.call(cb,obj,&[entries,obj]));
                    cx.root_reset(mark); result.map(|_| true)
                });
                match result { Ok(false) => continue, Err(e) => self.report_error(e), Ok(true) => {} }
                delivered = true;
                self.record_ops(); self.microtasks(events); self.after_turn(events);
                if self.document != doc { return self.host.flush_layout(measurer); }
            }
            if !delivered { return laid_out; }
            laid_out |= self.host.flush_layout(measurer);
        }
        self.host.resize_pending = true;
        laid_out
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
    super::mapped_rect(tree, i, local, None)
}

impl PageSession {
    pub(crate) fn deliver_intersections(&mut self, events: &mut Events) {
        use crate::tree_build::layout_id;
        let tree = &self.host.paint_tree;
        let mut clips = HashMap::<usize, Rect>::new();
        let mut bounds = HashMap::<NodeId, Option<Rect>>::new();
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
            let [top, right, bottom, left] = std::array::from_fn(|i| {
                let edge = o.root_margin[i];
                let axis = if i % 2 == 0 { root_box.height } else { root_box.width };
                if edge.is_percent { axis * edge.value / 100. } else { edge.value }
            });
            let root_bounds = Rect::new(
                root_box.x - left,
                root_box.y - top,
                root_box.width + left + right,
                root_box.height + top + bottom,
            );
            for &target in &o.targets {
                let box_id = layout_id(target);
                let bbox = *bounds.entry(target).or_insert_with(|| tree.bounding_client_rect(box_id));
                let mut intersection = bbox.and_then(|b| overlap(b, root_bounds));
                let mut ancestor = tree.find(box_id).and_then(|n| n.parent);
                while let Some(i) = ancestor {
                    if Some(i) == root_index {
                        break;
                    }
                    let n = &tree.nodes[i];
                    let (clip_x, clip_y) = n.style.box_style.clip_axes();
                    if i != 0 && (clip_x || clip_y) {
                        intersection = intersection.and_then(|b| {
                            let mut clip = *clips.entry(i).or_insert_with(|| client_overflow_clip(tree, i));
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
                if o.prev.insert(target, bucket) != Some(bucket) {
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
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { return };
            let result = js.with_context(Some(&mut self.host), |cx| {
                let args = with_host(cx, |vm, h| {
                    let Some(o) = h.intersection_observers.get(&id) else { return Ok(None) };
                    if o.pending_entries.is_empty() {
                        return Ok(None);
                    }
                    let (cb, obj) = (JsValue::from_obj(o.callback), JsValue::from_obj(o.obj));
                    Ok(Some((cb, obj, drain_records(vm, h, id))))
                })?;
                let Some((cb, obj, entries)) = args else { return Ok(()) };
                let mark = cx.root_mark();
                cx.root(cb);
                cx.root(obj);
                cx.root(entries);
                let result = cx.call(cb, obj, &[entries, obj]);
                cx.root_reset(mark);
                result.map(|_| ())
            });
            self.record_ops();
            if let Err(e) = result {
                self.report_error(e);
            }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != document {
                return;
            }
        }
    }
}
