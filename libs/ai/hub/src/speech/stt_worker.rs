//! The STT session worker: choose an engine once, then serve utterances.

use super::remote::{RemotePipe, RemoteStream};
use super::{SpeechReach, SttConfig, SttEngine, SttEngineInfo, SttEvent, SttMsg, Transcript};
use crate::client::RequestPolicy;
use crate::pipe::PipeId;
use crate::registry::Domain;
use makepad_system_speech as sys;
use makepad_system_speech::{ListenHandle, SttCapabilities};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Discovery inputs for one session. Tests can supply an empty machine without changing
/// process-wide pins, model paths or the installed OS recognizer.
pub(super) struct Sources<'a> {
    #[cfg(feature = "stt")]
    pub weights: fn() -> Option<std::path::PathBuf>,
    #[cfg(feature = "stt")]
    pub moonshine: fn() -> Option<std::path::PathBuf>,
    pub nodes: super::remote::Nodes<'a>,
    pub os_on_device: fn(&str) -> bool,
}

impl Default for Sources<'_> {
    fn default() -> Self {
        Self {
            #[cfg(feature = "stt")]
            weights: super::weights::whisper_model_path,
            #[cfg(feature = "stt")]
            moonshine: super::weights::moonshine_model_dir,
            nodes: Default::default(),
            os_on_device: sys::stt::on_device,
        }
    }
}

pub(super) fn run(
    mut config: SttConfig,
    msg_rx: Receiver<SttMsg>,
    event_tx: Sender<SttEvent>,
    generation: Arc<AtomicU64>,
    sources: &Sources,
) {
    let wake = config.wake.clone();
    let send = move |event: SttEvent| {
        let _ = event_tx.send(event);
        if let Some(wake) = &wake {
            wake();
        }
    };

    config.reach = config.effective_reach();
    let mut engine = match choose(&config, &send, sources) {
        Ok(engine) => engine,
        Err(why) => return send(SttEvent::Failed(why)),
    };
    send(SttEvent::Ready(engine.info()));

    let mut listening: Option<Listening> = None;
    let mut stream = StreamBuffer::new(config.partial_interval_ms);
    let mut remote = None;
    let mut active = generation.load(Ordering::Relaxed);
    let mut last_partial = String::new();
    let mut pending = None;
    loop {
        if let Some(live) = listening.as_mut() {
            let mut ended = false;
            while let Ok(event) = live.events.try_recv() {
                match event {
                    sys::SttEvent::Level(level) => send(SttEvent::Level(level)),
                    sys::SttEvent::Partial(text) => send(SttEvent::Partial(text)),
                    sys::SttEvent::Final(transcript) => {
                        send(SttEvent::Final { utterance: 0, transcript, secs: 0.0 })
                    }
                    sys::SttEvent::Error(error) => {
                        send(SttEvent::Error { utterance: None, message: error.to_string() })
                    }
                    sys::SttEvent::Ended => ended = true,
                }
            }
            if ended {
                listening = None;
                send(SttEvent::ListenEnded);
            }
        }

        let next = match pending.take() {
            Some(msg) => Ok(msg),
            None => msg_rx.recv_timeout(Duration::from_millis(20)),
        };
        let current = generation.load(Ordering::Relaxed);
        if active != current {
            active = current;
            stream.take();
            last_partial.clear();
            remote = None;
        }
        let cancelled = || active != generation.load(Ordering::Relaxed);
        let mut partial = |text: String| {
            if config.partial_results && !cancelled() && !text.is_empty() && text != last_partial {
                last_partial = text.clone();
                send(SttEvent::Partial(text));
            }
        };
        match next {
            Ok(SttMsg::Transcribe { utterance, generation: mine, samples }) => {
                if mine != active || cancelled() {
                    continue;
                }
                // An interleaved file job can need the very same model. Free
                // the stream first and keep its PCM for a full-buffer final.
                remote = None;
                let started = Instant::now();
                match engine.transcribe(&samples, &config, &cancelled) {
                    _ if cancelled() => {}
                    Ok(transcript) => send(SttEvent::Final { utterance, transcript, secs: started.elapsed().as_secs_f64() }),
                    Err(message) => send(SttEvent::Error { utterance: Some(utterance), message }),
                }
            }
            Ok(SttMsg::Feed { generation: mine, samples }) => {
                if mine != active || samples.is_empty() {
                    continue;
                }
                if stream.samples.is_empty() {
                    remote = engine.open_stream(&config).unwrap_or_else(|why| {
                        eprintln!("[hub-stt] stream unavailable, using /generate: {why}");
                        None
                    });
                }
                stream.push(&samples);
                // Coalesce only contiguous PCM in this generation. Never read
                // past a cancellation, a final, or an unrelated command.
                while let Ok(next) = msg_rx.try_recv() {
                    match next {
                        SttMsg::Feed { generation: g, samples } if g == active => stream.push(&samples),
                        other => {
                            pending = Some(other);
                            break;
                        }
                    }
                }
                if cancelled() {
                    continue;
                }
                if let Some(socket) = remote.as_mut() {
                    if let Err(why) = socket.push(&stream.samples, false, &cancelled) {
                        if cancelled() {
                            continue;
                        }
                        eprintln!("[hub-stt] stream send failed, using /generate: {why}");
                        remote = None;
                    }
                }
                if pending.is_none() && remote.is_none() && config.partial_results && stream.partial_due() {
                    if let Ok(transcript) = engine.transcribe(stream.partial_window(), &config, &cancelled) {
                        let (confirmed, tentative) = stream.stabilize(&transcript.text());
                        partial(format!("{confirmed}{tentative}"));
                    }
                }
            }
            Ok(SttMsg::EndUtterance { utterance, generation: mine }) => {
                if mine != active || cancelled() || stream.samples.is_empty() {
                    continue;
                }
                let samples = stream.take();
                let started = Instant::now();
                let result = match remote.take() {
                    Some(socket) => socket.finish(&samples, &cancelled, &mut partial).or_else(|why| {
                        if cancelled() {
                            return Err(why);
                        }
                        eprintln!("[hub-stt] stream ended early, retrying utterance with /generate: {why}");
                        engine.transcribe(&samples, &config, &cancelled)
                    }),
                    None => engine.transcribe(&samples, &config, &cancelled),
                };
                last_partial.clear();
                match result {
                    _ if cancelled() => {}
                    Ok(transcript) => send(SttEvent::Final { utterance, transcript, secs: started.elapsed().as_secs_f64() }),
                    Err(message) => send(SttEvent::Error { utterance: Some(utterance), message }),
                }
                continue;
            }
            Ok(SttMsg::Listen) => {
                if listening.is_some() {
                    continue;
                }
                match engine.listen(&config) {
                    Ok(live) => listening = Some(live),
                    Err(message) => send(SttEvent::Error { utterance: None, message }),
                }
            }
            Ok(SttMsg::StopListening) => {
                // Keep draining events: the engine still delivers its final
                // result and `Ended` after being told to stop.
                if let Some(live) = listening.as_mut() {
                    if let Some(handle) = live.handle.take() {
                        handle.stop();
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Replies can arrive while the microphone is quiet. Do not wait
        // for the next chunk before publishing them.
        if pending.is_none() && !cancelled() {
            if let Some(socket) = remote.as_mut() {
                match socket.receive(&mut partial) {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        eprintln!("[hub-stt] premature final, using /generate");
                        remote = None;
                    }
                    Err(why) => {
                        eprintln!("[hub-stt] stream interrupted, using /generate: {why}");
                        remote = None;
                    }
                }
            }
        }
    }
}

/// The fed PCM of the utterance in progress, and when a new partial is due.
pub(crate) struct StreamBuffer {
    samples: Vec<f32>,
    /// `samples.len()` when the last partial was read.
    read_upto: usize,
    interval: usize,
    agreement: super::LocalAgreement2,
}

/// Whisper reads 30 s at a time: a partial over a longer utterance reads the
/// last stretch of it, so its cost stays flat while the speaker goes on.
const PARTIAL_WINDOW_SECS: usize = 28;

impl StreamBuffer {
    pub(crate) fn new(interval_ms: u32) -> Self {
        let interval = (interval_ms.max(100) as usize).saturating_mul(super::STT_SAMPLE_RATE as usize / 1000);
        Self { samples: Vec::new(), read_upto: 0, interval, agreement: Default::default() }
    }

    pub(crate) fn push(&mut self, samples: &[f32]) {
        self.samples.extend_from_slice(samples);
    }

    /// Enough new audio has come in since the last partial.
    pub(crate) fn partial_due(&self) -> bool {
        self.samples.len() >= self.read_upto.saturating_add(self.interval)
    }

    pub(crate) fn partial_window(&self) -> &[f32] {
        let max = PARTIAL_WINDOW_SECS * super::STT_SAMPLE_RATE as usize;
        &self.samples[self.samples.len().saturating_sub(max)..]
    }

    pub(crate) fn stabilize(&mut self, text: &str) -> (&str, &str) {
        // Once the window slides, its first word is no longer the same prefix.
        if self.samples.len() > self.partial_window().len() {
            self.agreement.reset();
        }
        self.read_upto = self.samples.len();
        self.agreement.update(text)
    }

    /// The whole utterance; the buffer starts the next one empty.
    pub(crate) fn take(&mut self) -> Vec<f32> {
        self.read_upto = 0;
        self.agreement.reset();
        std::mem::take(&mut self.samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "stt")]
    #[test]
    fn utterance_ctx_scales_proportionally_and_clamps() {
        assert_eq!(utterance_ctx(0), 256);
        assert_eq!(utterance_ctx(40_000), 256);
        assert_eq!(utterance_ctx(207 * 320), 320);
        assert_eq!(utterance_ctx(10 * 16_000), 576);
        assert_eq!(transcription_ctx(24 * 16_000, false), 1280);
        assert_eq!(transcription_ctx(24 * 16_000 + 1, false), 1500);
        assert_eq!(transcription_ctx(25 * 16_000, true), 1344);
        assert_eq!(utterance_ctx(30 * 16_000), 1500);

        let config = SttConfig { prompt: "Notes, Finder".into(), ..SttConfig::os_voice_control() };
        let params = whisper_params(&config);
        assert_eq!(config.engine, SttEngine::Whisper);
        assert!(config.partial_results && params.single_segment && params.no_timestamps);
        assert_eq!(config.partial_interval_ms, 280);
        assert_eq!(params.max_tokens, 96);
        assert_eq!(params.no_speech_thold, 0.60);
        assert_eq!(params.prompt, "Notes, Finder");
    }

    #[cfg(feature = "stt")]
    #[test]
    fn moonshine_stops_after_any_window_once_cancelled() {
        let mut segments = Vec::new();
        for (text, cancel) in [("", false), ("", true), ("come here", false), ("stop", true)] {
            let flow = moonshine_window(&mut segments, 16_000..24_000, text, &|| cancel);
            assert_eq!(flow.is_break(), cancel, "{text:?}");
        }
        let kept: Vec<_> = segments.iter().map(|s| (s.start_ms, s.end_ms, s.text.as_str())).collect();
        assert_eq!(kept, [(1000, 1500, "come here"), (1000, 1500, "stop")]);
    }

    #[test]
    fn a_partial_is_due_each_interval_of_new_audio() {
        let mut b = StreamBuffer::new(500);
        b.push(&vec![0.0; 7_999]);
        assert!(!b.partial_due());
        b.push(&[0.0]);
        assert!(b.partial_due());
        assert_eq!(b.stabilize("hello"), ("", "hello"));
        assert!(!b.partial_due());
        b.push(&vec![0.0; 8_000]);
        assert!(b.partial_due());
    }

    #[test]
    fn the_partial_window_is_capped_and_take_resets() {
        let mut b = StreamBuffer::new(1000);
        b.push(&vec![0.0; 40 * 16_000]);
        assert_eq!(b.partial_window().len(), 28 * 16_000);
        let all = b.take();
        assert_eq!(all.len(), 40 * 16_000);
        assert!(!b.partial_due());
        assert!(b.partial_window().is_empty());
    }
}

/// An engine-owned microphone session in progress.
struct Listening {
    handle: Option<ListenHandle>,
    events: Receiver<sys::SttEvent>,
}

trait Engine {
    fn open_stream(&self, _config: &SttConfig) -> Result<Option<RemoteStream>, String> {
        Ok(None)
    }
    fn info(&self) -> SttEngineInfo;
    fn transcribe(&mut self, samples_16k: &[f32], config: &SttConfig, cancelled: &dyn Fn() -> bool) -> Result<Transcript, String>;
    fn listen(&mut self, config: &SttConfig) -> Result<Listening, String>;
}

// ----------------------------------------------------------------- choosing

fn choose(config: &SttConfig, send: &dyn Fn(SttEvent), sources: &Sources) -> Result<Box<dyn Engine>, String> {
    let policy = if config.on_device_only { RequestPolicy::on_device() } else { RequestPolicy::default() };
    if config.engine == SttEngine::Moonshine {
        if !config.hubs.is_empty() {
            return Err("Moonshine runs in this process and cannot use named hubs.".into());
        }
        #[cfg(feature = "stt")]
        return moonshine::load(sources.moonshine, send);
        #[cfg(not(feature = "stt"))]
        return Err("moonshine is not compiled into this build".into());
    }
    if !config.hubs.is_empty() {
        if config.on_device_only {
            return Err("On-device recognition cannot use named hubs.".into());
        }
        // (the named hubs and nothing else: not this process, this machine, the beacon or the OS)
        send(SttEvent::Loading { phase: "reaching the voice hub".into(), fraction: 0.0 });
        let mut why = Vec::new();
        for hub in &config.hubs {
            match RemotePipe::whisper_at(hub) {
                Ok(pipe) => return Ok(Box::new(RemoteStt { pipe })),
                Err(e) => why.push(e),
            }
        }
        why.dedup();
        return Err(why.join("; "));
    }
    let want_whisper = matches!(config.engine, SttEngine::Auto | SttEngine::Whisper);
    let want_system = matches!(config.engine, SttEngine::Auto | SttEngine::System);
    let mut reasons: Vec<String> = Vec::new();

    if want_whisper {
        #[cfg(feature = "stt")]
        {
            if !super::in_process_allowed("whisper") {
                reasons.push("in-process whisper is off on this platform (MAKEPAD=whisper enables it)".into());
            } else if let Some(path) = (sources.weights)() {
                match whisper::elect_and_load(&path, config, send, &policy) {
                    Ok(engine) => return Ok(engine),
                    Err(why) => { policy.check()?; reasons.push(why); }
                }
            } else {
                reasons.push(format!("no whisper weights ({}) on this machine", super::weights::WHISPER_MODEL_FILE));
            }
        }
        #[cfg(not(feature = "stt"))]
        reasons.push("whisper is not compiled into this build".into());

        if config.reach >= SpeechReach::Machine {
            send(SttEvent::Loading { phase: "looking for a whisper node".into(), fraction: 0.0 });
            match RemotePipe::find_with(config.reach, Domain::Stt, &["whisper"], &policy, &sources.nodes)? {
                Some(pipe) => return Ok(Box::new(RemoteStt { pipe })),
                None => reasons.push(format!("no node in reach ({:?}) serves stt.whisper", config.reach)),
            }
        }
    }

    if want_system {
        let available = if config.on_device_only {
            (sources.os_on_device)(&config.language)
        } else {
            sys::stt::available()
        };
        if available {
            let _ = sys::stt::prepare(&config.language);
            return Ok(Box::new(SystemStt));
        }
        reasons.push(format!("no system recognizer here ({})", sys::stt::engine_name()));
    }

    if config.on_device_only {
        return Err("No on-device speech recognizer here. Install a speech model in AI Hub.".into());
    }
    Err(reasons.join("; "))
}

fn stt_options(config: &SttConfig) -> sys::SttOptions {
    sys::SttOptions {
        language: config.language.clone(),
        partial_results: config.partial_results,
        prefer_offline: config.prefer_offline,
        on_device_only: config.on_device_only,
        timestamps: config.timestamps,
    }
}

// ------------------------------------------------------------- the OS engine

struct SystemStt;

impl Engine for SystemStt {
    fn info(&self) -> SttEngineInfo {
        SttEngineInfo {
            pipe: PipeId::new("stt.system"),
            engine: sys::stt::engine_name().to_string(),
            remote: None,
            capabilities: sys::stt::capabilities(),
        }
    }

    fn transcribe(&mut self, samples_16k: &[f32], config: &SttConfig, _cancelled: &dyn Fn() -> bool) -> Result<Transcript, String> {
        sys::stt::transcribe(samples_16k, &stt_options(config)).map_err(|e| e.to_string())
    }

    fn listen(&mut self, config: &SttConfig) -> Result<Listening, String> {
        let (tx, events) = channel();
        let handle = sys::stt::listen(&stt_options(config), tx).map_err(|e| e.to_string())?;
        Ok(Listening { handle: Some(handle), events })
    }
}

// ---------------------------------------------------------------- remote pipe

struct RemoteStt {
    pipe: RemotePipe,
}

impl Engine for RemoteStt {
    fn open_stream(&self, config: &SttConfig) -> Result<Option<RemoteStream>, String> {
        self.pipe.open_stream(config)
    }

    fn info(&self) -> SttEngineInfo {
        SttEngineInfo {
            pipe: PipeId::new("stt.whisper"),
            engine: format!("whisper ({})", self.pipe.model),
            remote: Some(self.pipe.base_url.clone()),
            capabilities: SttCapabilities { pcm_input: true, engine_mic: false, partial_results: true, offline: true },
        }
    }

    fn transcribe(&mut self, samples_16k: &[f32], config: &SttConfig, cancelled: &dyn Fn() -> bool) -> Result<Transcript, String> {
        self.pipe.transcribe(samples_16k, &config.language, &config.prompt, cancelled)
    }

    fn listen(&mut self, _config: &SttConfig) -> Result<Listening, String> {
        Err("a remote whisper takes PCM; record and call transcribe".to_string())
    }
}

// ----------------------------------------------------- in-process moonshine

/// One recognition by Moonshine as timed segments. `cancelled` is asked
/// after every window of up to 28 s, with or without words.
#[cfg(feature = "stt")]
pub(crate) fn moonshine_segments(
    model: &makepad_ai_speech::moonshine::Moonshine,
    state: &mut makepad_ai_speech::moonshine::MoonshineState,
    samples_16k: &[f32],
    max_tokens: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<super::Segment>, String> {
    let mut segments = Vec::new();
    state.transcribe(model, samples_16k, (max_tokens > 0).then_some(max_tokens), &mut |range, text| {
        moonshine_window(&mut segments, range, text, cancelled)
    }).map_err(|e| e.to_string())?;
    Ok(segments)
}

/// Keep a window's words, if any, and end the work if it was cancelled.
#[cfg(feature = "stt")]
fn moonshine_window(
    segments: &mut Vec<super::Segment>,
    range: std::ops::Range<usize>,
    text: &str,
    cancelled: &dyn Fn() -> bool,
) -> std::ops::ControlFlow<()> {
    let ms = |sample: usize| (sample / (super::STT_SAMPLE_RATE as usize / 1000)) as i64;
    if !text.is_empty() {
        segments.push(super::Segment { start_ms: ms(range.start), end_ms: ms(range.end), text: text.to_string() });
    }
    if cancelled() { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
}

#[cfg(feature = "stt")]
mod moonshine {
    use super::super::weights::MOONSHINE_MODEL_ID;
    use super::*;
    use makepad_ai_speech::moonshine::{Moonshine, MoonshineState};

    /// Every session has its own copy: 108 MB, loaded in a fraction of a second.
    struct MoonshineLocal {
        model: Moonshine,
        state: MoonshineState,
    }

    pub(super) fn load(find: fn() -> Option<std::path::PathBuf>, send: &dyn Fn(SttEvent)) -> Result<Box<dyn Engine>, String> {
        let dir = find().ok_or_else(|| format!("No {MOONSHINE_MODEL_ID} model on this machine. Install it in AI Hub."))?;
        send(SttEvent::Loading { phase: format!("loading {MOONSHINE_MODEL_ID}"), fraction: 0.0 });
        let model = Moonshine::load(&dir).map_err(|e| format!("could not load {}: {e}", dir.display()))?;
        send(SttEvent::Loading { phase: format!("loaded {MOONSHINE_MODEL_ID}"), fraction: 1.0 });
        Ok(Box::new(MoonshineLocal { model, state: MoonshineState::new() }))
    }

    impl Engine for MoonshineLocal {
        fn info(&self) -> SttEngineInfo {
            SttEngineInfo {
                pipe: PipeId::new("stt.moonshine-tiny"),
                engine: format!("moonshine ({MOONSHINE_MODEL_ID}, cpu)"),
                remote: None,
                capabilities: SttCapabilities { pcm_input: true, engine_mic: false, partial_results: true, offline: true },
            }
        }

        fn transcribe(&mut self, samples_16k: &[f32], config: &SttConfig, cancelled: &dyn Fn() -> bool) -> Result<Transcript, String> {
            let segments = moonshine_segments(&self.model, &mut self.state, samples_16k, config.max_tokens, cancelled)?;
            Ok(Transcript { segments, language: Some("en".into()) })
        }

        fn listen(&mut self, _config: &SttConfig) -> Result<Listening, String> {
            Err("moonshine takes PCM; record and call transcribe".to_string())
        }
    }
}

// ------------------------------------------------------- in-process whisper

/// One encoder position covers 20 ms. Leave one second of margin and
/// round up to a whole block, within the model's 30-second context.
#[cfg(feature = "stt")]
fn utterance_ctx(samples: usize) -> usize {
    (samples / 320 + 50).next_multiple_of(64).clamp(256, 1500)
}

#[cfg(feature = "stt")]
pub(crate) fn transcription_ctx(samples: usize, single_segment: bool) -> usize {
    if single_segment || samples <= 24 * super::STT_SAMPLE_RATE as usize {
        utterance_ctx(samples)
    } else {
        1500
    }
}

/// Whisper's override is process-wide. Only recognition workers enter here.
/// Keep concurrent hub sessions from changing one another's window, and
/// restore the model default even when a decode unwinds.
#[cfg(feature = "stt")]
pub(crate) fn with_audio_ctx<T>(positions: usize, decode: impl FnOnce() -> T) -> T {
    static CONTEXT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            makepad_ai_speech::whisper::set_audio_ctx(0);
        }
    }
    let _guard = CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    makepad_ai_speech::whisper::set_audio_ctx(positions);
    let _reset = Reset;
    decode()
}

#[cfg(feature = "stt")]
pub(crate) fn language_code(language: &str) -> String {
    language.trim().split(['-', '_']).next().filter(|s| !s.is_empty()).unwrap_or("en").to_ascii_lowercase()
}

#[cfg(feature = "stt")]
pub(crate) use whisper::whisper_params;

#[cfg(feature = "stt")]
mod whisper {
    use super::super::weights;
    use super::*;
    use crate::machine::{self, Claim, ResidencyState};
    use makepad_ai_speech::whisper::{WhisperModel, WhisperParams, WhisperState};
    use std::path::Path;

    /// How long to wait on another process's `Loading` before loading our
    /// own copy. Whisper turbo streams 1.6 GB; a minute covers a cold disk.
    const HOLDER_PATIENCE: Duration = Duration::from_secs(60);
    const POLL: Duration = Duration::from_millis(150);

    pub(super) struct WhisperLocal {
        model: WhisperModel,
        state: WhisperState,
        name: String,
        /// The won machine election, held for the life of the engine.
        _residency: Option<machine::ResidencyGuard>,
    }

    impl Engine for WhisperLocal {
        fn info(&self) -> SttEngineInfo {
            SttEngineInfo {
                pipe: PipeId::new("stt.whisper"),
                engine: format!("whisper ({}, {})", self.name, makepad_ai_speech::whisper::accel_backend_name()),
                remote: None,
                capabilities: SttCapabilities { pcm_input: true, engine_mic: false, partial_results: true, offline: true },
            }
        }

        fn transcribe(&mut self, samples_16k: &[f32], config: &SttConfig, _cancelled: &dyn Fn() -> bool) -> Result<Transcript, String> {
            let params = whisper_params(config);
            let ctx = transcription_ctx(samples_16k.len(), params.single_segment);
            let segments = with_audio_ctx(ctx, || self.state.transcribe(&self.model, samples_16k, &params));
            Ok(Transcript {
                segments: segments
                    .into_iter()
                    .map(|s| super::super::Segment { start_ms: s.start_ms, end_ms: s.end_ms, text: s.text })
                    .collect(),
                language: self.state.detected_language().map(|(code, _)| code.to_string()),
            })
        }

        fn listen(&mut self, _config: &SttConfig) -> Result<Listening, String> {
            Err("whisper takes PCM; record and call transcribe".to_string())
        }
    }

    pub(crate) fn whisper_params(config: &SttConfig) -> WhisperParams {
        let mut params = WhisperParams::default();
        // Whisper wants the bare language code; a BCP-47 tag loses its region.
        params.language = language_code(&config.language);
        params.prompt = config.prompt.clone();
        params.no_timestamps = !config.timestamps;
        params.single_segment = config.single_segment;
        if config.max_tokens > 0 {
            params.max_tokens = config.max_tokens;
        }
        if let Some(threshold) = config.silence_threshold {
            params.no_speech_thold = threshold;
        }
        params
    }

    /// The machine election around the load (aicore §3): route to a serving
    /// holder, wait on a loading one, else claim and load here.
    pub(super) fn elect_and_load(
        path: &Path,
        config: &SttConfig,
        send: &dyn Fn(SttEvent),
        policy: &RequestPolicy,
    ) -> Result<Box<dyn Engine>, String> {
        let key = weights::election_key(path);
        let deadline = Instant::now() + HOLDER_PATIENCE;
        loop {
            match machine::read_holder(&key) {
                Ok(Some(record)) => match record.state {
                    ResidencyState::Ready { port } if port > 0 && config.reach >= SpeechReach::Machine => {
                        let url = format!("http://127.0.0.1:{port}");
                        if let Some((_, pipe)) = RemotePipe::at_with(&url, Domain::Stt, &["whisper"], policy) {
                            return Ok(Box::new(RemoteStt { pipe }));
                        }
                        policy.check()?;
                        // The holder serves something, but not this pipe.
                        break;
                    }
                    ResidencyState::Ready { .. } => {
                        eprintln!("[hub-stt] {key}: held by pid {} without a usable route — loading a duplicate copy", record.pid);
                        break;
                    }
                    ResidencyState::Loading { fraction } => {
                        send(SttEvent::Loading { phase: format!("waiting on pid {}", record.pid), fraction });
                        if Instant::now() > deadline {
                            break;
                        }
                        std::thread::sleep(POLL * 4);
                    }
                    ResidencyState::Failed { .. } => break,
                },
                _ => break,
            }
        }

        let mut guard = match machine::claim(&key) {
            Ok(Claim::Won(mut guard)) => {
                let _ = guard.publish(ResidencyState::Loading { fraction: 0.0 });
                Some(guard)
            }
            _ => None,
        };

        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        send(SttEvent::Loading { phase: format!("loading {name}"), fraction: 0.0 });
        let started = Instant::now();
        let model = match WhisperModel::load_file(&path.to_string_lossy()) {
            Ok(model) => model,
            Err(error) => {
                let reason = format!("could not load {}: {error:?}", path.display());
                if let Some(guard) = guard.as_mut() {
                    let retry_after_ms = unix_ms() + 30_000;
                    let _ = guard.publish(ResidencyState::Failed { reason: reason.clone(), retry_after_ms });
                }
                return Err(reason);
            }
        };
        let state = WhisperState::new(&model);
        if let Some(guard) = guard.as_mut() {
            // Resident but not serving a port: co-located claimants see the
            // election held and fall back per the documented soft failure.
            let _ = guard.publish(ResidencyState::Ready { port: 0 });
        }
        send(SttEvent::Loading {
            phase: format!("loaded {name} in {:.1}s", started.elapsed().as_secs_f64()),
            fraction: 1.0,
        });
        Ok(Box::new(WhisperLocal { model, state, name, _residency: guard }))
    }

    fn unix_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}
