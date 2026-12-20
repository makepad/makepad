#![forbid(unsafe_code)]
//! Speech recognition opens an ordinary RTC microphone track. Capture revoke
//! therefore stops the same source the recognizer reads. Speech work, including
//! finalization of utterances, runs on the serial media worker.
#[cfg(feature = "rtc")]
pub(crate) use speech::*;
#[cfg(not(feature = "rtc"))]
pub(crate) fn install(_: &mut makepad_js::vm::Vm, _: &mut crate::js_host::WebHost) {}

#[cfg(feature = "rtc")]
mod speech {
use crate::events_js::{event_handlers, idl};
use crate::js_host::{accessor, arg, field, internal, method, own, set_slot, slot, slot_attributes, host_parts, with_host, WebHost};
use crate::media_recorder_js::{later, receiver, set, submit, target, AudioCursor, Recording};
use crate::messaging_js::{define_interface, illegal, message_owner, new_proto};
use crate::rtc_js::{self, fire, text};
use crate::window_ai_js::{allow_speech, on_page_hide, secure_origin};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_lock_free::{Slot, UiCell};
use makepad_web_rtc::TrackReadyState;
use makepad_web_types::ai::{SpeechBackend, SpeechError, SpeechRecogConfig, SpeechSynthRequest, SpeechTranscriptEvent, SpeechVoiceInfo};
use makepad_web_types::rtc::{AudioCaptureParams, CapturedAudioChunk, LiveAudioOutputSink, MediaDeviceKind, MediaDevicePolicy};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

// Keep the service handles and per-document lifetimes together. The underlying
// host may be shared by pages. No JS references live outside the VM.
struct PageSpeech {
    backend: Option<Arc<dyn SpeechBackend>>,
    active: UiCell<Active>,
}

#[derive(Default)]
pub(crate) struct Active {
    pub recordings: HashMap<u64, Recording>,
    listening: HashMap<u64, Recognition>,
    playing: HashMap<u64, Playback>,
}

pub(crate) fn with_media<T>(h: &WebHost, f: impl FnOnce(&mut Active) -> T) -> T {
    let backend = h.config.speech.as_ref().expect("installed page speech");
    let page = (backend.as_ref() as &dyn std::any::Any).downcast_ref::<PageSpeech>().expect("page speech");
    page.active.with(f)
}

impl SpeechBackend for PageSpeech {
    fn cancel_recognition(&self, id: u64) {
        if let Some(b) = &self.backend { b.cancel_recognition(id); }
    }
    fn stt_available(&self) -> bool { self.backend.as_ref().is_some_and(|b| b.stt_available()) }
    fn start_recognition(&self, cfg: SpeechRecogConfig) -> Result<u64, SpeechError> {
        self.backend.as_ref().ok_or(SpeechError::Unavailable)?.start_recognition(cfg)
    }
    fn push_pcm_16k(&self, id: u64, pcm: &[f32]) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> {
        self.backend.as_ref().ok_or(SpeechError::Unavailable)?.push_pcm_16k(id, pcm)
    }
    fn stop_recognition(&self, id: u64) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> {
        self.backend.as_ref().ok_or(SpeechError::Unavailable)?.stop_recognition(id)
    }
    fn list_voices(&self) -> Vec<SpeechVoiceInfo> {
        self.backend.as_ref().map_or_else(Vec::new, |b| b.list_voices())
    }
    fn synthesize(&self, req: SpeechSynthRequest) -> Result<Vec<f32>, SpeechError> {
        self.backend.as_ref().ok_or(SpeechError::Unavailable)?.synthesize(req)
    }
}

fn service(h: &WebHost) -> Option<Arc<dyn SpeechBackend>> {
    let backend = h.config.speech.as_deref()?;
    (backend as &dyn std::any::Any).downcast_ref::<PageSpeech>()?.backend.clone()
}

// Publish the handle independently of the worker-owned decoder so that
// revocation can interrupt a running recognition operation.
struct Handle {
    backend: Arc<dyn SpeechBackend>,
    id: OnceLock<u64>,
    active: AtomicBool,
}

struct Session {
    handle: Arc<Handle>,
    cfg: Option<SpeechRecogConfig>,
    partial: Vec<f32>,
}

impl Session {
    fn transcribe(&mut self, chunks: Vec<CapturedAudioChunk>, stop: bool) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> {
        let handle = &self.handle;
        if !handle.active.load(Ordering::Acquire) { return Err(SpeechError::Aborted); }
        if let Some(cfg) = self.cfg.take() {
            let id = handle.backend.start_recognition(cfg)?;
            let _ = handle.id.set(id);
            if !handle.active.load(Ordering::Acquire) {
                handle.backend.cancel_recognition(id);
                return Err(SpeechError::Aborted);
            }
        }
        let id = *handle.id.get().ok_or(SpeechError::InvalidSession)?;
        let mut events = Vec::new();
        for c in chunks {
            if c.sample_rate != 48_000 || !matches!(c.channels, 1 | 2) { return Err(SpeechError::InvalidInput); }
            for frame in c.samples.chunks_exact(c.channels as usize) {
                self.partial.push((frame[0] + frame[frame.len() - 1]) * 0.5);
                if self.partial.len() == 512 * 3 {
                    let mut block = [0.; 512];
                    for (dst, src) in block.iter_mut().zip(self.partial.chunks_exact(3)) {
                        *dst = (src[0] + src[1] + src[2]) / 3.;
                    }
                    self.partial.clear();
                    events.extend(handle.backend.push_pcm_16k(id, &block)?);
                }
            }
        }
        if stop {
            let tail: Vec<f32> = self.partial.chunks(3).map(|p| p.iter().sum::<f32>() / p.len() as f32).collect();
            if !tail.is_empty() { events.extend(handle.backend.push_pcm_16k(id, &tail)?); }
            events.extend(handle.backend.stop_recognition(id)?);
            handle.active.store(false, Ordering::Release);
        }
        Ok(events)
    }
}

struct Recognition {
    source: AudioCursor,
    handle: Arc<Handle>,
    session: Arc<UiCell<Session>>,
    results: Arc<Slot<Vec<SpeechTranscriptEvent>>>,
    continuous: bool,
    speaking: bool,
    stopping: bool,
    busy: bool,
}

impl Drop for Recognition {
    fn drop(&mut self) {
        self.source.track.stop();
        if self.handle.active.swap(false, Ordering::AcqRel) {
            if let Some(&id) = self.handle.id.get() { self.handle.backend.cancel_recognition(id); }
        }
    }
}

const RECOG: &str = "SpeechRecognition";
const SYNTH: &str = "SpeechSynthesis";
const UTTERANCE: &str = "SpeechSynthesisUtterance";
const RUN: usize = 1;
const STREAM: usize = 2;

fn recognition_ctor(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, RECOG)?;
    let (vm, h) = host_parts(cx)?;
    secure_origin(vm, h)?;
    let t = target(vm, h, RECOG, proto, vec![JsValue::NULL, JsValue::NULL]);
    let o = t.as_obj().unwrap();
    let lang = vm.new_string("");
    field(vm, o, "lang", lang);
    field(vm, o, "interimResults", JsValue::FALSE);
    field(vm, o, "continuous", JsValue::FALSE);
    field(vm, o, "maxAlternatives", JsValue::from_i32(1));
    Ok(t)
}

fn permitted(vm: &mut Vm, h: &mut WebHost, prompt: bool) -> JsResult<String> {
    let origin = secure_origin(vm, h)?;
    let doc = message_owner(vm, h).doc.unwrap_or(h.page.doc);
    if !h.policy_allows(doc, "microphone") || !allow_speech(vm, h, prompt) {
        return Err(h.dom_exception(vm, "NotAllowedError", "Speech recognition requires an authorized media tap"));
    }
    let kind = MediaDeviceKind::AudioInput;
    if h.config.media_device_policy != MediaDevicePolicy::AllowAllForTests {
        rtc_js::mirror_grants_of(h, &origin);
        if !rtc_js::engine(h).privacy().has_grant(&origin, kind) {
            return Err(h.dom_exception(vm, "NotAllowedError", "Microphone permission is required"));
        }
    }
    Ok(origin)
}

fn start(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t, RECOG)?;
    let cfg = SpeechRecogConfig {
        language: text(cx, t, "lang")?.unwrap_or_default(),
        continuous: rtc_js::flag(cx, t, "continuous")?.unwrap_or(false),
        interim_results: rtc_js::flag(cx, t, "interimResults")?.unwrap_or(false),
        max_alternatives: crate::webcodecs_js::uint(cx, t, "maxAlternatives", Some(1))?.max(1) as u32,
    };
    let run = JsValue::from_obj(cx.vm.new_object());
    cx.root(run);
    let mic = with_host(cx, |vm, h| {
        if !internal(vm, t, RUN).is_null() { return Err(h.dom_exception(vm, "InvalidStateError", "Already listening")); }
        let origin = permitted(vm, h, true)?;
        let backend = service(h).filter(|b| b.stt_available())
            .ok_or_else(|| h.dom_exception(vm, "NotSupportedError", "Recognition is unavailable"))?;
        let continuous = cfg.continuous;
        let stream = rtc_js::open_capture(vm, h, &origin, None, Some(AudioCaptureParams::default()))
            .map_err(|e| rtc_js::rtc_err(vm, h, e))?;
        let source = AudioCursor::from_stream(vm, h, stream)?;
        let mic = h.sub.rtc.tracks[&h.sub.rtc.track_ids[&source.track.id()]].obj;
        let handle = Arc::new(Handle { backend, id: OnceLock::new(), active: AtomicBool::new(true) });
        let session = Session { handle: handle.clone(), cfg: Some(cfg), partial: Vec::with_capacity(1536) };
        let rec = Recognition {
            source, handle, session: Arc::new(UiCell::new(session)), results: Arc::default(),
            continuous, speaking: false, stopping: false, busy: false,
        };
        with_media(h, |m| m.listening.insert(id, rec));
        set(vm, t, STREAM, stream);
        set(vm, t, RUN, run);
        for kind in ["start", "audiostart"] { h.sub.rtc.notes.push_back(rtc_js::RtcNote::Fire(t.as_obj().unwrap(), kind)); }
        Ok(JsValue::from_obj(mic))
    })?;
    let revoked = crate::transform_stream_js::bound(cx, |cx, _, a| {
        if internal(cx.vm, a[0], RUN) == a[1] { end(cx, a[0], Some("not-allowed"))?; }
        Ok(JsValue::UNDEFINED)
    }, &[t, run]);
    idl(cx, mic, "ended", Some(revoked))?;
    if let Err(e) = later(cx, 0, listen, &[t, run]) {
        end(cx, t, Some("aborted"))?;
        return Err(e);
    }
    Ok(JsValue::UNDEFINED)
}

fn end(cx: &mut JsContext, t: JsValue, reason: Option<&str>) -> JsResult<JsValue> {
    let id = receiver(cx, t, RECOG)?;
    let Some(rec) = with_host(cx, |vm, h| {
        set(vm, t, RUN, JsValue::NULL);
        set(vm, t, STREAM, JsValue::NULL);
        h.sub.rtc.capture_dirty = true;
        Ok(with_media(h, |m| m.listening.remove(&id)))
    })? else { return Ok(JsValue::UNDEFINED) };
    let speaking = rec.speaking;
    drop(rec);
    let obj = t.as_obj().unwrap();
    if let Some(name) = reason {
        let error = cx.vm.new_string(name);
        fire(cx, obj, "error", "SpeechRecognitionErrorEvent", &[("error", error)])?;
    }
    if speaking { fire(cx, obj, "speechend", "Event", &[])?; }
    fire(cx, obj, "audioend", "Event", &[])?;
    fire(cx, obj, "end", "Event", &[])?;
    Ok(JsValue::UNDEFINED)
}

fn stop(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t, RECOG)?;
    let now = with_host(cx, |_, h| Ok(with_media(h, |m| m.listening.get_mut(&id).is_some_and(|rec| {
        rec.stopping = true;
        !rec.busy
    }))))?;
    if now { listen(cx, JsValue::UNDEFINED, &[t, internal(cx.vm, t, RUN)])?; }
    Ok(JsValue::UNDEFINED)
}

fn live(cx: &mut JsContext, id: u64) -> JsResult<bool> {
    with_host(cx, |vm, h| Ok(permitted(vm, h, false).is_ok() && with_media(h, |m| m.listening.get(&id)
        .is_some_and(|r| r.source.track.ready_state() == TrackReadyState::Live))))
}

fn listen(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, run) = (a[0], a[1]);
    if internal(cx.vm, t, RUN) != run { return Ok(JsValue::UNDEFINED); }
    let id = receiver(cx, t, RECOG)?;
    if !live(cx, id)? { return end(cx, t, Some("not-allowed")); }
    let task = with_host(cx, |_, h| Ok(with_media(h, |m| {
        let r = m.listening.get_mut(&id)?;
        if r.busy { return None; }
        r.busy = true;
        let chunks = if r.stopping { Vec::new() } else { r.source.read() };
        Some((chunks, r.session.clone(), r.results.clone(), r.stopping, r.source.track.clone()))
    })))?;
    let Some((chunks, session, results, stopping, track)) = task else { return Ok(JsValue::UNDEFINED) };
    let args = [t, run, JsValue::from_bool(stopping)];
    submit(cx, &args, recognized, failed, move || {
        if track.ready_state() != TrackReadyState::Live { return Err("Microphone revoked".into()); }
        let events = session.with(|s| s.transcribe(chunks, stopping)).map_err(|e| format!("{e:?}"))?;
        results.replace(Some(events));
        Ok(Vec::new())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn recognized(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, run) = (a[0], a[1]);
    if internal(cx.vm, t, RUN) != run { return Ok(JsValue::UNDEFINED); }
    let id = receiver(cx, t, RECOG)?;
    if !live(cx, id)? { return end(cx, t, Some("not-allowed")); }
    let Some((events, continuous)) = with_host(cx, |_, h| Ok(with_media(h, |m| {
        let rec = m.listening.get(&id)?;
        Some((rec.results.replace(None)?, rec.continuous))
    })))? else { return Ok(JsValue::UNDEFINED) };
    let obj = t.as_obj().unwrap();
    for result in events {
        if !live(cx, id)? { return end(cx, t, Some("not-allowed")); }
        let first = with_host(cx, |_, h| Ok(with_media(h, |m| m.listening.get_mut(&id)
            .is_some_and(|r| !std::mem::replace(&mut r.speaking, true)))))?;
        if first { fire(cx, obj, "speechstart", "Event", &[])?; }
        if internal(cx.vm, t, RUN) != run { return Ok(JsValue::UNDEFINED); }
        let alt = cx.vm.new_object();
        let transcript = cx.vm.new_string(&result.text);
        field(cx.vm, alt, "transcript", transcript);
        field(cx.vm, alt, "confidence", JsValue::number(result.confidence.into()));
        let hypothesis = cx.vm.new_array(vec![JsValue::from_obj(alt)]);
        field(cx.vm, hypothesis, "isFinal", JsValue::from_bool(result.is_final));
        let list = cx.vm.new_array(vec![JsValue::from_obj(hypothesis)]);
        fire(cx, obj, "result", "SpeechRecognitionEvent", &[("resultIndex", JsValue::from_i32(0)), ("results", JsValue::from_obj(list))])?;
        if internal(cx.vm, t, RUN) != run { return Ok(JsValue::UNDEFINED); }
        if result.is_final && !continuous { return end(cx, t, None); }
    }
    if a[2] == JsValue::TRUE { return end(cx, t, None); }
    let stop = with_host(cx, |_, h| Ok(with_media(h, |m| m.listening.get_mut(&id).is_some_and(|r| {
        r.busy = false;
        r.stopping
    }))))?;
    later(cx, if stop { 0 } else { 32 }, listen, &[t, run])?;
    Ok(JsValue::UNDEFINED)
}

fn failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if internal(cx.vm, a[0], RUN) == a[1] { end(cx, a[0], Some("audio-capture"))?; }
    Ok(JsValue::UNDEFINED)
}

struct Playback {
    output: Box<dyn LiveAudioOutputSink>,
    samples: Arc<Slot<Vec<f32>>>,
    cursor: usize,
    timer_due: bool,
    muted: bool,
}

const PAUSED: usize = 2;
const QUEUE: usize = 3;

fn synthesis(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = crate::window_attributes::receiver(cx, t, true)?;
    let (vm, h) = host_parts(cx)?;
    secure_origin(vm, h)?;
    if let Ok(v) = slot(vm, h, JsValue::from_obj(window), "speechSynthesis") { return Ok(v); }
    let synth = target(vm, h, SYNTH, h.proto(vm, SYNTH), vec![JsValue::NULL, JsValue::FALSE]);
    set_slot(vm, h, window, "speechSynthesis", synth);
    Ok(synth)
}

fn utterance(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, UTTERANCE)?;
    cx.root(JsValue::from_obj(proto));
    let s = if arg(a, 0).is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    let (vm, h) = host_parts(cx)?;
    secure_origin(vm, h)?;
    let v = target(vm, h, UTTERANCE, proto, Vec::new());
    let o = v.as_obj().unwrap();
    for (k, s) in [("text", s.as_str()), ("lang", "")] { let value = vm.new_string(s); field(vm, o, k, value); }
    for k in ["rate", "volume", "pitch"] { field(vm, o, k, JsValue::number(1.)); }
    field(vm, o, "voice", JsValue::NULL);
    Ok(v)
}

fn get_voices(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, t, SYNTH)?;
    let voices = with_host(cx, |_, h| Ok(service(h).map_or_else(Vec::new, |b| b.list_voices())))?;
    let mut list = Vec::new();
    for voice in voices {
        let o = cx.vm.new_object();
        for (key, s) in [("name", voice.name), ("lang", voice.language), ("voiceURI", voice.voice_uri)] {
            let v = cx.vm.new_string(&s);
            field(cx.vm, o, key, v);
        }
        field(cx.vm, o, "localService", JsValue::from_bool(voice.local_service));
        field(cx.vm, o, "default", JsValue::from_bool(voice.is_default));
        list.push(JsValue::from_obj(o));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(list)))
}

fn speak(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    receiver(cx, t, SYNTH)?;
    let utterance = arg(a, 0);
    receiver(cx, utterance, UTTERANCE)?;
    cx.vm.host_internal_mut(t.as_obj().unwrap()).unwrap().push(utterance);
    if internal(cx.vm, t, RUN).is_null() && internal(cx.vm, t, PAUSED) != JsValue::TRUE {
        begin(cx, t)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn begin(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    let u = internal(cx.vm, t, QUEUE);
    if u.is_undefined() { return Ok(()); }
    cx.root(u);
    let id = receiver(cx, t, SYNTH)?;
    let run = JsValue::from_obj(cx.vm.new_object());
    set(cx.vm, t, RUN, run);
    let voice = cx.get_named(u, "voice")?;
    cx.root(voice);
    let number = |cx: &mut JsContext, k| -> JsResult<f32> {
        let v = cx.get_named(u, k)?;
        Ok(crate::js_host::idl_num(cx, v, true, k)? as f32)
    };
    let req = SpeechSynthRequest {
        text: text(cx, u, "text")?.unwrap_or_default(),
        language: text(cx, u, "lang")?.unwrap_or_default(),
        voice_uri: text(cx, voice, "voiceURI")?,
        pitch: number(cx, "pitch")?, rate: number(cx, "rate")?, volume: number(cx, "volume")?,
        sample_rate_hz: 48_000,
    };
    if internal(cx.vm, t, RUN) != run { return Ok(()); }
    let output = with_host(cx, |vm, h| {
        let doc = message_owner(vm, h).doc.unwrap_or(h.page.doc);
        #[cfg(feature = "audio")]
        let allowed = h.sub.audio.may_autoplay(h.config.audio_autoplay) && !h.playback_barred(doc);
        #[cfg(not(feature = "audio"))]
        let allowed = h.config.audio_autoplay == crate::AudioAutoplayPolicy::Allow;
        if !allowed || !h.policy_allows(doc, "autoplay") { return Ok(None); }
        let Some(backend) = service(h) else { return Ok(None) };
        let Some(output) = h.config.media_device_host.as_ref().and_then(|b| b.open_audio_output()) else { return Ok(None) };
        let muted = h.media_playback.tab_muted;
        output.set_muted(muted);
        Ok(Some((backend, output, muted)))
    })?;
    let Some((backend, output, muted)) = output else {
        return later(cx, 0, synthesis_failed, &[t, run]);
    };
    let samples = Arc::new(Slot::default());
    let playback = Playback { output, samples: samples.clone(), cursor: 0, timer_due: false, muted };
    let samples = Arc::downgrade(&samples);
    with_host(cx, |_, h| Ok(with_media(h, |m| m.playing.insert(id, playback))))?;
    submit(cx, &[t, run], play, synthesis_failed, move || {
        if samples.strong_count() == 0 { return Ok(Vec::new()); }
        let pcm = backend.synthesize(req).map_err(|e| format!("{e:?}"))?;
        if let Some(samples) = samples.upgrade() { samples.replace(Some(pcm)); }
        Ok(Vec::new())
    })
}

fn play(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, run) = (a[0], a[1]);
    if internal(cx.vm, t, RUN) != run { return Ok(JsValue::UNDEFINED); }
    let paused = internal(cx.vm, t, PAUSED) == JsValue::TRUE;
    let id = receiver(cx, t, SYNTH)?;
    let state = with_host(cx, |_, h| Ok(with_media(h, |m| {
        let player = m.playing.get_mut(&id)?;
        if player.muted != h.media_playback.tab_muted {
            player.muted = h.media_playback.tab_muted;
            player.output.set_muted(player.muted);
        }
        if a.len() == 2 { player.timer_due = false; }
        if paused || player.timer_due { return None; }
        player.samples.with(|pcm| {
            player.timer_due = true;
            let first = player.cursor == 0;
            let end = (player.cursor + 960).min(pcm.len());
            let mut out = [0.; 1920];
            for (dst, &sample) in out.chunks_exact_mut(2).zip(&pcm[player.cursor..end]) { dst.fill(sample); }
            if !player.muted { player.output.push_pcm_48k_stereo(&out[..(end - player.cursor) * 2]); }
            player.cursor = end;
            (first, end == pcm.len())
        })
    })))?;
    let Some((first, last)) = state else { return Ok(JsValue::UNDEFINED) };
    let obj = internal(cx.vm, t, QUEUE).as_obj().unwrap();
    if first { fire(cx, obj, "start", "Event", &[])?; }
    if internal(cx.vm, t, RUN) == run {
        later(cx, 20, if last { finish } else { play }, &[t, run])?;
    }
    Ok(JsValue::UNDEFINED)
}

fn finish(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, run) = (a[0], a[1]);
    if internal(cx.vm, t, RUN) != run { return Ok(JsValue::UNDEFINED); }
    let id = receiver(cx, t, SYNTH)?;
    with_host(cx, |_, h| Ok(with_media(h, |m| m.playing.remove(&id))))?;
    let item = cx.vm.host_internal_mut(t.as_obj().unwrap()).unwrap().remove(QUEUE);
    set(cx.vm, t, RUN, JsValue::NULL);
    fire(cx, item.as_obj().unwrap(), if a.len() > 2 { "error" } else { "end" }, "Event", &[])?;
    if internal(cx.vm, t, PAUSED) != JsValue::TRUE && internal(cx.vm, t, RUN).is_null() { begin(cx, t)?; }
    Ok(JsValue::UNDEFINED)
}

fn synthesis_failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    finish(cx, JsValue::UNDEFINED, &[a[0], a[1], JsValue::TRUE])
}

fn cancel(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t, SYNTH)?;
    let (vm, h) = host_parts(cx)?;
    with_media(h, |m| m.playing.remove(&id));
    let slots = vm.host_internal_mut(t.as_obj().unwrap()).unwrap();
    slots[RUN] = JsValue::NULL;
    slots.truncate(QUEUE);
    Ok(JsValue::UNDEFINED)
}

fn pause(cx: &mut JsContext, t: JsValue, paused: bool) -> JsResult<JsValue> {
    receiver(cx, t, SYNTH)?;
    if internal(cx.vm, t, PAUSED) != JsValue::from_bool(paused) {
        set(cx.vm, t, PAUSED, JsValue::from_bool(paused));
        if !internal(cx.vm, t, RUN).is_null() {
            if let Some(obj) = internal(cx.vm, t, QUEUE).as_obj() {
                fire(cx, obj, if paused { "pause" } else { "resume" }, "Event", &[])?;
            }
        }
        if !paused {
            let run = internal(cx.vm, t, RUN);
            if run.is_null() { begin(cx, t)?; } else { play(cx, JsValue::UNDEFINED, &[t, run, JsValue::FALSE])?; }
        }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || secure_origin(vm, h).is_err() { return; }
    let backend = h.config.speech.take();
    h.config.speech = Some(Arc::new(PageSpeech { backend, active: UiCell::new(Active::default()) }));
    on_page_hide(vm, h, |cx, _, _| with_host(cx, |_, h| {
        with_media(h, |m| *m = Active::default());
        Ok(JsValue::UNDEFINED)
    }));
    let recog = define_interface(vm, h, RECOG, "EventTarget", recognition_ctor);
    let ctor = own(vm, recog, "constructor");
    field(vm, vm.global, "webkitSpeechRecognition", ctor);
    event_handlers!(vm, recog; "start", "audiostart", "audioend", "speechstart", "speechend", "result", "error", "end");
    method(vm, recog, "start", 0, start);
    method(vm, recog, "stop", 0, stop);
    method(vm, recog, "abort", 0, |cx, t, _| end(cx, t, Some("aborted")));
    let event = define_interface(vm, h, "SpeechRecognitionEvent", "Event", illegal);
    slot_attributes!(vm, event, "results" "resultIndex");
    let error = define_interface(vm, h, "SpeechRecognitionErrorEvent", "Event", illegal);
    slot_attributes!(vm, error, "error");
    let u = define_interface(vm, h, UTTERANCE, "EventTarget", utterance);
    event_handlers!(vm, u; "start", "end", "error", "pause", "resume");
    let synth = define_interface(vm, h, SYNTH, "EventTarget", illegal);
    accessor(vm, vm.global, "speechSynthesis", Some(synthesis), None);
    method(vm, synth, "getVoices", 0, get_voices);
    method(vm, synth, "speak", 1, speak);
    method(vm, synth, "cancel", 0, cancel);
    method(vm, synth, "pause", 0, |cx, t, _| pause(cx, t, true));
    method(vm, synth, "resume", 0, |cx, t, _| pause(cx, t, false));
    accessor(vm, synth, "speaking", Some(|cx, t, _| { receiver(cx, t, SYNTH)?; Ok(JsValue::from_bool(!internal(cx.vm, t, RUN).is_null())) }), None);
    accessor(vm, synth, "pending", Some(|cx, t, _| {
        receiver(cx, t, SYNTH)?;
        let index = QUEUE + usize::from(!internal(cx.vm, t, RUN).is_null());
        Ok(JsValue::from_bool(!internal(cx.vm, t, index).is_undefined()))
    }), None);
    accessor(vm, synth, "paused", Some(|cx, t, _| { receiver(cx, t, SYNTH)?; Ok(internal(cx.vm, t, PAUSED)) }), None);
}
}
