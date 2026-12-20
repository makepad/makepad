#![forbid(unsafe_code)]

//! Speech runs on a host worker. Each session owns its VAD and decoder state.
//! Only immutable model weights survive the end of a recognition session.

use makepad_web_media_host::ai_taps::AiTapGate;
use makepad_web_types::ai::{
    SpeechBackend, SpeechError, SpeechRecogConfig, SpeechSynthRequest, SpeechTranscriptEvent, SpeechVoiceInfo,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(feature = "speech")]
use makepad_ai_speech::{kokoro::KokoroSpeaker, vad::SileroVad, whisper};

const VAD_SAMPLES: usize = 512;
const SAMPLES_PER_MS: u64 = 16;

enum Models {
    Stub,
    #[cfg(feature = "speech")]
    Local {
        whisper: Arc<whisper::WhisperModel>,
        vad: Vec<u8>,
        speaker: Option<Mutex<Box<KokoroSpeaker>>>,
    },
}

enum Decoder {
    Stub,
    #[cfg(feature = "speech")]
    Local {
        vad: Box<SileroVad>,
        model: Arc<whisper::WhisperModel>,
        state: whisper::WhisperState,
    },
}

struct Recognition {
    config: SpeechRecogConfig,
    decoder: Decoder,
    pending: Vec<f32>,
    speech: Vec<f32>,
    elapsed: u64,
    start: u64,
    silent: usize,
    ended: bool,
}

struct Session {
    state: Mutex<Recognition>,
    cancelled: AtomicBool,
    gate: Option<Arc<AiTapGate>>,
}

impl Session {
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.gate.as_ref().is_some_and(|gate| !gate.is_live())
    }
}

impl Recognition {
    fn push(&mut self, session: &Arc<Session>, mut samples: &[f32])
        -> Result<Vec<SpeechTranscriptEvent>, SpeechError>
    {
        let mut events = Vec::new();
        while !samples.is_empty() && !self.ended {
            if session.cancelled() { return Err(SpeechError::Aborted); }
            let n = samples.len().min(VAD_SAMPLES - self.pending.len());
            self.pending.extend_from_slice(&samples[..n]);
            samples = &samples[n..];
            if self.pending.len() < VAD_SAMPLES { break; }
            let voiced = match &mut self.decoder {
                Decoder::Stub => self.pending.iter().any(|x| x.abs() >= 0.01),
                #[cfg(feature = "speech")]
                Decoder::Local { vad, .. } => vad.process_chunk(&self.pending) >= 0.5,
            };
            if voiced {
                if self.speech.is_empty() { self.start = self.elapsed; }
                self.silent = 0;
            } else {
                self.silent = self.silent.saturating_add(1);
            }
            if voiced || !self.speech.is_empty() {
                self.speech.extend_from_slice(&self.pending);
            }
            self.pending.clear();
            self.elapsed += VAD_SAMPLES as u64;
            if self.speech.is_empty() { continue; }
            // Keep short pauses within an utterance, and split continuous
            // speech at Whisper's 30-second input window.
            let stub = matches!(self.decoder, Decoder::Stub);
            let final_result = self.silent >= (if stub { 1 } else { 10 }) || self.speech.len() >= 30 * 16_000;
            if final_result || (self.config.interim_results && (stub || self.speech.len() % (32 * VAD_SAMPLES) == 0)) {
                if let Some(event) = self.transcribe(session, final_result)? { events.push(event); }
            }
        }
        Ok(events)
    }

    fn transcribe(&mut self, session: &Arc<Session>, is_final: bool)
        -> Result<Option<SpeechTranscriptEvent>, SpeechError>
    {
        if session.cancelled() { return Err(SpeechError::Aborted); }
        if self.speech.is_empty() { return Ok(None); }
        let (text, confidence) = match &mut self.decoder {
            Decoder::Stub => ("speech".to_owned(), 1.0),
            #[cfg(feature = "speech")]
            Decoder::Local { model, state, .. } => {
                let active = session.clone();
                let lang = self.config.language.split('-').next().filter(|s| !s.is_empty()).unwrap_or("auto");
                let params = whisper::WhisperParams {
                    language: lang.to_ascii_lowercase(),
                    abort: Some(whisper::Abort::new(move || active.cancelled())),
                    ..Default::default()
                };
                let segments = state.transcribe(model, &self.speech, &params);
                let text: String = segments.into_iter().map(|segment| segment.text).collect();
                // Whisper does not expose a confidence for the aggregate text.
                (text.trim().to_owned(), 0.0)
            }
        };
        if session.cancelled() { return Err(SpeechError::Aborted); }
        if is_final {
            self.speech.clear();
            self.ended = !self.config.continuous;
        }
        Ok((!text.is_empty()).then_some(SpeechTranscriptEvent {
            text, confidence, is_final, start_ms: self.start / SAMPLES_PER_MS, end_ms: self.elapsed / SAMPLES_PER_MS,
        }))
    }
}

pub struct HostSpeechBackend {
    models: Models,
    sessions: Mutex<HashMap<u64, Arc<Session>>>,
    next_id: AtomicU64,
    spoken: AtomicU64,
}

impl HostSpeechBackend {
    fn new(models: Models) -> Self {
        Self {
            models, sessions: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1), spoken: AtomicU64::new(0),
        }
    }

    /// Explicit deterministic recognizer for tests. Never a production fallback.
    pub fn with_stub() -> Self { Self::new(Models::Stub) }

    /// Model paths come from the host. This never resolves remote assets.
    #[cfg(feature = "speech")]
    pub fn from_local_models(whisper_path: &str, vad_path: &str, kokoro: Option<(&str, &str)>)
        -> Result<Self, SpeechError>
    {
        let vad = std::fs::read(vad_path).map_err(|_| SpeechError::Unavailable)?;
        SileroVad::from_onnx_bytes(&vad).map_err(|_| SpeechError::Unavailable)?;
        let model = whisper::WhisperModel::load_file(whisper_path).map_err(|_| SpeechError::Unavailable)?;
        let speaker = kokoro.map(|(model, voice)| {
            KokoroSpeaker::load_with_voice(model, voice)
                .map(|s| Mutex::new(Box::new(s))).map_err(|_| SpeechError::VoiceUnavailable)
        }).transpose()?;
        let current = whisper::gpu_pacing();
        whisper::set_gpu_pacing(whisper::GpuPacing {
            pieces_per_layer: current.pieces_per_layer.max(2), duty: current.duty.min(0.5),
        });
        Ok(Self::new(Models::Local { whisper: Arc::new(model), vad, speaker }))
    }

    pub fn live_sessions(&self) -> usize {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn utterances_spoken(&self) -> u64 { self.spoken.load(Ordering::Relaxed) }

    pub(crate) fn start(&self, config: SpeechRecogConfig, gate: Option<Arc<AiTapGate>>) -> Result<u64, SpeechError> {
        if config.max_alternatives == 0 { return Err(SpeechError::InvalidInput); }
        let decoder = match &self.models {
            Models::Stub => Decoder::Stub,
            #[cfg(feature = "speech")]
            Models::Local { whisper, vad, .. } => Decoder::Local {
                vad: Box::new(SileroVad::from_onnx_bytes(vad).map_err(|_| SpeechError::Unavailable)?),
                model: whisper.clone(), state: whisper::WhisperState::new(whisper),
            },
        };
        let session = Arc::new(Session {
            state: Mutex::new(Recognition {
                config, decoder, pending: Vec::with_capacity(VAD_SAMPLES), speech: Vec::new(),
                elapsed: 0, start: 0, silent: 0, ended: false,
            }),
            gate, cancelled: AtomicBool::new(false),
        });
        if session.cancelled() { return Err(SpeechError::Aborted); }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(id, session);
        Ok(id)
    }
}

impl SpeechBackend for HostSpeechBackend {

    fn stt_available(&self) -> bool { true }

    fn start_recognition(&self, cfg: SpeechRecogConfig) -> Result<u64, SpeechError> { self.start(cfg, None) }

    fn push_pcm_16k(&self, id: u64, samples: &[f32]) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> {
        if samples.iter().any(|sample| !sample.is_finite()) { return Err(SpeechError::InvalidInput); }
        let session = self.sessions.lock().unwrap_or_else(|e| e.into_inner())
            .get(&id).cloned().ok_or(SpeechError::InvalidSession)?;
        let mut state = session.state.try_lock().map_err(|_| SpeechError::InvalidSession)?;
        state.push(&session, samples)
    }

    fn cancel_recognition(&self, id: u64) {
        let session = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        if let Some(session) = session {
            session.cancelled.store(true, Ordering::Release);
        }
    }

    fn stop_recognition(&self, id: u64) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> {
        let session = self.sessions.lock().unwrap_or_else(|e| e.into_inner())
            .remove(&id).ok_or(SpeechError::InvalidSession)?;
        let Ok(mut state) = session.state.try_lock() else {
            session.cancelled.store(true, Ordering::Release);
            return Err(SpeechError::Aborted);
        };
        if session.cancelled() { return Err(SpeechError::Aborted); }
        let mut events = Vec::new();
        if !state.pending.is_empty() {
            let left = VAD_SAMPLES - state.pending.len();
            events = state.push(&session, &[0.0; VAD_SAMPLES][..left])?;
        }
        events.extend(state.transcribe(&session, true)?);
        Ok(events)
    }

    fn list_voices(&self) -> Vec<SpeechVoiceInfo> {
        let (uri, name) = match &self.models {
            Models::Stub => ("local:stub", "Test voice"),
            #[cfg(feature = "speech")]
            Models::Local { speaker: None, .. } => return Vec::new(),
            #[cfg(feature = "speech")]
            Models::Local { .. } => ("local:kokoro", "Kokoro"),
        };
        vec![SpeechVoiceInfo {
            voice_uri: uri.into(), name: name.into(), language: "en-US".into(), local_service: true, is_default: true,
        }]
    }

    fn synthesize(&self, req: SpeechSynthRequest) -> Result<Vec<f32>, SpeechError> {
        if req.text.trim().is_empty() || !(8000..=192000).contains(&req.sample_rate_hz)
            || !(0.1..=10.0).contains(&req.rate) || !(0.0..=2.0).contains(&req.pitch)
            || !(0.0..=1.0).contains(&req.volume)
        {
            return Err(SpeechError::InvalidInput);
        }
        if let Some(uri) = req.voice_uri.as_deref().filter(|s| !s.is_empty()) {
            if !self.list_voices().iter().any(|voice| voice.voice_uri == uri) {
                return Err(SpeechError::VoiceUnavailable);
            }
        }
        let pcm = match &self.models {
            Models::Stub => (0..req.sample_rate_hz / 10).map(|i| {
                (std::f32::consts::TAU * 220.0 * req.pitch * i as f32 / req.sample_rate_hz as f32).sin() * req.volume
            }).collect(),
            #[cfg(feature = "speech")]
            Models::Local { speaker, .. } => {
                let mut speaker = speaker.as_ref().ok_or(SpeechError::VoiceUnavailable)?
                    .lock().unwrap_or_else(|e| e.into_inner());
                let audio = speaker.synthesize_with_speed(&req.text, req.rate)
                    .map_err(|_| SpeechError::ExecutionFailed("Kokoro synthesis failed".into()))?;
                let step = f64::from(audio.sample_rate) / f64::from(req.sample_rate_hz);
                let len = (audio.samples.len() as f64 / step).floor() as usize;
                (0..len).map(|i| {
                    let pos = i as f64 * step;
                    let j = pos as usize;
                    let x = audio.samples[j];
                    let y = audio.samples.get(j + 1).copied().unwrap_or(x);
                    (x + (y - x) * pos.fract() as f32) * req.volume
                }).collect()
            }
        };
        self.spoken.fetch_add(1, Ordering::Relaxed);
        Ok(pcm)
    }
}
