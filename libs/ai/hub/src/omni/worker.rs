use super::tdm::{Duplex, Framer, Native, Sink, Thinker, BLOCK};
use super::{KokoroVoiceOutput, OmniEvent, OmniVoiceConfig, OmniVoiceOutput, WakeHook, HIDDEN_WIDTH};
use crate::speech::PcmSpscRing;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, Thread};

type Capture = PcmSpscRing<65536>;
const OUTPUT: usize = 131072;
const PACKET: usize = 960;
const EVENTS: usize = 64;

struct Shared {
    stopped: AtomicBool,
    utterance_generation: AtomicU64,
    resetting: AtomicU64,
    active: AtomicU64,
    finished: AtomicU64,
    output: PcmSpscRing<OUTPUT>,
    wake: Option<WakeHook>,
}

impl Shared {
    fn notify(&self) {
        if let Some(wake) = &self.wake { wake(); }
    }

    fn generation(&self) -> u64 { self.utterance_generation.load(Ordering::Acquire) }
}

enum Command {
    Result(u64, String),
    Reset(Arc<Capture>, String, String),
}

#[derive(Default, Clone, Copy)]
struct Packet {
    generation: u64,
    utterance: u64,
    remaining: usize,
}

/// One producer/consumer handle. The worker owns all inference, including
/// model loading. Dropping the handle signals shutdown without joining.
pub struct OmniVoiceSession {
    shared: Arc<Shared>,
    input: Arc<Capture>,
    worker: Thread,
    commands: SyncSender<(u64, Command)>,
    events: Receiver<(u64, OmniEvent)>,
    packets: Receiver<Packet>,
    reading: Packet,
    interrupted: Option<u64>,
    barge_power: Option<f32>,
    power: f32,
    samples: usize,
    loud: bool,
}

type OutputFactory = Box<dyn FnOnce(&OmniVoiceConfig) -> Result<Box<dyn OmniVoiceOutput>, String> + Send>;

struct Worker {
    shared: Arc<Shared>,
    input: Arc<Capture>,
    generation: u64,
    commands: Receiver<(u64, Command)>,
    events: SyncSender<(u64, OmniEvent)>,
    packets: SyncSender<Packet>,
    utterance: u64,
    speaking: bool,
}

impl OmniVoiceSession {
    /// Scratch capacity for a full event mailbox and an out-of-band interruption.
    pub const POLL_CAPACITY: usize = EVENTS + 1;

    pub fn start(config: OmniVoiceConfig) -> Result<Self, String> {
        Self::with_output(config, Self::kokoro)
    }

    fn kokoro(config: &OmniVoiceConfig) -> Result<Box<dyn OmniVoiceOutput>, String> {
        Ok(Box::new(KokoroVoiceOutput::load(&config.cache, &config.voice)?))
    }

    /// Select the installed native voice on Metal, with Kokoro for other
    /// platforms and partial installations. All file access is on the worker.
    pub fn preferred(config: OmniVoiceConfig) -> Result<Self, String> {
        Self::with_output(config, |config| {
            if !config.thinker.is_file() || !config.encoder.is_file() {
                return Err("Install the MiniCPM-o 5.5 model and audio encoder to use Omni Voice.".into());
            }
            #[cfg(all(feature = "omni-token2wav", target_os = "macos"))]
            {
                use makepad_ai_speech::token2wav::{Backend, Token2WavPipeline};
                if let Some(root) = config.thinker.parent().filter(|root| Token2WavPipeline::is_installed(root)) {
                    return Ok(Box::new(Token2WavPipeline::load(root, Backend::Metal)?));
                }
            }
            Self::kokoro(config)
        })
    }

    #[cfg(feature = "omni-token2wav")]
    pub fn token2wav(config: OmniVoiceConfig, backend: makepad_ai_speech::token2wav::Backend) -> Result<Self, String> {
        Self::with_output(config, move |config| {
            let root = config.thinker.parent().ok_or("missing omni model directory")?;
            Ok(Box::new(makepad_ai_speech::token2wav::Token2WavPipeline::load(root, backend)?))
        })
    }

    /// The factory runs on the resident thread. Metal objects stay on the
    /// thread that constructed them and the voice itself need not be Send.
    pub fn with_output(config: OmniVoiceConfig, factory: impl FnOnce(&OmniVoiceConfig)
        -> Result<Box<dyn OmniVoiceOutput>, String> + Send + 'static) -> Result<Self, String> {
        Self::spawn(config, Box::new(factory))
    }

    fn spawn(mut config: OmniVoiceConfig, factory: OutputFactory) -> Result<Self, String> {
        if !(0.0..=1.0).contains(&config.speak_threshold) || !config.speech_rms.is_finite() ||
            config.speech_rms <= 0. || config.barge_rms.is_some_and(|x| !x.is_finite() || x <= 0.) {
            return Err("invalid omni speech threshold".into());
        }
        let (mut session, mut worker) = Self::pair(config.wake.take(), config.barge_rms);
        let handle = thread::Builder::new().name("omni-voice".into()).spawn(move || {
            if let Err(e) = worker.run(config, factory) {
                worker.event(OmniEvent::Error(e));
            }
        }).map_err(|e| e.to_string())?;
        session.worker = handle.thread().clone();
        Ok(session)
    }

    fn pair(wake: Option<WakeHook>, barge: Option<f32>) -> (Self, Worker) {
        let shared = Arc::new(Shared {
            output: PcmSpscRing::new(), stopped: AtomicBool::new(false),
            utterance_generation: AtomicU64::new(1), resetting: AtomicU64::new(0),
            active: AtomicU64::new(0),
            finished: AtomicU64::new(0), wake,
        });
        let input = Arc::new(Capture::new());
        let (events, rx) = sync_channel(EVENTS);
        let (tx, commands) = sync_channel(EVENTS);
        let (packets, metadata) = sync_channel(OUTPUT.div_ceil(PACKET) + 1);
        let session = Self {
            shared: shared.clone(), input: input.clone(), worker: thread::current(), commands: tx,
            packets: metadata, reading: Packet::default(), events: rx, interrupted: None,
            barge_power: barge.map(|r| r * r), power: 0., samples: 0, loud: false,
        };
        let worker = Worker {
            shared, input, generation: 1, commands, events, packets,
            utterance: 0, speaking: false,
        };
        (session, worker)
    }

    /// Returns accepted samples. Keep and retry any unaccepted suffix.
    pub fn push_pcm(&mut self, pcm: &[f32]) -> usize {
        let mut n = 0;
        for &sample in pcm {
            if !self.input.push(sample) { break }
            n += 1;
            if let Some(threshold) = self.barge_power {
                self.power += sample * sample;
                self.samples += 1;
                if self.samples == BLOCK {
                    let loud = self.power >= BLOCK as f32 * threshold;
                    if loud && self.loud && self.is_speaking() {
                        self.barge_in();
                    }
                    self.loud = loud;
                    self.samples = 0;
                    self.power = 0.;
                }
            }
        }
        if n != 0 { self.worker.unpark(); }
        n
    }

    pub fn pop_pcm(&mut self, out: &mut [f32]) -> usize { self.pop_pcm_tagged(out).1 }

    /// Returns one utterance per read, even across a partial packet.
    pub fn pop_pcm_tagged(&mut self, out: &mut [f32]) -> (u64, usize) {
        let mut n = 0;
        let mut id = 0;
        while n < out.len() {
            if self.reading.remaining == 0 {
                let Ok(packet) = self.packets.try_recv() else { break };
                self.reading = packet;
            }
            if self.reading.generation != self.shared.generation() {
                self.discard_packet();
                continue;
            }
            if n > 0 && id != self.reading.utterance { break }
            id = self.reading.utterance;
            let end = (n + self.reading.remaining).min(out.len());
            let got = self.shared.output.pop_slice(&mut out[n..end]);
            debug_assert_eq!(got, end - n);
            self.reading.remaining -= got;
            n += got;
        }
        if n > 0 { self.worker.unpark(); }
        self.is_speaking();
        (id, n)
    }

    fn is_speaking(&self) -> bool {
        let active = self.shared.active.load(Ordering::Acquire);
        if active == 0 { return false }
        if self.shared.finished.load(Ordering::Acquire) != active || self.shared.output.available() != 0 {
            return true;
        }
        match self.shared.active.compare_exchange(active, 0, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => false,
            Err(current) => current != 0,
        }
    }

    fn discard_packet(&mut self) {
        let mut discard = [0.; PACKET];
        self.shared.output.pop_slice(&mut discard[..self.reading.remaining]);
        self.reading.remaining = 0;
        self.worker.unpark();
    }

    pub fn generation(&self) -> u64 { self.shared.generation() }

    /// Only the consumer advances the PCM read cursor. A packet racing
    /// cancellation still has the old generation and is skipped on read.
    pub fn barge_in(&mut self) -> u64 {
        self.shared.utterance_generation.fetch_add(1, Ordering::AcqRel);
        let id = self.shared.active.swap(0, Ordering::AcqRel);
        if id != 0 { self.interrupted = Some(id); }
        if self.reading.remaining > 0 { self.discard_packet(); }
        while let Ok(packet) = self.packets.try_recv() {
            self.reading = packet;
            if packet.generation == self.shared.generation() { break }
            self.discard_packet();
        }
        self.worker.unpark();
        self.shared.notify();
        id
    }

    /// On backpressure the caller retains the complete reply for retry.
    pub fn push_tool_result(&mut self, call_id: u64, result: String) -> Result<(), TrySendError<String>> {
        match self.commands.try_send((self.generation(), Command::Result(call_id, result))) {
            Ok(()) => { self.worker.unpark(); Ok(()) }
            Err(TrySendError::Full((_, Command::Result(_, text)))) => Err(TrySendError::Full(text)),
            Err(TrySendError::Disconnected((_, Command::Result(_, text)))) => Err(TrySendError::Disconnected(text)),
            Err(_) => unreachable!("only a tool reply was submitted"),
        }
    }

    /// A new caller gets a fresh microphone ring and system prompt. No
    /// samples from the previous stream can be reinterpreted as new input.
    pub fn reset(&mut self, task: String, tools_json: String) -> Result<(), String> {
        // Publish the handoff before waking the worker. Until it has the
        // new capture ring, it must never label old input with the new epoch.
        self.shared.resetting.store(self.generation() + 1, Ordering::Release);
        self.barge_in();
        self.interrupted = None;
        self.samples = 0;
        self.power = 0.;
        self.loud = false;
        let input = Arc::new(Capture::new());
        let command = Command::Reset(input.clone(), task, tools_json);
        if let Err(e) = self.commands.try_send((self.generation(), command)) {
            self.shared.resetting.store(0, Ordering::Release);
            self.worker.unpark();
            return Err(format!("cannot reset omni stream: {e}"));
        }
        self.input = input;
        self.worker.unpark();
        Ok(())
    }

    /// Reserve scratch once with [Self::POLL_CAPACITY]. A smaller
    /// scratch drains one batch at a time without allocating or losing events.
    pub fn poll(&mut self, scratch: &mut Vec<OmniEvent>) {
        scratch.clear();
        if let Some(utterance_id) = self.interrupted.take() {
            scratch.push(OmniEvent::BargeIn { utterance_id });
        }
        let mut received = false;
        while scratch.len() < scratch.capacity() || scratch.capacity() == 0 {
            let Ok((generation, event)) = self.events.try_recv() else { break };
            received = true;
            if generation == self.generation() || matches!(event, OmniEvent::Error(_)) { scratch.push(event); }
        }
        if received { self.worker.unpark(); }
    }
}

impl Drop for OmniVoiceSession {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

impl Worker {
    fn run(&mut self, config: OmniVoiceConfig, factory: OutputFactory) -> Result<(), String> {
        let mut output = factory(&config)?;
        if self.shared.stopped.load(Ordering::Acquire) { return Ok(()) }
        let mut model = Native::load(&config)?;
        let mut duplex = Duplex::new(&mut model, &config.task, &config.tools_json, config.speak_threshold)?;
        let mut framer = Framer::new(config.early_flush, config.speech_rms);
        self.event(OmniEvent::Ready);
        while !self.shared.stopped.load(Ordering::Acquire) {
            let epoch = self.shared.generation();
            if epoch != self.generation {
                self.generation = epoch;
                self.speaking = false;
                output.cancel();
                if self.shared.resetting.load(Ordering::Acquire) == 0 { duplex.cancel(&mut model)?; }
                framer.reset();
            }
            while let Ok((generation, command)) = self.commands.try_recv() {
                match command {
                    Command::Reset(input, task, tools) => {
                        if self.shared.resetting.load(Ordering::Acquire) != generation { continue }
                        self.input = input;
                        self.generation = self.shared.generation();
                        self.speaking = false;
                        output.cancel();
                        model.clear()?;
                        duplex.reconfigure(&mut model, &task, &tools)?;
                        framer.reset();
                        if self.shared.resetting.compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                            self.event(OmniEvent::Ready);
                        }
                    }
                    Command::Result(id, data) if generation == self.generation => {
                        if let Err(e) = duplex.result(&model, id, &data) { self.event(OmniEvent::Warning(e)); }
                    }
                    _ => {}
                }
            }
            if self.cancelled() { continue; }
            if self.shared.resetting.load(Ordering::Acquire) != 0 {
                thread::park();
                continue;
            }
            let block = framer.input();
            if self.input.available() < block.len() {
                thread::park();
                continue;
            }
            self.input.pop_slice(block);
            if framer.advance() {
                duplex.unit(&mut model, framer.samples(), &mut Playback { worker: self, output: &mut *output })?;
                framer.begin(model.prime());
            }
        }
        Ok(())
    }

    fn publish(&self, mut pcm: &[f32]) {
        while !pcm.is_empty() && !self.cancelled() {
            let mut n = 0;
            for &sample in &pcm[..PACKET.min(pcm.len())] {
                if !self.shared.output.push(sample) { break }
                n += 1;
            }
            if n == 0 {
                thread::park();
                continue;
            }
            // Publish a descriptor even if interrupted during the copy. The
            // consumer must retire those exact samples before the next turn.
            let packet = Packet { generation: self.generation, utterance: self.utterance, remaining: n };
            loop {
                match self.packets.try_send(packet) {
                    Ok(()) => break,
                    Err(TrySendError::Full(_)) if !self.shared.stopped.load(Ordering::Acquire) => thread::park(),
                    Err(_) => return,
                }
            }
            self.shared.notify();
            pcm = &pcm[n..];
        }
    }

    fn cancelled(&self) -> bool {
        self.shared.stopped.load(Ordering::Acquire) || self.generation != self.shared.generation()
    }

    fn event(&mut self, mut event: OmniEvent) {
        let fatal = matches!(event, OmniEvent::Error(_));
        while !self.shared.stopped.load(Ordering::Acquire) && (fatal || self.generation == self.shared.generation()) {
            match self.events.try_send((self.generation, event)) {
                Ok(()) => { self.shared.notify(); break }
                Err(TrySendError::Full((_, pending))) => { event = pending; thread::park(); }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    }
}

struct Playback<'a> {
    worker: &'a mut Worker,
    output: &'a mut dyn OmniVoiceOutput,
}

impl Sink for Playback<'_> {
    fn cancelled(&self) -> bool { self.worker.cancelled() }
    fn event(&mut self, event: OmniEvent) { self.worker.event(event) }

    fn spoken(&mut self, id: i32, hidden: &[f32; HIDDEN_WIDTH], text: &str) -> Result<(), String> {
        let w = &mut self.worker;
        if !w.speaking {
            w.utterance += 1;
            w.speaking = true;
            w.shared.active.store(w.utterance, Ordering::Release);
            if w.cancelled() {
                w.shared.active.store(0, Ordering::Release);
                return Ok(());
            }
            w.event(OmniEvent::SpeechStarted { utterance_id: w.utterance });
        }
        self.output.token(id, hidden, text, &mut |samples| w.publish(samples))
    }

    fn flush_chunk(&mut self) -> Result<(), String> {
        let w = &mut self.worker;
        if w.speaking && !w.cancelled() {
            self.output.flush_chunk(&mut |samples| w.publish(samples))?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        let w = &mut self.worker;
        if w.speaking {
            self.output.finish(&mut |samples| w.publish(samples))?;
            w.speaking = false;
            w.shared.finished.store(w.utterance, Ordering::Release);
            w.event(OmniEvent::SpeechEnded { utterance_id: w.utterance });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::omni::NativeToken2Wav;
    use std::time::{Duration, Instant};

    impl OmniVoiceSession {
        pub(crate) fn failed_for_test(message: &str) -> Self {
            let (session, mut worker) = Self::pair(None, None);
            worker.event(OmniEvent::Error(message.into()));
            session
        }
    }

    #[test]
    fn preferred_reports_missing_weights_from_the_voice_worker() {
        let mut config = OmniVoiceConfig::new(std::path::Path::new(""), Default::default(), Default::default());
        let (send, receive) = sync_channel(1);
        config.wake = Some(Arc::new(move || {
            let _ = send.try_send(thread::current());
        }));
        let mut session = OmniVoiceSession::preferred(config).unwrap();
        let worker = receive.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(worker.name(), Some("omni-voice"));
        assert_ne!(worker.id(), thread::current().id());
        let mut events = Vec::with_capacity(1);
        session.poll(&mut events);
        assert!(matches!(&events[..], [OmniEvent::Error(message)] if message.contains("Install")));
    }

    #[test]
    fn short_slots_publish_pcm_before_finishing_one_utterance() {
        struct Voice(f32);
        impl NativeToken2Wav for Voice {
            fn push_token(&mut self, id: i32, _: &[f32; HIDDEN_WIDTH],
                _: &mut dyn FnMut(&[f32])) -> Result<(), String> {
                self.0 = id as f32;
                Ok(())
            }
            fn flush_chunk(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
                pcm(&[self.0]);
                Ok(())
            }
            fn flush(&mut self, _: &mut dyn FnMut(&[f32])) -> Result<(), String> { Ok(()) }
            fn reset(&mut self) {}
        }
        let (mut session, mut worker) = OmniVoiceSession::pair(None, None);
        let mut voice = Voice(0.);
        let mut playback = Playback { worker: &mut worker, output: &mut voice };
        let mut events = Vec::with_capacity(EVENTS);
        for id in 1..=2 {
            playback.spoken(id, &[0.; HIDDEN_WIDTH], "").unwrap();
            playback.flush_chunk().unwrap();
            let mut pcm = [0.; 1];
            assert_eq!(session.pop_pcm_tagged(&mut pcm), (1, 1));
            assert_eq!(pcm, [id as f32]);
            assert!(session.is_speaking());
        }
        session.poll(&mut events);
        assert_eq!(events, [OmniEvent::SpeechStarted { utterance_id: 1 }]);
        playback.finish().unwrap();
        session.poll(&mut events);
        assert_eq!(events, [OmniEvent::SpeechEnded { utterance_id: 1 }]);
        assert!(!session.is_speaking());
    }

    #[test]
    fn loud_input_after_playback_finishes_does_not_barge_in() {
        let (mut session, worker) = OmniVoiceSession::pair(None, Some(0.01));
        worker.shared.active.store(7, Ordering::Release);
        worker.shared.finished.store(7, Ordering::Release);
        assert_eq!(session.push_pcm(&[0.1; 2 * BLOCK]), 2 * BLOCK);
        assert_eq!(session.generation(), worker.generation);
        assert_eq!(worker.shared.active.load(Ordering::Acquire), 0);
        let mut events = Vec::with_capacity(1);
        session.poll(&mut events);
        assert!(events.is_empty());
    }

    #[test]
    fn fatal_error_survives_a_generation_change_before_send() {
        let (mut session, mut worker) = OmniVoiceSession::pair(None, None);
        session.barge_in();
        assert!(worker.cancelled());
        worker.event(OmniEvent::Error("worker failed".into()));
        let mut events = Vec::with_capacity(1);
        session.poll(&mut events);
        assert_eq!(events, [OmniEvent::Error("worker failed".into())]);
    }

    #[test]
    fn barge_in_discards_queued_and_late_pcm_and_cancels_the_utterance() {
        let (mut session, mut worker) = OmniVoiceSession::pair(None, Some(0.01));
        let mut events = Vec::with_capacity(EVENTS);
        worker.utterance = 7;
        worker.shared.active.store(worker.utterance, Ordering::Release);
        worker.publish(&[0.2; OUTPUT]);
        let mut pcm = [0.; 320];
        assert_eq!(session.pop_pcm_tagged(&mut pcm), (7, 320));
        assert_eq!(session.push_pcm(&[0.1; BLOCK]), BLOCK);
        assert_eq!(session.generation(), 1);
        let start = Instant::now();
        assert_eq!(session.push_pcm(&[0.1; BLOCK]), BLOCK);
        let flush = start.elapsed();
        assert!(flush < Duration::from_millis(1), "flush {flush:?}");
        assert_eq!(session.generation(), 2);
        assert!(worker.cancelled());
        assert_eq!(session.shared.output.available(), 0);
        session.poll(&mut events);
        assert_eq!(events, [OmniEvent::BargeIn { utterance_id: 7 }]);
        // A producer can be preempted between publishing samples and their descriptor.
        worker.shared.output.push(0.9);
        worker.packets.try_send(Packet { generation: 1, utterance: 7, remaining: 1 }).unwrap();
        worker.generation = 2;
        worker.utterance = 8;
        worker.publish(&[0.4; 160]);
        assert_eq!(session.pop_pcm_tagged(&mut pcm), (8, 160));
        assert_eq!(&pcm[..160], &[0.4; 160]);
        eprintln!("omni full playback flush {flush:?}");
    }

    #[test]
    fn event_batches_and_tool_replies_keep_order_across_backpressure() {
        let (mut session, mut worker) = OmniVoiceSession::pair(None, None);
        let mut events = Vec::with_capacity(1);
        worker.event(OmniEvent::Ready);
        worker.event(OmniEvent::ToolCall { call_id: 3, name: "lookup".into(), arguments: "{}".into() });
        session.poll(&mut events);
        assert_eq!(events, [OmniEvent::Ready]);
        session.poll(&mut events);
        assert!(matches!(events.as_slice(), [OmniEvent::ToolCall { call_id: 3, .. }]));
        session.push_tool_result(3, "sunny".into()).unwrap();
        assert!(matches!(worker.commands.try_recv(), Ok((1, Command::Result(3, result))) if result == "sunny"));
        session.push_pcm(&[0.1; BLOCK]);
        worker.event(OmniEvent::SilentUnitDropped);
        session.reset(String::new(), String::new()).unwrap();
        session.poll(&mut events);
        assert!(events.is_empty());
        assert_eq!(session.input.available(), 0);
        assert_eq!(worker.input.available(), BLOCK);
        for n in 1..EVENTS { session.push_tool_result(n as u64, String::new()).unwrap(); }
        let Err(TrySendError::Full(text)) = session.push_tool_result(100, "retry".into()) else {
            panic!("expected backpressure");
        };
        assert_eq!(text, "retry");
    }

    // Opt into a real-time, wall-clock A/B run with installed Q4 weights.
    // The clips end at speech offset. Keep feeding silence to exercise
    // delayed replies. No external files are needed by the normal suite.
    #[test]
    fn paced_duplex() {
        let Some(dir) = std::env::var_os("OMNI_CLIPS").map(std::path::PathBuf::from) else { return };
        let task = std::env::var("OMNI_TASK").unwrap_or_default();
        let cache = crate::home::weights_dir();
        for adaptive in [true, false] {
            let mut config = OmniVoiceConfig::from_cache(&cache, "minicpm-o-5.5-q4").unwrap();
            config.task.clone_from(&task);
            config.early_flush = adaptive;
            config.barge_rms = None;
            let reader = thread::current();
            config.wake = Some(Arc::new(move || reader.unpark()));
            #[cfg(feature = "omni-token2wav")]
            let native = std::env::var_os("OMNI_NATIVE").is_some();
            #[cfg(not(feature = "omni-token2wav"))]
            let native = false;
            let mut session = match native {
                #[cfg(feature = "omni-token2wav")]
                true => OmniVoiceSession::token2wav(config, makepad_ai_speech::token2wav::Backend::Metal),
                _ => OmniVoiceSession::start(config),
            }.unwrap();
            let mut events = Vec::with_capacity(EVENTS);
            let mut ttfa = Vec::new();
            let mut rejected = 0;
            for index in 0..=if native { 1 } else { 40 } {
                let name = match index {
                    0 => "silence".into(),
                    1..=20 => format!("addressed{index:02}"),
                    _ => format!("room{:02}", index - 20),
                };
                let mut audio = if index == 0 { vec![0.; 6 * 16000] } else {
                    let bytes = std::fs::read(dir.join(format!("{name}.wav"))).unwrap();
                    let (pcm, rate) = crate::wav::decode_wav_to_mono_f32(&bytes).unwrap();
                    assert_eq!(rate, 16000);
                    session.reset(task.clone(), String::new()).unwrap();
                    pcm
                };
                let timeout = Instant::now() + Duration::from_secs(90);
                loop {
                    session.poll(&mut events);
                    if events.contains(&OmniEvent::Ready) { break }
                    assert!(events.is_empty() && Instant::now() < timeout, "{events:?}");
                    thread::park_timeout(timeout.saturating_duration_since(Instant::now()));
                }
                let end = Duration::from_secs_f64(audio.len() as f64 / 16000.);
                audio.resize(audio.len() + 4 * 16000, 0.);
                let mut first = None;
                let mut token_ms = None;
                let mut recorded = Vec::new();
                let mut listens = 0;
                let mut evictions = 0;
                let mut packet = [0.; PACKET];
                let start = Instant::now();
                for (i, chunk) in audio.chunks(BLOCK).enumerate() {
                    let deadline = start + Duration::from_millis((i as u64 + 1) * 20);
                    loop {
                        session.poll(&mut events);
                        for event in &events {
                            match event {
                                OmniEvent::SilentUnitDropped => listens += 1,
                                OmniEvent::SilentWindowEvicted => evictions += 1,
                                OmniEvent::SpeechStarted { .. } => {
                                    token_ms.get_or_insert((start.elapsed().as_secs_f64() - end.as_secs_f64()) * 1000.);
                                }
                                OmniEvent::SpeechEnded { .. } => {}
                                other => panic!("unexpected {other:?}"),
                            }
                        }
                        loop {
                            let n = session.pop_pcm(&mut packet);
                            if n == 0 { break }
                            assert!(packet[..n].iter().all(|v| v.is_finite() && v.abs() <= 1.));
                            if first.is_none() && packet[..n].iter().any(|v| v.abs() > 0.001) {
                                first = Some((start.elapsed().as_secs_f64() - end.as_secs_f64()) * 1000.);
                            }
                            recorded.extend_from_slice(&packet[..n]);
                        }
                        if Instant::now() >= deadline { break }
                        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                    }
                    assert_eq!(session.push_pcm(chunk), chunk.len());
                    if first.is_some() && start.elapsed() > end && recorded.len() >= 12000 { break }
                    if token_ms.is_none() && start.elapsed() >= end + Duration::from_secs(2) { break }
                }
                let spoken = token_ms.is_some();
                let rms = (recorded.iter().map(|x| x * x).sum::<f32>() / recorded.len().max(1) as f32).sqrt();
                eprintln!("adaptive={adaptive} clip={name} listen={listens} evicted={evictions} speak={spoken} token_ms={token_ms:?} ttfa_ms={first:?} samples={} rms={rms:.5}", recorded.len());
                if index == 0 { assert!(!spoken && evictions > 0); }
                else if index <= 20 {
                    if let Some(ms) = first {
                        if ttfa.is_empty() {
                            std::fs::write(dir.join(format!("output-{native}-{adaptive}.wav")),
                                crate::wav::encode_wav_pcm16_mono(&recorded, 24000)).unwrap();
                        }
                        ttfa.push(ms);
                    }
                } else if !spoken && listens > 0 { rejected += 1; }
            }
            ttfa.sort_by(f64::total_cmp);
            let n = ttfa.len();
            assert!(n > 0);
            if native {
                eprintln!("native first audible {:.3}ms", ttfa[0]);
                break;
            }
            eprintln!("adaptive={adaptive} answered={n}/20 rejected={rejected}/20 median_ms={:.3}",
                (ttfa[(n - 1) / 2] + ttfa[n / 2]) * 0.5);
        }
    }
}
