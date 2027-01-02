//! The TTS session worker: choose a voice engine once, then render utterances
//! in order. Audio goes back as PCM; the app plays it.

use super::remote::{Nodes, RemotePipe};
use super::weights;
use makepad_system_speech::Voice;
use super::{SpeechAudio, SpeechReach, TtsConfig, TtsEngine, TtsEngineInfo, TtsEvent, TtsMsg, WordTiming};
use crate::client::RequestPolicy;
use crate::pipe::PipeId;
use crate::registry::Domain;
use makepad_system_speech as sys;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

pub(crate) fn run(
    config: TtsConfig,
    msg_rx: Receiver<TtsMsg>,
    event_tx: Sender<TtsEvent>,
    generation: Arc<AtomicU64>,
) {
    let wake = config.wake.clone();
    let send = move |event: TtsEvent| {
        let _ = event_tx.send(event);
        if let Some(wake) = &wake {
            wake();
        }
    };

    let mut engine = match choose(&config, &send) {
        Ok(engine) => engine,
        Err(why) => return send(TtsEvent::Failed(why)),
    };
    send(TtsEvent::Ready(engine.info()));

    while let Ok(TtsMsg::Say { utterance, generation: mine, text, options }) = msg_rx.recv() {
        if mine != generation.load(Ordering::Relaxed) {
            continue;
        }
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let started = Instant::now();
        let say_config = options.applied_to(&config);
        let mut chunk_index = 0u32;
        let mut emit = |audio: SpeechAudio| {
            if mine == generation.load(Ordering::Relaxed) {
                send(TtsEvent::AudioChunk { utterance, index: chunk_index, audio });
            }
            chunk_index += 1;
        };
        let cancelled = || mine != generation.load(Ordering::Relaxed);
        match engine.synthesize(text, &say_config, &cancelled, &mut emit) {
            _ if cancelled() => {}
            Ok((audio, timings)) if !audio.is_empty() => {
                send(TtsEvent::Audio { utterance, audio, timings, secs: started.elapsed().as_secs_f64() });
            }
            Ok(_) => send(TtsEvent::Error { utterance, message: "engine produced no audio".into() }),
            Err(message) => send(TtsEvent::Error { utterance, message }),
        }
    }
}

/// What an engine renders for one text: the PCM, and the words' times when
/// it knows them.
type Spoken = (SpeechAudio, Option<Vec<WordTiming>>);

trait Engine {
    fn info(&self) -> TtsEngineInfo;
    /// `on_chunk` gets each clause as it is ready when `config.stream` is on and the
    /// engine can; the return value is always the whole take.
    fn synthesize(&mut self, text: &str, config: &TtsConfig, cancelled: &dyn Fn() -> bool, on_chunk: &mut dyn FnMut(SpeechAudio)) -> Result<Spoken, String>;
}

// ----------------------------------------------------------------- choosing

fn choose(config: &TtsConfig, send: &dyn Fn(TtsEvent)) -> Result<Box<dyn Engine>, String> {
    let want_kokoro = matches!(config.engine, TtsEngine::Auto | TtsEngine::Kokoro);
    let want_system = matches!(config.engine, TtsEngine::Auto | TtsEngine::System);
    let mut reasons: Vec<String> = Vec::new();
    let policy = if config.on_device_only { RequestPolicy::on_device() } else { RequestPolicy::default() };

    if want_kokoro {
        #[cfg(feature = "tts")]
        {
            if !super::in_process_allowed("kokoro") {
                reasons.push("in-process kokoro is off on this platform (MAKEPAD=kokoro enables it)".into());
            } else if let Some(path) = weights::kokoro_model_path() {
                match kokoro::elect_and_load(&path, config, send, &policy) {
                    Ok(engine) => return Ok(engine),
                    Err(why) => reasons.push(why),
                }
            } else {
                reasons.push(format!("no kokoro weights ({}) on this machine", weights::KOKORO_MODEL_FILE));
            }
        }
        #[cfg(not(feature = "tts"))]
        reasons.push("kokoro is not compiled into this build".into());

        if config.reach >= SpeechReach::Machine {
            send(TtsEvent::Loading { phase: "looking for a kokoro node".into(), fraction: 0.0 });
            match find_node(config, &policy, &Nodes::default()) {
                Ok(Some(pipe)) => return Ok(Box::new(RemoteTts::new(pipe))),
                Err(why) => reasons.push(why),
                Ok(None) => reasons.push(format!("no node in reach ({:?}) serves tts.kokoro", config.reach)),
            }
        }
    }

    if want_system {
        if sys::tts::available() {
            match SystemTts::new(sys::tts::voices(), config) {
                Some(engine) => return Ok(Box::new(engine)),
                None => reasons.push(format!("no system voice is known to do without a network ({})", sys::tts::engine_name())),
            }
        } else {
            reasons.push(format!("no system voice here ({})", sys::tts::engine_name()));
        }
    }

    Err(reasons.join("; "))
}

/// The node that speaks for this config. On-device, the policy leaves only this machine's own.
fn find_node(config: &TtsConfig, policy: &RequestPolicy, nodes: &Nodes) -> Result<Option<RemotePipe>, String> {
    let reach = if config.on_device_only { config.reach.min(SpeechReach::Machine) } else { config.reach };
    RemotePipe::find_with(reach, Domain::Speech, &["kokoro"], policy, nodes)
}

/// The Kokoro voice a config asks for, as a bare pack name.
fn kokoro_voice_name(config: &TtsConfig) -> String {
    config
        .voice
        .as_deref()
        .map(|v| v.strip_suffix(".mkvoice").unwrap_or(v).to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(weights::kokoro_default_voice)
}

// ------------------------------------------------------------- the OS engine

struct SystemTts {
    voices: Vec<Voice>,
    /// Only `voices` may be used: the OS's own choice could be one that needs a network.
    on_device_only: bool,
}

impl SystemTts {
    /// `None` when an on-device session is left without a voice that is known to need no network,
    /// also where the OS lists no voices at all.
    fn new(mut voices: Vec<Voice>, config: &TtsConfig) -> Option<Self> {
        let on_device_only = config.on_device_only;
        if on_device_only {
            voices.retain(|voice| voice.offline);
        }
        (!on_device_only || !voices.is_empty()).then_some(Self { voices, on_device_only })
    }

    /// The voice to name to the OS: one that it lists, since any other name (a Kokoro pack's,
    /// whatever it is called) is refused or replaced there. `None` leaves it to go by the
    /// language, which an on-device session never does.
    fn voice(&self, config: &TtsConfig) -> Option<String> {
        let asked = config.voice.clone().filter(|id| self.voices.iter().any(|voice| voice.id == *id));
        if asked.is_some() || !self.on_device_only {
            return asked;
        }
        let language = |tag: &str| tag.split(['-', '_']).next().unwrap_or_default().to_ascii_lowercase();
        let wanted = language(&config.language);
        self.voices.iter().find(|voice| language(&voice.language) == wanted).or(self.voices.first()).map(|voice| voice.id.clone())
    }
}

impl Engine for SystemTts {
    fn info(&self) -> TtsEngineInfo {
        TtsEngineInfo {
            pipe: PipeId::new("tts.system"),
            engine: sys::tts::engine_name().to_string(),
            remote: None,
            // The OS decides per voice (Apple 22.05 kHz, Windows 16/22/24 kHz
            // by voice); every `Audio` event carries its own rate.
            sample_rate: 0,
            voices: self.voices.clone(),
        }
    }

    fn synthesize(&mut self, text: &str, config: &TtsConfig, _cancelled: &dyn Fn() -> bool, _on_chunk: &mut dyn FnMut(SpeechAudio)) -> Result<Spoken, String> {
        let options = sys::TtsOptions {
            voice: self.voice(config),
            language: config.language.clone(),
            rate: config.rate,
            pitch: config.pitch,
        };
        let audio = sys::tts::synthesize(text, &options).map_err(|e| e.to_string())?;
        Ok((audio, None))
    }
}

// ---------------------------------------------------------------- remote pipe

struct RemoteTts {
    pipe: RemotePipe,
    /// The node's own list of installed voices (older nodes: the English catalogue).
    voices: Vec<Voice>,
}

impl RemoteTts {
    fn new(pipe: RemotePipe) -> Self {
        let voices = pipe.voices();
        RemoteTts { pipe, voices }
    }
}

impl Engine for RemoteTts {
    fn info(&self) -> TtsEngineInfo {
        TtsEngineInfo {
            pipe: PipeId::new("tts.kokoro"),
            engine: format!("kokoro ({})", self.pipe.model),
            remote: Some(self.pipe.base_url.clone()),
            sample_rate: 24_000,
            voices: self.voices.clone(),
        }
    }

    fn synthesize(&mut self, text: &str, config: &TtsConfig, cancelled: &dyn Fn() -> bool, on_chunk: &mut dyn FnMut(SpeechAudio)) -> Result<Spoken, String> {
        if config.stream {
            return self.pipe.synthesize_streaming(text, &kokoro_voice_name(config), config.rate, cancelled, on_chunk);
        }
        self.pipe.synthesize(text, &kokoro_voice_name(config), config.rate, cancelled)
    }
}

// -------------------------------------------------------- in-process kokoro

#[cfg(feature = "tts")]
mod kokoro {
    use super::super::Voice;
    use super::*;
    use crate::machine::{self, Claim, ResidencyState};
    use super::super::kokoro_bank::KokoroBank;
    use std::path::Path;
    use std::time::Duration;

    const HOLDER_PATIENCE: Duration = Duration::from_secs(30);
    const POLL: Duration = Duration::from_millis(150);

    pub(super) struct KokoroLocal {
        bank: KokoroBank,
        voices: Vec<Voice>,
        _residency: Option<machine::ResidencyGuard>,
    }

    impl Engine for KokoroLocal {
        fn info(&self) -> TtsEngineInfo {
            TtsEngineInfo {
                pipe: PipeId::new("tts.kokoro"),
                engine: format!("kokoro ({})", weights::KOKORO_MODEL_FILE),
                remote: None,
                sample_rate: makepad_ai_speech::kokoro::SAMPLE_RATE,
                voices: self.voices.clone(),
            }
        }

        fn synthesize(&mut self, text: &str, config: &TtsConfig, _cancelled: &dyn Fn() -> bool, on_chunk: &mut dyn FnMut(SpeechAudio)) -> Result<Spoken, String> {
            let voice = kokoro_voice_name(config);
            let audio = if config.stream {
                self.bank.synthesize_streaming(&voice, &weights::kokoro_voice_path, text, config.rate, &mut |_, _| true, &mut |samples: &[f32]| {
                    on_chunk(SpeechAudio { samples: samples.to_vec(), sample_rate: makepad_ai_speech::kokoro::SAMPLE_RATE });
                })?
            } else {
                self.bank.synthesize(&voice, &weights::kokoro_voice_path, text, config.rate, &mut |_, _| true)?
            };
            let timings = audio.timings.map(|words| {
                words
                    .into_iter()
                    .map(|w| WordTiming { word: w.word, start: w.start, end: w.end })
                    .collect()
            });
            Ok((SpeechAudio { samples: audio.samples, sample_rate: audio.sample_rate }, timings))
        }
    }

    pub(super) fn elect_and_load(
        path: &Path,
        config: &TtsConfig,
        send: &dyn Fn(TtsEvent),
        policy: &RequestPolicy,
    ) -> Result<Box<dyn Engine>, String> {
        let key = weights::election_key(path);
        let deadline = Instant::now() + HOLDER_PATIENCE;
        loop {
            match machine::read_holder(&key) {
                Ok(Some(record)) => match record.state {
                    ResidencyState::Ready { port } if port > 0 && config.reach >= SpeechReach::Machine => {
                        let url = format!("http://127.0.0.1:{port}");
                        if let Some((_, pipe)) = RemotePipe::at_with(&url, Domain::Speech, &["kokoro"], policy) {
                            return Ok(Box::new(RemoteTts::new(pipe)));
                        }
                        break;
                    }
                    ResidencyState::Ready { .. } => {
                        eprintln!("[hub-tts] {key}: held by pid {} without a usable route — loading a duplicate copy", record.pid);
                        break;
                    }
                    ResidencyState::Loading { fraction } => {
                        send(TtsEvent::Loading { phase: format!("waiting on pid {}", record.pid), fraction });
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

        let voice = kokoro_voice_name(config);
        send(TtsEvent::Loading { phase: format!("loading {}", weights::KOKORO_MODEL_FILE), fraction: 0.0 });
        let started = Instant::now();
        let mut bank = KokoroBank::new(path.to_path_buf(), weights::kokoro_zh_model_path());
        // Warm-up, discarded: loads the model the default voice needs (and the
        // first synthesis initializes the Metal context on this thread: better
        // now than on the first sentence).
        if let Err(reason) = bank.synthesize(&voice, &weights::kokoro_voice_path, "Hi.", 1.0, &mut |_, _| true) {
            let reason = format!("could not load {}: {reason}", path.display());
            if let Some(guard) = guard.as_mut() {
                let _ = guard.publish(ResidencyState::Failed { reason: reason.clone(), retry_after_ms: unix_ms() + 30_000 });
            }
            return Err(reason);
        }
        if let Some(guard) = guard.as_mut() {
            let _ = guard.publish(ResidencyState::Ready { port: 0 });
        }
        send(TtsEvent::Loading {
            phase: format!("loaded kokoro in {:.1}s", started.elapsed().as_secs_f64()),
            fraction: 1.0,
        });
        Ok(Box::new(KokoroLocal { bank, voices: weights::kokoro_voices(), _residency: guard }))
    }

    fn unix_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn voice(id: &str, language: &str, offline: bool) -> Voice {
        Voice { offline, language: language.into(), id: id.into(), ..weights::kokoro_voice(id) }
    }

    fn asks(voice: &str, on_device_only: bool) -> TtsConfig {
        TtsConfig { voice: Some(voice.into()), on_device_only, ..TtsConfig::default() }
    }

    #[test]
    fn an_on_device_voice_never_asks_a_pinned_hub_however_late_it_is_pinned() {
        let (pinned, lookups) = (RefCell::new(Vec::new()), Cell::new(0));
        let nodes = Nodes {
            machine_ports: &|| {
                // Somebody pins another machine's hub just as the search begins.
                pinned.borrow_mut().push("http://192.0.2.1:8765".to_string());
                Vec::new()
            },
            add_and_order_network: &|_, _| lookups.set(lookups.get() + 1),
            tier: &|_| panic!("no node is there to rank"),
        };
        for reach in [SpeechReach::Machine, SpeechReach::Lan] {
            let config = TtsConfig { reach, ..asks("bm_fable", true) };
            assert!(matches!(find_node(&config, &RequestPolicy::on_device(), &nodes), Ok(None)));
        }
        assert_eq!((pinned.borrow().len(), lookups.get()), (2, 0), "pins and LAN are never looked at");
        let config = TtsConfig { reach: SpeechReach::Machine, ..asks("bm_fable", false) };
        assert!(matches!(find_node(&config, &RequestPolicy::default(), &nodes), Ok(None)));
        assert_eq!(lookups.get(), 1, "without the setting they are");
    }

    #[test]
    fn the_system_is_named_only_voices_of_its_own() {
        let all = || vec![voice("com.apple.voice.a", "en-US", true), voice("English_(America)", "en-US", true)];
        // `mine` is a pack that somebody made: its name alone does not tell.
        for id in ["bm_fable", "bm_fable.mkvoice", "af_maple", "zf_xiaobei", "jf_alpha", "mine", "mine.mkvoice", ""] {
            assert_eq!(SystemTts::new(all(), &asks("", false)).unwrap().voice(&asks(id, false)), None, "{id}");
            assert_eq!(SystemTts::new(all(), &asks("", true)).unwrap().voice(&asks(id, true)).as_deref(), Some("com.apple.voice.a"), "{id}");
        }
        for on_device_only in [false, true] {
            let engine = SystemTts::new(all(), &asks("", on_device_only)).unwrap();
            for id in ["com.apple.voice.a", "English_(America)"] {
                assert_eq!(engine.voice(&asks(id, on_device_only)).as_deref(), Some(id));
            }
        }
    }

    #[test]
    fn a_system_that_lists_no_voices_is_no_on_device_engine() {
        assert!(SystemTts::new(Vec::new(), &asks("", true)).is_none());
        // Elsewhere it speaks as it likes, and is told no name that it may not know.
        let engine = SystemTts::new(Vec::new(), &asks("mine", false)).unwrap();
        assert_eq!(engine.voice(&asks("mine", false)), None);
    }

    #[test]
    fn an_on_device_voice_of_the_system_needs_no_network() {
        let all = || vec![voice("far-en", "en-US", false), voice("near-nl", "nl-NL", true), voice("near-en", "en_GB", true)];
        let engine = SystemTts::new(all(), &asks("", true)).unwrap();
        assert!(engine.voices.iter().map(|voice| voice.id.as_str()).eq(["near-nl", "near-en"]));
        // Neither the one that was asked for nor the system's own choice, which could be it.
        for (id, is) in [("far-en", "near-en"), ("bm_fable", "near-en"), ("near-nl", "near-nl")] {
            assert_eq!(engine.voice(&asks(id, true)).as_deref(), Some(is));
        }
        assert!(SystemTts::new(vec![voice("far-en", "en-US", false)], &asks("", true)).is_none());
        let engine = SystemTts::new(all(), &asks("", false)).unwrap();
        assert_eq!((engine.voices.len(), engine.voice(&asks("far-en", false)).as_deref()), (3, Some("far-en")));
    }
}
