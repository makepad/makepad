//! Duplex voice on the hub's existing audio websocket. POST /realtime with
//! a continuous 48 kHz mic feed (including silence). Output is 24 kHz stereo
//! with identical channels. Start `prompt` with a task string, or a JSON
//! object containing `task`, `voice` and an OpenAI-style `tools` array.
//! Each `aux.data.events` array contains ordered notifications. The accompanying
//! PCM frame, if any, belongs to `aux.data.utterance_id`. Reply via
//! one `control.prompt` JSON string per audio step containing
//! `{"tool_results":[{"call_id":1,"result":"..."}]}`. Controls coalesce
//! between steps, so batch simultaneous replies. `reset` interrupts speech.

use crate::backend::{
    ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, LiveAudioIn, LiveAudioOut,
    LiveMediaKind, ProgressSink,
};
use crate::error::AssetAiError;
use crate::omni::{OmniEvent, OmniVoiceConfig, OmniVoiceSession, INPUT_HZ, OUTPUT_HZ};
use crate::realtime_audio::{AUDIO_CODEC_FRAME, AUDIO_SAMPLE_RATE_HZ};
use crate::speech::{PcmSpscRing, RtMonoDecimator};
use makepad_strict_json::{obj, parse_depth, s, Value, TOOL_JSON_DEPTH};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const INPUT_FRAME: usize = AUDIO_CODEC_FRAME * INPUT_HZ as usize / AUDIO_SAMPLE_RATE_HZ as usize;
const OUTPUT_FRAME: usize = AUDIO_CODEC_FRAME * OUTPUT_HZ as usize / AUDIO_SAMPLE_RATE_HZ as usize;
const _: () = assert!(INPUT_HZ == crate::speech::STT_SAMPLE_RATE);

pub(crate) struct OmniBackend {
    model_id: String,
    paths: Option<VerifiedPaths>,
    session: Option<OmniVoiceSession>,
    voice: String,
    prompt: String,
    input: Capture,
    events: Vec<OmniEvent>,
}

#[derive(PartialEq)]
struct VerifiedPaths {
    cache: PathBuf,
    thinker: PathBuf,
    encoder: PathBuf,
}

#[derive(Default)]
struct Capture {
    decimator: RtMonoDecimator,
    ring: PcmSpscRing<{ INPUT_FRAME.next_power_of_two() }>,
    pending: VecDeque<f32>,
}

impl Capture {
    fn feed(
        &mut self,
        stereo: Option<&[f32]>,
        max_queue_ms: u32,
        mut push: impl FnMut(&[f32]) -> usize,
    ) -> Result<usize, AssetAiError> {
        if let Some(pcm) = stereo {
            if pcm.len() != 2 * AUDIO_CODEC_FRAME {
                return Err(AssetAiError::Params("expected a 40 ms stereo frame".into()));
            }
            let mono = pcm.chunks_exact(2).map(|p| p[0] * 0.5 + p[1] * 0.5);
            self.decimator.push_mono(AUDIO_SAMPLE_RATE_HZ as f64, mono, &self.ring);
            let mut input = [0.0; INPUT_FRAME];
            let n = self.ring.pop_slice(&mut input);
            let written = if self.pending.is_empty() { push(&input[..n]) } else { 0 };
            self.pending.extend(&input[written..n]);
        }
        // The worker can be occupied loading the weights. Retain the suffix
        // of a short write under the same queue policy as the wire.
        while !self.pending.is_empty() {
            let n = push(self.pending.as_slices().0);
            if n == 0 { break }
            self.pending.drain(..n);
        }
        let limit = (max_queue_ms as usize).saturating_mul(INPUT_HZ as usize / 1000).max(INPUT_FRAME);
        let dropped = if max_queue_ms == 0 { 0 } else { self.pending.len().saturating_sub(limit) };
        if dropped > 0 {
            self.pending.drain(..dropped);
            eprintln!("omni: microphone queue overrun, skipped {dropped} samples");
        }
        Ok(dropped)
    }
}

fn parse_json(text: &str) -> Result<Value, AssetAiError> {
    parse_depth(text.as_bytes(), TOOL_JSON_DEPTH).map_err(|e| AssetAiError::Params(format!("omni: {e}")))
}

fn configure(config: &mut OmniVoiceConfig, prompt: &str) -> Result<(), AssetAiError> {
    if !prompt.trim_start().starts_with('{') {
        if !prompt.is_empty() { config.task = prompt.to_owned(); }
        return Ok(());
    }
    let options = parse_json(prompt)?;
    if let Some(task) = options.get("task") {
        config.task = task.as_str().ok_or_else(|| AssetAiError::Params("task must be text".into()))?.to_owned();
    }
    if let Some(voice) = options.get("voice") {
        let name = voice.as_str().ok_or_else(|| AssetAiError::Params("voice must be text".into()))?;
        config.voice = crate::kokoro_backend::normalize_voice(name).map_err(|e| AssetAiError::Params(e.to_string()))?;
    }
    if let Some(tools) = options.get("tools") {
        if tools.as_arr().is_none() {
            return Err(AssetAiError::Params("tools must be an array".into()));
        }
        config.tools_json = tools.to_json();
    }
    Ok(())
}

fn tool_results(prompt: &str) -> Result<Vec<(u64, String)>, AssetAiError> {
    let update = parse_json(prompt)?;
    let results = update.get("tool_results").and_then(Value::as_arr)
        .ok_or_else(|| AssetAiError::Params("expected tool_results on a running voice session".into()))?;
    results.iter().map(|item| {
        let id = item.get("call_id").and_then(Value::as_u64)
            .ok_or_else(|| AssetAiError::Params("expected numeric call_id".into()))?;
        let result = item.get("result").ok_or_else(|| AssetAiError::Params("missing tool result".into()))?;
        Ok((id, result.as_str().map_or_else(|| result.to_json(), str::to_owned)))
    }).collect()
}

fn aux(events: &mut Vec<OmniEvent>, dropped: usize, playback: Option<u64>) -> Result<Option<String>, AssetAiError> {
    if events.is_empty() && dropped == 0 {
        return Ok(playback.map(|id| format!(r#"{{"events":[],"utterance_id":{id}}}"#)));
    }
    let mut messages = Vec::new();
    let speech = |kind: &str, id| obj(vec![("type", s(kind)), ("utterance_id", Value::Int(id as i64))]);
    for event in events.drain(..) {
        messages.push(match event {
            OmniEvent::Ready => obj(vec![("type", s("ready"))]),
            OmniEvent::Error(message) => return Err(AssetAiError::Backend(message)),
            OmniEvent::Warning(message) => obj(vec![("type", s("warning")), ("message", s(message))]),
            OmniEvent::SilentUnitDropped => obj(vec![("type", s("silent_unit_dropped"))]),
            OmniEvent::SilentWindowEvicted => obj(vec![("type", s("silent_window_evicted"))]),
            OmniEvent::SpeechStarted { utterance_id } => speech("speech_started", utterance_id),
            OmniEvent::SpeechEnded { utterance_id } => speech("speech_ended", utterance_id),
            OmniEvent::BargeIn { utterance_id } => speech("barge_in", utterance_id),
            OmniEvent::ToolCall { call_id, name, arguments } => obj(vec![
                ("type", s("tool_call")), ("call_id", Value::Int(call_id as i64)),
                ("name", s(name)), ("arguments", parse_json(&arguments)?),
            ]),
        });
    }
    if dropped > 0 {
        messages.push(obj(vec![("type", s("input_overrun")), ("samples", Value::Int(dropped as i64))]));
    }
    let mut fields = vec![("events", Value::Arr(messages))];
    if let Some(id) = playback { fields.push(("utterance_id", Value::Int(id as i64))); }
    Ok(Some(obj(fields).to_json()))
}

impl OmniBackend {
    pub(crate) fn new(model: &str) -> Self {
        Self {
            model_id: model.to_owned(), paths: None, session: None, voice: String::new(),
            prompt: String::new(), input: Capture::default(), events: Vec::with_capacity(OmniVoiceSession::POLL_CAPACITY),
        }
    }

    fn open(&mut self, prompt: &str) -> Result<(), AssetAiError> {
        let paths = self.paths.as_ref().ok_or_else(|| AssetAiError::Backend("omni is not loaded".into()))?;
        let mut config = OmniVoiceConfig::new(&paths.cache, paths.thinker.clone(), paths.encoder.clone());
        configure(&mut config, prompt)?;
        // A new job can reuse the weights, never the previous caller's
        // microphone, recurrent state, tool replies or pending playback.
        self.input = Capture::default();
        self.prompt.clear();
        self.prompt.push_str(prompt);
        self.events.clear();
        if let Some(session) = self.session.as_mut().filter(|_| self.voice == config.voice) {
            if session.reset(config.task.clone(), config.tools_json.clone()).is_ok() { return Ok(()) }
        }
        self.session = None;
        self.voice.clone_from(&config.voice);
        self.session = Some(OmniVoiceSession::preferred(config).map_err(AssetAiError::Backend)?);
        Ok(())
    }
}

impl ContentBackend for OmniBackend {
    fn model_id(&self) -> &str { &self.model_id }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        ctx.cancel.check()?;
        // The voice and system prefill are selected by the first live frame.
        let paths = VerifiedPaths {
            cache: ctx.cache_dir.to_path_buf(),
            thinker: ctx.path_by_role("llm-gguf")?,
            encoder: ctx.path_by_role("audio-encoder")?,
        };
        if self.paths.as_ref() != Some(&paths) {
            self.unload()?;
            self.paths = Some(paths);
        }
        Ok(())
    }

    fn is_resident(&self) -> bool { self.session.is_some() }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        self.session = None;
        self.paths = None;
        self.events.clear();
        self.input = Capture::default();
        self.prompt.clear();
        Ok(())
    }

    fn generate(&mut self, _: &GenerateParams, _: ProgressSink, _: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
        Err(AssetAiError::Params("omni voice requires POST /realtime".into()))
    }

    fn live_supported(&self) -> bool { true }
    fn live_requires_image(&self) -> bool { false }
    fn live_media_kind(&self) -> LiveMediaKind { LiveMediaKind::Audio }

    fn live_audio_step(&mut self, frame: LiveAudioIn<'_>, cancel: &CancelToken) -> Result<LiveAudioOut, AssetAiError> {
        cancel.check()?;
        let start = Instant::now();
        if frame.sample_rate_hz != AUDIO_SAMPLE_RATE_HZ {
            return Err(AssetAiError::Params("omni wire input must be 48 kHz".into()));
        }
        if frame.frame_index == 0 { self.open(&frame.config.prompt)?; }
        let session = self.session.as_mut().ok_or_else(|| AssetAiError::Backend("missing omni stream start".into()))?;
        if frame.reset { session.barge_in(); }
        if self.prompt != frame.config.prompt {
            for (id, result) in tool_results(&frame.config.prompt)? {
                session.push_tool_result(id, result)
                    .map_err(|e| AssetAiError::Backend(format!("cannot deliver tool result {id}: {e}")))?;
            }
            self.prompt.clone_from(&frame.config.prompt);
        }
        let dropped = self.input.feed(frame.pcm_stereo, frame.config.audio.max_queue_ms, |pcm| session.push_pcm(pcm))?;
        session.poll(&mut self.events);
        let mut output = [0.0; OUTPUT_FRAME];
        let (utterance, count) = session.pop_pcm_tagged(&mut output);
        let aux_json = aux(&mut self.events, dropped, (count > 0).then_some(utterance))
            .inspect_err(|_| self.session = None)?;
        let pcm_stereo = if count == 0 {
            Arc::default()
        } else {
            let mut stereo = [0.0; 2 * OUTPUT_FRAME];
            for (pair, sample) in stereo.chunks_exact_mut(2).zip(&output[..count]) {
                pair.fill(*sample);
            }
            Arc::from(&stereo[..2 * count])
        };
        Ok(LiveAudioOut {
            pcm_stereo, sample_rate_hz: OUTPUT_HZ, aux_json,
            model_ms: start.elapsed().as_secs_f64() * 1000.,
            encode_ms: 0., transformer_ms: 0., decode_ms: 0.,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{backend_compiled, backend_live_media_kind, backend_live_supported, create_backend, LiveParams};
    use crate::protocol::RealtimeRequestJson;
    use crate::realtime::RealtimeSession;
    use crate::realtime_wire::{encode_audio_frame, AudioFrameHeader, AudioFrameKind};

    #[test]
    fn fatal_error_releases_session_and_same_voice_open_recovers_from_a_dead_worker() {
        let mut backend = OmniBackend::new("minicpm-o-5.5-q4");
        backend.paths = Some(VerifiedPaths { cache: PathBuf::new(), thinker: PathBuf::new(), encoder: PathBuf::new() });
        backend.voice = "test_voice".into();
        backend.session = Some(OmniVoiceSession::failed_for_test("worker failed"));
        let frame = LiveAudioIn {
            pcm_stereo: None, sample_rate_hz: AUDIO_SAMPLE_RATE_HZ, frame_index: 1, reset: false,
            buffered_in_ms: 0., dropped_frames: 0, overruns: 0, config: &Default::default(),
        };
        assert!(matches!(backend.live_audio_step(frame, &CancelToken::new()),
            Err(AssetAiError::Backend(message)) if message == "worker failed"));
        assert!(!backend.is_resident());

        // A new caller can arrive before the previous worker's error was polled.
        backend.session = Some(OmniVoiceSession::failed_for_test("unread error"));
        backend.open(r#"{"voice":"test_voice"}"#).unwrap();
        assert_eq!(backend.session.as_ref().unwrap().generation(), 1);
    }

    #[test]
    fn realtime_admission_and_websocket_audio_agree() {
        let registry = crate::registry::embedded_registry();
        for tier in ["minicpm-o-5.5-q4", "minicpm-o-5.5-q8", "minicpm-o-5.5-q3"] {
            let model = registry.find(tier).unwrap();
            assert!(model.available && backend_compiled(&model.backend) && backend_live_supported(model));
            let backend = create_backend(model).unwrap();
            assert!(backend.live_supported() && !backend.live_requires_image() && !backend.is_resident());
            assert_eq!(backend.live_media_kind(), LiveMediaKind::Audio);
            let request = RealtimeRequestJson { model: tier.to_string(), ..Default::default() };
            let params = LiveParams::from_request_for(&request, backend_live_media_kind(model)).unwrap();
            let wire = RealtimeSession::new("voice".into(), &params);
            let header = AudioFrameHeader {
                kind: AudioFrameKind::Pcm16, channels: 1, frames_per_ch: 1920, sample_rate_hz: 48_000, frame_index: 0,
            };
            let payload = [0u8, 64].repeat(1920);
            wire.handle_binary(&encode_audio_frame(header, &payload)).unwrap();
            let input = wire.audio().unwrap().try_pop_frame().unwrap();
            let mut captured = Vec::new();
            Capture::default().feed(Some(&input), 320, |samples| {
                captured.extend_from_slice(samples);
                samples.len()
            }).unwrap();
            assert_eq!(captured.len(), 640);
            assert!(captured[1..].iter().all(|v| (*v - 0.5).abs() < 1e-6));
            let update = obj(vec![("type", s("control")), ("reset", Value::Bool(true)),
                ("prompt", s(r#"{"tool_results":[{"call_id":7,"result":{"speed":2}},{"call_id":8,"result":"ok"}]}"#))]);
            wire.handle_text(&update.to_json()).unwrap();
            let snapshot = wire.snapshot_and_take_reset();
            assert!(snapshot.reset && !wire.snapshot_and_take_reset().reset);
            assert_eq!(tool_results(&snapshot.config.prompt).unwrap(), [(7, r#"{"speed":2}"#.to_owned()), (8, "ok".to_owned())]);
        }
    }

    #[test]
    fn open_prompt_accepts_a_task_or_structured_voice_options() {
        let mut config = OmniVoiceConfig::from_cache(std::path::Path::new("weights"), "minicpm-o-5.5-q4").unwrap();
        configure(&mut config, "Listen for questions").unwrap();
        assert_eq!(config.task, "Listen for questions");
        configure(&mut config, r#"{"task":"Answer briefly","voice":"af_sky","tools":[]}"#).unwrap();
        assert_eq!(config.task, "Answer briefly");
        assert_eq!(config.voice, "af_sky");
        assert_eq!(config.tools_json, "[]");
        assert!(configure(&mut config, r#"{"voice":"../voice.mkvoice"}"#).is_err());
        assert!(configure(&mut config, r#"{"tools":"invalid"}"#).is_err());
    }

    #[test]
    fn capture_preserves_partial_writes_and_reports_overruns() {
        let mut capture = Capture::default();
        let frame = [0.25; AUDIO_CODEC_FRAME * 2];
        let mut room = 200;
        assert_eq!(capture.feed(Some(&frame), 0, |pcm| {
            let written = pcm.len().min(room);
            room -= written;
            written
        }).unwrap(), 0);
        assert_eq!(capture.pending.len(), 440);
        assert_eq!(capture.feed(Some(&frame), 0, |_| 0).unwrap(), 0);
        assert_eq!(capture.pending.len(), 1080);
        assert_eq!(capture.feed(None, 40, |_| 0).unwrap(), 440);
        let mut recovered = 0;
        capture.feed(None, 40, |pcm| {
            assert!(pcm.iter().all(|v| (*v - 0.25).abs() < 1e-6));
            recovered += pcm.len();
            pcm.len()
        }).unwrap();
        assert_eq!(recovered, 640);
    }

    #[test]
    fn aux_keeps_spoken_audio_and_typed_tools_separate() {
        let mut events = vec![
            OmniEvent::SpeechStarted { utterance_id: 8 },
            OmniEvent::ToolCall { call_id: 9, name: "lookup".into(), arguments: r#"{"place":"London","count":1}"#.into() },
        ];
        let message = parse_json(&aux(&mut events, 0, Some(8)).unwrap().unwrap()).unwrap();
        assert_eq!(message.get("utterance_id").and_then(Value::as_u64), Some(8));
        let ordered = message.get("events").and_then(Value::as_arr).unwrap();
        assert_eq!(ordered[0].get("type").and_then(Value::as_str), Some("speech_started"));
        assert_eq!(ordered[1].get("call_id").and_then(Value::as_u64), Some(9));
        assert_eq!(ordered[1].get("arguments").unwrap().get("count").and_then(Value::as_u64), Some(1));
        assert_eq!(aux(&mut events, 0, None).unwrap(), None);
        assert!(tool_results(r#"{"tool_results":[{"call_id":7}]}"#).is_err());
    }

    #[test]
    fn websocket_delivers_a_call_with_no_pcm_frame() {
        use makepad_network::http_server::WebSocketOut;

        struct SilentCall<'a>(&'a RealtimeSession);
        impl ContentBackend for SilentCall<'_> {
            fn model_id(&self) -> &str { "voice" }
            fn ensure_loaded(&mut self, _: &mut BackendCtx) -> Result<(), AssetAiError> { Ok(()) }
            fn generate(&mut self, _: &GenerateParams, _: ProgressSink, _: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
                unreachable!()
            }
            fn live_audio_step(&mut self, _: LiveAudioIn<'_>, _: &CancelToken) -> Result<LiveAudioOut, AssetAiError> {
                self.0.request_stop();
                let mut events = vec![OmniEvent::ToolCall { call_id: 17, name: "lookup".into(), arguments: "{}".into() }];
                Ok(LiveAudioOut {
                    pcm_stereo: Arc::default(), sample_rate_hz: OUTPUT_HZ, aux_json: aux(&mut events, 0, None)?,
                    model_ms: 0., encode_ms: 0., transformer_ms: 0., decode_ms: 0.,
                })
            }
        }

        let open = RealtimeRequestJson { model: "voice".into(), loop_mode: Some("feedback".into()), ..Default::default() };
        let params = LiveParams::from_request_for(&open, LiveMediaKind::Audio).unwrap();
        let wire = RealtimeSession::new("voice".into(), &params);
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(wire.add_socket(1, tx));
        crate::realtime_audio::run_live_audio(&wire, &mut SilentCall(&wire), &CancelToken::new(), |_, _, _, _| {}).unwrap();
        let WebSocketOut::TrackedBinary(message, _) = rx.try_recv().unwrap() else { panic!("expected aux") };
        let packet = parse_json(std::str::from_utf8(&message).unwrap()).unwrap();
        assert_eq!(packet.get("type").and_then(Value::as_str), Some("aux"));
        let events = packet.get("data").unwrap().get("events").unwrap().as_arr().unwrap();
        assert_eq!(events[0].get("call_id").and_then(Value::as_u64), Some(17));
        let WebSocketOut::TrackedBinary(stats, _) = rx.try_recv().unwrap() else { panic!("expected stats") };
        assert!(std::str::from_utf8(&stats).unwrap().contains("\"type\":\"stats\""));
        assert!(rx.try_recv().is_err());
    }
}
