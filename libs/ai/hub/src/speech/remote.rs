//! A speech pipe on another node: the co-located machine node over loopback,
//! or a LAN node found through the beacon listener. Fed PCM uses one
//! WebSocket per utterance on hubs advertising `stt_stream`. File jobs and
//! older hubs use `/generate`.

use super::{SpeechReach, SttConfig};
use crate::client::{ArtifactBytes, ContentProvider, LocalService, RequestPolicy};
use crate::job::{process_origin, GenJob, GenOutput, GenPick, GenRouter, JobPoll, Want};
use crate::protocol::{
    GenerateRequestJson, SpeechTimingsJson, TranscriptJson, MODEL_STATE_DOWNLOADING, MODEL_STATE_LOADED,
    MODEL_STATE_READY, SPEECH_TIMINGS_FORMAT,
};
use crate::registry::Domain;
use crate::http_client::HttpClientRequest;
use crate::wav;
use crate::web_socket::HubWebSocket;
use makepad_micro_serde::{DeJson, DeJsonErr, DeJsonState, SerJson, SerJsonState};
use makepad_network::{web_socket_parser::WebSocketMessage, WsSend};
use makepad_system_speech::{Segment, SpeechAudio, Transcript};
use crate::progress_watch::{ProgressWatch, STALL_AFTER};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Poll cadence for speech jobs: an utterance transcribes in well under a
/// second on a warm node, so the poll interval IS the latency floor.
const POLL: Duration = Duration::from_millis(40);
/// First LAN lookup: beacons come every 2 s, so a fresh listener may need a
/// moment before it has heard anyone.
const FIRST_BEACON_WAIT: Duration = Duration::from_millis(2500);

pub(crate) struct RemotePipe {
    pub base_url: String,
    pub model: String,
    policy: RequestPolicy,
    streaming: OnceLock<bool>,
}

impl RemotePipe {
    /// The best node in reach serving this pipe, by tier then model readiness.
    pub(crate) fn find(reach: SpeechReach, domain: Domain, backends: &[&str]) -> Option<RemotePipe> {
        Self::find_with(reach, domain, backends, &RequestPolicy::default(), &Nodes::default()).ok().flatten()
    }

    pub(super) fn find_with(
        reach: SpeechReach, domain: Domain, backends: &[&str], policy: &RequestPolicy, nodes: &Nodes,
    ) -> Result<Option<Self>, String> {
        let mut best = None;
        for url in nodes.candidates(reach, policy) {
            let candidate = Self::at_with(&url, domain, backends, policy);
            policy.check()?;
            let Some((rank, pipe)) = candidate else { continue };
            // All strict candidates have the same tier. Looking up the interface here
            // would open a socket even though we only need the model's readiness.
            let tier = if policy.is_on_device() { 0 } else { (nodes.tier)(&url) };
            let key = (std::cmp::Reverse(tier), rank);
            if best.as_ref().is_none_or(|(previous, _)| key > *previous) {
                best = Some((key, pipe));
            }
        }
        Ok(best.map(|(_, pipe)| pipe))
    }

    /// The speech-to-text pipe of the hub at `base_url` and no other, or why there is none, in
    /// words for the person: a hub that does not answer, one without the model, one whose model
    /// is not installed or still arriving. Only a loaded or ready model serves.
    pub(crate) fn whisper_at(base_url: &str) -> Result<RemotePipe, String> {
        let models = LocalService::new(base_url).list_models().map_err(|_| "the voice hub does not answer".to_string())?;
        let Some(model) = models.into_iter().find(|m| m.available && m.domain == Domain::Stt.as_str() && m.backend == "whisper") else {
            return Err("the voice hub has no speech-to-text model (whisper)".to_string());
        };
        match model.state.as_str() {
            MODEL_STATE_LOADED | MODEL_STATE_READY => Ok(RemotePipe { base_url: base_url.to_string(), model: model.id, policy: RequestPolicy::default(), streaming: OnceLock::new() }),
            MODEL_STATE_DOWNLOADING => Err("the voice hub is still downloading its whisper model".to_string()),
            _ => Err("the whisper model is not installed on the voice hub".to_string()),
        }
    }

    /// The pipe at one node, with its readiness rank, when it serves one.
    #[cfg(feature = "tts")]
    pub(crate) fn at(base_url: &str, domain: Domain, backends: &[&str]) -> Option<(u8, RemotePipe)> {
        Self::at_with(base_url, domain, backends, &RequestPolicy::default())
    }

    pub(super) fn at_with(base_url: &str, domain: Domain, backends: &[&str], policy: &RequestPolicy) -> Option<(u8, RemotePipe)> {
        let service = LocalService::new(base_url).with_policy(policy.clone());
        let models = service.list_models().ok()?;
        let mut best: Option<(u8, String)> = None;
        for model in models {
            if !model.available || model.domain != domain.as_str() {
                continue;
            }
            if !backends.iter().any(|b| *b == model.backend) {
                continue;
            }
            let rank = match model.state.as_str() {
                MODEL_STATE_LOADED => 3,
                MODEL_STATE_READY => 2,
                MODEL_STATE_DOWNLOADING if !policy.is_on_device() => 1,
                // "absent": the node could acquire it, but a first utterance
                // would wait on a 1.6 GB download. Not a serving pipe today.
                _ => continue,
            };
            if best.as_ref().map_or(true, |(r, _)| rank > *r) {
                best = Some((rank, model.id));
            }
        }
        let (rank, model) = best?;
        Some((rank, RemotePipe { base_url: base_url.to_string(), model, policy: policy.clone(), streaming: OnceLock::new() }))
    }

    /// The node's installed voices (`GET /voices`), or the built-in English
    /// catalogue from a node that predates the route.
    pub(crate) fn voices(&self) -> Vec<makepad_system_speech::Voice> {
        use makepad_system_speech::{Voice, VoiceGender};
        match LocalService::new(&self.base_url).list_voices() {
            Ok(list) if !list.is_empty() => list
                .into_iter()
                .map(|v| Voice {
                    id: v.id,
                    name: v.name,
                    language: v.language,
                    gender: match v.gender.as_str() {
                        "female" => VoiceGender::Female,
                        "male" => VoiceGender::Male,
                        _ => VoiceGender::Unknown,
                    },
                    offline: true,
                })
                .collect(),
            _ => super::weights::kokoro_voice_catalogue(),
        }
    }

    pub(super) fn open_stream(&self, config: &SttConfig) -> Result<Option<RemoteStream>, String> {
        let service = LocalService::new(&self.base_url).with_policy(self.policy.clone());
        let streaming = self.streaming.get_or_init(|| {
            service.health().ok().and_then(|health| health.realtime)
                .is_some_and(|features| features.iter().any(|name| name == STT_STREAM))
        });
        self.policy.check()?;
        if !streaming {
            return Ok(None);
        }
        let body = StreamRequest {
            model: self.model.clone(),
            mode: STT_STREAM.to_string(),
            language: Some(config.language.clone()),
            prompt: Some(config.prompt.clone()),
            partial_results: Some(config.partial_results),
            partial_interval_ms: Some(config.partial_interval_ms),
            single_segment: Some(config.single_segment),
            max_tokens: Some(config.max_tokens),
            silence_threshold: config.silence_threshold,
        }.serialize_json();
        let url = format!("{}/realtime", service.base_url());
        let request = HttpClientRequest::post(&url, "application/json", body.as_bytes());
        let response = self.policy.fetch(&request).map_err(|e| e.to_string())?;
        let status = response.status;
        let bytes = response.read_body_to_vec(crate::client::MAX_JSON_BODY).map_err(|e| e.to_string())?;
        use crate::realtime_wire::{classify_realtime_open_response, RealtimeOpenResponse};
        let (id, path) = match classify_realtime_open_response(status, &bytes) {
            RealtimeOpenResponse::Accepted { job_id, ws_path } => (job_id, ws_path),
            RealtimeOpenResponse::Unavailable { reason } | RealtimeOpenResponse::Failed { reason } => return Err(reason),
        };
        if !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return Err("invalid STT stream job id".into());
        }
        // The socket always goes to the selected origin. A strict session's
        // policy already verified that origin on the admission request.
        let socket = HubWebSocket::open(service.base_url(), &path).map_err(|why| {
            let _ = service.cancel(&id);
            why
        })?;
        socket.set_read_timeout(Duration::from_millis(1));
        Ok(Some(RemoteStream { socket, sent: 0 }))
    }

    pub(crate) fn transcribe(&self, samples_16k: &[f32], language: &str, prompt: &str, cancelled: &dyn Fn() -> bool) -> Result<Transcript, String> {
        let wav = wav::encode_wav_pcm16_mono(samples_16k, super::STT_SAMPLE_RATE);
        let request = GenerateRequestJson {
            model: self.model.clone(),
            input_b64: Some(base64(&wav)),
            input_content_type: Some("audio/wav".to_string()),
            language: Some(language.to_string()),
            prompt: (!prompt.trim().is_empty()).then(|| prompt.to_string()),
            // The wire has no "timestamps" knob; the backend always times its
            // segments and a caller that does not want them ignores them.
            ..Default::default()
        };
        let output = self.run_job_with(Domain::Stt, request, Want::Outputs { media: 1, text: 0 }, true, cancelled, &mut |_| {})?;
        let bytes = output.artifacts.into_iter().next().ok_or_else(|| "job finished without an artifact".to_string())?.bytes;
        let text = std::str::from_utf8(&bytes).map_err(|_| "transcript is not utf-8".to_string())?;
        let json = TranscriptJson::deserialize_json(text).map_err(|e| format!("transcript json: {e:?}"))?;
        Ok(Transcript {
            segments: json
                .segments
                .into_iter()
                .map(|s| Segment { start_ms: s.start_ms, end_ms: s.end_ms, text: s.text })
                .collect(),
            language: json.language,
        })
    }

    /// The PCM, and the word timings when the node sent them (a node that
    /// predates them sends the WAV alone).
    pub(crate) fn synthesize(
        &self,
        text: &str,
        voice: &str,
        speed: f32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(SpeechAudio, Option<Vec<super::WordTiming>>), String> {
        let request = GenerateRequestJson {
            model: self.model.clone(),
            text: Some(text.to_string()),
            voice: (!voice.is_empty()).then(|| voice.to_string()),
            speed: Some(speed as f64),
            ..Default::default()
        };
        let artifacts = self.run_job_with(Domain::Speech, request, Want::All, false, cancelled, &mut |_| {})?.artifacts;
        self.take_from(artifacts)
    }

    fn take_from(&self, artifacts: Vec<ArtifactBytes>) -> Result<(SpeechAudio, Option<Vec<super::WordTiming>>), String> {
        let first = artifacts.first().ok_or_else(|| "job finished without an artifact".to_string())?;
        let (samples, sample_rate) = wav::decode_wav_to_mono_f32(&first.bytes)?;
        // Timings are a nicety: an unreadable sidecar costs the timings, not
        // the take.
        let timings = artifacts
            .iter()
            .skip(1)
            .find(|artifact| artifact.content_type.starts_with("application/json"))
            .and_then(|artifact| std::str::from_utf8(&artifact.bytes).ok())
            .and_then(|text| SpeechTimingsJson::deserialize_json(text).ok())
            .filter(|json| json.format == SPEECH_TIMINGS_FORMAT)
            .map(|json| {
                json.words
                    .into_iter()
                    .map(|w| super::WordTiming { word: w.word, start: w.start, end: w.end })
                    .collect()
            });
        Ok((SpeechAudio { samples, sample_rate }, timings))
    }

    /// [`Self::synthesize`] with `stream: true`: `on_chunk` gets each clause's audio
    /// (mono f32 PCM + rate) as the node publishes it; the return value is the whole
    /// take with its word timings, exactly as the non-streaming call gives it.
    pub(crate) fn synthesize_streaming(
        &self,
        text: &str,
        voice: &str,
        speed: f32,
        cancelled: &dyn Fn() -> bool,
        on_chunk: &mut dyn FnMut(SpeechAudio),
    ) -> Result<(SpeechAudio, Option<Vec<super::WordTiming>>), String> {
        let request = GenerateRequestJson {
            model: self.model.clone(),
            text: Some(text.to_string()),
            voice: (!voice.is_empty()).then(|| voice.to_string()),
            speed: Some(speed as f64),
            stream: Some(true),
            ..Default::default()
        };
        let output = self.run_job_with(Domain::Speech, request, Want::All, false, cancelled, &mut |chunk| {
            if let Ok((samples, sample_rate)) = wav::decode_wav_to_mono_f32(&chunk.bytes) {
                on_chunk(SpeechAudio { samples, sample_rate });
            }
        })?;
        self.take_from(output.artifacts)
    }

    /// Run one job on this node to completion.
    fn run_job_with(
        &self,
        domain: Domain,
        request: GenerateRequestJson,
        want: Want,
        discard: bool,
        cancelled: &dyn Fn() -> bool,
        on_chunk: &mut dyn FnMut(ArtifactBytes),
    ) -> Result<GenOutput, String> {
        if cancelled() { return Err("cancelled".into()); }
        let router = Arc::new(PipeRouter { base_url: self.base_url.clone(), policy: self.policy.clone() });
        let mut job = GenJob::new(router, process_origin("speech"));
        job.start(domain, request, want).map_err(|e| format!("{}: {e}", self.base_url))?;
        // A job is lost only when it stops moving, never for taking long: a node
        // that fell over mid-job keeps answering `running` with an unchanged
        // stage until its lease janitor runs. This caller has no one to ask, so
        // it ends the job with an error naming the silence.
        let mut watch = ProgressWatch::new(Instant::now());
        let mut last = None;
        loop {
            if cancelled() {
                job.cancel();
                return Err("cancelled".into());
            }
            let event = job.poll();
            self.policy.check()?;
            let moved = match event {
                JobPoll::Done(output) => {
                    if discard {
                        // (what was said is the person's: the hub deletes the job once its output
                        // is here; counted, never the contents)
                        if let Err(why) = job.discard() {
                            eprintln!("[speech] the hub did not delete a finished job: {why}");
                        }
                    }
                    self.policy.check()?;
                    return Ok(output);
                }
                JobPoll::Chunk(chunk) => {
                    on_chunk(chunk);
                    true
                }
                JobPoll::Failed(error) => return Err(format!("{}: {error}", self.base_url)),
                JobPoll::Delta(_) => true,
                JobPoll::Progress { permille, stage } => {
                    let state = Some((permille, stage));
                    let moved = last != state;
                    last = state;
                    moved
                }
                JobPoll::Pending => false,
            };
            let now = Instant::now();
            if moved || job.waiting_for_worker() {
                watch.progress(now);
            } else if watch.stalled(now, STALL_AFTER) {
                job.cancel();
                return Err(format!(
                    "{}: speech job made no progress for {} min",
                    self.base_url,
                    STALL_AFTER.as_secs() / 60
                ));
            }
            std::thread::sleep(POLL);
        }
    }
}

pub(crate) const STT_STREAM: &str = "stt_stream";
pub(crate) const FRAME_SAMPLES: usize = super::STT_SAMPLE_RATE as usize * 40 / 1000;
pub(crate) const END_UTTERANCE: &str = r#"{"type":"end"}"#;

/// The STT subset of POST /realtime. Binary frames are little-endian mono
/// PCM16 at 16 kHz. Only the last frame may be shorter than 40 ms.
#[derive(SerJson, DeJson)]
pub struct StreamRequest {
    pub model: String,
    pub mode: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub partial_results: Option<bool>,
    pub partial_interval_ms: Option<u32>,
    pub single_segment: Option<bool>,
    pub max_tokens: Option<usize>,
    pub silence_threshold: Option<f32>,
}

#[derive(SerJson, DeJson)]
pub struct StreamPartial {
    pub confirmed: String,
    pub tentative: String,
}

#[derive(SerJson, DeJson)]
pub struct StreamFinal {
    pub text: String,
    pub lang: String,
    pub ms: u64,
}

#[derive(Default, SerJson, DeJson)]
pub struct StreamReply {
    pub partial: Option<StreamPartial>,
    #[rename(final)]
    pub result: Option<StreamFinal>,
    pub error: Option<String>,
}

pub(super) struct RemoteStream {
    socket: HubWebSocket,
    /// Offset in the retained utterance. If the socket fails the same
    /// samples can still be submitted in full to /generate.
    sent: usize,
}

impl RemoteStream {
    pub(super) fn push(&mut self, samples: &[f32], end: bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        for frame in samples[self.sent..].chunks(FRAME_SAMPLES) {
            if cancelled() {
                return Err("cancelled".into());
            }
            if !end && frame.len() < FRAME_SAMPLES {
                break;
            }
            let mut pcm = Vec::with_capacity(2 * frame.len());
            for sample in frame {
                let value = (sample * 32768.0).round() as i16;
                pcm.extend_from_slice(&value.to_le_bytes());
            }
            self.socket.send(WsSend::Binary(pcm)).map_err(|e| e.to_string())?;
            self.sent += frame.len();
        }
        Ok(())
    }

    /// The hub sends its JSON as either text or binary. A final and the
    /// socket close can arrive in the same read.
    pub(super) fn receive(&mut self, partial: &mut dyn FnMut(String)) -> Result<Option<Transcript>, String> {
        let mut result = None;
        let read = self.socket.read(|frame| {
            if result.is_some() {
                return;
            }
            let text = match frame {
                WebSocketMessage::Text(text) => text,
                WebSocketMessage::Binary(bytes) => std::str::from_utf8(bytes).unwrap_or_default(),
                _ => return,
            };
            match StreamReply::deserialize_json_lenient(text) {
                Ok(StreamReply { result: Some(answer), .. }) => {
                    let mut transcript = Transcript::from_text(answer.text);
                    if !answer.lang.is_empty() && answer.lang != "auto" {
                        transcript.language = Some(answer.lang);
                    }
                    result = Some(Ok(transcript));
                }
                Ok(StreamReply { partial: Some(mut words), .. }) => {
                    words.confirmed.push_str(&words.tentative);
                    partial(words.confirmed);
                }
                Ok(StreamReply { error: Some(why), .. }) => result = Some(Err(why)),
                _ => result = Some(Err("unexpected STT stream response".into())),
            }
        });
        if let Some(result) = result {
            return result.map(Some);
        }
        match read {
            Ok(()) => Ok(None),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub(super) fn finish(
        mut self, samples: &[f32], cancelled: &dyn Fn() -> bool, partial: &mut dyn FnMut(String),
    ) -> Result<Transcript, String> {
        self.push(samples, true, cancelled)?;
        self.socket.send(WsSend::Text(END_UTTERANCE.into())).map_err(|e| e.to_string())?;
        self.socket.set_read_timeout(POLL);
        let mut watch = ProgressWatch::new(Instant::now());
        while !cancelled() {
            if let Some(transcript) = self.receive(&mut |text| {
                watch.progress(Instant::now());
                partial(text);
            })? {
                return Ok(transcript);
            }
            if watch.stalled(Instant::now(), STALL_AFTER) {
                return Err("STT stream stopped responding".into());
            }
        }
        Err("cancelled".into())
    }
}

/// This pipe's node and nothing else: it was chosen for its model already.
struct PipeRouter {
    base_url: String,
    policy: RequestPolicy,
}

impl GenRouter for PipeRouter {
    fn route(&self, _domain: &str, request: &GenerateRequestJson, excluded: &[String]) -> Result<GenPick, String> {
        if excluded.contains(&self.base_url) {
            return Err(format!("{} refused the job", self.base_url));
        }
        Ok(GenPick { provider: Box::new(LocalService::new(&self.base_url).with_policy(self.policy.clone())), base_url: self.base_url.clone(), model: request.model.clone(), model_state: None })
    }
}

fn machine_ports() -> Vec<u16> {
    crate::machine::read_node_entries().into_iter()
        .map(|(_, entry)| entry.port).filter(|port| *port != 0).collect()
}

pub(super) struct Nodes<'a> {
    pub machine_ports: &'a dyn Fn() -> Vec<u16>,
    pub add_and_order_network: &'a dyn Fn(SpeechReach, &mut Vec<String>),
    pub tier: &'a dyn Fn(&str) -> u8,
}

impl Default for Nodes<'_> {
    fn default() -> Self {
        Self { machine_ports: &machine_ports, add_and_order_network: &add_and_order_network, tier: &crate::hub_order::tier }
    }
}

impl Nodes<'_> {
    pub(super) fn candidates(&self, reach: SpeechReach, policy: &RequestPolicy) -> Vec<String> {
        let mut urls = Vec::new();
        if reach >= SpeechReach::Machine {
            urls.extend((self.machine_ports)().into_iter().map(|port| format!("http://127.0.0.1:{port}")));
        }
        if !policy.is_on_device() {
            (self.add_and_order_network)(reach, &mut urls);
        }
        urls
    }
}

fn add_and_order_network(reach: SpeechReach, urls: &mut Vec<String>) {
    if reach >= SpeechReach::Lan {
        let discovered = crate::discovery::start_listener();
        // Give a brand-new listener one beacon interval to hear the fleet,
        // once per process; afterwards the live set is whatever it is.
        static WAITED: OnceLock<()> = OnceLock::new();
        if matches!(&discovered, crate::discovery::Discovery::Available(_)) && discovered.nodes().is_empty() && WAITED.get().is_none() {
            let deadline = Instant::now() + FIRST_BEACON_WAIT;
            while discovered.nodes().is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = WAITED.set(());
        }
        for node in discovered.nodes() {
            let url = node.base_url.trim_end_matches('/').to_string();
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    for pinned in crate::hub_order::pinned_bases() {
        if !urls.contains(&pinned) {
            urls.push(pinned);
        }
    }
    // One ranking for every client: this machine's hub, a pinned hub, the rest
    // sorted; and `find` takes the first of equal readiness, not the last heard.
    crate::hub_order::order(urls);
}

fn base64(bytes: &[u8]) -> String {
    String::from_utf8(makepad_base64::base64_encode(bytes, &makepad_base64::BASE64_STANDARD))
        .unwrap_or_default()
}
