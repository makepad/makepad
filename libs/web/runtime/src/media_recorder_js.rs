#![forbid(unsafe_code)]
//! Audio-only MediaRecorder. The codec worker owns the encoder and muxer.
//! Reading a track has its own cursor, independent of WebRTC senders and playout.
#[cfg(feature = "rtc")]
pub(crate) use recorder::*;
#[cfg(not(feature = "rtc"))]
pub(crate) fn install(_: &mut makepad_js::vm::Vm, _: &mut crate::js_host::WebHost) {}

#[cfg(feature = "rtc")]
mod recorder {
use crate::blob_js::{alloc_blob, BlobData, BlobRead};
use crate::events_js::event_handlers;
use crate::fetch_js::Capability;
use crate::js_host::{member, accessor, arg, internal, method, own, slot_attributes, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, message_owner, new_proto};
use crate::rtc_js::{fire, text};
use crate::speech_js::with_media;
use crate::transform_stream_js::bound;
use crate::webcodecs_js::{self, Notice, Output};
use crate::window_ai_js::secure_origin;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId};
use makepad_lock_free::UiCell;
use makepad_opus::{Bandwidth, Channels, Encoder, EncoderConfig, FrameSize};
use makepad_web_rtc::{MediaStreamTrack, TrackReadyState};
use makepad_web_types::rtc::CapturedAudioChunk;
use std::sync::Arc;

const WEBM: &str = "audio/webm;codecs=opus";
const OGG: &str = "audio/ogg;codecs=opus";
const OPUS_HEAD: &[u8] = b"OpusHead\x01\x02\x78\0\x80\xbb\0\0\0\0\0";
const STREAM: usize = 1;
const RATE: usize = 2;
const RUN: usize = 3;
const PAUSED: usize = 4;
const FORMAT: usize = 5;
const FRAME: usize = FrameSize::Ms20 as usize;

pub(crate) fn target(vm: &mut Vm, h: &mut WebHost, class: &str, proto: ObjId, mut slots: Vec<JsValue>) -> JsValue {
    let id = h.fresh_id();
    slots.insert(0, JsValue::from_obj(h.proto(vm, class)));
    h.host_event_targets.insert(id, Vec::new());
    if let Some(doc) = message_owner(vm, h).doc { h.events.target_owner_frame.insert(id, doc); }
    h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, slots)
}

pub(crate) fn receiver(cx: &mut JsContext, t: JsValue, class: &str) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
    if internal(vm, t, 0).as_obj() != Some(h.proto(vm, class)) {
        return Err(vm.type_error("Illegal invocation"));
    }
    let doc = message_owner(vm, h).doc;
    if h.events.target_owner_frame.get(&id).copied() != doc || !h.frame_task_live(message_owner(vm, h)) {
        return Err(h.dom_exception(vm, "InvalidStateError", "Inactive document"));
    }
    secure_origin(vm, h)?;
    Ok(id)
}

pub(crate) fn set(vm: &mut Vm, t: JsValue, slot: usize, value: JsValue) {
    vm.host_internal_mut(t.as_obj().unwrap()).unwrap()[slot] = value;
}

// Use a pristine host timer cloned into the calling realm, even if page script
// replaced setTimeout. Each pull waits for the previous worker completion.
pub(crate) fn later(cx: &mut JsContext, ms: i32, cb: NativeCallback, args: &[JsValue]) -> JsResult<()> {
    let callback = bound(cx, cb, args);
    let (timer, window) = with_host(cx, |vm, h| {
        let key = vm.atoms.intern("setTimeout");
        let timer = h.frames.pristine_root_props.iter().find_map(|&(k, slot, _)| match slot {
            SlotValue::Data(f) if k == key => f.as_obj(),
            _ => None,
        }).and_then(|f| vm.clone_native_fn_in_current_realm(f)).ok_or_else(|| vm.type_error("Timer unavailable"))?;
        Ok((JsValue::from_obj(timer), JsValue::from_obj(crate::window_attributes::realm_window(vm, h))))
    })?;
    cx.call(timer, window, &[callback, JsValue::from_i32(ms)])?;
    Ok(())
}

pub(crate) fn submit(cx: &mut JsContext, args: &[JsValue], done: NativeCallback, failed: NativeCallback,
    job: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static) -> JsResult<()> {
    let cap = Capability::new(cx)?;
    let ok = bound(cx, done, args);
    let err = bound(cx, failed, args);
    let then = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).promise_then))?;
    cx.call(JsValue::from_obj(then), cap.value(), &[ok, err])?;
    webcodecs_js::submit(cx, args[0], Notice::BlobRead(cap, BlobRead::ArrayBuffer), move || job().map(Output::Bytes))
}

pub(crate) struct AudioCursor {
    pub track: Arc<MediaStreamTrack>,
    at: u64,
}

impl AudioCursor {
    pub fn from_stream(vm: &mut Vm, h: &mut WebHost, stream: JsValue) -> JsResult<Self> {
        let sid = h.receiver_id(vm, stream, HostClass::EventTargetObj)?;
        let ids = h.sub.rtc.streams.get(&sid).map(|s| &s.tracks);
        #[cfg(feature = "audio")]
        let ids = ids.or_else(|| h.sub.audio.streams.get(&sid).map(|s| &s.tracks));
        let ids = ids.ok_or_else(|| vm.type_error("Expected a MediaStream"))?;
        let [tid] = ids.as_slice() else {
            return Err(h.dom_exception(vm, "NotSupportedError", "Recording requires one audio track"));
        };
        let tid = *tid;
        let track = h.sub.rtc.tracks.get(&tid).map(|t| t.track.clone());
        #[cfg(feature = "audio")]
        let track = track.or_else(|| h.sub.audio.tracks.contains_key(&tid).then(|| crate::rtc_webaudio::engine_track(h, tid)));
        let track = track.filter(|t| t.audio_source().is_some() && t.ready_state() == TrackReadyState::Live)
            .ok_or_else(|| h.dom_exception(vm, "NotSupportedError", "Expected a live audio track"))?;
        Ok(Self { track, at: 0 })
    }

    pub fn read(&mut self) -> Vec<CapturedAudioChunk> {
        let mut chunks = Vec::new();
        if self.track.ready_state() != TrackReadyState::Live { return chunks; }
        if let Some(source) = self.track.audio_source() { source.read_chunks(&mut self.at, &mut chunks); }
        if !self.track.enabled() || self.track.muted() {
            for c in &mut chunks { c.samples.fill(0.); }
        }
        chunks
    }
}

pub(crate) struct Recording {
    source: AudioCursor,
    worker: Arc<UiCell<Option<Box<Mux>>>>,
    slice_ms: Option<f64>,
    last_ms: f64,
    started: f64,
}

// Each emitted chunk is a complete finite WebM segment. Each packet has its
// own cluster, keeping relative timestamps at zero regardless of run length.
fn element(id: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = id.to_be_bytes()[(id.leading_zeros() / 8) as usize..].to_vec();
    let n = bytes.len() as u64;
    let width = ((64 - (n + 1).leading_zeros()) as usize).div_ceil(7);
    let len = (1u64 << (7 * width)) | n;
    out.extend_from_slice(&len.to_be_bytes()[8 - width..]);
    out.extend_from_slice(bytes);
    out
}

fn uint(id: u32, n: u64) -> Vec<u8> {
    element(id, &n.to_be_bytes()[(n.leading_zeros() / 8).min(7) as usize..])
}

// One Opus packet fits on one page, including its terminating lace. Each
// flushed slice is an independent logical stream for concatenated playback.
fn ogg_page(out: &mut Vec<u8>, serial: u32, index: u32, flags: u8, granule: u64, packet: &[u8]) {
    let start = out.len();
    out.extend_from_slice(b"OggS\0");
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&index.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.push((packet.len() / 255 + 1) as u8);
    out.resize(out.len() + packet.len() / 255, 255);
    out.push((packet.len() % 255) as u8);
    out.extend_from_slice(packet);
    let mut crc = 0u32;
    for &byte in &out[start..] {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc >> 31 == 0 { 0 } else { 0x04c11db7 };
        }
    }
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}

struct Mux {
    encoder: Encoder,
    pending: Vec<f32>,
    clusters: Vec<u8>,
    ms: u64,
    ogg_serial: Option<u32>,
}

impl Mux {
    fn new(bitrate: u32, ogg: bool) -> Self {
        Self {
            encoder: Encoder::new(EncoderConfig { channels: Channels::Stereo, bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate }),
            pending: Vec::with_capacity(FRAME * 2), clusters: Vec::new(), ms: 0, ogg_serial: ogg.then_some(1),
        }
    }

    fn packet(&mut self, padding: usize, last: bool) {
        let mut block = vec![0x81, 0, 0, 0x80];
        block.resize(4 + self.encoder.packet_bytes(), 0);
        let len = self.encoder.encode(&self.pending, &mut block[4..]);
        self.pending.clear();
        block.truncate(4 + len);
        if let Some(serial) = self.ogg_serial {
            if self.ms == 0 {
                ogg_page(&mut self.clusters, serial, 0, 2, 0, OPUS_HEAD);
                ogg_page(&mut self.clusters, serial, 1, 0, 0, b"OpusTags\x07\0\0\0Makepad\0\0\0\0");
            }
            let index = (self.ms / 20) as u32;
            self.ms += 20;
            let granule = self.ms * 48 - padding as u64;
            ogg_page(&mut self.clusters, serial, index.wrapping_add(2), if last { 4 } else { 0 }, granule, &block[4..]);
            return;
        }
        let packet = if padding == 0 { element(0xa3, &block) } else {
            block[3] = 0;
            let discard_ns = (padding as u64 * 1_000_000_000).div_ceil(48_000);
            element(0xa0, &[element(0xa1, &block), element(0x75a2, &discard_ns.to_be_bytes())].concat())
        };
        let data = [uint(0xe7, self.ms), packet].concat();
        self.clusters.extend(element(0x1f43_b675, &data));
        self.ms += 20;
    }

    fn encode(&mut self, chunks: Vec<CapturedAudioChunk>, flush: bool, quota: usize) -> Result<Vec<u8>, String> {
        for c in chunks {
            if c.sample_rate != 48_000 || !matches!(c.channels, 1 | 2) { return Err("Invalid audio capture format".into()); }
            for frame in c.samples.chunks_exact(c.channels as usize) {
                self.pending.extend([frame[0], frame[frame.len() - 1]]);
                if self.pending.len() == FRAME * 2 {
                    self.packet(0, false);
                    if self.clusters.len() > quota { return Err("Recording exceeds the page audio budget".into()); }
                }
            }
        }
        if !flush { return Ok(Vec::new()); }
        if self.pending.is_empty() && self.ms == 0 { return Ok(Vec::new()); }
        let duration = self.ms as f64 + self.pending.len() as f64 / 96.;
        // The restricted-low-delay encoder has 120 samples of lookahead.
        // Mark tail padding for discard so slices do not accumulate silence.
        for n in 1..=120 {
            self.pending.extend([0., 0.]);
            if self.pending.len() == FRAME * 2 { self.packet(0, n == 120); }
        }
        if !self.pending.is_empty() {
            let padding = FRAME - self.pending.len() / 2;
            self.pending.resize(FRAME * 2, 0.);
            self.packet(padding, true);
        }
        if self.clusters.len() > quota { return Err("Recording exceeds the page audio budget".into()); }
        self.ms = 0;
        self.encoder.reset();
        if let Some(serial) = &mut self.ogg_serial {
            *serial = serial.wrapping_add(1);
            return Ok(std::mem::take(&mut self.clusters));
        }
        let header = element(0x1a45_dfa3, &[element(0x4282, b"webm"), uint(0x4287, 4), uint(0x4285, 2)].concat());
        let info = element(0x1549_a966, &[uint(0x2ad7b1, 1_000_000), element(0x4d80, b"Makepad"),
            element(0x5741, b"Makepad"), element(0x4489, &duration.to_be_bytes())].concat());
        let audio = element(0xe1, &[element(0xb5, &48_000f64.to_be_bytes()), uint(0x9f, 2)].concat());
        let track = element(0xae, &[uint(0xd7, 1), uint(0x73c5, 1), uint(0x83, 2), element(0x86, b"A_OPUS"),
            element(0x63a2, OPUS_HEAD), uint(0x56aa, 2_500_000),
            uint(0x56bb, 80_000_000), uint(0x23e383, 20_000_000), audio].concat());
        let segment = [info, element(0x1654_ae6b, &track), std::mem::take(&mut self.clusters)].concat();
        Ok([header, element(0x1853_8067, &segment)].concat())
    }
}

fn supported(mime: &str) -> Option<&'static str> {
    if mime.is_empty() { return Some(WEBM); }
    let lower = mime.to_ascii_lowercase();
    let mut parts = lower.split(';').map(str::trim);
    let format = match parts.next()? { "audio/webm" => WEBM, "audio/ogg" => OGG, _ => return None };
    let Some(codec) = parts.next() else { return Some(format) };
    let (name, value) = codec.split_once('=')?;
    (name.trim() == "codecs" && matches!(value.trim(), "opus" | "\"opus\"") && parts.next().is_none()).then_some(format)
}

#[test]
fn w4b_ogg_opus_slices_decode_and_trim_exactly() {
    use makepad_audio_decode::ogg::PacketReader;
    use makepad_opus::Decoder;
    let mut mux = Mux::new(102_000, true);
    for (i, frames) in [FRAME - 120, FRAME + 11].into_iter().enumerate() {
        let chunk = CapturedAudioChunk { sample_rate: 48_000, channels: 1, timestamp_us: 0,
            samples: (0..frames).map(|i| (i as f32 * 0.1).sin() * 0.25).collect() };
        let data = mux.encode(vec![chunk], true, 4096).unwrap();
        let mut reader = PacketReader::new(&data);
        assert_eq!(reader.next_packet().unwrap().unwrap().data, OPUS_HEAD);
        assert_eq!(reader.serial(), Some(i as u32 + 1));
        assert!(reader.next_packet().unwrap().unwrap().data.starts_with(b"OpusTags"));
        let mut decoder = Decoder::new(Channels::Stereo);
        let mut audible = false;
        let mut end = None;
        while let Some(packet) = reader.next_packet().unwrap() {
            let mut out = [0.; FRAME * 2];
            assert_eq!(decoder.decode(packet.data, &mut out).unwrap(), FRAME);
            audible |= out.iter().any(|v| v.abs() > 0.01);
            if packet.end_of_stream { end = packet.granule; }
        }
        assert!(audible);
        assert_eq!(end, Some(frames as u64 + 120));
    }
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "MediaRecorder")?;
    cx.root(JsValue::from_obj(proto));
    let stream = arg(a, 0);
    let init = arg(a, 1);
    let mime = text(cx, init, "mimeType")?.unwrap_or_default();
    let rate = member(cx, init, "audioBitsPerSecond")?;
    let rate = if rate.is_undefined() { member(cx, init, "bitsPerSecond")? } else { rate };
    let rate = if rate.is_undefined() { 128_000 } else { cx.to_uint32(rate)?.clamp(500, 510_400) };
    let (vm, h) = host_parts(cx)?;
    secure_origin(vm, h)?;
    let mime = supported(&mime).ok_or_else(|| h.dom_exception(vm, "NotSupportedError", "Unsupported recorder MIME type"))?;
    if crate::media_devices_js::stream_id(vm, h, stream).is_none() { return Err(vm.type_error("Expected a MediaStream")); }
    let format = vm.new_string(mime);
    Ok(target(vm, h, "MediaRecorder", proto, vec![stream, JsValue::number(rate as f64), JsValue::NULL, JsValue::FALSE, format]))
}

fn start(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let slice_ms = if arg(a, 0).is_undefined() { None } else { Some(f64::from(cx.to_uint32(a[0])?)) };
    let id = receiver(cx, t, "MediaRecorder")?;
    if !internal(cx.vm, t, RUN).is_null() { return invalid(cx); }
    let run = JsValue::from_obj(cx.vm.new_object());
    cx.root(run);
    with_host(cx, |vm, h| {
        let mut source = AudioCursor::from_stream(vm, h, internal(vm, t, STREAM))?;
        source.read(); // Exclude PCM retained before start().
        let now = h.clock.now();
        with_media(h, |m| m.recordings.insert(id, Recording {
            source, worker: Arc::new(UiCell::new(None)), slice_ms, last_ms: now, started: now,
        }));
        set(vm, t, RUN, run);
        set(vm, t, PAUSED, JsValue::FALSE);
        h.sub.rtc.notes.push_back(crate::rtc_js::RtcNote::Fire(t.as_obj().unwrap(), "start"));
        Ok(())
    })?;
    later(cx, 20, pull, &[t, run])?;
    Ok(JsValue::UNDEFINED)
}

fn invalid(cx: &mut JsContext) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "InvalidStateError", "Invalid recorder state")))
}

fn pull(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if internal(cx.vm, a[0], RUN) == a[1] { process(cx, a[0], Action::Pull)?; }
    Ok(JsValue::UNDEFINED)
}

#[derive(Clone, Copy, PartialEq)]
enum Action { Pull, Pause, Request, Stop }

fn process(cx: &mut JsContext, t: JsValue, action: Action) -> JsResult<JsValue> {
    let id = receiver(cx, t, "MediaRecorder")?;
    let run = internal(cx.vm, t, RUN);
    if run.is_null() { return if action == Action::Stop { Ok(JsValue::UNDEFINED) } else { invalid(cx) }; }
    let paused = internal(cx.vm, t, PAUSED) == JsValue::TRUE;
    let rate = internal(cx.vm, t, RATE).as_number().unwrap() as u32;
    let ogg = &*cx.to_string(internal(cx.vm, t, FORMAT))? == OGG;
    let task = with_host(cx, |_, h| {
        let now = h.clock.now();
        Ok(with_media(h, |m| {
            let r = m.recordings.get_mut(&id)?;
            let finish = action == Action::Stop || r.source.track.ready_state() != TrackReadyState::Live;
            let mut chunks = r.source.read();
            if paused { chunks.clear(); }
            let flush = finish || action == Action::Request || action == Action::Pull && r.slice_ms.is_some_and(|s| !paused && now - r.last_ms >= s);
            let time = r.last_ms - r.started;
            if flush { r.last_ms = now; }
            let worker = r.worker.clone();
            if finish { m.recordings.remove(&id); }
            Some((chunks, flush, finish, time, worker, h.config.max_audio_buffer_bytes))
        }))
    })?;
    let Some((chunks, flush, finish, time, worker, quota)) = task else {
        set(cx.vm, t, RUN, JsValue::NULL);
        return Ok(JsValue::UNDEFINED);
    };
    if finish { set(cx.vm, t, RUN, JsValue::NULL); }
    if !flush && chunks.is_empty() {
        if action == Action::Pull { later(cx, 20, pull, &[t, run])?; }
    } else {
        let args = [t, run, JsValue::from_bool(flush), JsValue::from_bool(finish), JsValue::number(time), JsValue::from_bool(action == Action::Pull)];
        submit(cx, &args, complete, failed, move || worker.with(|slot| {
            slot.get_or_insert_with(|| Box::new(Mux::new(rate, ogg))).encode(chunks, flush, quota)
        }))?;
    }
    Ok(JsValue::UNDEFINED)
}

fn complete(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, run, flush, finish, time, tick, bytes) = (a[0], a[1], a[2], a[3], a[4], a[5], a[6]);
    if flush == JsValue::TRUE {
        let bytes = bytes.as_obj().and_then(|b| cx.vm.array_buffer_vec_mut(b)).map(std::mem::take).unwrap_or_default();
        let mime = cx.to_string(internal(cx.vm, t, FORMAT))?;
        let blob = with_host(cx, |vm, h| Ok(alloc_blob(vm, h, BlobData::new(bytes, &mime))))?;
        fire(cx, t.as_obj().unwrap(), "dataavailable", "BlobEvent", &[("data", blob), ("timecode", time)])?;
    }
    if finish == JsValue::TRUE { fire(cx, t.as_obj().unwrap(), "stop", "Event", &[])?; }
    else if tick == JsValue::TRUE && internal(cx.vm, t, RUN) == run { later(cx, 20, pull, &[t, run])?; }
    Ok(JsValue::UNDEFINED)
}

fn failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let t = a[0];
    let id = receiver(cx, t, "MediaRecorder")?;
    if internal(cx.vm, t, RUN) == a[1] {
        with_host(cx, |_, h| Ok(with_media(h, |m| m.recordings.remove(&id))))?;
        set(cx.vm, t, RUN, JsValue::NULL);
    }
    fire(cx, t.as_obj().unwrap(), "error", "Event", &[])?;
    fire(cx, t.as_obj().unwrap(), "stop", "Event", &[])?;
    Ok(JsValue::UNDEFINED)
}

fn pause(cx: &mut JsContext, t: JsValue, paused: bool) -> JsResult<JsValue> {
    let id = receiver(cx, t, "MediaRecorder")?;
    if internal(cx.vm, t, RUN).is_null() { return invalid(cx); }
    if internal(cx.vm, t, PAUSED) != JsValue::from_bool(paused) {
        if paused { process(cx, t, Action::Pause)?; }
        with_host(cx, |vm, h| {
            if !paused { with_media(h, |m| { if let Some(r) = m.recordings.get_mut(&id) { r.source.read(); } }); }
            set(vm, t, PAUSED, JsValue::from_bool(paused));
            h.sub.rtc.notes.push_back(crate::rtc_js::RtcNote::Fire(t.as_obj().unwrap(), if paused { "pause" } else { "resume" }));
            Ok(())
        })?;
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || secure_origin(vm, h).is_err() { return; }
    let event = define_interface(vm, h, "BlobEvent", "Event", |cx, _, a| {
        crate::rtc_events_js::construct(cx, a, 2, |cx, init| {
            let blob = crate::rtc_js::required(cx, init, "data")?;
            cx.root(blob);
            with_host(cx, |vm, h| h.receiver_id(vm, blob, HostClass::Blob))?;
            let time = member(cx, init, "timecode")?;
            let n = if time.is_undefined() { 0. } else { cx.to_number(time)? };
            Ok(vec![("data", blob), ("timecode", JsValue::number(n))])
        })
    });
    slot_attributes!(vm, event, "data" "timecode");
    let p = define_interface(vm, h, "MediaRecorder", "EventTarget", construct);
    let ctor = own(vm, p, "constructor").as_obj().unwrap();
    method(vm, ctor, "isTypeSupported", 1, |cx, _, a| {
        let s = cx.to_string(arg(a, 0))?;
        Ok(JsValue::from_bool(supported(&s).is_some()))
    });
    accessor(vm, p, "state", Some(|cx, t, _| {
        receiver(cx, t, "MediaRecorder")?;
        let state = if internal(cx.vm, t, RUN).is_null() { "inactive" }
            else if internal(cx.vm, t, PAUSED) == JsValue::TRUE { "paused" } else { "recording" };
        Ok(cx.vm.new_string(state))
    }), None);
    accessor(vm, p, "mimeType", Some(|cx, t, _| { receiver(cx, t, "MediaRecorder")?; Ok(internal(cx.vm, t, FORMAT)) }), None);
    accessor(vm, p, "stream", Some(|cx, t, _| { receiver(cx, t, "MediaRecorder")?; Ok(internal(cx.vm, t, STREAM)) }), None);
    accessor(vm, p, "audioBitsPerSecond", Some(|cx, t, _| { receiver(cx, t, "MediaRecorder")?; Ok(internal(cx.vm, t, RATE)) }), None);
    accessor(vm, p, "videoBitsPerSecond", Some(|cx, t, _| { receiver(cx, t, "MediaRecorder")?; Ok(JsValue::from_i32(0)) }), None);
    method(vm, p, "start", 0, start);
    method(vm, p, "pause", 0, |cx, t, _| pause(cx, t, true));
    method(vm, p, "resume", 0, |cx, t, _| pause(cx, t, false));
    method(vm, p, "requestData", 0, |cx, t, _| process(cx, t, Action::Request));
    method(vm, p, "stop", 0, |cx, t, _| process(cx, t, Action::Stop));
    event_handlers!(vm, p; "start", "pause", "resume", "stop", "error", "dataavailable");
}
}
