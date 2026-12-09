//! WebCodecs control queues and workspace codec adapters. Codec history is
//! confined to the serial worker. Reset removes pending work and its callbacks.
#![forbid(unsafe_code)]

use crate::events_js::{dispatch, idl, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, own, report_throw, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, new_proto};
use crate::webcodecs_js::*;
use crate::webcodecs_media::{self as media, alaw, expand, packet, ulaw, Audio, Chunk, Frame, Media, Sample};
use makepad_js::{error::JsResult, vm::Vm, JsContext, JsException, JsValue};
use makepad_opus as opus;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    AudioDec,
    AudioEnc,
    VideoDec,
    VideoEnc,
}
impl Kind {
    pub(super) fn video(self) -> bool {
        matches!(self, Self::VideoEnc | Self::VideoDec)
    }
    pub(super) fn encode(self) -> bool {
        matches!(self, Self::AudioEnc | Self::VideoEnc)
    }
    fn name(self) -> &'static str {
        match self {
            Self::VideoEnc => "VideoEncoder",
            Self::VideoDec => "VideoDecoder",
            Self::AudioEnc => "AudioEncoder",
            Self::AudioDec => "AudioDecoder",
        }
    }
    fn input(self) -> &'static str {
        match self {
            Self::AudioDec => "EncodedAudioChunk",
            Self::VideoDec => "EncodedVideoChunk",
            Self::AudioEnc => "AudioData",
            Self::VideoEnc => "VideoFrame",
        }
    }
}
impl Config {
    pub(super) fn supported(&self) -> bool {
        if self.kind.video() {
            return matches!(self.codec.as_str(), "png" | "mjpeg")
                && (!self.kind.encode()
                    || makepad_image_decode::checked_pixel_count_with_limit(self.width, self.height, self.limit).is_ok());
        }
        match self.codec.as_str() {
            "opus" => {
                self.rate == 48000
                    && matches!(self.channels, 1 | 2)
                    && (self.description.is_empty()
                        || !self.kind.encode()
                            && self.description.len() >= 19
                            && self.description.starts_with(b"OpusHead")
                            && self.description[8] < 16
                            && self.description[9] as usize == self.channels
                            && self.description[18] == 0)
            }
            "pcm" | "pcm-f32" | "pcm-s16" | "alaw" | "ulaw" => true,
            "mp3" | "vorbis" | "flac" => !self.kind.encode(),
            _ => false,
        }
    }
}

pub(super) struct Codec {
    kind: Kind,
    state: &'static str,
    queue: usize,
    key_required: bool,
    generation: u64,
    dequeue_scheduled: bool,
    engine: Option<Arc<Mutex<Engine>>>,
}
fn with_codec<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Codec) -> R) -> JsResult<R> {
    with_host(cx, |vm, h| {
        let tid = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        let token = internal(vm, t, 0);
        let id = resource_id(vm, h, token).filter(|_| tid != 0);
        match id.and_then(|id| h.sub.codecs.entries.get_mut(&id)) {
            Some(Entry::Codec(c)) => Ok(f(c)),
            _ => Err(vm.type_error("Expected a codec")),
        }
    })
}
fn brand(cx: &mut JsContext, t: JsValue, kind: Kind) -> JsResult<()> {
    if with_codec(cx, t, |c| c.kind == kind)? {
        Ok(())
    } else {
        Err(cx.vm.type_error("Illegal codec receiver"))
    }
}
fn new_codec(cx: &mut JsContext, args: &[JsValue], kind: Kind) -> JsResult<JsValue> {
    let proto = new_proto(cx, kind.name())?;
    let init = init_dict(cx, args)?;
    let output = option(cx, init, "output")?;
    cx.root(output);
    let error = option(cx, init, "error")?;
    if !cx.vm.is_callable(output) || !cx.vm.is_callable(error) {
        return Err(cx.vm.type_error("Expected output and error callbacks"));
    }
    with_host(cx, |vm, h| {
        let state = Codec {
            kind,
            state: "unconfigured",
            queue: 0,
            key_required: true,
            generation: 0,
            dequeue_scheduled: false,
            engine: None,
        };
        let token = wrap(vm, h, vm.realm.object_proto, Entry::Codec(state), vec![]);
        let tid = h.fresh_id();
        h.host_event_targets.insert(tid, vec![]);
        Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![token, output, error]))
    })
}

pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    macro_rules! interface {
        ($kind:expr) => {{
            let k = $kind;
            let p = define_interface(vm, h, k.name(), "EventTarget", |cx, _, a| new_codec(cx, a, $kind));
            let ctor = own(vm, p, "constructor").as_obj().unwrap();
            method(vm, ctor, "isConfigSupported", 1, |cx, _, a| supported_config(cx, arg(a, 0), $kind));
            accessor(
                vm,
                p,
                "state",
                Some(|cx, t, _| {
                    brand(cx, t, $kind)?;
                    let s = with_codec(cx, t, |c| c.state)?;
                    Ok(cx.vm.new_string(s))
                }),
                None,
            );
            accessor(
                vm,
                p,
                if k.encode() { "encodeQueueSize" } else { "decodeQueueSize" },
                Some(|cx, t, _| {
                    brand(cx, t, $kind)?;
                    with_codec(cx, t, |c| JsValue::number(c.queue as f64))
                }),
                None,
            );
            accessor(
                vm,
                p,
                "ondequeue",
                Some(|cx, t, _| {
                    brand(cx, t, $kind)?;
                    idl(cx, t, "dequeue", None)
                }),
                Some(|cx, t, a| {
                    brand(cx, t, $kind)?;
                    idl(cx, t, "dequeue", Some(arg(a, 0)))
                }),
            );
            method(vm, p, "configure", 1, |cx, t, a| {
                brand(cx, t, $kind)?;
                configure(cx, t, a)
            });
            method(vm, p, if k.encode() { "encode" } else { "decode" }, 1, |cx, t, a| {
                brand(cx, t, $kind)?;
                process(cx, t, a)
            });
            method(vm, p, "flush", 0, |cx, t, a| {
                brand(cx, t, $kind)?;
                flush(cx, t, a)
            });
            method(vm, p, "reset", 0, |cx, t, _| {
                brand(cx, t, $kind)?;
                reset(cx, t, false)
            });
            method(vm, p, "close", 0, |cx, t, _| {
                brand(cx, t, $kind)?;
                reset(cx, t, true)
            });
        }};
    }
    interface!(Kind::AudioEnc);
    interface!(Kind::AudioDec);
    interface!(Kind::VideoEnc);
    interface!(Kind::VideoDec);
}

fn configure(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let kind = with_codec(cx, t, |c| c.kind)?;
    let (cfg, _) = config(cx, arg(a, 0), kind)?;
    if with_codec(cx, t, |c| c.state == "closed")? {
        return error(cx, "InvalidStateError", "Codec is closed");
    }
    if let Some(old) = with_codec(cx, t, |c| c.engine.clone())? {
        // Emit the old encoder's last partial packet ahead of the new configuration.
        submit(cx, t, Notice::Drain, move || old.lock().map_err(|_| "Codec failed")?.run(None))?;
    }
    let supported = cfg.supported();
    with_codec(cx, t, |c| {
        c.state = "configured";
        c.key_required = true;
        c.engine = supported.then(|| Arc::new(Mutex::new(Engine::new(cfg.clone()))));
    })?;
    if supported {
        submit(cx, t, Notice::Configure, || Ok(Output::Media(vec![], None)))?;
    } else {
        submit(cx, t, Notice::Unsupported, || Err("Unsupported codec configuration".into()))?;
    }
    Ok(JsValue::UNDEFINED)
}
fn process(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if with_codec(cx, t, |c| c.kind == Kind::VideoEnc)? {
        // Both video encoders are intra-only. Every output satisfies a key frame request.
        let _key_frame = option(cx, arg(a, 1), "keyFrame")?;
    }
    let (kind, state, engine, guard) = with_codec(cx, t, |c| (c.kind, c.state, c.engine.clone(), c.key_required))?;
    if state != "configured" {
        return error(cx, "InvalidStateError", "Codec is not configured");
    }
    let input = media::active(cx, arg(a, 0), kind.input())?;
    if guard && matches!(&input,Media::Chunk(c) if !c.key) {
        return error(cx, "DataError", "A key chunk is required");
    }
    let Some(engine) = engine else {
        return Ok(JsValue::UNDEFINED);
    };
    with_codec(cx, t, |c| {
        c.queue += 1;
        c.key_required = false;
    })?;
    submit(cx, t, Notice::Process, move || engine.lock().map_err(|_| "Codec failed")?.run(Some(input)))?;
    Ok(JsValue::UNDEFINED)
}
fn flush(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    if with_codec(cx, t, |c| c.state != "configured")? {
        let e = error(cx, "InvalidStateError", "Codec is not configured");
        return cap.settle(cx, e);
    }
    let engine = with_codec(cx, t, |c| {
        c.key_required = true;
        c.engine.clone()
    })?;
    let r = submit(cx, t, Notice::Flush(cap), move || match engine {
        Some(e) => e.lock().map_err(|_| "Codec failed")?.run(None),
        None => Err("Unsupported configuration".into()),
    });
    if let Err(e) = r {
        return cap.settle(cx, Err(e));
    }
    Ok(JsValue::from_obj(cap.promise()))
}
fn reset(cx: &mut JsContext, t: JsValue, close: bool) -> JsResult<JsValue> {
    if with_codec(cx, t, |c| c.state == "closed")? {
        return error(cx, "InvalidStateError", "Codec is closed");
    }
    clear(cx, t, close)?;
    let caps = cancel(cx, t)?;
    let e = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "AbortError", "Codec was reset")))?;
    reject_all(cx, caps, e)?;
    Ok(JsValue::UNDEFINED)
}
fn clear(cx: &mut JsContext, t: JsValue, close: bool) -> JsResult<()> {
    let had_queue = with_codec(cx, t, |c| {
        let had_queue = c.queue != 0;
        c.state = if close { "closed" } else { "unconfigured" };
        c.queue = 0;
        c.key_required = true;
        c.engine = None;
        c.generation += 1;
        had_queue
    })?;
    if had_queue {
        notify_dequeue(cx, t)?;
    }
    Ok(())
}
fn notify_dequeue(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    if !with_codec(cx, t, |c| std::mem::replace(&mut c.dequeue_scheduled, true))? {
        schedule_dequeue(cx, t)?;
    }
    Ok(())
}
pub(super) fn dequeued(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    with_codec(cx, t, |c| c.queue -= 1)?;
    notify_dequeue(cx, t)
}
pub(super) fn fire_dequeue(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", LiveEvent::new("dequeue", false, false, JsValue::NULL)).1))?;
    let result = dispatch(cx, t, ev);
    with_codec(cx, t, |c| c.dequeue_scheduled = false)?;
    result.map(|_| ())
}
fn callback(cx: &mut JsContext, t: JsValue, index: usize, args: &[JsValue]) -> JsResult<()> {
    let f = internal(cx.vm, t, index);
    match cx.call(f, t, args) {
        Ok(_) => Ok(()),
        Err(JsException::Thrown(e)) => report_throw(cx, e),
        Err(e) => Err(e),
    }
}
pub(super) fn completed(cx: &mut JsContext, t: JsValue, n: Notice, r: ResultData) -> JsResult<()> {
    let generation = with_codec(cx, t, |c| c.generation)?;
    match r {
        Err(msg) => {
            clear(cx, t, true)?;
            let name = if matches!(n, Notice::Unsupported) { "NotSupportedError" } else { "EncodingError" };
            let err = with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, &msg)))?;
            let JsException::Thrown(value) = err else {
                return Err(err);
            };
            cx.root(value);
            let mut caps = cancel(cx, t)?;
            if let Notice::Flush(c) = n {
                caps.push(c);
            }
            reject_all(cx, caps, err)?;
            callback(cx, t, 2, &[value])?;
        }
        Ok(Output::Media(frames, mut config)) => {
            for frame in frames {
                if with_codec(cx, t, |c| c.generation != generation)? {
                    break;
                }
                let encoded = matches!(frame, Media::Chunk(_));
                let v = with_host(cx, |vm, h| Ok(media::output(vm, h, frame)))?;
                cx.root(v);
                if encoded {
                    let metadata = encoder_metadata(cx.vm, config.take().as_ref());
                    callback(cx, t, 1, &[v, metadata])?;
                } else {
                    callback(cx, t, 1, &[v])?;
                }
            }
            if let Notice::Flush(cap) = n {
                let result = if with_codec(cx, t, |c| c.generation != generation)? {
                    error(cx, "AbortError", "Codec was reset")
                } else {
                    Ok(JsValue::UNDEFINED)
                };
                cap.settle(cx, result)?;
            }
        }
        Ok(Output::Picture(_) | Output::Bitmap(_)) => unreachable!(),
    }
    Ok(())
}

struct Engine {
    cfg: Config,
    encoder: Option<Box<opus::Encoder>>,
    decoder: Option<Box<opus::Decoder>>,
    announced: bool,
    preskip: usize,
    gain: f32,
    samples: Vec<f32>,
    timestamp: f64,
    vorbis: Option<VorbisPackets>,
    mp3: Mp3History,
}
impl Engine {
    fn new(cfg: Config) -> Self {
        let head = cfg.description.as_slice();
        let (preskip, gain) = if cfg.codec == "opus" && !head.is_empty() {
            (
                usize::from(u16::from_le_bytes([head[10], head[11]])),
                10f32.powf(i16::from_le_bytes([head[16], head[17]]) as f32 / 5120.),
            )
        } else {
            (0, 1.)
        };
        Self {
            cfg,
            announced: false,
            preskip,
            gain,
            encoder: None,
            decoder: None,
            samples: vec![],
            timestamp: 0.,
            vorbis: None,
            mp3: Mp3History::default(),
        }
    }
    fn run(&mut self, input: Option<Media>) -> ResultData {
        let frames = match input {
            Some(Media::Audio(a)) => {
                if a.rate != f64::from(self.cfg.rate) || a.channels != self.cfg.channels {
                    return Err("Audio format differs from the encoder configuration".into());
                }
                if self.cfg.codec == "opus" {
                    self.encode_opus(Some(&a))?
                } else {
                    vec![self.encode_pcm(&a)?]
                }
            }
            Some(Media::Video(f)) => {
                let rgba = f.visible_rgba(self.cfg.limit)?;
                let pixels = media::resize(rgba, f.visible.w, f.visible.h, self.cfg.width, self.cfg.height)?;
                let w = self.cfg.width;
                let h = self.cfg.height;
                let bytes = if self.cfg.codec == "png" {
                    crate::gpu_bridge::encode_png(w as u32, h as u32, &pixels)
                } else {
                    let mut out = Vec::new();
                    jpeg_encoder::Encoder::new(&mut out, 85)
                        .encode(&pixels, w as u16, h as u16, jpeg_encoder::ColorType::Rgba)
                        .map_err(|e| e.to_string())?;
                    out
                };
                vec![packet(true, f.timestamp, f.duration, bytes)]
            }
            Some(Media::Chunk(c)) if c.video => {
                let limits =
                    makepad_image_decode::Limits { max_decoded_bytes: self.cfg.limit, ..makepad_image_decode::Limits::DEFAULT };
                let fmt = if self.cfg.codec == "png" { "png" } else { "jpg" };
                if makepad_image_decode::detect_image_format(&c.bytes) != Some(fmt) {
                    return Err("Wrong video bitstream format".into());
                }
                let pic =
                    makepad_image_decode::decode_with(std::path::Path::new(""), &c.bytes, &limits).map_err(|e| e.to_string())?;
                vec![Media::Video(Frame::rgba(pic.width, pic.height, Arc::new(pic.into_first_frame()), c.timestamp, c.duration))]
            }
            Some(Media::Chunk(c)) => self.decode_audio(&c)?,
            None if self.encoder.is_some() => self.encode_opus(None)?,
            None => vec![],
            _ => return Err("Unexpected codec input".into()),
        };
        let config = (self.cfg.kind.encode() && !frames.is_empty() && !self.announced).then(|| self.cfg.clone());
        self.announced |= config.is_some();
        Ok(Output::Media(frames, config))
    }
    fn opus_channels(&self) -> opus::Channels {
        if self.cfg.channels == 1 {
            opus::Channels::Mono
        } else {
            opus::Channels::Stereo
        }
    }
    fn encode_opus(&mut self, audio: Option<&Audio>) -> Result<Vec<Media>, String> {
        let channels = self.opus_channels();
        let config = opus::EncoderConfig {
            channels,
            bitrate: self.cfg.bitrate,
            bandwidth: opus::Bandwidth::Full,
            frame: opus::FrameSize::Ms20,
        };
        let encoder = self.encoder.get_or_insert_with(|| Box::new(opus::Encoder::new(config)));
        let mut out = Vec::new();
        let length = opus::MAX_FRAME * self.cfg.channels;
        let mut emit = |pcm: &mut Vec<f32>, ts| {
            let duration = (pcm.len() / self.cfg.channels) as f64 * 1e6 / 48000.;
            pcm.resize(length, 0.);
            let mut bytes = vec![0; encoder.packet_bytes()];
            let used = encoder.encode(pcm, &mut bytes);
            bytes.truncate(used);
            out.push(packet(false, ts, Some(duration.round()), bytes));
            pcm.clear();
        };
        if let Some(a) = audio {
            let expected = self.timestamp + (self.samples.len() / a.channels) as f64 * 1e6 / a.rate;
            if !self.samples.is_empty() && (expected - a.timestamp).abs() > 1. {
                emit(&mut self.samples, self.timestamp);
            }
            for i in 0..a.frames {
                if self.samples.is_empty() {
                    self.timestamp = (a.timestamp + i as f64 * 1e6 / a.rate).round();
                }
                for ch in 0..a.channels {
                    self.samples.push(a.pcm(i, ch));
                }
                if self.samples.len() == length {
                    emit(&mut self.samples, self.timestamp);
                }
            }
        } else if !self.samples.is_empty() {
            emit(&mut self.samples, self.timestamp);
        }
        Ok(out)
    }
    fn encode_pcm(&self, a: &Audio) -> Result<Media, String> {
        let mut bytes = Vec::new();
        for f in 0..a.frames {
            for c in 0..a.channels {
                let n = a.pcm(f, c);
                let pcm = (n * 32768.).round() as i16;
                match self.cfg.codec.as_str() {
                    "pcm-f32" => bytes.extend_from_slice(&n.to_le_bytes()),
                    "pcm" | "pcm-s16" => bytes.extend_from_slice(&pcm.to_le_bytes()),
                    "ulaw" => bytes.push(ulaw(pcm)),
                    "alaw" => bytes.push(alaw(pcm)),
                    _ => return Err("Unsupported PCM encoding".into()),
                }
            }
        }
        Ok(packet(false, a.timestamp, Some(a.duration()), bytes))
    }
    fn decode_audio(&mut self, c: &Chunk) -> Result<Vec<Media>, String> {
        let cfg = &self.cfg;
        let a = match cfg.codec.as_str() {
            "opus" => {
                let channels = self.opus_channels();
                let decoder = self.decoder.get_or_insert_with(|| Box::new(opus::Decoder::new(channels)));
                let frames = opus::packet::duration(&c.bytes).map_err(|_| "Invalid Opus packet")? as usize;
                let mut pcm = vec![0.; frames * cfg.channels];
                let count = decoder.decode(&c.bytes, &mut pcm).map_err(|_| "Invalid Opus packet")?;
                let count = c.duration.map(|us| ((us * 48000. / 1e6).round() as usize).min(count)).unwrap_or(count);
                let skip = self.preskip.min(count);
                self.preskip -= skip;
                let output = &mut pcm[skip * cfg.channels..count * cfg.channels];
                if self.gain != 1. {
                    for sample in &mut *output {
                        *sample *= self.gain;
                    }
                }
                decoded_audio(cfg.rate, cfg.channels, c.timestamp + (skip as f64 * 1e6 / 48000.).round(), output)
            }
            "pcm" | "pcm-s16" | "pcm-f32" | "alaw" | "ulaw" => {
                let (size, kind) = match cfg.codec.as_str() {
                    "pcm-f32" => (4, Sample::F32),
                    "alaw" | "ulaw" => (1, Sample::S16),
                    _ => (2, Sample::S16),
                };
                if c.bytes.is_empty() || c.bytes.len() % size != 0 || c.bytes.len() / size % cfg.channels != 0 {
                    return Err("Incomplete PCM frame".into());
                }
                let bytes = if size == 1 {
                    c.bytes.iter().flat_map(|&v| expand(v, cfg.codec == "alaw").to_le_bytes()).collect()
                } else {
                    c.bytes.to_vec()
                };
                Audio::packed(kind, cfg.rate as f64, cfg.channels, c.timestamp, bytes)
            }
            "vorbis" if !c.bytes.starts_with(b"OggS") => {
                if self.vorbis.is_none() {
                    self.vorbis = Some(VorbisPackets::new(&cfg.description)?);
                }
                let Some(audio) = self.vorbis.as_mut().unwrap().decode(c, cfg.limit)? else {
                    return Ok(vec![]);
                };
                audio
            }
            "flac" if !c.bytes.starts_with(b"fLaC") => flac_frame(cfg, c)?,
            "mp3" if !c.bytes.starts_with(b"ID3") => self.mp3.decode(c, cfg.limit)?,
            codec => {
                use makepad_audio_decode as audio;
                let kind = match codec {
                    "mp3" => audio::AudioFormat::Mp3,
                    "vorbis" => audio::AudioFormat::OggVorbis,
                    "flac" => audio::AudioFormat::Flac,
                    _ => return Err("Unknown audio codec".into()),
                };
                let limits = audio::Limits { max_frames: cfg.limit / 4 / cfg.channels, max_channels: cfg.channels };
                let decoded = audio::decode_audio_limited(&c.bytes, kind, limits).map_err(|e| e.to_string())?;
                decoded_audio(decoded.rate, decoded.channels as usize, c.timestamp, &decoded.pcm_interleaved_f32)
            }
        };
        Ok(if a.frames == 0 { Vec::new() } else { vec![Media::Audio(a)] })
    }
}
// A WebCodecs FLAC chunk is a frame, independent of the file's frame numbers,
// final sample count and whole-stream MD5. Validate its own CRC and STREAMINFO.
fn flac_frame(config: &Config, chunk: &Chunk) -> Result<Audio, String> {
    use makepad_audio_decode::flac::{frame, metadata};
    let mut header = Vec::new();
    let description = if config.description.len() == metadata::STREAMINFO_LEN {
        header.extend_from_slice(b"fLaC\x80\0\0\x22");
        header.extend_from_slice(&config.description);
        &header[..]
    } else {
        &config.description[..]
    };
    let info = metadata::parse_metadata(description, 8).map_err(|e| e.to_string())?.info;
    let frame = frame::parse_header(&chunk.bytes, &info).map_err(|e| e.to_string())?;
    let frames = frame.blocksize as usize;
    let channels = info.channels as usize;
    if frames * channels > config.limit / 8 {
        return Err("FLAC frame exceeds decode budget".into());
    }
    let mut scratch: Vec<_> = (0..channels).map(|_| Vec::with_capacity(frames)).collect();
    let mut samples = Vec::with_capacity(frames * channels);
    let (_, used) = frame::decode_frame(&chunk.bytes, &info, &mut samples, &mut scratch).map_err(|e| e.to_string())?;
    if used != chunk.bytes.len() {
        return Err("Expected one FLAC frame".into());
    }
    let scale = (1u64 << (info.bits_per_sample - 1)) as f32;
    let bytes = samples.iter().flat_map(|&n| (n as f32 / scale).to_le_bytes()).collect();
    Ok(Audio::packed(Sample::F32, info.sample_rate as f64, channels, chunk.timestamp, bytes))
}

// The workspace MP3 decoder borrows a contiguous input. Prime it with just the
// preceding Layer III reservoir (up to 511 bytes) and two granules of filter
// history. This keeps both decoding work and retained history independent of
// the length of the stream, and avoids file-level padding on individual packets.
#[derive(Default)]
struct Mp3History {
    frames: std::collections::VecDeque<(makepad_audio_decode::mp3::FrameHeader, Vec<u8>)>,
}
impl Mp3History {
    fn decode(&mut self, chunk: &Chunk, limit: usize) -> Result<Audio, String> {
        use makepad_audio_decode::mp3::{FrameHeader, Mp3Decoder};
        if chunk.bytes.is_empty() {
            return Err("Empty MP3 chunk".into());
        }
        let mut bytes = Vec::new();
        for (_, frame) in &self.frames {
            bytes.extend_from_slice(frame);
        }
        let mut current = &chunk.bytes[..];
        let mut wanted = 0;
        while !current.is_empty() {
            let word = current.get(..4).ok_or("Truncated MP3 header")?;
            let hdr = FrameHeader::parse(u32::from_be_bytes(word.try_into().unwrap())).ok_or("Invalid MP3 frame")?;
            let frame = current.get(..hdr.frame_bytes).ok_or("Truncated MP3 frame")?;
            wanted += hdr.samples_per_frame() * hdr.channels();
            if wanted > limit / 4 {
                return Err("MP3 output exceeds decode budget".into());
            }
            bytes.extend_from_slice(frame);
            self.frames.push_back((hdr, frame.to_vec()));
            current = &current[frame.len()..];
        }
        let (mut samples, mut reservoir, mut keep) = (0, 0, 0);
        for (h, _) in self.frames.iter().rev() {
            if samples >= 1152 && reservoir >= 511 {
                break;
            }
            if samples >= 1152 {
                reservoir += h.main_data_bytes();
            } else {
                samples += h.samples_per_frame();
            }
            keep += 1;
        }
        self.frames.drain(..self.frames.len() - keep);
        let mut dec = Mp3Decoder::new(&bytes).map_err(|e| e.to_string())?;
        dec.set_gapless(false);
        let (rate, ch) = (dec.rate(), dec.channels() as usize);
        let mut pcm = Vec::new();
        while let Some(frame) = dec.next_frame().map_err(|e| e.to_string())? {
            if frame.rate != rate || usize::from(frame.channels) != ch {
                return Err("MP3 format changed inside chunk".into());
            }
            pcm.extend_from_slice(frame.pcm);
        }
        let start = pcm.len().saturating_sub(wanted);
        Ok(decoded_audio(rate, ch, chunk.timestamp, &pcm[start..]))
    }
}

// One Vorbis packet overlaps its predecessor. Reframe that pair and the Xiph
// headers for the workspace Ogg reader. Only its first output block belongs
// to this packet: draining its end-of-file tail would duplicate the next lapping interval.
struct VorbisPackets {
    headers: Vec<u8>,
    sequence: u32,
    previous: Option<Arc<Vec<u8>>>,
}
impl VorbisPackets {
    fn new(description: &[u8]) -> Result<Self, String> {
        let Some((&2, mut data)) = description.split_first() else {
            return Err("Missing Xiph-laced Vorbis headers".into());
        };
        let mut lengths = [0usize; 2];
        for len in &mut lengths {
            loop {
                let (&b, rest) = data.split_first().ok_or("Short Vorbis header length")?;
                data = rest;
                *len += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        let mut headers = Vec::new();
        let mut sequence = 0;
        for len in lengths {
            let part = data.get(..len).ok_or("Short Vorbis header")?;
            ogg_packet(&mut headers, &mut sequence, part);
            data = &data[len..];
        }
        ogg_packet(&mut headers, &mut sequence, data);
        makepad_audio_decode::vorbis::VorbisDecoder::new(&headers).map_err(|e| e.to_string())?;
        Ok(Self { headers, sequence, previous: None })
    }
    fn decode(&mut self, c: &Chunk, limit: usize) -> Result<Option<Audio>, String> {
        if c.bytes.first().is_none_or(|b| b & 1 != 0) {
            return Err("Expected Vorbis audio packet".into());
        }
        let Some(previous) = self.previous.replace(c.bytes.clone()) else {
            return Ok(None);
        };
        let mut stream = self.headers.clone();
        let mut seq = self.sequence;
        ogg_packet(&mut stream, &mut seq, &previous);
        ogg_packet(&mut stream, &mut seq, &c.bytes);
        let mut dec = makepad_audio_decode::vorbis::VorbisDecoder::new(&stream).map_err(|e| e.to_string())?;
        let (rate, channels) = (dec.rate(), dec.channels() as usize);
        let pcm = dec.next_block().map_err(|e| e.to_string())?.ok_or("Missing Vorbis audio")?;
        if pcm.len() > limit / 4 {
            return Err("Vorbis output exceeds decode budget".into());
        }
        Ok(Some(decoded_audio(rate, channels, c.timestamp, pcm)))
    }
}
fn ogg_packet(out: &mut Vec<u8>, sequence: &mut u32, mut packet: &[u8]) {
    let mut flag = if *sequence == 0 { 2 } else { 0 };
    loop {
        let start = out.len();
        let count = (packet.len() / 255 + 1).min(255);
        let size = packet.len().min(count * 255);
        let finished = size < count * 255;
        out.extend_from_slice(b"OggS");
        out.extend_from_slice(&[0, flag]);
        out.extend_from_slice(&u64::MAX.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&sequence.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.push(count as u8);
        out.resize(out.len() + count, 255);
        if finished {
            *out.last_mut().unwrap() = (size % 255) as u8;
        }
        out.extend_from_slice(&packet[..size]);
        let mut crc = 0u32;
        for &b in &out[start..] {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = if crc >> 31 != 0 { (crc << 1) ^ 0x04c11db7 } else { crc << 1 };
            }
        }
        out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
        *sequence += 1;
        if finished {
            break;
        }
        packet = &packet[size..];
        flag = 1;
    }
}
fn decoded_audio(rate: u32, ch: usize, ts: f64, pcm: &[f32]) -> Audio {
    Audio::packed(Sample::F32, rate as f64, ch, ts, pcm.iter().flat_map(|n| n.to_le_bytes()).collect())
}
