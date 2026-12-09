//! WebCodecs immutable media resources. Clones and queued codec inputs share the
//! allocation. Closing a wrapper drops its reference independently of its siblings.
#![forbid(unsafe_code)]

use crate::js_host::{accessor, arg, field, method, with_host, WebHost};
use crate::messaging_js::{define_interface, new_proto};
use crate::transform_stream_js::promise;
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

#[derive(Clone)]
pub(super) struct Frame {
    format: Pixel,
    w: usize,
    h: usize,
    pub visible: Rect,
    display: (usize, usize),
    pub timestamp: f64,
    pub duration: Option<f64>,
    planes: Vec<Plane>,
    bytes: Arc<Vec<u8>>,
}
impl Frame {
    pub(super) fn new_bytes(&self) -> usize {
        unique_bytes(&self.bytes)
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
        }
    }
    fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        let at = |i: usize, x, y| self.planes[i].offset + self.planes[i].stride * y + x;
        let a = at(0, if self.format.rgb() { x * 4 } else { x }, y);
        if self.format.rgb() {
            let mut px: [u8; 4] = self.bytes[a..a + 4].try_into().unwrap();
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
        let (c, d, e) = (self.bytes[a] as i32 - 16, self.bytes[u] as i32 - 128, self.bytes[v] as i32 - 128);
        let rgb = |n: i32| ((298 * c + n + 128) >> 8).clamp(0, 255) as u8;
        [rgb(409 * e), rgb(-100 * d - 208 * e), rgb(516 * d), 255]
    }
    fn copy(&self, r: Rect, fmt: Pixel, planes: &[Plane], dst: &mut [u8]) {
        if self.format != fmt {
            for y in 0..r.h {
                let row = planes[0].offset + y * planes[0].stride;
                for x in 0..r.w {
                    let mut p = self.pixel(r.x + x, r.y + y);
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
                    dst[b..b + width].copy_from_slice(&self.bytes[a..a + width]);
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
        self.copy(self.visible, Pixel::Rgba, &[Plane { offset: 0, stride: self.visible.w * 4, end: len }], &mut bytes);
        Ok(bytes)
    }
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
pub(super) fn output(vm: &mut Vm, h: &mut WebHost, m: Media) -> JsValue {
    wrap(vm, h, h.protos[m.name()], Entry::Media(m), vec![])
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
        promise(cx, r)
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
    with_host(cx, |vm, h| {
        let id = resource_id(vm, h, t);
        match id.and_then(|id| h.sub.codecs.entries.get_mut(&id)) {
            Some(Entry::Media(m)) if m.name() == name => {
                let duration = if name == "AudioData" { Some(0.) } else { m.duration() };
                *m = Media::Closed(name, m.timestamp(), duration);
                Ok(JsValue::UNDEFINED)
            }
            _ => Err(vm.type_error("Illegal invocation")),
        }
    })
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
        Frame { format: fmt, w, h, visible: full, display: (w, h), timestamp: 0., duration: None, planes, bytes: Arc::new(bytes) }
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
    if let Some(d) = dest {
        let range = dest_range(cx, d, len)?;
        f.copy(r, fmt, &planes, dest_bytes(cx.vm, range, len));
        let mut out = Vec::new();
        for p in planes {
            let o = cx.vm.new_object();
            field(cx.vm, o, "offset", JsValue::number(p.offset as f64));
            field(cx.vm, o, "stride", JsValue::number(p.stride as f64));
            out.push(cx.root(JsValue::from_obj(o)));
        }
        Ok(JsValue::from_obj(cx.vm.new_array(out)))
    } else {
        Ok(JsValue::number(len as f64))
    }
}

// ITU-T G.711 segmented logarithmic quantizers, including the alternating A-law inversion.
pub(super) fn ulaw(sample: i16) -> u8 {
    let n = i32::from(sample);
    let v = n.abs().min(32635) + 132;
    let segment = (24 - v.leading_zeros()) as u8;
    let mantissa = ((v >> (segment + 3)) & 15) as u8;
    !(if n < 0 { 0x80 } else { 0 } | segment << 4 | mantissa)
}
pub(super) fn alaw(sample: i16) -> u8 {
    let n = i32::from(sample);
    let v = if n < 0 { -n - 1 } else { n };
    let segment = (24i32 - v.leading_zeros() as i32).max(0) as u8;
    let mantissa = ((v >> (if segment == 0 { 4 } else { segment + 3 })) & 15) as u8;
    (segment << 4 | mantissa) ^ if n < 0 { 0x55 } else { 0xd5 }
}
pub(super) fn expand(byte: u8, a: bool) -> i16 {
    let b = if a { byte ^ 0x55 } else { !byte };
    let seg = (b >> 4) & 7;
    let m = i32::from(b & 15);
    let n = if a {
        match seg {
            0 => m * 16 + 8,
            _ => (m * 16 + 264) << (seg - 1),
        }
    } else {
        ((m * 8 + 132) << seg) - 132
    };
    if (b & 128 != 0) == a {
        n as i16
    } else {
        -n as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
