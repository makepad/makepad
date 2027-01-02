//! The `whisper` backend: speech-to-text (the `stt` domain) through the
//! in-repo Whisper port — the wire side of the `stt.whisper` pipe a machine
//! node or LAN box publishes. This file only wraps the engine.
//!
//! Request: `{model: "whisper-large-v3-turbo", input_b64: <audio>,
//! input_content_type: "audio/wav", language: "en"}` -> one
//! `application/json` artifact, a [`TranscriptJson`]: the segments with
//! millisecond timing and the joined text. Any audio file the in-repo
//! decoders read (WAV, MP3, Ogg Vorbis, FLAC) is accepted; it is downmixed and
//! resampled to 16 kHz here, so a client never has to.

use crate::backend::{ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, ProgressSink};
use crate::error::AssetAiError;
use crate::protocol::{
    ForceAlignRequestJson, ForceWindowJson, TranscriptJson, TranscriptSegmentJson, FORCE_ALIGN_WINDOWS_INPUT, STT_MODE_FORCE_ALIGN,
    STT_MODE_WORDS,
};
use crate::speech::remote::{StreamFinal, StreamPartial, StreamReply, StreamRequest, FRAME_SAMPLES, STT_STREAM};
use crate::speech::stt_worker::{language_code, whisper_params, StreamBuffer};
use crate::speech::{SttConfig, STT_SAMPLE_RATE as WHISPER_SAMPLE_RATE};
use makepad_micro_serde::DeJson;
use makepad_micro_serde::SerJson;

/// One utterance handed to the engine: 16 kHz mono PCM plus the language.
pub struct TranscribeJob<'a> {
    pub samples_16k: &'a [f32],
    /// ISO 639-1, or `"auto"` to detect it from the audio.
    pub language: String,
    /// Text the model reads as the words just before (steers script and spelling); empty for none.
    pub prompt: String,
}

/// Pluggable recognition: the real path calls the makepad-ai-speech whisper engine; tests plug in
/// a closure.
pub type TranscribeFn =
    Box<dyn FnMut(&TranscribeJob) -> Result<Vec<TranscriptSegmentJson>, AssetAiError> + Send>;

enum Recognizer {
    Stub(TranscribeFn),
    #[cfg(feature = "stt")]
    Whisper(whisper_engine::WhisperEngine),
    #[cfg(feature = "stt")]
    Moonshine(MoonshineEngine),
}

pub struct WhisperBackend {
    model_id: String,
    recognizer: Recognizer,
}

impl WhisperBackend {
    /// Test/CI constructor: recognition is the given closure, no weights.
    pub fn with_stub(model_id: &str, recognize: TranscribeFn) -> Self {
        Self { model_id: model_id.to_string(), recognizer: Recognizer::Stub(recognize) }
    }

    #[cfg(feature = "stt")]
    pub fn new_whisper(model_id: &str) -> Self {
        Self { model_id: model_id.to_string(), recognizer: Recognizer::Whisper(whisper_engine::WhisperEngine::new()) }
    }

    #[cfg(feature = "stt")]
    pub fn new_moonshine(model_id: &str) -> Self {
        Self { model_id: model_id.to_string(), recognizer: Recognizer::Moonshine(MoonshineEngine::default()) }
    }
}

/// The Moonshine model behind the same requests, transcripts only.
#[cfg(feature = "stt")]
#[derive(Default)]
struct MoonshineEngine {
    loaded: Option<(makepad_ai_speech::moonshine::Moonshine, makepad_ai_speech::moonshine::MoonshineState)>,
}

#[cfg(feature = "stt")]
impl MoonshineEngine {
    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        if self.loaded.is_some() {
            return Ok(());
        }
        let files = ctx.ensure_files()?;
        let dir = files.first().and_then(|file| file.parent())
            .ok_or_else(|| AssetAiError::Backend("the registry lists no moonshine files".into()))?;
        let model = makepad_ai_speech::moonshine::Moonshine::load(dir).map_err(|e| AssetAiError::Backend(e.to_string()))?;
        self.loaded = Some((model, Default::default()));
        Ok(())
    }

    fn transcribe(&mut self, samples: &[f32], max_tokens: usize, cancel: &CancelToken) -> Result<Vec<TranscriptSegmentJson>, AssetAiError> {
        let (model, state) = self.loaded.as_mut()
            .ok_or_else(|| AssetAiError::Backend("moonshine used before ensure_loaded".into()))?;
        let segments = crate::speech::stt_worker::moonshine_segments(model, state, samples, max_tokens, &|| cancel.is_cancelled())
            .map_err(AssetAiError::Backend)?;
        Ok(segments.into_iter().map(|s| TranscriptSegmentJson { start_ms: s.start_ms, end_ms: s.end_ms, text: s.text }).collect())
    }
}

/// State of one `stt_stream` utterance. Drain all queued PCM into this
/// buffer before scheduling a decode, so a busy recognizer skips ahead.
pub struct SttStream {
    config: SttConfig,
    buffer: StreamBuffer,
}

impl SttStream {
    pub fn from_request(json: &str) -> Result<Self, AssetAiError> {
        let request = StreamRequest::deserialize_json_lenient(json)
            .map_err(|e| AssetAiError::Params(format!("bad STT stream request: {e:?}")))?;
        if request.mode != STT_STREAM {
            return Err(AssetAiError::Params("expected stt_stream mode".into()));
        }
        let mut config = SttConfig::os_voice_control();
        if let Some(language) = request.language {
            config.language = language;
        }
        config.prompt = request.prompt.unwrap_or_default();
        config.partial_results = request.partial_results.unwrap_or(config.partial_results);
        config.partial_interval_ms = request.partial_interval_ms.unwrap_or(config.partial_interval_ms);
        config.single_segment = request.single_segment.unwrap_or(config.single_segment);
        config.max_tokens = request.max_tokens.unwrap_or(config.max_tokens);
        if let Some(threshold) = request.silence_threshold {
            if !(0.0..=1.0).contains(&threshold) {
                return Err(AssetAiError::Params("invalid STT silence threshold".into()));
            }
            config.silence_threshold = Some(threshold);
        }
        Ok(Self { buffer: StreamBuffer::new(config.partial_interval_ms), config })
    }

    /// Whether [`ContentBackend::stt_stream`] has a decode to run now.
    pub fn due(&self, end: bool) -> bool {
        end || self.config.partial_results && self.buffer.partial_due()
    }

    /// Refuse a binary message that is not one frame of the wire.
    pub(crate) fn check_pcm16(bytes: &[u8]) -> Result<(), AssetAiError> {
        if bytes.is_empty() || bytes.len() % 2 != 0 || bytes.len() > FRAME_SAMPLES * 2 {
            return Err(AssetAiError::Params("expected up to 40 ms of mono PCM16 at 16 kHz".into()));
        }
        Ok(())
    }

    /// One 40 ms frame, or the remaining samples before the end marker.
    pub fn push_pcm16(&mut self, bytes: &[u8]) -> Result<(), AssetAiError> {
        Self::check_pcm16(bytes)?;
        let mut pcm = [0.0; FRAME_SAMPLES];
        for (sample, pair) in pcm.iter_mut().zip(bytes.chunks_exact(2)) {
            *sample = i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
        }
        self.buffer.push(&pcm[..bytes.len() / 2]);
        Ok(())
    }
}

impl WhisperBackend {
    fn recognize(
        &mut self, samples: &[f32], config: &SttConfig, cancel: &CancelToken,
    ) -> Result<TranscriptJson, AssetAiError> {
        cancel.check()?;
        let params = whisper_params(config);
        let segments = match &mut self.recognizer {
            Recognizer::Stub(recognize) => recognize(&TranscribeJob {
                samples_16k: samples, language: params.language, prompt: params.prompt,
            })?,
            Recognizer::Whisper(engine) => engine.transcribe(samples, params, cancel)?,
            Recognizer::Moonshine(engine) => engine.transcribe(samples, config.max_tokens, cancel)?,
        };
        cancel.check()?;
        let text = segments.iter().map(|s| s.text.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
        let language = match &self.recognizer {
            Recognizer::Stub(_) => None,
            Recognizer::Whisper(engine) => engine.detected_language(),
            Recognizer::Moonshine(_) => Some("en".to_string()),
        };
        Ok(TranscriptJson { text, segments, language })
    }
}

/// Decode the request's audio to 16 kHz mono: any file the in-repo decoders
/// read (WAV, MP3, Ogg Vorbis, FLAC; sniffed from the bytes).
fn decode_input(params: &GenerateParams) -> Result<Vec<f32>, AssetAiError> {
    if params.input_bytes.is_empty() {
        return Err(AssetAiError::Params("speech recognition needs `input_b64` audio (WAV, MP3, Ogg Vorbis or FLAC)".into()));
    }
    let audio = makepad_audio_decode::decode_any(&params.input_bytes)
        .map_err(|e| AssetAiError::Params(format!("input audio ({}): {e}", params.input_content_type)))?;
    let channels = audio.channels.max(1) as usize;
    if audio.rate == 0 || audio.frames() == 0 {
        return Err(AssetAiError::Params("input audio holds no samples".into()));
    }
    let samples: Vec<f32> = audio
        .pcm_interleaved_f32
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect();
    Ok(if audio.rate == WHISPER_SAMPLE_RATE {
        samples
    } else {
        crate::resample::resample_channel(&samples, audio.rate, WHISPER_SAMPLE_RATE)
    })
}

impl ContentBackend for WhisperBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        match &mut self.recognizer {
            Recognizer::Stub(_) => Ok(()),
            #[cfg(feature = "stt")]
            Recognizer::Whisper(engine) => engine.ensure_loaded(_ctx),
            #[cfg(feature = "stt")]
            Recognizer::Moonshine(engine) => engine.ensure_loaded(_ctx),
        }
    }

    fn is_resident(&self) -> bool {
        match &self.recognizer {
            Recognizer::Stub(_) => false,
            #[cfg(feature = "stt")]
            Recognizer::Whisper(engine) => engine.is_resident(),
            #[cfg(feature = "stt")]
            Recognizer::Moonshine(engine) => engine.loaded.is_some(),
        }
    }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        match &mut self.recognizer {
            Recognizer::Stub(_) => {}
            #[cfg(feature = "stt")]
            Recognizer::Whisper(engine) => engine.unload(),
            #[cfg(feature = "stt")]
            Recognizer::Moonshine(engine) => engine.loaded = None,
        }
        Ok(())
    }

    /// Run one due partial or the final on the speech worker. Hold GPU
    /// priority only while decoding, never while waiting for microphone data.
    fn stt_stream(
        &mut self, stream: &mut SttStream, end: bool, cancel: &CancelToken, gate: &crate::gpu_qos::PreemptGate,
    ) -> Result<Option<String>, AssetAiError> {
        cancel.check()?;
        if !stream.due(end) {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let all;
        let samples = if end {
            all = stream.buffer.take();
            all.as_slice()
        } else {
            stream.buffer.partial_window()
        };
        let answer = {
            let _voice = gate.acquire_realtime();
            self.recognize(samples, &stream.config, cancel)?
        };
        let reply = if end {
            let lang = answer.language.unwrap_or_else(|| language_code(&stream.config.language));
            let ms = started.elapsed().as_millis() as u64;
            StreamReply { result: Some(StreamFinal { text: answer.text, lang, ms }), ..Default::default() }
        } else {
            let (confirmed, tentative) = stream.buffer.stabilize(&answer.text);
            let partial = StreamPartial { confirmed: confirmed.to_string(), tentative: tentative.to_string() };
            StreamReply { partial: Some(partial), ..Default::default() }
        };
        Ok(Some(reply.serialize_json()))
    }

    fn generate(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        progress("decode", 0.05);
        let samples = decode_input(params)?;
        cancel.check()?;
        let mode = SttMode::of(&params.request_domain)?;
        if mode != SttMode::Transcript {
            return self.align(mode, params, &samples, &language_code(&params.language), progress, cancel);
        }
        let config = SttConfig { language: params.language.clone(), prompt: params.prompt.clone(), ..Default::default() };
        progress("transcribe", 0.1);
        let json = self.recognize(&samples, &config, cancel)?.serialize_json();
        progress("done", 1.0);
        Ok(vec![ArtifactData { content_type: "application/json", ext: "json", bytes: json.into_bytes() }])
    }
}

/// What an stt job answers, from the request's `domain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SttMode {
    /// The segments and the joined text ([`TranscriptJson`]).
    Transcript,
    /// Segments with timed words and their tokens ([`AlignedTranscriptJson`]).
    Words,
    /// Known tokens aligned over windows ([`ForceAlignJson`]).
    ForceAlign,
}

impl SttMode {
    fn of(domain: &str) -> Result<SttMode, AssetAiError> {
        match domain.trim() {
            "" | "stt" => Ok(SttMode::Transcript),
            STT_MODE_WORDS => Ok(SttMode::Words),
            STT_MODE_FORCE_ALIGN => Ok(SttMode::ForceAlign),
            other => Err(AssetAiError::Params(format!(
                "stt domain {other:?}: the answers are the transcript (no domain), \"{STT_MODE_WORDS}\" or \"{STT_MODE_FORCE_ALIGN}\""
            ))),
        }
    }
}

/// The force-align job's windows, checked against the decoded samples.
fn force_windows(params: &GenerateParams, samples: usize) -> Result<Vec<ForceWindowJson>, AssetAiError> {
    let input = params
        .inputs
        .iter()
        .find(|input| input.name == FORCE_ALIGN_WINDOWS_INPUT)
        .ok_or_else(|| AssetAiError::Params(format!("force_align needs the named input `{FORCE_ALIGN_WINDOWS_INPUT}` (application/json)")))?;
    let text = std::str::from_utf8(&input.bytes).map_err(|_| AssetAiError::Params("force_align windows are not UTF-8".into()))?;
    let request = ForceAlignRequestJson::deserialize_json(text).map_err(|e| AssetAiError::Params(format!("force_align windows: {e:?}")))?;
    for (index, window) in request.windows.iter().enumerate() {
        if window.start > window.end || window.end as usize > samples || window.tokens.is_empty() || window.lead_pad > 30 * WHISPER_SAMPLE_RATE as u64 {
            return Err(AssetAiError::Params(format!(
                "force_align window {index} ({}..{} after {} padding, {} tokens) is outside the {samples} input samples",
                window.start,
                window.end,
                window.lead_pad,
                window.tokens.len()
            )));
        }
    }
    Ok(request.windows)
}

/// One word as the engine times it.
pub struct WordTiming {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub score: f32,
}

impl WhisperBackend {
    fn align(
        &mut self,
        mode: SttMode,
        params: &GenerateParams,
        samples: &[f32],
        language: &str,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        let windows = if mode == SttMode::ForceAlign { force_windows(params, samples.len())? } else { Vec::new() };
        #[cfg(not(feature = "stt"))]
        {
            let _ = (windows, language, progress, cancel);
            Err(AssetAiError::Unavailable("word alignment needs the whisper engine (the `stt` feature)".into()))
        }
        #[cfg(feature = "stt")]
        {
            use crate::protocol::{AlignedSegmentJson, AlignedTranscriptJson, ForceAlignJson, ForcedWindowJson, WordSpanJson};
            let word_json = |word: &WordTiming| WordSpanJson { text: word.text.clone(), start_ms: word.start_ms, end_ms: word.end_ms, score: word.score };
            let Recognizer::Whisper(engine) = &mut self.recognizer else {
                return Err(AssetAiError::Unavailable("word alignment needs the whisper engine".into()));
            };
            let json = match mode {
                SttMode::Words => {
                    progress("transcribe with word timing", 0.1);
                    let segments = engine
                        .transcribe_aligned(samples, language, cancel)?
                        .into_iter()
                        .map(|segment| AlignedSegmentJson {
                            start_ms: segment.start_ms,
                            end_ms: segment.end_ms,
                            text: segment.text,
                            words: segment.words.iter().map(word_json).collect(),
                            tokens: segment.tokens,
                        })
                        .collect();
                    AlignedTranscriptJson { segments }.serialize_json()
                }
                SttMode::ForceAlign => {
                    let mut out = Vec::with_capacity(windows.len());
                    for (index, window) in windows.iter().enumerate() {
                        cancel.check()?;
                        progress(&format!("force align {}/{}", index + 1, windows.len()), 0.1 + 0.85 * index as f64 / windows.len().max(1) as f64);
                        let mut audio = vec![0.0f32; window.lead_pad as usize];
                        audio.extend_from_slice(&samples[window.start as usize..window.end as usize]);
                        let words = engine.force_align(&audio, &window.tokens, language)?;
                        out.push(ForcedWindowJson { words: words.map(|words| words.iter().map(word_json).collect()) });
                    }
                    ForceAlignJson { windows: out }.serialize_json()
                }
                SttMode::Transcript => unreachable!("the transcript is answered by generate"),
            };
            cancel.check()?;
            progress("done", 1.0);
            Ok(vec![ArtifactData { content_type: "application/json", ext: "json", bytes: json.into_bytes() }])
        }
    }
}

#[cfg(feature = "stt")]
mod whisper_engine {
    use super::{TranscriptSegmentJson, WordTiming};
    use crate::speech::stt_worker::{transcription_ctx, with_audio_ctx};
    use crate::backend::{BackendCtx, CancelToken};
    use crate::error::AssetAiError;
    use makepad_ai_speech::whisper::{WhisperModel, WhisperParams, WhisperState};
    use std::path::PathBuf;

    /// One segment of a word-timed transcription.
    pub struct AlignedSegment {
        pub start_ms: i64,
        pub end_ms: i64,
        pub text: String,
        pub words: Vec<WordTiming>,
        pub tokens: Vec<i32>,
    }

    /// The job's cancel as the transcription's stop: a cancelled job, or a service that stops
    /// (its jobs are cancelled), ends the transcription between encoder layers or tokens instead
    /// of after the whole of it (the caller's `cancel.check()` then answers Cancelled).
    fn abort(cancel: &CancelToken) -> makepad_ai_speech::whisper::Abort {
        let cancel = cancel.clone();
        makepad_ai_speech::whisper::Abort::new(move || cancel.is_cancelled())
    }

    fn timing(word: makepad_ai_speech::whisper::WordSpan) -> WordTiming {
        WordTiming { text: word.text, start_ms: word.start_ms, end_ms: word.end_ms, score: word.score }
    }

    pub struct WhisperEngine {
        model_path: Option<PathBuf>,
        loaded: Option<(WhisperModel, WhisperState)>,
    }

    impl WhisperEngine {
        pub fn new() -> Self {
            Self { model_path: None, loaded: None }
        }

        /// The registry file (downloaded on demand into the cache) or, as the
        /// dev fallback, the same chain the in-process session uses.
        pub fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            let path = match ctx.ensure_files() {
                Ok(files) => files
                    .into_iter()
                    .find(|f| f.extension().is_some_and(|e| e == "bin"))
                    .or_else(crate::speech::weights::whisper_model_path),
                Err(_) => crate::speech::weights::whisper_model_path(),
            }
            .ok_or_else(|| {
                AssetAiError::Backend(format!(
                    "whisper weights not found (expected {} in the cache stt/ dir or MAKEPAD_VOICE_MODEL)",
                    crate::speech::weights::WHISPER_MODEL_FILE
                ))
            })?;
            if self.model_path.as_ref() != Some(&path) {
                self.model_path = Some(path.clone());
                self.loaded = None;
            }
            if self.loaded.is_none() {
                let model = WhisperModel::load_file(&path.to_string_lossy())
                    .map_err(|e| AssetAiError::Backend(format!("whisper load {}: {e:?}", path.display())))?;
                let state = WhisperState::new(&model);
                self.loaded = Some((model, state));
            }
            Ok(())
        }

        pub fn is_resident(&self) -> bool {
            self.loaded.is_some()
        }

        /// The language the last `"auto"` transcription settled on.
        pub fn detected_language(&self) -> Option<String> {
            let (_, state) = self.loaded.as_ref()?;
            state.detected_language().map(|(code, _)| code.to_string())
        }

        pub fn unload(&mut self) {
            self.loaded = None;
            // The CUDA backend keeps Whisper's f32 weights on the device per
            // thread; without this an unloaded Whisper still holds ~4 GB.
            makepad_ai_speech::whisper::release_device_state();
        }

        /// The bake's word-timed transcription: cross-attention DTW over
        /// the alignment heads, greedy, no prompt, the model's own token
        /// limit per window.
        pub fn transcribe_aligned(&mut self, samples_16k: &[f32], language: &str, cancel: &CancelToken) -> Result<Vec<AlignedSegment>, AssetAiError> {
            let (model, state) = self
                .loaded
                .as_mut()
                .ok_or_else(|| AssetAiError::Backend("whisper used before ensure_loaded".into()))?;
            let mut params = WhisperParams::default();
            params.language = language.to_string();
            params.no_timestamps = false;
            params.single_segment = false;
            params.temperature = 0.0;
            params.suppress_blank = true;
            params.max_tokens = 0;
            params.abort = Some(abort(cancel));
            Ok(with_audio_ctx(1500, || state.transcribe_aligned(model, samples_16k, &params))
                .into_iter()
                .map(|segment| AlignedSegment {
                    start_ms: segment.start_ms,
                    end_ms: segment.end_ms,
                    text: segment.text,
                    words: segment.words.into_iter().map(timing).collect(),
                    tokens: segment.tokens,
                })
                .collect())
        }

        /// Teacher-forced alignment of `tokens` over `samples_16k`.
        pub fn force_align(&mut self, samples_16k: &[f32], tokens: &[i32], language: &str) -> Result<Option<Vec<WordTiming>>, AssetAiError> {
            let (model, state) = self
                .loaded
                .as_mut()
                .ok_or_else(|| AssetAiError::Backend("whisper used before ensure_loaded".into()))?;
            Ok(with_audio_ctx(1500, || state.force_align(model, samples_16k, tokens, language)).map(|words| words.into_iter().map(timing).collect()))
        }

        pub fn transcribe(&mut self, samples: &[f32], mut params: WhisperParams, cancel: &CancelToken) -> Result<Vec<TranscriptSegmentJson>, AssetAiError> {
            let (model, state) = self
                .loaded
                .as_mut()
                .ok_or_else(|| AssetAiError::Backend("whisper used before ensure_loaded".into()))?;
            params.abort = Some(abort(cancel));
            let ctx = transcription_ctx(samples.len(), params.single_segment);
            Ok(with_audio_ctx(ctx, || state.transcribe(model, samples, &params))
                .into_iter()
                .map(|s| TranscriptSegmentJson { start_ms: s.start_ms, end_ms: s.end_ms, text: s.text })
                .collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::GenerateParams;
    use crate::protocol::GenerateRequestJson;
    use makepad_micro_serde::DeJson;

    use crate::speech::{SttEvent, SttSession};
    use makepad_network::http_server::{start_http_server, HttpServer, HttpServerRequest, HttpServerResponse, HttpServerThread, WebSocketOut};
    use std::sync::mpsc;
    use std::time::Duration;

    struct SpeechHub {
        server: HttpServerThread,
        requests: mpsc::Receiver<HttpServerRequest>,
    }

    impl SpeechHub {
        fn start() -> (Self, SttSession) {
            let (request, requests) = mpsc::channel();
            let server = start_http_server(HttpServer {
                listen_address: ([127, 0, 0, 1], 0).into(),
                request,
                post_max_size: 1 << 20,
                post_max_size_overrides: Vec::new(),
                pre_admit_posts: false,
                client_ip_resolver: None,
                trusted_proxy: None,
                allowed_methods: None,
            }).unwrap();
            let session = SttSession::start(SttConfig {
                hubs: vec![format!("http://{}", server.local_addr())],
                prompt: "Notes".into(),
                ..SttConfig::os_voice_control()
            });
            let hub = Self { server, requests };
            hub.answer("/models", r#"{"models":[{"id":"test","domain":"stt","backend":"whisper","available":true,"gated":false,"state":"ready"}]}"#);
            assert!(matches!(session.recv_timeout(Duration::from_secs(1)), Some(SttEvent::Loading { .. })));
            assert!(matches!(session.recv_timeout(Duration::from_secs(1)), Some(SttEvent::Ready(_))));
            (hub, session)
        }

        fn next(&self) -> HttpServerRequest {
            self.requests.recv_timeout(Duration::from_secs(1)).expect("speech request")
        }

        fn answer(&self, path: &str, json: &str) -> String {
            let (url, tx, body) = match self.next() {
                HttpServerRequest::Get { headers, response_sender } => (headers.path, response_sender, Vec::new()),
                HttpServerRequest::Post { headers, response, body } => (headers.path, response, body),
                _ => panic!("expected HTTP request for {path}"),
            };
            assert_eq!(url, path);
            let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
            tx.send(HttpServerResponse::new(header, json.as_bytes().to_vec())).unwrap();
            String::from_utf8(body).unwrap()
        }
    }

    impl Drop for SpeechHub {
        fn drop(&mut self) {
            self.server.stop();
        }
    }

    #[test]
    fn streaming_ws_emits_partials_and_final() {
        let (hub, session) = SpeechHub::start();
        session.feed(vec![0.25; 123]);
        hub.answer("/health", r#"{"service":"makepad-asset-ai","version":"0.3.0","models_loaded":[],"realtime":["stt_stream"]}"#);
        let request = hub.answer("/realtime", r#"{"job_id":"one","ws_path":"/realtime/one"}"#);
        let mut stream = SttStream::from_request(&request).unwrap();
        assert!(stream.push_pcm16(&[1]).is_err());
        assert!(stream.push_pcm16(&[0; 1282]).is_err());
        let HttpServerRequest::ConnectWebSocket { headers, response_sender, .. } = hub.next() else { panic!("expected upgrade") };
        assert_eq!(headers.path, "/realtime/one");
        let gate = std::sync::Arc::new(crate::gpu_qos::PreemptGate::new());
        let check_gate = gate.clone();
        let mut backend = WhisperBackend::with_stub("test", Box::new(move |job| {
            assert!(check_gate.is_preempted());
            assert_eq!(job.prompt, "Notes");
            assert_eq!(job.language, "en");
            assert!(job.samples_16k.iter().all(|&s| s == 0.25));
            let text = match job.samples_16k.len() {
                4480 => "Open now",
                8960 => "Open Notes",
                8963 => "Open Notes.",
                count => panic!("unexpected sample count {count}"),
            };
            Ok(vec![TranscriptSegmentJson { start_ms: 0, end_ms: 0, text: text.into() }])
        }));
        let cancel = CancelToken::new();
        for (index, (prefix, tail)) in [("", "Open now"), ("Open", " Notes")].into_iter().enumerate() {
            session.feed(vec![0.25; if index == 0 { 4480 - 123 } else { 4480 }]);
            for i in 0..7 {
                let HttpServerRequest::BinaryMessage { data, .. } = hub.next() else { panic!("expected PCM") };
                assert_eq!(data.len(), 1280);
                stream.push_pcm16(&data).unwrap();
                let reply = backend.stt_stream(&mut stream, false, &cancel, &gate).unwrap();
                assert!(!gate.is_preempted());
                assert_eq!(reply.is_some(), i == 6);
                if let Some(json) = reply {
                    let words = StreamReply::deserialize_json(&json).unwrap().partial.unwrap();
                    assert_eq!((words.confirmed.as_str(), words.tentative.as_str()), (prefix, tail));
                    response_sender.send(WebSocketOut::Binary(json.into_bytes())).unwrap();
                }
            }
            assert_eq!(session.recv_timeout(Duration::from_secs(1)), Some(SttEvent::Partial(format!("{prefix}{tail}"))));
        }
        session.feed(vec![0.25; 3]);
        let id = session.end_utterance();
        let HttpServerRequest::BinaryMessage { data, .. } = hub.next() else { panic!("expected short tail") };
        assert_eq!(data.len(), 6);
        stream.push_pcm16(&data).unwrap();
        let HttpServerRequest::TextMessage { string, .. } = hub.next() else { panic!("expected end") };
        assert_eq!(string, crate::speech::remote::END_UTTERANCE);
        let json = backend.stt_stream(&mut stream, true, &cancel, &gate).unwrap().unwrap();
        assert!(json.contains(r#""final":{"text":"Open Notes.","lang":"en","ms":"#), "{json}");
        response_sender.send(WebSocketOut::Text(json)).unwrap();
        response_sender.send(WebSocketOut::Close).unwrap();
        let Some(SttEvent::Final { utterance, transcript, .. }) = session.recv_timeout(Duration::from_secs(1)) else { panic!("expected final") };
        assert_eq!(utterance, id);
        assert_eq!(transcript.text(), "Open Notes.");
        assert_eq!(transcript.language.as_deref(), Some("en"));
    }

    #[test]
    fn missing_stt_stream_falls_back_to_generate() {
        let (hub, session) = SpeechHub::start();
        // The first generation has reached the worker. Its samples must
        // never be joined to the next utterance, even on an older hub.
        session.feed(vec![0.25; 333]);
        hub.answer("/health", r#"{"service":"makepad-asset-ai","version":"0.3.0","models_loaded":[],"realtime":["audio_stream"]}"#);
        session.cancel();
        session.feed(vec![0.5; 640]);
        let id = session.end_utterance();
        let body = hub.answer("/generate", r#"{"job_id":"one"}"#);
        let request = GenerateRequestJson::deserialize_json(&body).unwrap();
        let params = GenerateParams::from_request(&request).unwrap();
        assert_eq!(decode_input(&params).unwrap().len(), 640);
        assert_eq!(params.prompt, "Notes");
        hub.answer("/job/one", r#"{"job_id":"one","state":"done","artifacts":[{"id":"text","url":"/artifact/text","content_type":"application/json"}]}"#);
        hub.answer("/artifact/text", r#"{"text":"Notes","segments":[{"start_ms":0,"end_ms":40,"text":"Notes"}]}"#);
        hub.answer("/job/one/discard", "{}");
        let Some(SttEvent::Final { utterance, transcript, .. }) = session.recv_timeout(Duration::from_secs(1)) else { panic!("expected fallback") };
        assert_eq!(utterance, id);
        assert_eq!(transcript.text(), "Notes");
    }

    fn params_with_wav(samples: &[f32], rate: u32, language: &str) -> GenerateParams {
        let wav = crate::wav::encode_wav_pcm16_mono(samples, rate);
        let request = GenerateRequestJson {
            model: "whisper-large-v3-turbo".into(),
            input_b64: Some(
                String::from_utf8(makepad_base64::base64_encode(&wav, &makepad_base64::BASE64_STANDARD)).unwrap(),
            ),
            input_content_type: Some("audio/wav".into()),
            language: Some(language.into()),
            ..Default::default()
        };
        GenerateParams::from_request(&request).unwrap()
    }

    #[test]
    fn transcribes_wav_input_to_a_json_transcript() {
        let mut seen_len = 0usize;
        let mut seen_lang = String::new();
        let mut backend = WhisperBackend::with_stub(
            "whisper-large-v3-turbo",
            Box::new(|job| {
                Ok(vec![TranscriptSegmentJson { start_ms: 0, end_ms: 500, text: format!("heard {} samples", job.samples_16k.len()) }])
            }),
        );
        let params = params_with_wav(&vec![0.1; 16_000], 16_000, "en-GB");
        let out = backend
            .generate(&params, &mut |_, _| {}, &CancelToken::new())
            .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content_type, "application/json");
        let json = TranscriptJson::deserialize_json(std::str::from_utf8(&out[0].bytes).unwrap()).unwrap();
        assert_eq!(json.text, "heard 16000 samples");
        assert_eq!(json.segments[0].end_ms, 500);
        let _ = (&mut seen_len, &mut seen_lang);
    }

    #[test]
    fn resamples_non_16k_input_and_bares_the_language() {
        let mut backend = WhisperBackend::with_stub(
            "whisper-large-v3-turbo",
            Box::new(|job| {
                Ok(vec![TranscriptSegmentJson { start_ms: 0, end_ms: 0, text: format!("{} {}", job.samples_16k.len(), job.language) }])
            }),
        );
        // One second at 48 kHz must arrive as one second at 16 kHz.
        let params = params_with_wav(&vec![0.0; 48_000], 48_000, "pt-BR");
        let out = backend.generate(&params, &mut |_, _| {}, &CancelToken::new()).unwrap();
        let json = TranscriptJson::deserialize_json(std::str::from_utf8(&out[0].bytes).unwrap()).unwrap();
        let (len, lang) = json.text.split_once(' ').unwrap();
        let len: usize = len.parse().unwrap();
        assert!((15_900..=16_100).contains(&len), "{len}");
        assert_eq!(lang, "pt");
    }

    #[test]
    fn alignment_modes_are_named_by_the_domain_and_check_their_windows() {
        assert_eq!(SttMode::of("").unwrap(), SttMode::Transcript);
        assert_eq!(SttMode::of("words").unwrap(), SttMode::Words);
        assert_eq!(SttMode::of("force_align").unwrap(), SttMode::ForceAlign);
        assert!(SttMode::of("lyrics").is_err());
        // The stub recognizer has no decoder to align with: a typed refusal.
        let mut backend = WhisperBackend::with_stub("whisper-large-v3-turbo", Box::new(|_| Ok(Vec::new())));
        let mut params = params_with_wav(&vec![0.0; 16_000], 16_000, "en");
        params.request_domain = "words".into();
        assert!(matches!(backend.generate(&params, &mut |_, _| {}, &CancelToken::new()), Err(AssetAiError::Unavailable(_))));
        // Windows must lie inside the decoded samples.
        let windows = |json: &str| {
            let mut params = params_with_wav(&vec![0.0; 16_000], 16_000, "en");
            params.inputs.push(crate::backend::NamedInput { name: "windows".into(), content_type: "application/json".into(), bytes: json.as_bytes().to_vec() });
            force_windows(&params, 16_000)
        };
        assert_eq!(windows(r#"{"windows":[{"start":0,"end":16000,"lead_pad":800,"tokens":[1,2]}]}"#).unwrap().len(), 1);
        assert!(windows(r#"{"windows":[{"start":0,"end":16001,"lead_pad":0,"tokens":[1]}]}"#).is_err());
        assert!(windows(r#"{"windows":[{"start":10,"end":5,"lead_pad":0,"tokens":[1]}]}"#).is_err());
        assert!(windows(r#"{"windows":[{"start":0,"end":5,"lead_pad":0,"tokens":[]}]}"#).is_err());
    }

    #[test]
    fn refuses_a_request_without_audio() {
        let mut backend = WhisperBackend::with_stub("whisper-large-v3-turbo", Box::new(|_| Ok(Vec::new())));
        let request = GenerateRequestJson { model: "whisper-large-v3-turbo".into(), ..Default::default() };
        let params = GenerateParams::from_request(&request).unwrap();
        assert!(backend.generate(&params, &mut |_, _| {}, &CancelToken::new()).is_err());
    }
}
