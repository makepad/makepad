//! WebCodecs immutable media resources. Clones and queued codec inputs share the
//! allocation. Closing a wrapper drops its reference independently of its siblings.
#![forbid(unsafe_code)]

use crate::js_host::{accessor, arg, field, method, host_parts, with_host, Capability, WebHost};
use crate::messaging_js::{define_interface, new_proto};
use crate::webcodecs_js::*;
use makepad_js::{error::JsResult, vm::Vm, JsContext, JsValue, ObjId, PropFlags};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Pixel {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
    I420,
    Nv12,
}
impl Pixel {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "RGBA" => Self::Rgba,
            "RGBX" => Self::Rgbx,
            "BGRA" => Self::Bgra,
            "BGRX" => Self::Bgrx,
            "I420" => Self::I420,
            "NV12" => Self::Nv12,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Self::Rgba => "RGBA",
            Self::Rgbx => "RGBX",
            Self::Bgra => "BGRA",
            Self::Bgrx => "BGRX",
            Self::I420 => "I420",
            Self::Nv12 => "NV12",
        }
    }
    // (horizontal and vertical subsampling, bytes per sample group).
    fn planes(self) -> &'static [(usize, usize)] {
        match self {
            Self::I420 => &[(1, 1), (2, 1), (2, 1)],
            Self::Nv12 => &[(1, 1), (2, 2)],
            _ => &[(1, 4)],
        }
    }
    fn rgb(self) -> bool {
        self.planes().len() == 1
    }
}

#[derive(Clone, Copy)]
pub(super) struct Rect {
    x: usize,
    y: usize,
    pub w: usize,
    pub h: usize,
}
impl Rect {
    fn full(w: usize, h: usize) -> Self {
        Self { x: 0, y: 0, w, h }
    }
    fn read(cx: &mut JsContext, v: JsValue, fallback: Self, w: usize, h: usize, fmt: Pixel) -> JsResult<Self> {
        if v.is_undefined() {
            return Ok(fallback);
        }
        let r = Self {
            x: uint(cx, v, "x", Some(0))?,
            y: uint(cx, v, "y", Some(0))?,
            w: uint(cx, v, "width", None)?,
            h: uint(cx, v, "height", None)?,
        };
        if r.w == 0
            || r.h == 0
            || r.w > w.saturating_sub(r.x)
            || r.h > h.saturating_sub(r.y)
            || !fmt.rgb() && (r.x % 2 != 0 || r.y % 2 != 0)
        {
            return Err(cx.vm.type_error("Invalid or unaligned frame rectangle"));
        }
        Ok(r)
    }
    fn object(self, vm: &mut Vm) -> JsValue {
        let o = vm.new_object();
        for (k, v) in [
            ("x", self.x),
            ("y", self.y),
            ("width", self.w),
            ("height", self.h),
            ("top", self.y),
            ("left", self.x),
            ("right", self.x + self.w),
            ("bottom", self.y + self.h),
        ] {
            readonly(vm, o, k, JsValue::number(v as f64));
        }
        JsValue::from_obj(o)
    }
}

#[derive(Clone, Copy)]
struct Plane {
    offset: usize,
    stride: usize,
    end: usize,
}
fn layout(cx: &mut JsContext, fmt: Pixel, rect: Rect, value: JsValue) -> JsResult<(Vec<Plane>, usize)> {
    if !value.is_undefined() && uint(cx, value, "length", None)? != fmt.planes().len() {
        return Err(cx.vm.type_error("Expected one layout per plane"));
    }
    let mut planes: Vec<Plane> = Vec::new();
    let mut bytes = 0;
    for (i, &(sub, group)) in fmt.planes().iter().enumerate() {
        let width = rect.w.div_ceil(sub).checked_mul(group).ok_or_else(|| cx.vm.type_error("Plane width overflow"))?;
        let (offset, stride) = if value.is_undefined() {
            (bytes, width)
        } else {
            let item = option(cx, value, &i.to_string())?;
            cx.root(item);
            (uint(cx, item, "offset", None)?, uint(cx, item, "stride", None)?)
        };
        let end = stride
            .checked_mul(rect.h.div_ceil(sub))
            .and_then(|n| n.checked_add(offset))
            .filter(|&n| n <= u32::MAX as usize)
            .ok_or_else(|| cx.vm.type_error("Plane size overflow"))?;
        if stride < width || planes.iter().any(|p| offset < p.end && p.offset < end) {
            return Err(cx.vm.type_error("Short stride or overlapping planes"));
        }
        bytes = bytes.max(end);
        planes.push(Plane { offset, stride, end });
    }
    Ok((planes, bytes))
}

/// The platform picture itself is a lease. Retaining a frame or cloning it
/// pins that picture without downloading any pixels. CPU consumers share the
/// first readback, including when a frame is serialized for another realm.
#[cfg(feature = "rtc")]
struct Surface {
    picture: makepad_web_rtc::video::DecodedPicture,
    rgba: std::sync::OnceLock<Result<Arc<Vec<u8>>, String>>,
}

#[derive(Clone)]
pub(super) struct Frame {
    #[cfg(feature = "rtc")]
    surface: Option<Arc<Surface>>,
    format: Pixel,
    w: usize,
    h: usize,
    pub visible: Rect,
    display: (usize, usize),
    pub timestamp: f64,
    pub duration: Option<f64>,
    planes: Vec<Plane>,
    bytes: Arc<Vec<u8>>,
    /// The same picture where 8-bit sRGB loses some of it: what a canvas draws. A crop,
    /// resize or flip keeps only `bytes`.
    pub wide: Option<Arc<crate::canvas2d::WideImage>>,
}
impl Frame {
    pub(super) fn new_bytes(&self) -> usize {
        #[cfg(feature = "rtc")]
        if let Some(surface) = &self.surface {
            return if Arc::strong_count(surface) == 1 { self.planes[0].end } else { 0 };
        }
        unique_bytes(&self.bytes)
    }
    fn needs_readback(&self) -> bool {
        #[cfg(feature = "rtc")]
        if let Some(surface) = &self.surface { return surface.rgba.get().is_none(); }
        false
    }
    pub fn rgba(w: usize, h: usize, bytes: Arc<Vec<u8>>, timestamp: f64, duration: Option<f64>) -> Self {
        Self {
            format: Pixel::Rgba,
            w,
            h,
            visible: Rect::full(w, h),
            display: (w, h),
            timestamp,
            duration,
            planes: vec![Plane { offset: 0, stride: w * 4, end: bytes.len() }],
            bytes,
            wide: None,
            #[cfg(feature = "rtc")]
            surface: None,
        }
    }
    #[cfg(feature = "rtc")]
    pub(super) fn surface(w: usize, h: usize, picture: makepad_web_rtc::video::DecodedPicture, ts: f64, duration: Option<f64>) -> Self {
        let mut frame = Self::rgba(w, h, Arc::default(), ts, duration);
        frame.planes[0].end = w * h * 4;
        frame.surface = Some(Arc::new(Surface { picture, rgba: std::sync::OnceLock::new() }));
        frame
    }

    fn pixels(&self) -> Result<&Arc<Vec<u8>>, String> {
        #[cfg(feature = "rtc")]
        if let Some(surface) = &self.surface {
            return surface.rgba.get_or_init(|| {
                let rgb = surface.picture.read_rgb8().map_err(|e| e.to_string())?;
                if rgb.len() != self.w * self.h * 3 { return Err("Invalid picture readback".into()); }
                Ok(Arc::new(rgb.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect()))
            }).as_ref().map_err(Clone::clone);
        }
        Ok(&self.bytes)
    }

    fn pixel(&self, bytes: &[u8], x: usize, y: usize) -> [u8; 4] {
        let at = |i: usize, x, y| self.planes[i].offset + self.planes[i].stride * y + x;
        let a = at(0, if self.format.rgb() { x * 4 } else { x }, y);
        if self.format.rgb() {
            let mut px: [u8; 4] = bytes[a..a + 4].try_into().unwrap();
            if matches!(self.format, Pixel::Bgra | Pixel::Bgrx) {
                px.swap(0, 2);
            }
            if matches!(self.format, Pixel::Bgrx | Pixel::Rgbx) {
                px[3] = 255;
            }
            return px;
        }
        let (u, v) = if self.format == Pixel::Nv12 {
            let u = at(1, (x / 2) * 2, y / 2);
            (u, u + 1)
        } else {
            (at(1, x / 2, y / 2), at(2, x / 2, y / 2))
        };
        let (c, d, e) = (bytes[a] as i32 - 16, bytes[u] as i32 - 128, bytes[v] as i32 - 128);
        let rgb = |n: i32| ((298 * c + n + 128) >> 8).clamp(0, 255) as u8;
        [rgb(409 * e), rgb(-100 * d - 208 * e), rgb(516 * d), 255]
    }
    fn copy(&self, bytes: &[u8], r: Rect, fmt: Pixel, planes: &[Plane], dst: &mut [u8]) {
        if self.format != fmt {
            for y in 0..r.h {
                let row = planes[0].offset + y * planes[0].stride;
                for x in 0..r.w {
                    let mut p = self.pixel(bytes, r.x + x, r.y + y);
                    if matches!(fmt, Pixel::Bgra | Pixel::Bgrx) {
                        p.swap(0, 2);
                    }
                    if matches!(fmt, Pixel::Rgbx | Pixel::Bgrx) {
                        p[3] = 255;
                    }
                    dst[row + x * 4..row + x * 4 + 4].copy_from_slice(&p);
                }
            }
        } else {
            for (i, &(sub, group)) in fmt.planes().iter().enumerate() {
                let width = r.w.div_ceil(sub) * group;
                for y in 0..r.h.div_ceil(sub) {
                    let a = self.planes[i].offset + (r.y / sub + y) * self.planes[i].stride + (r.x / sub) * group;
                    let b = planes[i].offset + y * planes[i].stride;
                    dst[b..b + width].copy_from_slice(&bytes[a..a + width]);
                }
            }
        }
    }
    pub fn visible_rgba(&self, limit: usize) -> Result<Vec<u8>, String> {
        let len = self
            .visible
            .w
            .checked_mul(self.visible.h)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n <= limit)
            .ok_or("Frame exceeds the decoded byte limit")?;
        let mut bytes = vec![0; len];
        self.copy(self.pixels()?, self.visible, Pixel::Rgba, &[Plane { offset: 0, stride: self.visible.w * 4, end: len }], &mut bytes);
        Ok(bytes)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct BitmapOptions {
    pub crop: Option<(i64, i64, u32, u32)>,
    pub flip_y: bool,
    pub premultiply: Option<bool>,
    pub resize_width: Option<u32>,
    pub resize_height: Option<u32>,
    pub pixelated: bool,
}

/// Sample the logical crop directly, including transparent pixels beyond the source. Only
/// the final bitmap is allocated, even for a very large crop resized to a small output.
pub(super) fn transform_rgba(frame: Frame, options: BitmapOptions, source_premultiplied: bool, limit: usize) -> Result<(Frame, bool), String> {
    let visible = frame.visible;
    let full = (0, 0, visible.w as u32, visible.h as u32);
    let (x, y, cw, ch) = options.crop.unwrap_or(full);
    if cw == 0 || ch == 0 { return Err("Empty bitmap source".into()); }
    let proportional = |dst, other, side| u32::try_from((u64::from(dst) * u64::from(other)).div_ceil(u64::from(side)))
        .map_err(|_| "Bitmap dimension overflow");
    let (w, h) = match (options.resize_width, options.resize_height) {
        (Some(w), Some(h)) => (w, h),
        (None, None) => (cw, ch),
        (Some(w), None) => (w, proportional(w, ch, cw)?),
        (None, Some(h)) => (proportional(h, cw, ch)?, h),
    };
    let premultiplied = options.premultiply.unwrap_or(source_premultiplied);
    let scaled = (w, h) != (cw, ch);
    if !scaled && (x, y, cw, ch) == full && !options.flip_y && premultiplied == source_premultiplied {
        return Ok((frame, premultiplied));
    }
    let (w, h) = (w as usize, h as usize);
    let len = w.checked_mul(h).and_then(|n| makepad_image_decode::checked_rgba_byte_len(n, limit))
        .ok_or("Bitmap exceeds the decoded byte limit")?;
    let mut out = vec![0; len];
    let source = frame.pixels()?;
    if !scaled {
        let left = x.max(0);
        let right = (x + i64::from(cw)).min(visible.w as i64);
        if right > left {
            let width = (right - left) as usize;
            let plane = Plane { offset: 0, stride: width * 4, end: width * 4 };
            for sy in y.max(0)..(y + i64::from(ch)).min(visible.h as i64) {
                let dy = (sy - y) as usize;
                let row = if options.flip_y { h - 1 - dy } else { dy };
                let dst = (row * w + (left - x) as usize) * 4;
                let src = Rect { x: visible.x + left as usize, y: visible.y + sy as usize, w: width, h: 1 };
                frame.copy(source, src, Pixel::Rgba, &[plane], &mut out[dst..dst + width * 4]);
            }
        }
    } else {
        let sample = |cx: i64, cy: i64| {
            let (sx, sy) = (x + cx, y + cy);
            if (0..visible.w as i64).contains(&sx) && (0..visible.h as i64).contains(&sy) {
                frame.pixel(source, visible.x + sx as usize, visible.y + sy as usize)
            } else {
                [0; 4]
            }
        };
        let (scale_x, scale_y) = (f64::from(cw) / w as f64, f64::from(ch) / h as f64);
        for (dy, row) in out.chunks_exact_mut(w * 4).enumerate() {
            let cy = if options.flip_y { h - 1 - dy } else { dy };
            let sy = ((cy as f64 + 0.5) * scale_y - 0.5).clamp(0., f64::from(ch - 1));
            let y0 = sy as i64;
            let y1 = (y0 + 1).min(i64::from(ch - 1));
            for (dx, pixel) in row.chunks_exact_mut(4).enumerate() {
                let sx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0., f64::from(cw - 1));
                if options.pixelated {
                    pixel.copy_from_slice(&sample(sx.round() as i64, sy.round() as i64));
                } else {
                    let x0 = sx as i64;
                    let x1 = (x0 + 1).min(i64::from(cw - 1));
                    let (a, b, c, d) = (sample(x0, y0), sample(x1, y0), sample(x0, y1), sample(x1, y1));
                    let (fx, fy) = (sx.fract(), sy.fract());
                    for i in 0..4 {
                        let top = f64::from(a[i]) * (1. - fx) + f64::from(b[i]) * fx;
                        let bottom = f64::from(c[i]) * (1. - fx) + f64::from(d[i]) * fx;
                        pixel[i] = (top * (1. - fy) + bottom * fy).round() as u8;
                    }
                }
            }
        }
    }
    if premultiplied != source_premultiplied {
        for pixel in out.chunks_exact_mut(4) {
            let alpha = u16::from(pixel[3]);
            for color in &mut pixel[..3] {
                let c = u16::from(*color);
                let straight = |c: u16| (c * 255 + alpha / 2).checked_div(alpha).unwrap_or(0).min(255);
                *color = if premultiplied { (c * alpha + 127) / 255 } else { straight(c) } as u8;
            }
        }
    }
    Ok((Frame::rgba(w, h, Arc::new(out), frame.timestamp, frame.duration), premultiplied))
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Sample {
    U8,
    S16,
    S32,
    F32,
}
impl Sample {
    fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::S16 => 2,
            _ => 4,
        }
    }
    fn read(self, b: &[u8]) -> f64 {
        match self {
            Self::U8 => (f64::from(b[0]) - 128.) / 128.,
            Self::S16 => i16::from_le_bytes(b.try_into().unwrap()) as f64 / 32768.,
            Self::S32 => i32::from_le_bytes(b.try_into().unwrap()) as f64 / 2147483648.,
            Self::F32 => f32::from_le_bytes(b.try_into().unwrap()) as f64,
        }
    }
    fn write(self, n: f64, b: &mut [u8]) {
        match self {
            Self::U8 => b[0] = (n * 128. + 128.).round() as u8,
            Self::S16 => b.copy_from_slice(&((n * 32768.).round() as i16).to_le_bytes()),
            Self::S32 => b.copy_from_slice(&((n * 2147483648.).round() as i32).to_le_bytes()),
            Self::F32 => b.copy_from_slice(&(n as f32).to_le_bytes()),
        }
    }
}
#[derive(Clone, Copy)]
struct AudioFormat {
    kind: Sample,
    planar: bool,
}
impl AudioFormat {
    fn parse(s: &str) -> Option<Self> {
        let base = s.strip_suffix("-planar").unwrap_or(s);
        let kind = match base {
            "u8" => Sample::U8,
            "s16" => Sample::S16,
            "s32" => Sample::S32,
            "f32" => Sample::F32,
            _ => return None,
        };
        Some(Self { kind, planar: base != s })
    }
    fn name(self) -> &'static str {
        match (self.kind, self.planar) {
            (Sample::U8, false) => "u8",
            (Sample::U8, true) => "u8-planar",
            (Sample::S16, false) => "s16",
            (Sample::S16, true) => "s16-planar",
            (Sample::S32, false) => "s32",
            (Sample::S32, true) => "s32-planar",
            (Sample::F32, false) => "f32",
            (Sample::F32, true) => "f32-planar",
        }
    }
}
#[derive(Clone)]
pub(super) struct Audio {
    format: AudioFormat,
    pub rate: f64,
    pub frames: usize,
    pub channels: usize,
    pub timestamp: f64,
    bytes: Arc<Vec<u8>>,
}
impl Audio {
    pub fn packed(kind: Sample, rate: f64, channels: usize, timestamp: f64, bytes: Vec<u8>) -> Self {
        Self {
            format: AudioFormat { kind, planar: false },
            rate,
            frames: bytes.len() / kind.bytes() / channels,
            channels,
            timestamp,
            bytes: Arc::new(bytes),
        }
    }
    pub fn duration(&self) -> f64 {
        (self.frames as f64 * 1e6 / self.rate).trunc()
    }
    fn sample(&self, frame: usize, channel: usize) -> &[u8] {
        let idx = if self.format.planar { channel * self.frames + frame } else { frame * self.channels + channel };
        let n = self.format.kind.bytes();
        &self.bytes[idx * n..idx * n + n]
    }
    pub fn pcm(&self, frame: usize, ch: usize) -> f32 {
        self.format.kind.read(self.sample(frame, ch)) as f32
    }
    fn copy(&self, fmt: AudioFormat, plane: usize, first: usize, count: usize, out: &mut [u8]) {
        let source = self.format;
        if source.kind == fmt.kind && (source.planar == fmt.planar || self.channels == 1) {
            let start = if fmt.planar { plane * self.frames + first } else { first * self.channels } * fmt.kind.bytes();
            out.copy_from_slice(&self.bytes[start..start + out.len()]);
            return;
        }
        let channels = if fmt.planar { 1 } else { self.channels };
        for (i, dest) in out.chunks_exact_mut(fmt.kind.bytes()).enumerate().take(count * channels) {
            let b = self.sample(first + i / channels, if fmt.planar { plane } else { i % channels });
            if source.kind == fmt.kind {
                dest.copy_from_slice(b);
            } else {
                fmt.kind.write(source.kind.read(b), dest);
            }
        }
    }
}
#[derive(Clone)]
pub(super) struct Chunk {
    pub video: bool,
    pub key: bool,
    pub timestamp: f64,
    pub duration: Option<f64>,
    pub bytes: Arc<Vec<u8>>,
}
#[derive(Clone)]
pub(super) enum Media {
    Video(Frame),
    Audio(Audio),
    Chunk(Chunk),
    Closed(&'static str, f64, Option<f64>),
}
fn unique_bytes(bytes: &Arc<Vec<u8>>) -> usize {
    if Arc::strong_count(bytes) == 1 {
        bytes.len()
    } else {
        0
    }
}
impl Media {
    pub(super) fn new_bytes(&self) -> usize {
        match self {
            Self::Video(f) => f.new_bytes(),
            Self::Audio(a) => unique_bytes(&a.bytes),
            Self::Chunk(c) => unique_bytes(&c.bytes),
            Self::Closed(..) => 0,
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::Video(_) => "VideoFrame",
            Self::Audio(_) => "AudioData",
            Self::Chunk(c) if c.video => "EncodedVideoChunk",
            Self::Chunk(_) => "EncodedAudioChunk",
            Self::Closed(n, ..) => n,
        }
    }
    fn timestamp(&self) -> f64 {
        match self {
            Self::Video(f) => f.timestamp,
            Self::Audio(a) => a.timestamp,
            Self::Chunk(c) => c.timestamp,
            Self::Closed(_, ts, _) => *ts,
        }
    }
    fn duration(&self) -> Option<f64> {
        match self {
            Self::Video(f) => f.duration,
            Self::Audio(a) => Some(a.duration()),
            Self::Chunk(c) => c.duration,
            Self::Closed(_, _, d) => *d,
        }
    }
}
// Structured serialization of a `VideoFrame`: its numbers (format, sizes, visible rectangle,
// display size, times, then each plane's layout) beside the shared pixel bytes.
const WIRE_FORMATS: [Pixel; 6] = [Pixel::Rgba, Pixel::Rgbx, Pixel::Bgra, Pixel::Bgrx, Pixel::I420, Pixel::Nv12];

/// The serialized form of `v` when it is an open `VideoFrame`.
pub(crate) fn frame_to_wire(vm: &Vm, h: &WebHost, v: JsValue) -> Option<(Vec<f64>, Arc<Vec<u8>>)> {
    let Some(Entry::Media(Media::Video(f))) = h.sub.codecs.entries.get(&resource_id(vm, h, v)?) else { return None };
    let format = WIRE_FORMATS.iter().position(|p| *p == f.format)?;
    let mut values: Vec<f64> = [format, f.w, f.h, f.visible.x, f.visible.y, f.visible.w, f.visible.h, f.display.0, f.display.1]
        .map(|n| n as f64).into();
    values.extend([f.timestamp, f.duration.unwrap_or(f64::NAN)]);
    values.extend(f.planes.iter().flat_map(|p| [p.offset, p.stride, p.end]).map(|n| n as f64));
    Some((values, f.pixels().ok()?.clone()))
}

pub(crate) fn frame_from_wire(vm: &mut Vm, h: &mut WebHost, values: &[f64], bytes: Arc<Vec<u8>>) -> Option<JsValue> {
    let (head, planes) = values.split_first_chunk::<11>()?;
    let [format, w, h_, x, y, vw, vh, dw, dh, timestamp, duration] = *head;
    let frame = Frame {
        format: *WIRE_FORMATS.get(format as usize)?, w: w as usize, h: h_ as usize,
        visible: Rect { x: x as usize, y: y as usize, w: vw as usize, h: vh as usize },
        display: (dw as usize, dh as usize), timestamp, duration: (!duration.is_nan()).then_some(duration),
        planes: planes.chunks_exact(3).map(|p| Plane { offset: p[0] as usize, stride: p[1] as usize, end: p[2] as usize }).collect(),
        bytes,
        wide: None,
        #[cfg(feature = "rtc")]
        surface: None,
    };
    let proto = h.proto(vm, "VideoFrame");
    Some(wrap(vm, h, proto, Entry::Media(Media::Video(frame)), vec![]))
}

/// A transferred `VideoFrame` is closed once it has been serialized.
pub(crate) fn detach_frame(vm: &mut Vm, h: &mut WebHost, v: JsValue) {
    let Some(id) = resource_id(vm, h, v) else { return };
    if let Some(Entry::Media(m @ Media::Video(_))) = h.sub.codecs.entries.get_mut(&id) {
        *m = Media::Closed("VideoFrame", m.timestamp(), m.duration());
    }
}

pub(super) fn output(vm: &mut Vm, h: &mut WebHost, m: Media) -> JsValue {
    wrap(vm, h, h.proto(vm, m.name()), Entry::Media(m), vec![])
}
pub(super) fn snapshot(cx: &mut JsContext, t: JsValue, name: &'static str) -> JsResult<Media> {
    with_host(cx, |vm, h| match resource_id(vm, h, t).and_then(|id| h.sub.codecs.entries.get(&id)) {
        Some(Entry::Media(m)) if m.name() == name => Ok(m.clone()),
        _ => Err(vm.type_error(&format!("Expected {name}"))),
    })
}
pub(super) fn active(cx: &mut JsContext, t: JsValue, name: &'static str) -> JsResult<Media> {
    let m = snapshot(cx, t, name)?;
    if matches!(m, Media::Closed(..)) {
        return error(cx, "InvalidStateError", "Media resource is closed");
    }
    Ok(m)
}

fn readonly(vm: &mut Vm, o: ObjId, k: &str, value: JsValue) {
    let key = vm.atoms.intern(k);
    vm.define_value(o, key, value, PropFlags(PropFlags::ENUMERABLE));
}
fn property(cx: &mut JsContext, t: JsValue, class: &'static str, k: &str) -> JsResult<JsValue> {
    let m = snapshot(cx, t, class)?;
    let vm = &mut *cx.vm;
    Ok(match (k, &m) {
        ("timestamp", _) => JsValue::number(m.timestamp()),
        ("duration", _) => m.duration().map(JsValue::number).unwrap_or(JsValue::NULL),
        ("format", Media::Video(f)) => vm.new_string(f.format.name()),
        ("format", Media::Audio(a)) => vm.new_string(a.format.name()),
        ("codedWidth", Media::Video(f)) => JsValue::number(f.w as f64),
        ("codedHeight", Media::Video(f)) => JsValue::number(f.h as f64),
        ("codedRect", Media::Video(f)) => Rect::full(f.w, f.h).object(vm),
        ("visibleRect", Media::Video(f)) => f.visible.object(vm),
        ("displayWidth", Media::Video(f)) => JsValue::number(f.display.0 as f64),
        ("displayHeight", Media::Video(f)) => JsValue::number(f.display.1 as f64),
        ("colorSpace", _) => {
            let rgb = matches!(&m,Media::Video(f) if f.format.rgb());
            let o = vm.new_object();
            for (key, value) in [
                ("primaries", if rgb { "bt709" } else { "smpte170m" }),
                ("transfer", if rgb { "iec61966-2-1" } else { "bt709" }),
                ("matrix", if rgb { "rgb" } else { "smpte170m" }),
            ] {
                let v = if matches!(m, Media::Closed(..)) { JsValue::NULL } else { vm.new_string(value) };
                readonly(vm, o, key, v);
            }
            readonly(vm, o, "fullRange", if matches!(m, Media::Closed(..)) { JsValue::NULL } else { JsValue::from_bool(rgb) });
            JsValue::from_obj(o)
        }
        ("sampleRate", Media::Audio(a)) => JsValue::number(a.rate),
        ("numberOfFrames", Media::Audio(a)) => JsValue::number(a.frames as f64),
        ("numberOfChannels", Media::Audio(a)) => JsValue::number(a.channels as f64),
        ("type", Media::Chunk(c)) => vm.new_string(if c.key { "key" } else { "delta" }),
        ("byteLength", Media::Chunk(c)) => JsValue::number(c.bytes.len() as f64),
        ("format" | "codedRect" | "visibleRect", Media::Closed(..)) => JsValue::NULL,
        _ => JsValue::from_i32(0),
    })
}
macro_rules! getters {
    ($vm:expr,$p:expr,$class:literal,$($key:literal),+) => { $(accessor($vm,$p,$key,Some(|cx,t,_| property(cx,t,$class,$key)),None);)+ }
}
pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    let v = define_interface(vm, h, "VideoFrame", "", video_new);
    getters!(
        vm,
        v,
        "VideoFrame",
        "format",
        "codedWidth",
        "codedHeight",
        "codedRect",
        "visibleRect",
        "displayWidth",
        "displayHeight",
        "timestamp",
        "duration",
        "colorSpace"
    );
    method(vm, v, "allocationSize", 0, |cx, t, a| video_copy(cx, t, arg(a, 0), None));
    method(vm, v, "copyTo", 1, |cx, t, a| {
        let r = video_copy(cx, t, arg(a, 1), Some(arg(a, 0)));
        Capability::from_result(cx, r)
    });
    let a = define_interface(vm, h, "AudioData", "", audio_new);
    getters!(vm, a, "AudioData", "format", "sampleRate", "numberOfFrames", "numberOfChannels", "duration", "timestamp");
    method(vm, a, "allocationSize", 1, |cx, t, a| audio_copy(cx, t, arg(a, 0), None));
    method(vm, a, "copyTo", 2, |cx, t, a| audio_copy(cx, t, arg(a, 1), Some(arg(a, 0))));
    method(vm, v, "clone", 0, |cx, t, _| clone_media(cx, t, "VideoFrame"));
    method(vm, v, "close", 0, |cx, t, _| close(cx, t, "VideoFrame"));
    method(vm, a, "clone", 0, |cx, t, _| clone_media(cx, t, "AudioData"));
    method(vm, a, "close", 0, |cx, t, _| close(cx, t, "AudioData"));
    macro_rules! chunk {
        ($name:literal,$video:literal) => {{
            let p = define_interface(vm, h, $name, "", |cx, _, a| chunk_new(cx, a, $name, $video));
            getters!(vm, p, $name, "type", "timestamp", "duration", "byteLength");
            method(vm, p, "copyTo", 1, |cx, t, a| {
                let Media::Chunk(c) = snapshot(cx, t, $name)? else { unreachable!() };
                let r = dest_range(cx, arg(a, 0), c.bytes.len())?;
                dest_bytes(cx.vm, r, c.bytes.len()).copy_from_slice(&c.bytes);
                Ok(JsValue::UNDEFINED)
            });
        }};
    }
    chunk!("EncodedAudioChunk", false);
    chunk!("EncodedVideoChunk", true);
    install_pixel_sources(vm, h);
}
fn clone_media(cx: &mut JsContext, t: JsValue, name: &'static str) -> JsResult<JsValue> {
    let m = active(cx, t, name)?;
    with_host(cx, |vm, h| Ok(output(vm, h, m)))
}
fn close(cx: &mut JsContext, t: JsValue, name: &'static str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = resource_id(vm, h, t);
    match id.and_then(|id| h.sub.codecs.entries.get_mut(&id)) {
        Some(Entry::Media(m)) if m.name() == name => {
            let duration = if name == "AudioData" { Some(0.) } else { m.duration() };
            *m = Media::Closed(name, m.timestamp(), duration);
            Ok(JsValue::UNDEFINED)
        }
        _ => Err(vm.type_error("Illegal invocation")),
    }
}
fn chunk_new(cx: &mut JsContext, args: &[JsValue], name: &'static str, video: bool) -> JsResult<JsValue> {
    let proto = new_proto(cx, name)?;
    let init = init_dict(cx, args)?;
    let key = match string(cx, init, "type")?.as_str() {
        "key" => true,
        "delta" => false,
        _ => return Err(cx.vm.type_error("Invalid chunk type")),
    };
    let timestamp = time(cx, init, "timestamp", None)?;
    let duration = duration(cx, init, None)?;
    let data = option(cx, init, "data")?;
    let Some(b) = cx.vm.as_bytes_view(data) else {
        return Err(cx.vm.type_error("Expected chunk data"));
    };
    let c = Chunk { video, key, timestamp, duration, bytes: Arc::new(b.to_vec()) };
    with_host(cx, |vm, h| Ok(wrap(vm, h, proto, Entry::Media(Media::Chunk(c)), vec![])))
}
fn audio_new(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "AudioData")?;
    let init = init_dict(cx, args)?;
    let format = AudioFormat::parse(&string(cx, init, "format")?).ok_or_else(|| cx.vm.type_error("Invalid audio format"))?;
    let rate = option(cx, init, "sampleRate")?;
    let rate = cx.to_number(rate)? as f32;
    let frames = uint(cx, init, "numberOfFrames", None)?;
    let channels = uint(cx, init, "numberOfChannels", None)?;
    let timestamp = time(cx, init, "timestamp", None)?;
    let data = option(cx, init, "data")?;
    let Some(b) = cx.vm.as_bytes_view(data) else {
        return Err(cx.vm.type_error("Expected audio data"));
    };
    if !rate.is_finite()
        || rate <= 0.
        || frames == 0
        || channels == 0
        || frames.checked_mul(channels).and_then(|n| n.checked_mul(format.kind.bytes())) != Some(b.len())
    {
        return Err(cx.vm.type_error("Invalid audio dimensions or data size"));
    }
    let a = Audio { format, rate: f64::from(rate), frames, channels, timestamp, bytes: Arc::new(b.to_vec()) };
    with_host(cx, |vm, h| Ok(wrap(vm, h, proto, Entry::Media(Media::Audio(a)), vec![])))
}

fn video_new(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "VideoFrame")?;
    let (src, init) = (arg(args, 0), arg(args, 1));
    let copied = with_host(cx, |vm, h| {
        Ok(matches!(
            resource_id(vm, h, src).and_then(|id| h.sub.codecs.entries.get(&id)),
            Some(Entry::Media(Media::Video(_) | Media::Closed("VideoFrame", ..)))
        ))
    })?;
    let mut frame = if cx.vm.as_bytes_view(src).is_some() {
        let fmt = Pixel::parse(&string(cx, init, "format")?).ok_or_else(|| cx.vm.type_error("Unknown pixel format"))?;
        let w = uint(cx, init, "codedWidth", None)?;
        let h = uint(cx, init, "codedHeight", None)?;
        if w == 0 || h == 0 {
            return Err(cx.vm.type_error("Empty frame"));
        }
        let full = Rect::full(w, h);
        let l = option(cx, init, "layout")?;
        cx.root(l);
        let (planes, len) = layout(cx, fmt, full, l)?;
        let bytes = cx
            .vm
            .as_bytes_view(src)
            .and_then(|b| b.get(..len))
            .map(<[u8]>::to_vec)
            .ok_or_else(|| cx.vm.type_error("Frame buffer is too small"))?;
        Frame { format: fmt, w, h, visible: full, display: (w, h), timestamp: 0., duration: None, planes, bytes: Arc::new(bytes), wide: None, #[cfg(feature = "rtc")] surface: None }
    } else if copied {
        let Media::Video(f) = active(cx, src, "VideoFrame")? else { unreachable!() };
        f
    } else {
        let (f, clean) = bitmap_source(cx, src)?;
        if !clean {
            return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SecurityError", "The image source is not origin-clean")));
        }
        f
    };
    frame.timestamp = time(cx, init, "timestamp", copied.then_some(frame.timestamp))?;
    frame.duration = duration(cx, init, frame.duration)?;
    let r = option(cx, init, "visibleRect")?;
    let prev = frame.visible;
    frame.visible = Rect::read(cx, r, prev, frame.w, frame.h, frame.format)?;
    let dims = dimensions(cx, init, "displayWidth", "displayHeight")?;
    if let Some(size) = dims {
        frame.display = size;
    } else if !r.is_undefined() {
        frame.display = (
            ((frame.visible.w as f64 / prev.w as f64 * frame.display.0 as f64).round() as usize).max(1),
            ((frame.visible.h as f64 / prev.h as f64 * frame.display.1 as f64).round() as usize).max(1),
        );
    }
    with_host(cx, |vm, h| Ok(wrap(vm, h, proto, Entry::Media(Media::Video(frame)), vec![])))
}

fn audio_copy(cx: &mut JsContext, t: JsValue, opts: JsValue, dest: Option<JsValue>) -> JsResult<JsValue> {
    let Media::Audio(a) = active(cx, t, "AudioData")? else { unreachable!() };
    let fmt = option(cx, opts, "format")?;
    let fmt = if fmt.is_undefined() {
        a.format
    } else {
        AudioFormat::parse(&cx.to_string(fmt)?).ok_or_else(|| cx.vm.type_error("Invalid audio format"))?
    };
    let plane = uint(cx, opts, "planeIndex", None)?;
    let first = uint(cx, opts, "frameOffset", Some(0))?;
    let count = uint(cx, opts, "frameCount", Some(a.frames.saturating_sub(first)))?;
    if first >= a.frames || count > a.frames - first || plane >= if fmt.planar { a.channels } else { 1 } {
        return Err(cx.vm.range_error("Audio copy range is out of bounds"));
    }
    let channels = if fmt.planar { 1 } else { a.channels };
    let len = count
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(fmt.kind.bytes()))
        .ok_or_else(|| cx.vm.range_error("Audio allocation overflow"))?;
    if let Some(d) = dest {
        if cx.vm.as_bytes_view(d).is_some_and(|b| b.len() < len) {
            return Err(cx.vm.range_error("Short audio destination"));
        }
        let r = dest_range(cx, d, len)?;
        a.copy(fmt, plane, first, count, dest_bytes(cx.vm, r, len));
        Ok(JsValue::UNDEFINED)
    } else {
        Ok(JsValue::number(len as f64))
    }
}
fn video_copy(cx: &mut JsContext, t: JsValue, opts: JsValue, dest: Option<JsValue>) -> JsResult<JsValue> {
    let Media::Video(f) = active(cx, t, "VideoFrame")? else { unreachable!() };
    let fmt = option(cx, opts, "format")?;
    let fmt = if fmt.is_undefined() {
        f.format
    } else {
        Pixel::parse(&cx.to_string(fmt)?).ok_or_else(|| cx.vm.type_error("Unknown pixel format"))?
    };
    if fmt != f.format && !fmt.rgb() {
        return error(cx, "NotSupportedError", "Only RGB conversion is supported");
    }
    let r = option(cx, opts, "rect")?;
    let r = Rect::read(cx, r, f.visible, f.w, f.h, f.format)?;
    let l = option(cx, opts, "layout")?;
    cx.root(l);
    let (planes, len) = layout(cx, fmt, r, l)?;
    let Some(dest) = dest else { return Ok(JsValue::number(len as f64)); };
    let copy = FrameCopy { frame: f, rect: r, fmt, planes, len };
    if !copy.frame.needs_readback() { return copy.finish(cx, dest); }

    // GPU readback can wait on a fence. Keep the picture pinned on the
    // serial worker and validate the JS view again after returning.
    dest_range(cx, dest, len)?;
    let cap = Capability::new(cx)?;
    submit(cx, dest, Notice::Readback(cap), move || {
        copy.frame.pixels()?;
        Ok(Output::Readback(copy))
    })?;
    Ok(cap.value())
}

pub(super) struct FrameCopy {
    frame: Frame,
    rect: Rect,
    fmt: Pixel,
    planes: Vec<Plane>,
    len: usize,
}

impl FrameCopy {
    pub(super) fn finish(self, cx: &mut JsContext, dest: JsValue) -> JsResult<JsValue> {
        let range = dest_range(cx, dest, self.len)?;
        let Ok(bytes) = self.frame.pixels() else { return error(cx, "OperationError", "VideoFrame readback failed") };
        self.frame.copy(bytes, self.rect, self.fmt, &self.planes, dest_bytes(cx.vm, range, self.len));
        let mut out = Vec::new();
        for p in self.planes {
            let o = cx.vm.new_object();
            field(cx.vm, o, "offset", JsValue::number(p.offset as f64));
            field(cx.vm, o, "stride", JsValue::number(p.stride as f64));
            out.push(cx.root(JsValue::from_obj(o)));
        }
        Ok(JsValue::from_obj(cx.vm.new_array(out)))
    }
}

pub(super) use makepad_web_types::g711::{alaw, ulaw};
pub(super) fn expand(byte: u8, a_law: bool) -> i16 {
    use makepad_web_types::g711::{from_alaw, from_ulaw};
    if a_law { from_alaw(byte) } else { from_ulaw(byte) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "rtc")]
    #[test]
    fn surface_clones_retain_one_lease_and_share_one_readback() {
        use makepad_web_rtc::video::{stream_decoder::PictureStore, DecodedPicture, VideoFileError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Picture(AtomicUsize);
        impl PictureStore for Picture {
            fn read_rgb8(&self) -> Result<Vec<u8>, VideoFileError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(vec![7, 9, 13])
            }
        }
        let store = Arc::new(Picture(AtomicUsize::new(0)));
        let weak = Arc::downgrade(&store);
        let frame = Frame::surface(1, 1, DecodedPicture::new(1, false, store), 0., None);
        let copy = frame.clone();
        assert_eq!(weak.strong_count(), 1);
        assert!(copy.needs_readback());
        assert_eq!(weak.upgrade().unwrap().0.load(Ordering::Relaxed), 0);
        assert_eq!(frame.visible_rgba(4).unwrap(), [7, 9, 13, 255]);
        drop(frame);
        assert_eq!(copy.visible_rgba(4).unwrap(), [7, 9, 13, 255]);
        assert_eq!(weak.upgrade().unwrap().0.load(Ordering::Relaxed), 1);
        drop(copy);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn webcodecs_bitmap_storage() {
        let bytes = Arc::new(vec![7, 9, 13, 255]);
        let frame = Frame::rgba(1, 1, bytes.clone(), 0., None);
        let (same, _) = transform_rgba(frame, BitmapOptions::default(), false, 4).unwrap();
        assert!(Arc::ptr_eq(&bytes, &same.bytes), "default options share the source allocation");
        let options = BitmapOptions { crop: Some((-1_000_000_000, 0, 2_000_000_001, 1)), resize_width: Some(1), ..Default::default() };
        let (sample, _) = transform_rgba(same, options, false, 4).unwrap();
        assert_eq!(sample.bytes, bytes, "a large logical crop fits in the final pixel's budget");
    }

    #[test]
    fn webcodecs_bitmap_options() {
        use crate::{PageSession, RuntimeConfig, RuntimeEvent};
        use makepad_web_net::MockTransport;
        use makepad_web_types::{FixedTextMeasurer, MockGpuBackend, PageCommand, PageEvent, Size, WebGpuPolicy};
        use std::{sync::mpsc, time::{Duration, Instant}};

        let (wake, ready) = mpsc::channel();
        let config = RuntimeConfig { web_gpu_policy: WebGpuPolicy::AllowAll, gpu_backend: Some(Arc::new(MockGpuBackend::new())),
            wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..Default::default() };
        let mut page = PageSession::with_transport(Size::new(32., 32.), config, MockTransport::default());
        let png = crate::gpu_bridge::encode_png(1, 2, &[8, 16, 32, 255, 200, 100, 50, 128]);
        let html = r#"<!doctype html><script>
        window.result = 'pending';
        (async () => {
            const check = (v, name) => { if (!v) throw Error(name); };
            const pixels = async bitmap => {
                const frame = new VideoFrame(bitmap, {timestamp:0});
                const bytes = new Uint8Array(bitmap.width * bitmap.height * 4);
                await frame.copyTo(bytes); frame.close(); return bytes;
            };
            const data = new ImageData(new Uint8ClampedArray([8,16,32,255, 200,100,50,128, 12,24,36,255, 1,2,3,0]), 2, 2);
            const column = await createImageBitmap(data, 1, 0, 1, 2);
            check(column.width === 1 && column.height === 2, 'crop dimensions');
            check((await pixels(column)).join() === '200,100,50,128,1,2,3,0', 'right column pixels');
            const flipped = await pixels(await createImageBitmap(data, {imageOrientation:'flipY'}));
            check(flipped.join() === '12,24,36,255,1,2,3,0,8,16,32,255,200,100,50,128', 'flip both rows');
            const padded = await createImageBitmap(data, 1, 1, -2, -1);
            check((await pixels(padded)).join() === '0,0,0,0,8,16,32,255', 'negative crop and transparent padding');
            const pm = await createImageBitmap(column, {premultiplyAlpha:'premultiply'});
            const expected = '100,50,25,128,0,0,0,0';
            check((await pixels(pm)).join() === expected, 'premultiply rounding');
            for (const mode of ['premultiply', 'default']) {
                const again = await createImageBitmap(pm, {premultiplyAlpha:mode});
                check((await pixels(again)).join() === expected, mode + ' preserves premultiplied bytes');
            }
            const straight = await createImageBitmap(pm, {premultiplyAlpha:'none'});
            check((await pixels(straight)).join() === '199,100,50,128,0,0,0,0', 'unpremultiply including zero alpha');
            const scaled = await createImageBitmap(data, {resizeWidth:4, resizeQuality:'pixelated'});
            check(scaled.width === 4 && scaled.height === 4, 'proportional resize dimensions');
            const block = await pixels(scaled);
            for (let y=0; y<4; y++) for (let x=0; x<4; x++) for (let c=0; c<4; c++)
                check(block[(4*y+x)*4+c] === data.data[((y>>1)*2+(x>>1))*4+c], 'nearest pixel at ' + [x,y,c]);
            const blend = await createImageBitmap(column, {resizeHeight:3, resizeWidth:1});
            check((await pixels(blend)).slice(4,8).join() === '101,51,27,64', 'bilinear center sample');
            for (const [args, name] of [[[0,0,0,1],'RangeError'], [[{imageOrientation:'bogus'}],'TypeError'],
                [[{resizeWidth:0}],'InvalidStateError'], [[{resizeHeight:Infinity}],'TypeError'], [[false],'TypeError']]) {
                const promise = createImageBitmap(data, ...args);
                check(promise instanceof Promise, 'returned a promise for ' + name);
                check(await promise.then(() => '', e => e.name) === name, 'rejection for ' + JSON.stringify(args));
            }
            const reason = {};
            const thrown = createImageBitmap(data, {get resizeWidth() { throw reason; }});
            check(await thrown.then(() => false, e => e === reason), 'preserve getter exception');
            if (HAS_WEBGL) {
                const canvas = new OffscreenCanvas(2, 1);
                check(canvas.getContext('webgl'), 'offscreen WebGL context');
                const bitmap = canvas.transferToImageBitmap();
                check(bitmap.width === 2 && bitmap.height === 1, 'WebGL transfer dimensions');
            }
            const blob = new Blob([new Uint8Array(PNG_BYTES)]);
            const decoded = await createImageBitmap(blob, {imageOrientation:'flipY', premultiplyAlpha:'none'});
            check((await pixels(decoded)).join() === '200,100,50,128,8,16,32,255', 'Blob flip and straight alpha');
        })().then(() => window.result = 'ok', e => window.result = String(e));
        </script>"#.replace("PNG_BYTES", &format!("{png:?}")).replace("HAS_WEBGL", if cfg!(feature="webgl") { "true" } else { "false" });
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            page.poll(&mut FixedTextMeasurer);
            let events = page.handle_command(PageCommand::EvalJs { id: 1, source: "window.result".into() }, &mut FixedTextMeasurer);
            let result = events.into_iter().find_map(|e| match e {
                RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
                _ => None,
            }).expect("bitmap test result");
            if result != "pending" {
                assert_eq!(result, "ok", "createImageBitmap script");
                break;
            }
            ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("bitmap worker completion");
        }
    }

    #[test]
    fn webcodecs_g711_codewords() {
        for (byte, pcm) in [(0xff, 0), (0x7f, 0), (0x80, 32124), (0, -32124)] {
            assert_eq!(expand(byte, false), pcm);
            if byte != 0x7f {
                assert_eq!(ulaw(pcm), byte);
            }
        }
        for (byte, pcm) in [(0xd5, 8), (0x55, -8), (0xaa, 32256), (0x2a, -32256)] {
            assert_eq!(expand(byte, true), pcm);
            assert_eq!(alaw(pcm), byte);
        }
    }
}

pub(super) fn resize(bytes: Vec<u8>, sw: usize, sh: usize, w: usize, h: usize) -> Result<Vec<u8>, String> {
    if (sw, sh) == (w, h) {
        return Ok(bytes);
    }
    let px = makepad_image_decode::Limits::DEFAULT.checked_pixel_count(w, h).map_err(|e| e.to_string())?;
    let mut out = vec![0; px * 4];
    for y in 0..h {
        let row = (y * sh / h) * sw;
        for x in 0..w {
            let from = (row + x * sw / w) * 4;
            let to = (y * w + x) * 4;
            out[to..to + 4].copy_from_slice(&bytes[from..from + 4]);
        }
    }
    Ok(out)
}

pub(super) fn packet(video: bool, timestamp: f64, duration: Option<f64>, bytes: Vec<u8>) -> Media {
    Media::Chunk(Chunk { video, key: true, timestamp, duration, bytes: Arc::new(bytes) })
}
