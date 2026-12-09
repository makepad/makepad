//! Page-only GPU readback and set-of-mark annotations in final image pixels.
#![forbid(unsafe_code)]

use crate::tabs::TabId;
use makepad_ai_services::{
    pictures::{fit_pictures, RgbaPicture},
    wire::{ToolResult, MAX_RESULT_IMAGE_BYTES},
};
use makepad_strict_json::{obj, s, Value};
use makepad_web_renderer::{wt::*, DisplayListPainter, WebSurface};
use makepad_widgets::{
    makepad_platform::{
        makepad_network::digest::base64_encode,
        thread::{Class, TaskHandle},
    },
    *,
};
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
impl PixelRect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn overlap(self, b: Self) -> i32 {
        ((self.x + self.w).min(b.x + b.w) - self.x.max(b.x)).max(0)
            * ((self.y + self.h).min(b.y + b.h) - self.y.max(b.y)).max(0)
    }
    fn json(self) -> Value {
        Value::Arr([self.x, self.y, self.w, self.h].into_iter().map(|n| Value::Int(n.into())).collect())
    }
}
pub struct Badge {
    pub pill: PixelRect,
    target: PixelRect,
    tag: String,
    role: WebA11yRole,
}

pub fn place_badges(snapshot: &WebA11ySnapshot, width: u32, height: u32, interactive: bool) -> Vec<Badge> {
    let (w, h) = (width as i32, height as i32);
    let scale_x = width as f32 / snapshot.viewport.width;
    let scale_y = height as f32 / snapshot.viewport.height;
    let mut placed: Vec<Badge> = Vec::new();
    for n in &snapshot.nodes {
        let Some(id) = n.ref_id else { continue };
        if !n.states.contains(WebA11yStates::IN_VIEWPORT) || n.states.contains(WebA11yStates::OCCLUDED) {
            continue;
        }
        if interactive
            && !n.role.is_interactive()
            && !n.states.contains(WebA11yStates::CLICKABLE)
            && !n.states.contains(WebA11yStates::FOCUSABLE)
        {
            continue;
        }
        let b = n.clipped_bounds;
        let x = (b.x * scale_x).floor().clamp(0., w as f32) as i32;
        let y = (b.y * scale_y).floor().clamp(0., h as f32) as i32;
        let right = ((b.x + b.width) * scale_x).ceil().clamp(0., w as f32) as i32;
        let bottom = ((b.y + b.height) * scale_y).ceil().clamp(0., h as f32) as i32;
        if x >= right || y >= bottom {
            continue;
        }
        let tag = format!("e{}", id.0);
        let bw = (tag.len() as i32 * 6 + 5).min(w);
        let bh = 11.min(h);
        let mut best = PixelRect::new(x, y, bw, bh);
        let mut min_area = i64::MAX;
        let mut consider = |px: i32, py: i32| {
            let r = PixelRect::new(px.clamp(0, w - bw), py.clamp(0, h - bh), bw, bh);
            let area: i64 = placed.iter().map(|b| i64::from(r.overlap(b.pill))).sum();
            if area < min_area {
                best = r;
                min_area = area;
            }
            area == 0
        };
        let candidates = [
            (x, y - bh),
            (x + 1, y + 1),
            (right - bw, y - bh),
            (x, bottom),
            (x - bw - 2, (bottom + y - bh) / 2),
            (right + 2, (bottom + y - bh) / 2),
            (x + bw + 2, y),
            (x - bw - 2, y),
            (x, y + bh + 2),
            (x, y - bh - 2),
        ];
        candidates.into_iter().any(|(px, py)| consider(px, py));
        placed.push(Badge { pill: best, target: PixelRect::new(x, y, right - x, bottom - y), tag, role: n.role });
    }
    placed
}

const FONT: [[u8; 7]; 11] = [
    [14, 17, 19, 21, 25, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [30, 1, 1, 14, 1, 1, 30],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 16, 30, 1, 1, 30],
    [6, 8, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 2, 12],
    [0, 0, 14, 17, 31, 16, 14],
];
impl Badge {
    fn paint(&self, mut fill: impl FnMut(PixelRect, [u8; 4])) {
        let color = match self.role {
            WebA11yRole::Button | WebA11yRole::Link => [217, 48, 37, 255],
            WebA11yRole::CheckBox | WebA11yRole::Radio | WebA11yRole::ComboBox | WebA11yRole::ListBox => {
                [24, 128, 56, 255]
            }
            r if r.is_text_input() => [26, 115, 232, 255],
            _ => [142, 36, 170, 255],
        };
        let PixelRect { x, y, w, h } = self.target;
        let line = [color[0], color[1], color[2], 168];
        for (x, y, w, h) in [(x, y, w, 1), (x, y + h - 1, w, 1), (x, y, 1, h), (x + w - 1, y, 1, h)] {
            fill(PixelRect::new(x, y, w, h), line);
        }
        let p = self.pill;
        fill(p, [27, 27, 27, 255]);
        fill(PixelRect::new(p.x + 1, p.y + 1, p.w - 2, p.h - 2), color);
        for (i, c) in self.tag.bytes().enumerate() {
            let glyph = FONT[if c == b'e' { 10 } else { (c - b'0') as usize }];
            for (row, bits) in glyph.into_iter().enumerate() {
                for col in 0..5 {
                    let x = p.x + 3 + i as i32 * 6 + col;
                    let y = p.y + 2 + row as i32;
                    if bits & (16 >> col) != 0 && x < p.x + p.w && y < p.y + p.h {
                        fill(PixelRect::new(x, y, 1, 1), [255; 4]);
                    }
                }
            }
        }
    }
}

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

pub fn encode_som_png(
    picture: RgbaPicture,
    snap: &WebA11ySnapshot,
    som: bool,
    interactive: bool,
) -> Result<(Vec<u8>, Value), String> {
    let png = fit_pictures(&[(picture, [1, 1])], MAX_RESULT_IMAGE_BYTES, 1600, |_, img, _| {
        if !som {
            return;
        }
        for badge in place_badges(snap, img.width, img.height, interactive) {
            badge.paint(|r, c| {
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        let i = (y as usize * img.width as usize + x as usize) * 4;
                        for k in 0..3 {
                            img.rgba[i + k] = ((u32::from(c[k]) * u32::from(c[3])
                                + u32::from(img.rgba[i + k]) * (255 - u32::from(c[3])))
                                / 255) as u8;
                        }
                        img.rgba[i + 3] = 255;
                    }
                }
            });
        }
    });
    let (png, [w, h]) = png?.remove(0);
    // fit_pictures may have tried a different size last. Recompute the legend at the chosen size.
    let marks = if som { place_badges(snap, w, h, interactive) } else { Vec::new() };
    let legend = marks
        .iter()
        .map(|m| {
            obj(vec![
                ("ref", s(format!("@{}", m.tag))),
                ("role", s(m.role.as_str())),
                ("bounds", m.target.json()),
                ("badge", m.pill.json()),
            ])
        })
        .collect();
    let data = obj(vec![
        ("width", Value::Int(w.into())),
        ("height", Value::Int(h.into())),
        ("snapshot_id", Value::Int(snap.snapshot_id as i64)),
        ("doc_id", Value::Int(snap.doc_id as i64)),
        ("legend", Value::Arr(legend)),
    ]);
    Ok((png, data))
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

    pub fn draw_cef(&mut self, cx: &mut Cx2d, active: Option<TabId>, logical: Vec2d, frame: &mut image::DrawImage) {
        while let Some(request) = self.queue.pop_front() {
            if Some(request.tab) != active || frame.opacity == 0. {
                self.ready.push(ToolResult::unavailable(request.id, "no active page frame"));
                continue;
            }
            if !self.record(cx, request, None, logical, |cx| {
                frame.draw_abs(cx, makepad_widgets::Rect { pos: dvec2(0., 0.), size: logical })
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
