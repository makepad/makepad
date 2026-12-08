//! ImageDecoder uses the workspace image decoder's fully composited RGBA frames.
#![forbid(unsafe_code)]

use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto};
use crate::transform_stream_js::{bound, promise, then};
use crate::webcodecs_js::*;
use crate::webcodecs_media::{output, resize, Frame, Media};
use makepad_js::{error::JsResult, vm::Vm, GcTracer, JsContext, JsException, JsValue, ObjId, PropFlags};
use std::sync::Arc;

pub(super) struct Picture {
    frames: Vec<Frame>,
    repeat: f64,
}

pub(super) struct Image {
    mime: String,
    size: Option<(usize, usize)>,
    complete: bool,
    closed: bool,
    selected: bool,
    reader: Option<JsValue>,
    input: Vec<u8>,
    completed: Capability,
    ready: Capability,
    tracks: Option<ObjId>,
    track: Option<ObjId>,
    picture: Option<Picture>,
    requests: Vec<(usize, Capability)>,
}
impl Image {
    pub fn trace(&self, tr: &mut GcTracer) {
        if let Some(r) = self.reader {
            tr.mark_value(r);
        }
        self.completed.trace(tr);
        self.ready.trace(tr);
        for id in [self.tracks, self.track].into_iter().flatten() {
            tr.mark_obj(id);
        }
        for (_, cap) in &self.requests {
            cap.trace(tr);
        }
    }
}
fn with_image<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Image) -> R) -> JsResult<R> {
    with_host(cx, |vm, h| {
        let id = resource_id(vm, h, t);
        match id.and_then(|id| h.sub.codecs.entries.get_mut(&id)) {
            Some(Entry::Image(i)) => Ok(f(i)),
            _ => Err(vm.type_error("Expected ImageDecoder")),
        }
    })
}
fn owner(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if resource_id(vm, h, t).is_some_and(|id| matches!(h.sub.codecs.entries.get(&id), Some(Entry::ImageLink))) {
            return Ok(internal(vm, t, 0));
        }
        Err(vm.type_error("Expected an image track or track list"))
    })
}
fn format(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        _ => return None,
    })
}

pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    let p = define_interface(vm, h, "ImageDecoder", "", new_image);
    let ctor = own(vm, p, "constructor").as_obj().unwrap();
    method(vm, ctor, "isTypeSupported", 1, |cx, _, a| {
        let r = cx.to_string(arg(a, 0)).map(|s| JsValue::from_bool(format(&s.to_ascii_lowercase()).is_some()));
        promise(cx, r)
    });
    accessor(
        vm,
        p,
        "type",
        Some(|cx, t, _| {
            let s = with_image(cx, t, |i| i.mime.clone())?;
            Ok(cx.vm.new_string(&s))
        }),
        None,
    );
    accessor(vm, p, "complete", Some(|cx, t, _| with_image(cx, t, |i| JsValue::from_bool(i.complete))), None);
    accessor(vm, p, "completed", Some(|cx, t, _| with_image(cx, t, |i| JsValue::from_obj(i.completed.promise()))), None);
    accessor(vm, p, "tracks", Some(|cx, t, _| with_image(cx, t, |i| JsValue::from_obj(i.tracks.unwrap()))), None);
    method(vm, p, "decode", 0, decode);
    method(vm, p, "reset", 0, |cx, t, _| reset(cx, t, false));
    method(vm, p, "close", 0, |cx, t, _| reset(cx, t, true));

    let list = define_interface(vm, h, "ImageTrackList", "", illegal);
    accessor(
        vm,
        list,
        "ready",
        Some(|cx, t, _| {
            let v = owner(cx, t)?;
            with_image(cx, v, |i| JsValue::from_obj(i.ready.promise()))
        }),
        None,
    );
    accessor(
        vm,
        list,
        "length",
        Some(|cx, t, _| {
            let v = owner(cx, t)?;
            with_image(cx, v, |i| JsValue::from_i32(i.picture.is_some() as i32))
        }),
        None,
    );
    accessor(
        vm,
        list,
        "selectedIndex",
        Some(|cx, t, _| {
            let v = owner(cx, t)?;
            with_image(cx, v, |i| JsValue::from_i32(if i.selected { 0 } else { -1 }))
        }),
        None,
    );
    accessor(
        vm,
        list,
        "selectedTrack",
        Some(|cx, t, _| {
            let v = owner(cx, t)?;
            with_image(cx, v, |i| if i.selected { JsValue::from_obj(i.track.unwrap()) } else { JsValue::NULL })
        }),
        None,
    );
    let tr = define_interface(vm, h, "ImageTrack", "", illegal);
    accessor(
        vm,
        tr,
        "selected",
        Some(|cx, t, _| {
            let v = owner(cx, t)?;
            with_image(cx, v, |i| JsValue::from_bool(i.selected))
        }),
        Some(|cx, t, a| {
            let v = owner(cx, t)?;
            let selected = cx.vm.truthy(arg(a, 0));
            with_image(cx, v, |i| i.selected = selected && !i.closed)?;
            if !selected {
                reset(cx, v, false)?;
            }
            Ok(JsValue::UNDEFINED)
        }),
    );
}
fn new_image(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "ImageDecoder")?;
    let init = init_dict(cx, args)?;
    let mime = string(cx, init, "type")?.to_ascii_lowercase();
    let size = dimensions(cx, init, "desiredWidth", "desiredHeight")?;
    // The workspace exposes one intrinsic track for these containers.
    let _prefer_animation = option(cx, init, "preferAnimation")?;
    let color = option(cx, init, "colorSpaceConversion")?;
    if !color.is_undefined() && !matches!(&*cx.to_string(color)?, "default" | "none") {
        return Err(cx.vm.type_error("Unknown colorSpaceConversion"));
    }
    let data = option(cx, init, "data")?;
    cx.root(data);
    let stream = with_host(cx, |vm, h| Ok(h.try_id(vm, data, HostClass::ReadableStream).is_some()))?;
    let reader = if stream {
        if with_host(cx, |vm, h| Ok(crate::streams_js::is_locked_or_disturbed(vm, h, data.as_obj().unwrap())))? {
            return Err(cx.vm.type_error("Image stream is locked or disturbed"));
        }
        let r = stream_method(cx, 0, data, &[])?;
        Some(cx.root(r))
    } else {
        None
    };
    let bytes = if stream {
        None
    } else {
        let Some(b) = cx.vm.as_bytes_view(data).filter(|b| !b.is_empty()) else {
            return Err(cx.vm.type_error("Expected nonempty image data"));
        };
        Some(b.to_vec())
    };
    let ready = Capability::new(cx)?;
    let completed = Capability::new(cx)?;
    let state = Image {
        reader,
        input: Vec::new(),
        mime,
        size,
        closed: false,
        complete: !stream,
        selected: false,
        completed,
        ready,
        track: None,
        tracks: None,
        picture: None,
        requests: vec![],
    };
    let obj = with_host(cx, |vm, h| {
        let v = wrap(vm, h, proto, Entry::Image(state), vec![]);
        vm.temp_roots.push(v);
        let list = wrap(vm, h, h.protos["ImageTrackList"], Entry::ImageLink, vec![v]);
        vm.temp_roots.pop();
        let id = resource_id(vm, h, v).unwrap();
        if let Entry::Image(i) = h.sub.codecs.entries.get_mut(&id).unwrap() {
            i.tracks = list.as_obj();
        }
        Ok(v)
    })?;
    cx.root(obj);
    if let Some(b) = bytes {
        completed.settle(cx, Ok(JsValue::UNDEFINED))?;
        load(cx, obj, b)?;
    } else if let Some(r) = reader {
        read_chunk(cx, obj, r)?;
    }
    Ok(obj)
}
fn stream_method(cx: &mut JsContext, index: usize, target: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let f = with_host(cx, |_, h| Ok(h.sub.codecs.reader_methods.unwrap()[index]))?;
    cx.call(JsValue::from_obj(f), target, args)
}
fn read_chunk(cx: &mut JsContext, t: JsValue, reader: JsValue) -> JsResult<()> {
    let result = stream_method(cx, 1, reader, &[])?;
    cx.root(result);
    let ok = bound(cx, stream_ready, &[t]);
    let err = bound(cx, stream_error, &[t]);
    then(cx, result, ok, err)?;
    Ok(())
}
fn stream_ready(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let t = arg(a, 0);
    let Some(reader) = with_image(cx, t, |i| i.reader)? else {
        return Ok(JsValue::UNDEFINED);
    };
    let result = arg(a, 1).as_obj().unwrap();
    if own(cx.vm, result, "done") == JsValue::TRUE {
        let (cap, bytes) = with_image(cx, t, |i| {
            i.complete = true;
            i.reader = None;
            (i.completed, std::mem::take(&mut i.input))
        })?;
        stream_method(cx, 3, reader, &[])?;
        cap.settle(cx, Ok(JsValue::UNDEFINED))?;
        load(cx, t, bytes)?;
    } else {
        let v = own(cx.vm, result, "value");
        let ok = with_host(cx, |vm, h| {
            let id = resource_id(vm, h, t).unwrap();
            let Entry::Image(i) = h.sub.codecs.entries.get_mut(&id).unwrap() else { unreachable!() };
            use makepad_js::{object::TypedArrayKind, ObjectKind};
            if !matches!(
                v.as_obj().map(|o| &vm.heap.obj(o).kind),
                Some(ObjectKind::TypedArray { kind: TypedArrayKind::Uint8, .. })
            ) {
                return Ok(false);
            }
            let Some(b) = vm.as_bytes_view(v) else {
                return Ok(false);
            };
            if i.input.len().saturating_add(b.len()) > vm.budget.max_heap_bytes {
                return Ok(false);
            }
            i.input.extend_from_slice(b);
            Ok(true)
        })?;
        if ok {
            read_chunk(cx, t, reader)?;
        } else {
            let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "DataError", "Invalid image stream chunk or byte length")))?;
            fail(cx, t, e)?;
        }
    }
    Ok(JsValue::UNDEFINED)
}
fn stream_error(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let t = arg(a, 0);
    if !with_image(cx, t, |i| i.closed)? {
        let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "NotReadableError", "Image stream failed")))?;
        fail(cx, t, e)?;
    }
    Ok(JsValue::UNDEFINED)
}
fn load(cx: &mut JsContext, t: JsValue, bytes: Vec<u8>) -> JsResult<()> {
    let (mime, size) = with_image(cx, t, |i| (i.mime.clone(), i.size))?;
    let limit = cx.vm.budget.max_heap_bytes;
    submit(cx, t, Notice::Image, move || {
        let fmt = format(&mime).ok_or("Unsupported image type")?;
        if makepad_image_decode::detect_image_format(&bytes) != Some(fmt) {
            return Err("Image does not match the declared type".into());
        }
        let limits = makepad_image_decode::Limits { max_decoded_bytes: limit, ..makepad_image_decode::Limits::DEFAULT };
        let pic = makepad_image_decode::decode_with(std::path::Path::new(""), &bytes, &limits).map_err(|e| e.to_string())?;
        let (w, h) = size.unwrap_or((pic.width, pic.height));
        let px = limits.checked_pixel_count(w, h).map_err(|e| e.to_string())?;
        if pic.frames.len() > limit / 4 / px {
            return Err("Animation exceeds the decoded byte limit".into());
        }
        let mut frames = Vec::with_capacity(pic.frames.len());
        let mut ts = 0.;
        for (index, data) in pic.frames.into_iter().enumerate() {
            let duration = pic.delays.get(index).map(|d| (d * 1e6).round());
            let pixels = resize(data, pic.width, pic.height, w, h)?;
            frames.push(Frame::rgba(w, h, Arc::new(pixels), ts, duration));
            ts += duration.unwrap_or(0.);
        }
        Ok(Output::Picture(Picture { repeat: repetitions(fmt, &bytes).unwrap_or(0.), frames }))
    })
}
// The decoder returns composited frames and delays. Loop metadata remains in the container.
fn repetitions(format: &str, data: &[u8]) -> Option<f64> {
    fn plays(n: u32) -> f64 {
        if n == 0 {
            f64::INFINITY
        } else {
            f64::from(n - 1)
        }
    }
    match format {
        "gif" => {
            let mut at = 13;
            let palette = *data.get(10)?;
            if palette & 128 != 0 {
                at += 3 * (2usize << (palette & 7));
            }
            loop {
                match *data.get(at)? {
                    0x21 => {
                        let kind = *data.get(at + 1)?;
                        at += 2;
                        if kind == 0xff
                            && data.get(at..at + 12).is_some_and(|s| s == b"\x0bNETSCAPE2.0" || s == b"\x0bANIMEXTS1.0")
                        {
                            let ext = data.get(at + 12..at + 16)?;
                            if ext[..2] == [3, 1] {
                                let n = u16::from_le_bytes([ext[2], ext[3]]);
                                return Some(if n == 0 { f64::INFINITY } else { n as f64 });
                            }
                        }
                    }
                    0x2c => {
                        let flags = *data.get(at + 9)?;
                        at += 10;
                        if flags & 128 != 0 {
                            at += 3 * (2usize << (flags & 7));
                        }
                        at += 1;
                    }
                    _ => return None,
                }
                loop {
                    let len = usize::from(*data.get(at)?);
                    at += 1;
                    if len == 0 {
                        break;
                    }
                    at = at.checked_add(len)?;
                }
            }
        }
        "webp" => {
            let mut at = 12;
            while let Some(header) = data.get(at..at + 8) {
                let len = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
                if &header[..4] == b"ANIM" && len >= 6 {
                    return Some(plays(u16::from_le_bytes(data.get(at + 12..at + 14)?.try_into().ok()?) as u32));
                }
                at = at.checked_add(8 + len + (len % 2))?;
            }
            None
        }
        "png" => {
            let mut at = 8;
            while let Some(header) = data.get(at..at + 8) {
                let len = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
                if &header[4..8] == b"acTL" && len == 8 {
                    return Some(plays(u32::from_be_bytes(data.get(at + 12..at + 16)?.try_into().ok()?)));
                }
                at = at.checked_add(12 + len)?;
            }
            None
        }
        _ => None,
    }
}
fn fail(cx: &mut JsContext, t: JsValue, e: JsException) -> JsResult<()> {
    let caps = with_image(cx, t, |i| {
        i.closed = true;
        i.mime.clear();
        i.selected = false;
        i.picture = None;
        let mut caps = vec![i.ready, i.completed];
        caps.extend(i.requests.drain(..).map(|(_, c)| c));
        caps
    })?;
    reject_all(cx, caps, e)?;
    release_stream(cx, t)
}
fn release_stream(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    let reader = with_image(cx, t, |i| {
        i.input = Vec::new();
        i.reader.take()
    })?;
    if let Some(r) = reader {
        cx.root(r);
        let done = stream_method(cx, 2, r, &[])?;
        let noop = bound(cx, |_, _, _| Ok(JsValue::UNDEFINED), &[]);
        then(cx, done, JsValue::UNDEFINED, noop)?;
        stream_method(cx, 3, r, &[])?;
    }
    Ok(())
}
pub(super) fn completed(cx: &mut JsContext, t: JsValue, result: ResultData) -> JsResult<()> {
    let pic = match result {
        Ok(Output::Picture(p)) => p,
        Ok(_) => unreachable!(),
        Err(msg) => {
            let name = if with_image(cx, t, |i| format(&i.mime).is_none())? { "NotSupportedError" } else { "EncodingError" };
            let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, &msg)))?;
            return fail(cx, t, e);
        }
    };
    let ready = with_host(cx, |vm, h| {
        let id = resource_id(vm, h, t).unwrap();
        let tr = wrap(vm, h, h.protos["ImageTrack"], Entry::ImageLink, vec![t]);
        let track = tr.as_obj().unwrap();
        let Entry::Image(i) = h.sub.codecs.entries.get_mut(&id).unwrap() else { unreachable!() };
        i.track = Some(track);
        i.selected = true;
        let name = vm.new_string("Image");
        for (key, v) in [
            ("id", JsValue::from_i32(0)),
            ("displayName", name),
            ("animated", JsValue::from_bool(pic.frames.len() > 1)),
            ("frameCount", JsValue::number(pic.frames.len() as f64)),
            ("repetitionCount", JsValue::number(pic.repeat)),
        ] {
            let k = vm.atoms.intern(key);
            vm.define_value(track, k, v, PropFlags(PropFlags::ENUMERABLE));
        }
        let k = vm.atoms.intern("0");
        vm.define_value(i.tracks.unwrap(), k, tr, PropFlags(PropFlags::CONFIGURABLE | PropFlags::ENUMERABLE));
        vm.heap.note_alloc(pic.frames.iter().map(Frame::new_bytes).sum());
        i.picture = Some(pic);
        Ok(i.ready)
    })?;
    ready.settle(cx, Ok(JsValue::UNDEFINED))?;
    deliver(cx, t)
}
fn decode(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    // All frames supplied by the workspace decoder are fully composited.
    let idx = match option(cx, arg(a, 0), "completeFramesOnly").and_then(|_| uint(cx, arg(a, 0), "frameIndex", Some(0))) {
        Ok(n) => n,
        Err(e) => return cap.settle(cx, Err(e)),
    };
    let (closed, unselected, queue) = with_image(cx, t, |i| {
        let unselected = i.picture.is_some() && !i.selected;
        let queue = i.picture.is_some() && i.requests.is_empty();
        if !i.closed && !unselected {
            i.requests.push((idx, cap));
        }
        (i.closed, unselected, queue)
    })?;
    if closed || unselected {
        let e = error(cx, "InvalidStateError", "Image decoder is closed or no track selected");
        return cap.settle(cx, e);
    }
    if queue {
        let f = bound(
            cx,
            |cx, _, a| {
                deliver(cx, arg(a, 0))?;
                Ok(JsValue::UNDEFINED)
            },
            &[t],
        );
        let q = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().queue_microtask))?;
        cx.call(JsValue::from_obj(q), JsValue::UNDEFINED, &[f])?;
    }
    Ok(JsValue::from_obj(cap.promise()))
}
fn deliver(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    let requests = with_image(cx, t, |i| std::mem::take(&mut i.requests))?;
    for (_, cap) in &requests {
        cap.root(cx);
    }
    for (idx, cap) in requests {
        let frame = with_image(cx, t, |i| i.picture.as_ref().and_then(|p| p.frames.get(idx)).cloned())?;
        let result = if let Some(f) = frame {
            with_host(cx, |vm, h| {
                let image = output(vm, h, Media::Video(f));
                let o = vm.new_object();
                field(vm, o, "image", image);
                field(vm, o, "complete", JsValue::TRUE);
                Ok(JsValue::from_obj(o))
            })
        } else {
            Err(cx.vm.range_error("Image frame index out of bounds"))
        };
        cap.settle(cx, result)?;
    }
    Ok(())
}
fn reset(cx: &mut JsContext, t: JsValue, close: bool) -> JsResult<JsValue> {
    let mut caps = with_image(cx, t, |i| std::mem::take(&mut i.requests).into_iter().map(|(_, c)| c).collect::<Vec<_>>())?;
    if close {
        cancel(cx, t)?;
        let list = with_image(cx, t, |i| {
            i.closed = true;
            i.mime.clear();
            i.selected = false;
            i.picture = None;
            i.track = None;
            caps.extend([i.completed, i.ready]);
            i.tracks.unwrap()
        })?;
        let k = cx.vm.atoms.intern("0");
        cx.vm.delete_own(list, k);
    }
    let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "AbortError", "Image decode was reset")))?;
    reject_all(cx, caps, e)?;
    if close {
        release_stream(cx, t)?;
    }
    Ok(JsValue::UNDEFINED)
}
