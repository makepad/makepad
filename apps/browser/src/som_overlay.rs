//! Page-only GPU readback and set-of-mark annotations in final image pixels.
#![forbid(unsafe_code)]

use crate::tabs::TabId;
use makepad_ai_services::{
    pictures::{fit_pictures, RgbaPicture},
    wire::{ToolResult, MAX_RESULT_IMAGE_BYTES},
};
use makepad_strict_json::{obj, Value};
use makepad_web_renderer::{wt::*, DisplayListPainter, WebSurface};
use makepad_widgets::{
    makepad_platform::{
        makepad_network::digest::base64_encode,
        thread::{Class, TaskHandle},
    },
    *,
};
use std::collections::VecDeque;

pub(crate) use makepad_web_agent::mcp::{encode_som_png, place_badges, Badge};

pub fn draw_live(cx: &mut Cx2d, ink: &mut DrawColor, origin: Vec2d, badges: &[Badge]) {
    for mark in badges {
        mark.paint(|r, c| {
            ink.color = vec4(c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32) / 255.;
            ink.draw_abs(
                cx,
                makepad_widgets::Rect {
                    pos: origin + dvec2(r.x as f64, r.y as f64),
                    size: dvec2(r.w as f64, r.h as f64),
                },
            );
        });
    }
}

pub fn screenshot_reply(
    id: &str,
    picture: RgbaPicture,
    snap: &WebA11ySnapshot,
    som: bool,
    interactive: bool,
) -> ToolResult {
    let (png, legend) = match encode_som_png(picture, snap, som, interactive) {
        Ok(image) => image,
        Err(e) => return ToolResult::failed(id, e),
    };
    let data = legend.to_json();
    let mut result = ToolResult::ok(id, &data, "page screenshot").with_data(&data);
    result.images.push(base64_encode(&png));
    result
}

pub struct CaptureRequest {
    pub id: String,
    pub tab: TabId,
    /// `(wire_id, nav_epoch)` of the document whose `snapshot` was captured.
    pub placement: Option<(u64, u64)>,
    pub scale: f64,
    pub som: bool,
    pub interactive: bool,
    /// The page's accessibility snapshot, taken when the request came: a draw never asks a site.
    pub snapshot: Option<WebA11ySnapshot>,
}
struct Reading {
    request: CaptureRequest,
    snapshot: Option<WebA11ySnapshot>,
    ticket: ReadbackTicket,
    cancelled: bool,
    _texture: Texture,
    _pass: PicturePasses,
}
#[derive(Default)]
pub struct Captures {
    queue: VecDeque<CaptureRequest>,
    reads: Vec<Reading>,
    encoding: Vec<(String, TaskHandle<ToolResult>)>,
    ready: Vec<ToolResult>,
}
impl Captures {
    pub fn pending(&self) -> bool {
        !(self.queue.is_empty() && self.reads.is_empty() && self.encoding.is_empty() && self.ready.is_empty())
    }
    pub fn queue(&mut self, r: CaptureRequest) {
        self.queue.push_back(r);
    }

    pub fn cancel(&mut self, cx: &mut Cx, id: &str) {
        self.queue.retain(|r| r.id != id);
        for reading in &mut self.reads {
            if reading.request.id == id && !reading.cancelled {
                // The platform still publishes a terminal result. Drain it on the next signal.
                cx.cancel_texture_readback(reading.ticket);
                reading.cancelled = true;
            }
        }
        self.encoding.retain(|(call_id, task)| {
            if call_id != id {
                return true;
            }
            task.cancel();
            false
        });
        self.ready.retain(|r| r.call_id != id);
    }
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        surface: &mut WebSurface,
        painter: &mut DisplayListPainter,
        active: Option<TabId>,
        active_placement: Option<(u64, u64)>,
        ink: &mut DrawColor,
    ) {
        while let Some(mut r) = self.queue.pop_front() {
            if active != Some(r.tab) || (r.placement.is_some() && active_placement != r.placement) {
                self.ready.push(ToolResult::unavailable(r.id, "tab changed before capture"));
                continue;
            }
            let Some(list) = surface.display_list().cloned() else {
                self.ready.push(ToolResult::unavailable(r.id, "no page frame"));
                continue;
            };
            let snap = r.snapshot.take();
            if snap.is_none() && r.som {
                self.ready.push(ToolResult::unavailable(r.id, "the page did not answer in time"));
                continue;
            }
            let logical = dvec2(list.viewport.width as f64, list.viewport.height as f64);
            if !self.record(cx, r, snap, logical, |cx| {
                ink.color = vec4(1., 1., 1., 1.);
                ink.draw_abs(cx, makepad_widgets::Rect { pos: dvec2(0., 0.), size: logical });
                painter.paint(cx, dvec2(0., 0.), &list, surface.resources());
            }) {
                surface.redraw(cx);
                break;
            }
        }
    }

    pub fn draw_cef(&mut self, cx: &mut Cx2d, active: Option<TabId>, logical: Vec2d, visible: Vec2d, frame: &mut image::DrawImage) {
        while let Some(request) = self.queue.pop_front() {
            if Some(request.tab) != active || frame.opacity == 0. {
                self.ready.push(ToolResult::unavailable(request.id, "no active page frame"));
                continue;
            }
            if !self.record(cx, request, None, logical, |cx| {
                cx.push_clip_rect(makepad_widgets::Rect { pos: dvec2(0., 0.), size: visible });
                frame.draw_abs(cx, makepad_widgets::Rect { pos: dvec2(0., 0.), size: logical });
                cx.pop_clip_rect();
            }) {
                frame.area().redraw(cx);
                break;
            }
        }
    }

    fn record(
        &mut self,
        cx: &mut Cx2d,
        mut r: CaptureRequest,
        snapshot: Option<WebA11ySnapshot>,
        logical: Vec2d,
        paint: impl FnOnce(&mut Cx2d),
    ) -> bool {
        let scale = r.scale.min(1600. / logical.x.max(logical.y).max(1.));
        let mut pass = PicturePasses::default();
        let texture = pass.begin_scaled(cx, logical, scale, "browser page capture");
        paint(cx);
        pass.end(cx);
        match texture.read_back(cx, ReadbackRequest { next_render: true }) {
            Ok(ticket) => self.reads.push(Reading {
                request: r,
                snapshot,
                ticket,
                cancelled: false,
                _texture: texture,
                _pass: pass,
            }),
            Err(ReadbackError::Backpressure) => {
                r.snapshot = snapshot;
                self.queue.push_front(r);
                return false;
            }
            Err(e) => self.ready.push(ToolResult::failed(r.id, e.to_string())),
        }
        true
    }

    pub fn poll(&mut self, cx: &mut Cx, active: Option<TabId>) -> Vec<ToolResult> {
        self.queue.retain(|r| {
            if Some(r.tab) == active {
                return true;
            }
            self.ready.push(ToolResult::unavailable(&r.id, "tab changed before capture"));
            false
        });
        let tickets: Vec<_> = self.reads.iter().map(|r| r.ticket).collect();
        for read in cx.try_take_texture_readbacks_for(&tickets) {
            let index = self.reads.iter().position(|r| r.ticket == read.ticket).unwrap();
            let r = self.reads.swap_remove(index);
            if r.cancelled {
                continue;
            }
            let id = r.request.id;
            let rgba = match read.data {
                Ok(data) => data,
                Err(e) => {
                    self.ready.push(ToolResult::failed(id, e.to_string()));
                    continue;
                }
            };
            let call_id = id.clone();
            let job = cx.task_pool().submit(Class::Visible, move || {
                let pic = RgbaPicture { width: read.width as u32, height: read.height as u32, rgba: rgba.to_vec() };
                if let Some(snapshot) = r.snapshot {
                    screenshot_reply(&call_id, pic, &snapshot, r.request.som, r.request.interactive)
                } else {
                    match fit_pictures(&[(pic, [1, 1])], MAX_RESULT_IMAGE_BYTES, 1600, |_, _, _| {}) {
                        Ok(mut encoded) => {
                            let (png, [w, h]) = encoded.remove(0);
                            let data = obj(vec![
                                ("width", Value::Int(w.into())),
                                ("height", Value::Int(h.into())),
                                ("legend", Value::Arr(vec![])),
                            ]);
                            let mut result = ToolResult::ok(&call_id, "page screenshot", "page screenshot")
                                .with_data(data.to_json());
                            result.images.push(base64_encode(&png));
                            result
                        }
                        Err(e) => ToolResult::failed(&call_id, e),
                    }
                }
            });
            match job {
                Ok(task) => self.encoding.push((id, task)),
                Err(e) => self.ready.push(ToolResult::failed(id, format!("could not queue PNG encoding: {e:?}"))),
            }
        }
        self.encoding.retain_mut(|(id, task)| {
            let Some(r) = task.try_take() else { return true };
            self.ready
                .push(r.unwrap_or_else(|e| ToolResult::failed(id.as_str(), format!("PNG encoding failed: {e:?}"))));
            false
        });
        std::mem::take(&mut self.ready)
    }
}
