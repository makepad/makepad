//! Speech in the hub: speech-to-text and text-to-speech as sessions, the same
//! shape as [`crate::hub_chat::HubChatSession`] — poll-driven, headless, one
//! worker thread, events out, a wake hook for sleeping UIs.
//!
//! An app asks for a session and gets *a* recognizer or *a* voice; which one
//! is the hub's decision, made once at start and reported in `Ready`:
//!
//! ```text
//!   stt.whisper   in-process (weights here, machine election)  ─┐
//!   stt.whisper   machine node over loopback                    ├─ Auto ladder,
//!   stt.whisper   LAN node (a Mac serving a Quest)              │  best first
//!   stt.system    the OS recognizer (makepad-system-speech)    ─┘
//! ```
//!
//! `stt.moonshine-tiny`, the fast English ear for wake phrases, stays off the
//! ladder: a session gets it by asking for [`SttEngine::Moonshine`].
//!
//! and the mirror image for `tts.kokoro` / `tts.system`. [`SpeechReach`] is
//! the "don't reach out" knob: `Local` never touches a socket, `Machine` uses
//! loopback only, `Lan` uses everything. The API is identical either way.
//!
//! **Two STT input shapes.** Whisper and the Apple recognizer take PCM the
//! app recorded ([`SttSession::transcribe`], fed by the app's own VAD
//! pipeline). Android and Windows recognizers only listen to the microphone
//! themselves ([`SttSession::listen`]). `Ready` carries the capabilities so
//! the app picks the shape its engine supports instead of guessing.
//!
//! Audio always comes back as PCM: the app owns the device.

#[cfg(feature = "tts")]
pub(crate) mod kokoro_bank;
pub mod pcm_ring;
pub(crate) mod remote;
pub mod stabilizer;
pub(crate) mod stt_worker;
mod tts_worker;
pub mod weights;

pub use makepad_system_speech::{Segment, SpeechAudio, SttCapabilities, Transcript, Voice, VoiceGender};
pub use pcm_ring::{PcmSpscRing, RtMonoDecimator};
pub use stabilizer::LocalAgreement2;

use crate::pipe::PipeId;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;

/// Called after every event so a sleeping consumer wakes up (UI apps pass
/// their platform signal). The same type as the chat session's hook.
pub type WakeHook = Arc<dyn Fn() + Send + Sync>;

/// One word of a `say` text and when the rendered audio speaks it, in
/// seconds from the audio's first sample. `word` is the whitespace-separated
/// word as written, punctuation included.
#[derive(Clone, Debug, PartialEq)]
pub struct WordTiming {
    pub word: String,
    pub start: f64,
    pub end: f64,
}

/// The rate [`SttSession::transcribe`] expects: mono f32 at 16 kHz.
pub const STT_SAMPLE_RATE: u32 = 16_000;

/// How far a session may look for an engine. Ordered: each level includes
/// the ones below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SpeechReach {
    /// This process only: in-process engines and the OS engine. No sockets.
    Local,
    /// Plus the other nodes on this machine, over loopback.
    Machine,
    /// Plus dedicated nodes on the LAN.
    Lan,
}

impl Default for SpeechReach {
    fn default() -> Self {
        SpeechReach::Lan
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SttEngine {
    /// Whisper wherever it is (in-process, machine, LAN), else the OS engine.
    #[default]
    Auto,
    /// The OS recognizer only.
    System,
    /// Whisper only; fails when none is in reach.
    Whisper,
    /// Moonshine in this process only: English wake phrases and commands in
    /// milliseconds, on the CPU. Feed it speech: a voice gate must keep
    /// silence away, which it may answer with a stray word. It has no use for
    /// `language`, `prompt` or `silence_threshold`, and named `hubs` are an
    /// error.
    Moonshine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TtsEngine {
    /// Kokoro wherever it is, else the OS voice.
    #[default]
    Auto,
    /// The OS synthesizer only.
    System,
    /// Kokoro only; fails when none is in reach.
    Kokoro,
}

#[derive(Clone)]
pub struct SttConfig {
    pub engine: SttEngine,
    pub reach: SpeechReach,
    /// ISO 639-1 (`"en"`) or BCP-47; engines take what they need from it.
    /// `"auto"` makes Whisper pick the language from the audio itself and
    /// report it in `Transcript::language`.
    pub language: String,
    /// Whisper: text read as what was said just before; steers script and
    /// spelling (a Simplified Chinese sentence keeps Mandarin output
    /// Simplified). Empty for none.
    pub prompt: String,
    /// `listen` mode and fed PCM: emit partial hypotheses when the engine can.
    pub partial_results: bool,
    /// Fed PCM: how much new audio (milliseconds) makes the session re-read
    /// the utterance for a new partial. Shorter is livelier and costs more
    /// recognition work; the engine skips ahead when it falls behind.
    pub partial_interval_ms: u32,
    /// Prefer on-device recognition when the OS engine offers the choice.
    pub prefer_offline: bool,
    /// Require an installed on-device recognizer. Reach extends at most to a machine
    /// node over loopback. Named hubs are incompatible with this setting.
    pub on_device_only: bool,
    /// Ask for per-segment timing.
    pub timestamps: bool,
    /// Whisper: decode the whole buffer as one segment (live dictation).
    pub single_segment: bool,
    /// Whisper: cap tokens per utterance; 0 = the model's default.
    pub max_tokens: usize,
    /// Whisper: no-speech probability above which a chunk is treated as
    /// silence. `None` = the engine default.
    pub silence_threshold: Option<f32>,
    pub wake: Option<WakeHook>,
    /// Hubs (base URLs) that do the recognizing, and only they: with any named, nothing runs in
    /// this process or on this machine, no beacon is heard and the OS recognizer is not
    /// consulted. If none can transcribe, the session fails and says why.
    pub hubs: Vec<String>,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            engine: SttEngine::Auto,
            reach: SpeechReach::Lan,
            language: "en".to_string(),
            prompt: String::new(),
            partial_results: true,
            partial_interval_ms: 1000,
            prefer_offline: true,
            on_device_only: false,
            timestamps: true,
            single_segment: false,
            max_tokens: 0,
            silence_threshold: None,
            wake: None,
            hubs: Vec::new(),
        }
    }
}

impl SttConfig {
    /// Short spoken commands. Set `prompt` to the focused app and tab names
    /// before starting the session to bias spelling towards those names.
    pub fn os_voice_control() -> Self {
        Self {
            engine: SttEngine::Whisper,
            partial_results: true,
            partial_interval_ms: 280,
            timestamps: false,
            single_segment: true,
            max_tokens: 96,
            silence_threshold: Some(0.60),
            ..Self::default()
        }
    }

    fn effective_reach(&self) -> SpeechReach {
        if self.on_device_only { self.reach.min(SpeechReach::Machine) } else { self.reach }
    }

    /// The settings the Window voice input has always used for short,
    /// VAD-gated utterances: one segment, few tokens, a stricter silence gate.
    pub fn live_dictation() -> Self {
        Self {
            timestamps: false,
            single_segment: true,
            max_tokens: 48,
            silence_threshold: Some(0.65),
            ..Self::default()
        }
    }

    /// In-process Whisper only: no LAN, no OS recognizer. The window voice
    /// button and search-field mics use this so a machine with hub STT
    /// weights talks to Whisper here, on the default microphone.
    pub fn local_whisper() -> Self {
        Self {
            engine: SttEngine::Whisper,
            reach: SpeechReach::Local,
            ..Self::live_dictation()
        }
    }
}

#[derive(Clone)]
pub struct TtsConfig {
    pub engine: TtsEngine,
    pub reach: SpeechReach,
    /// Require that no text leaves this machine. Reach extends at most to a machine node
    /// over loopback, pinned hubs are not asked, and OS voices that need a network are
    /// neither listed nor used.
    pub on_device_only: bool,
    /// A [`Voice::id`] from `Ready`'s voice list; `None` = the engine's
    /// default for `language` (Kokoro: `MAKEPAD_TTS_VOICE` or `bm_daniel`).
    pub voice: Option<String>,
    pub language: String,
    /// 1.0 = normal speaking rate.
    pub rate: f32,
    /// 1.0 = normal pitch; engines without pitch control ignore it.
    pub pitch: f32,
    /// Stream: Kokoro (in-process or on a node) renders the text clause by clause
    /// and each clause arrives as a [`TtsEvent::AudioChunk`] the moment it is
    /// ready, ahead of the final [`TtsEvent::Audio`] (whole take + word timings).
    /// Play the chunks and use the final event for the timings only. Engines that
    /// cannot stream (the OS voices) send just the final event.
    pub stream: bool,
    pub wake: Option<WakeHook>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            engine: TtsEngine::Auto,
            reach: SpeechReach::Lan,
            on_device_only: false,
            voice: None,
            language: "en".to_string(),
            rate: 1.0,
            pitch: 1.0,
            stream: false,
            wake: None,
        }
    }
}

/// Which recognizer a session ended up with.
#[derive(Clone, Debug, PartialEq)]
pub struct SttEngineInfo {
    /// `stt.whisper`, `stt.moonshine-tiny` or `stt.system`.
    pub pipe: PipeId,
    /// A human-readable engine name: `"whisper (ggml-large-v3-turbo.bin)"`,
    /// `"apple-sfspeech"`, …
    pub engine: String,
    /// The node serving it when it is not this process.
    pub remote: Option<String>,
    pub capabilities: SttCapabilities,
}

/// Which voice a session ended up with.
#[derive(Clone, Debug, PartialEq)]
pub struct TtsEngineInfo {
    /// `tts.kokoro` or `tts.system`.
    pub pipe: PipeId,
    pub engine: String,
    pub remote: Option<String>,
    /// Sample rate the engine renders at.
    pub sample_rate: u32,
    /// The voices this engine offers; ids go into [`TtsConfig::voice`].
    pub voices: Vec<Voice>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SttEvent {
    /// Engine selection / weight load progress.
    Loading { phase: String, fraction: f64 },
    /// The engine is chosen and ready. Exactly once, before any result.
    Ready(SttEngineInfo),
    /// No engine could be had. Nothing else will ever arrive.
    Failed(String),
    /// `listen` mode: input level 0..1, when the engine reports one.
    Level(f32),
    /// Running hypothesis for `listen` or fed PCM, replacing the previous one.
    Partial(String),
    /// A finished utterance: the id [`SttSession::transcribe`] returned, or
    /// 0 for utterances the engine's own microphone session produced.
    Final { utterance: u64, transcript: Transcript, secs: f64 },
    /// One utterance failed; the session goes on.
    Error { utterance: Option<u64>, message: String },
    /// The engine's microphone session ended (stopped, or the engine decided
    /// the utterance was over). `listen` again to start another.
    ListenEnded,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TtsEvent {
    Loading { phase: String, fraction: f64 },
    Ready(TtsEngineInfo),
    Failed(String),
    /// The rendered speech for one `say`. Mono PCM at the engine's rate.
    /// `timings`: every whitespace-separated word of the text, in order,
    /// when the engine knows when it spoke them (Kokoro, in-process or on a
    /// node); `None` for the OS voices.
    Audio { utterance: u64, audio: SpeechAudio, timings: Option<Vec<WordTiming>>, secs: f64 },
    /// One clause of a streaming `say` (`TtsConfig::stream`), in order, before `Audio`.
    AudioChunk { utterance: u64, index: u32, audio: SpeechAudio },
    Error { utterance: u64, message: String },
}

pub(crate) enum SttMsg {
    Transcribe { utterance: u64, generation: u64, samples: Vec<f32> },
    /// Live PCM for the utterance in progress.
    Feed { generation: u64, samples: Vec<f32> },
    /// The speaker stopped: recognise what was fed, as utterance `utterance`.
    EndUtterance { utterance: u64, generation: u64 },
    Listen,
    StopListening,
}

pub(crate) enum TtsMsg {
    Say { utterance: u64, generation: u64, text: String, options: SayOptions },
}

/// What one utterance changes from the session's [`TtsConfig`]. Every field
/// is optional: `None` keeps the session's value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SayOptions {
    /// A [`Voice::id`] from `Ready`'s voice list.
    pub voice: Option<String>,
    /// Language of this utterance (ISO 639-1 or BCP-47).
    pub language: Option<String>,
    pub rate: Option<f32>,
    pub pitch: Option<f32>,
    /// Stream this utterance clause by clause (see `TtsConfig::stream`).
    pub stream: Option<bool>,
}

impl SayOptions {
    pub fn streaming() -> Self {
        Self { stream: Some(true), ..Self::default() }
    }

    pub fn voice(voice: impl Into<String>) -> Self {
        Self { voice: Some(voice.into()), ..Self::default() }
    }

    /// The session's config with this utterance's choices on top.
    pub(crate) fn applied_to(&self, base: &TtsConfig) -> TtsConfig {
        let mut config = base.clone();
        if let Some(voice) = &self.voice {
            config.voice = Some(voice.clone());
        }
        if let Some(language) = &self.language {
            config.language = language.clone();
        }
        if let Some(rate) = self.rate {
            config.rate = rate;
        }
        if let Some(pitch) = self.pitch {
            config.pitch = pitch;
        }
        if let Some(stream) = self.stream {
            config.stream = stream;
        }
        config
    }
}

/// A running speech-to-text session. Dropping it ends the worker.
///
/// One thread polls it; a consumer that wants to submit from one thread and
/// drain events on another takes it apart with [`SttSession::split`].
pub struct SttSession {
    handle: SttHandle,
    events: SttEvents,
}

/// The submitting half of a session: `Send + Sync`, clone-free by design (one
/// owner decides what the recognizer hears).
pub struct SttHandle {
    to_worker: Sender<SttMsg>,
    next_utterance: AtomicU64,
    generation: Arc<AtomicU64>,
}

/// The receiving half: the worker's events, in order.
pub struct SttEvents {
    from_worker: Receiver<SttEvent>,
}

impl SttSession {
    /// Pick an engine and get it ready, on a worker. Nothing blocks; progress
    /// and the outcome arrive through [`SttSession::poll`].
    pub fn start(config: SttConfig) -> Self {
        let (event_tx, from_worker) = channel();
        let (to_worker, msg_rx) = channel();
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = generation.clone();
        thread::Builder::new()
            .name("ai-hub-stt".into())
            .spawn(move || stt_worker::run(config, msg_rx, event_tx, worker_generation, &Default::default()))
            .expect("spawn stt worker");
        Self {
            handle: SttHandle { to_worker, next_utterance: AtomicU64::new(1), generation },
            events: SttEvents { from_worker },
        }
    }

    /// Take the session apart: submit from one thread, drain on another.
    pub fn split(self) -> (SttHandle, SttEvents) {
        (self.handle, self.events)
    }

    /// See [`SttHandle::transcribe`].
    pub fn transcribe(&self, samples_16k: Vec<f32>) -> u64 {
        self.handle.transcribe(samples_16k)
    }

    /// See [`SttHandle::listen`].
    pub fn listen(&self) {
        self.handle.listen()
    }

    pub fn stop_listening(&self) {
        self.handle.stop_listening()
    }

    /// See [`SttHandle::feed`].
    pub fn feed(&self, samples_16k: Vec<f32>) {
        self.handle.feed(samples_16k)
    }

    /// See [`SttHandle::end_utterance`].
    pub fn end_utterance(&self) -> u64 {
        self.handle.end_utterance()
    }

    /// See [`SttHandle::cancel`].
    pub fn cancel(&self) {
        self.handle.cancel()
    }

    pub fn poll(&self) -> Vec<SttEvent> {
        self.events.poll()
    }

    pub fn recv(&self) -> Option<SttEvent> {
        self.events.recv()
    }

    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<SttEvent> {
        self.events.recv_timeout(timeout)
    }
}

impl SttHandle {
    /// Queue caller-recorded PCM (mono f32 at [`STT_SAMPLE_RATE`]) for
    /// recognition. Returns the utterance id its `Final`/`Error` will carry.
    pub fn transcribe(&self, samples_16k: Vec<f32>) -> u64 {
        let utterance = self.next_utterance.fetch_add(1, Ordering::Relaxed);
        let _ = self.to_worker.send(SttMsg::Transcribe {
            utterance,
            generation: self.generation.load(Ordering::Relaxed),
            samples: samples_16k,
        });
        utterance
    }

    /// Let the engine listen on the microphone itself (engines whose
    /// capabilities say `engine_mic`). Results arrive as `Partial`/`Final`
    /// with utterance id 0, then `ListenEnded`.
    pub fn listen(&self) {
        let _ = self.to_worker.send(SttMsg::Listen);
    }

    pub fn stop_listening(&self) {
        let _ = self.to_worker.send(SttMsg::StopListening);
    }

    /// Live listening on PCM the caller captures (mono f32 at
    /// [`STT_SAMPLE_RATE`]): append a chunk of the utterance in progress. While
    /// audio keeps arriving the session re-reads what it has so far about every
    /// `SttConfig::partial_interval_ms` and sends `SttEvent::Partial` (the whole
    /// running hypothesis, replacing the last) when `partial_results` is on.
    pub fn feed(&self, samples_16k: Vec<f32>) {
        let _ = self.to_worker.send(SttMsg::Feed { generation: self.generation.load(Ordering::Relaxed), samples: samples_16k });
    }

    /// The speaker stopped: recognise everything fed since the last utterance
    /// and send it as `SttEvent::Final` with the returned id.
    pub fn end_utterance(&self) -> u64 {
        let utterance = self.next_utterance.fetch_add(1, Ordering::Relaxed);
        let _ = self.to_worker.send(SttMsg::EndUtterance { utterance, generation: self.generation.load(Ordering::Relaxed) });
        utterance
    }

    /// Drop every queued utterance; one already being recognized is
    /// discarded when it finishes instead of being reported.
    pub fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
}

impl SttEvents {
    pub fn poll(&self) -> Vec<SttEvent> {
        self.from_worker.try_iter().collect()
    }

    /// Block until the next event, or `None` once the worker is gone. For
    /// headless consumers with a thread to spare; UIs use `poll` + `wake`.
    pub fn recv(&self) -> Option<SttEvent> {
        self.from_worker.recv().ok()
    }

    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<SttEvent> {
        self.from_worker.recv_timeout(timeout).ok()
    }
}

impl Drop for SttHandle {
    fn drop(&mut self) { self.cancel(); }
}

/// A running text-to-speech session. Dropping it ends the worker. Take it
/// apart with [`TtsSession::split`] to speak from one thread and play from
/// another.
pub struct TtsSession {
    handle: TtsHandle,
    events: TtsEvents,
}

/// The speaking half of a session (`Send + Sync`).
pub struct TtsHandle {
    to_worker: Sender<TtsMsg>,
    next_utterance: AtomicU64,
    generation: Arc<AtomicU64>,
}

/// The receiving half: rendered audio and everything else, in order.
pub struct TtsEvents {
    from_worker: Receiver<TtsEvent>,
}

impl TtsSession {
    pub fn start(config: TtsConfig) -> Self {
        let (event_tx, from_worker) = channel();
        let (to_worker, msg_rx) = channel();
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = generation.clone();
        thread::Builder::new()
            .name("ai-hub-tts".into())
            .spawn(move || tts_worker::run(config, msg_rx, event_tx, worker_generation))
            .expect("spawn tts worker");
        Self {
            handle: TtsHandle { to_worker, next_utterance: AtomicU64::new(1), generation },
            events: TtsEvents { from_worker },
        }
    }

    /// Take the session apart: speak from one thread, play from another.
    pub fn split(self) -> (TtsHandle, TtsEvents) {
        (self.handle, self.events)
    }

    /// See [`TtsHandle::say`].
    pub fn say(&self, text: impl Into<String>) -> u64 {
        self.handle.say(text)
    }

    /// See [`TtsHandle::say_with`].
    pub fn say_with(&self, text: impl Into<String>, options: SayOptions) -> u64 {
        self.handle.say_with(text, options)
    }

    /// See [`TtsHandle::cancel`].
    pub fn cancel(&self) {
        self.handle.cancel()
    }

    pub fn poll(&self) -> Vec<TtsEvent> {
        self.events.poll()
    }

    pub fn recv(&self) -> Option<TtsEvent> {
        self.events.recv()
    }

    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<TtsEvent> {
        self.events.recv_timeout(timeout)
    }
}

impl TtsHandle {
    /// Queue text to render. Returns the utterance id its `Audio`/`Error`
    /// will carry. Utterances render in order.
    pub fn say(&self, text: impl Into<String>) -> u64 {
        self.say_with(text, SayOptions::default())
    }

    /// [`Self::say`] with this utterance's own voice, language, rate or pitch
    /// on top of the session's. Voices change between utterances at no cost
    /// beyond the first read of each voice pack.
    pub fn say_with(&self, text: impl Into<String>, options: SayOptions) -> u64 {
        let utterance = self.next_utterance.fetch_add(1, Ordering::Relaxed);
        let _ = self.to_worker.send(TtsMsg::Say {
            utterance,
            generation: self.generation.load(Ordering::Relaxed),
            text: text.into(),
            options,
        });
        utterance
    }

    /// Drop every queued utterance; one being rendered is discarded when it
    /// finishes. Playback of audio already delivered is the app's to stop.
    pub fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
}

impl TtsEvents {
    pub fn poll(&self) -> Vec<TtsEvent> {
        self.from_worker.try_iter().collect()
    }

    /// Block until the next event, or `None` once the worker is gone.
    pub fn recv(&self) -> Option<TtsEvent> {
        self.from_worker.recv().ok()
    }

    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<TtsEvent> {
        self.from_worker.recv_timeout(timeout).ok()
    }
}

impl Drop for TtsHandle {
    fn drop(&mut self) { self.cancel(); }
}

/// True when this build and platform may load a heavy speech model into this
/// process for `Auto`. Phones and headsets keep 1.6 GB Whisper / 327 MB
/// Kokoro off-device (their OS engine or a LAN node serve them) unless the
/// `MAKEPAD` config asks for it by name (`MAKEPAD=whisper`, `MAKEPAD=kokoro`).
#[cfg(any(feature = "stt", feature = "tts"))]
pub(crate) fn in_process_allowed(engine: &str) -> bool {
    if !cfg!(any(target_os = "ios", target_os = "android")) {
        return true;
    }
    std::env::var("MAKEPAD").is_ok_and(|configs| {
        configs.split(['+', ',']).any(|config| config.eq_ignore_ascii_case(engine))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod refusing_hub;

    #[test]
    fn dropping_the_speech_handle_ends_a_refused_utterance() {
        let hub = refusing_hub::RefusingHub::start(|path| {
            assert_eq!(path, "/models");
            r#"{"models":[{"id":"recognizer","domain":"stt","backend":"whisper","available":true,"gated":false,"state":"ready"}]}"#
        });
        let (handle, events) = SttSession::start(SttConfig {
            hubs: vec![hub.base.clone()], ..Default::default()
        }).split();
        handle.transcribe(vec![0.0; 16]);
        hub.wait_for_retry();
        let startup = events.poll();
        assert!(startup.iter().any(|event| matches!(event, SttEvent::Ready(_))));
        drop(handle);
        assert_eq!(events.from_worker.recv_timeout(std::time::Duration::from_secs(2)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected), "the speech worker must exit");
    }

    #[test]
    fn on_device_sessions_use_only_installed_engines_and_never_follow_a_redirect() {
        use std::cell::Cell;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};

        let strict = SttConfig { on_device_only: true, reach: SpeechReach::Lan, ..Default::default() };
        assert_eq!(strict.effective_reach(), SpeechReach::Machine, "on-device LAN reach ends at this machine");
        assert_eq!(SttConfig { reach: SpeechReach::Local, ..strict.clone() }.effective_reach(),
            SpeechReach::Local, "process-only recognition must keep its narrower reach");

        let port = Cell::new(None);
        let network_lookups = Cell::new(0);
        let pin = "http://192.0.2.1:8765";
        let sources = stt_worker::Sources {
            #[cfg(feature = "stt")]
            weights: || None,
            #[cfg(feature = "stt")]
            moonshine: || None,
            nodes: remote::Nodes {
                machine_ports: &|| port.get().into_iter().collect(),
                add_and_order_network: &|_, urls| {
                    network_lookups.set(network_lookups.get() + 1);
                    urls.push(pin.into());
                },
                tier: &|_| panic!("on-device discovery must skip interface-based tier lookup"),
            },
            os_on_device: |_| false,
        };
        use crate::client::RequestPolicy;
        assert_eq!(sources.nodes.candidates(SpeechReach::Machine, &RequestPolicy::default()), [pin],
            "the control must include the globally pinned non-loopback hub");
        network_lookups.set(0);
        assert!(sources.nodes.candidates(SpeechReach::Machine, &RequestPolicy::on_device()).is_empty(),
            "a global pin cannot become an on-device candidate");
        let failure = |config, expect_ready| {
            let (commands, input) = channel();
            commands.send(SttMsg::Transcribe { utterance: 1, generation: 0, samples: vec![0.25; 16] }).unwrap();
            drop(commands);
            let (send, events) = channel();
            stt_worker::run(config, input, send, Arc::default(), &sources);
            let events: Vec<_> = events.into_iter().collect();
            assert_eq!(events.iter().any(|e| matches!(e, SttEvent::Ready(_))), expect_ready,
                "only a local node serving Whisper may become ready");
            events.into_iter().find_map(|e| match e {
                SttEvent::Failed(why) if !expect_ready => Some(why),
                SttEvent::Error { message, .. } if expect_ready => Some(message),
                _ => None,
            }).expect("the worker must explain the failed discovery or utterance")
        };
        let named = failure(SttConfig { hubs: vec![pin.into()], ..strict.clone() }, false);
        assert!(named.contains("named hubs"), "a named hub must fail before discovery: {named}");
        for on_device_only in [false, true] {
            let config = SttConfig { on_device_only, reach: SpeechReach::Lan, engine: SttEngine::Moonshine, ..Default::default() };
            let absent = failure(config.clone(), false);
            assert!(absent.to_lowercase().contains("moonshine"), "the missing engine must be named: {absent}");
            let named = failure(SttConfig { hubs: vec![pin.into()], ..config }, false);
            assert!(named.contains("named hubs"), "{named}");
        }
        assert_eq!(network_lookups.get(), 0, "Moonshine never looks beyond this process");
        let absent = failure(strict.clone(), false);
        assert!(absent.contains("Install a speech model in AI Hub"), "an empty machine needs an actionable reason: {absent}");

        let target = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let target_addr = target.local_addr().unwrap();
        let target_requests = std::thread::spawn(move || {
            let mut requests = 0;
            for incoming in target.incoming() {
                let mut stream = incoming.unwrap();
                // An empty connection ends the fixture after all sessions have finished.
                if stream.read(&mut [0]).unwrap() == 0 { break; }
                requests += 1;
                let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
            }
            requests
        });

        let models = r#"{"models":[{"id":"recognizer","domain":"stt","backend":"whisper","available":true,"gated":false,"state":"ready"}]}"#;
        let admitted = r#"{"job_id":"one"}"#;
        let done = r#"{"job_id":"one","state":"done","artifacts":[{"id":"text","url":"/artifact/text","content_type":"application/json"}]}"#;
        let routes = [("/models", models), ("/generate", admitted), ("/job/one", done), ("/artifact/text", "")];
        for (last, (redirect_path, _)) in routes.iter().enumerate() {
            let source = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            port.set(Some(source.local_addr().unwrap().port()));
            let server = std::thread::spawn(move || {
                for (index, (path, body)) in routes[..=last].iter().enumerate() {
                    let (mut stream, _) = source.accept().unwrap();
                    let mut reader = BufReader::new(&stream);
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    assert_eq!(request.split_whitespace().nth(1), Some(*path), "unexpected speech request");
                    let mut length = 0;
                    for header in reader.by_ref().lines() {
                        let header = header.unwrap();
                        if header.is_empty() { break; }
                        if let Some((name, value)) = header.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") { length = value.trim().parse().unwrap(); }
                        }
                    }
                    reader.read_exact(&mut vec![0; length]).unwrap();
                    // Even a redirect carrying a plausible job id must fail admission.
                    let (status, location, body) = if index == last {
                        ("307 Temporary Redirect", format!("Location: http://{target_addr}/elsewhere\r\n"), admitted)
                    } else {
                        ("200 OK", String::new(), *body)
                    };
                    write!(stream, "HTTP/1.1 {status}\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            let why = failure(strict.clone(), last > 0);
            assert!(why.contains("307 redirect"), "the redirect at {redirect_path} must fail explicitly: {why}");
            server.join().unwrap();
        }
        drop(TcpStream::connect(target_addr).unwrap());
        assert_eq!(target_requests.join().unwrap(), 0, "the other origin must receive no request");
        assert_eq!(network_lookups.get(), 0, "private discovery must skip pins, LAN and interface lookup");
    }

    #[test]
    fn reach_is_ordered_inclusively() {
        assert!(SpeechReach::Local < SpeechReach::Machine);
        assert!(SpeechReach::Machine < SpeechReach::Lan);
        assert_eq!(SpeechReach::default(), SpeechReach::Lan);
    }

    #[test]
    fn live_dictation_keeps_the_window_voice_defaults() {
        let cfg = SttConfig::live_dictation();
        assert!(cfg.single_segment);
        assert_eq!(cfg.max_tokens, 48);
        assert_eq!(cfg.silence_threshold, Some(0.65));
        assert!(!cfg.timestamps);
    }

    #[test]
    fn local_whisper_stays_in_process() {
        let cfg = SttConfig::local_whisper();
        assert_eq!(cfg.engine, SttEngine::Whisper);
        assert_eq!(cfg.reach, SpeechReach::Local);
        assert!(cfg.single_segment);
    }

    #[test]
    fn utterance_ids_count_from_one_and_cancel_bumps_generation() {
        // A session whose worker fails fast (no engines in a Local reach on
        // a machine without weights) still hands out ids and generations.
        let session = TtsSession::start(TtsConfig {
            engine: TtsEngine::Kokoro,
            reach: SpeechReach::Local,
            ..TtsConfig::default()
        });
        assert_eq!(session.say("a"), 1);
        assert_eq!(session.say("b"), 2);
        session.cancel();
        assert_eq!(session.handle.generation.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn say_options_override_only_what_they_name() {
        let base = TtsConfig { voice: Some("bm_daniel".into()), rate: 1.0, ..TtsConfig::default() };
        let none = SayOptions::default().applied_to(&base);
        assert_eq!(none.voice.as_deref(), Some("bm_daniel"));
        let other = SayOptions { rate: Some(1.2), ..SayOptions::voice("zf_xiaobei") }.applied_to(&base);
        assert_eq!(other.voice.as_deref(), Some("zf_xiaobei"));
        assert_eq!(other.rate, 1.2);
        assert_eq!(other.language, base.language);
    }
}
