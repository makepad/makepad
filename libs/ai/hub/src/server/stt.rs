//! `POST /realtime` with `mode: "stt_stream"`: one utterance as a `SpeechRealtime` job. The
//! route thread puts the socket's PCM into the session; the speech worker decodes a partial
//! when one is due and the final at the end marker. The wire is `crate::speech::remote`'s.

use super::*;
use crate::backend::{CancelToken, ModelControl};
use crate::jobs::{CancelOutcome, JobClass, QueueClass};
use crate::realtime::SttStreamSession;
use crate::speech::remote::{StreamReply, StreamRequest, END_UTTERANCE, FRAME_SAMPLES, STT_STREAM};
use crate::whisper_backend::SttStream;

/// A speaker's audio arrives continuously: after this long without any, the client is gone or
/// stuck, and the speech worker is freed. A client still there retries through `/generate`.
const SILENT_CLIENT: Duration = Duration::from_secs(30);
/// The longest a cancel raised without a wake (local use, service stop) goes unnoticed.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// The answer to a `POST /realtime` that asks for `stt_stream`; None for any other.
pub(super) fn open(
    shared: &Arc<ServiceShared>,
    caller: &makepad_network::fleet::front::Caller,
    body: &[u8],
) -> Option<HttpServerResponse> {
    let text = std::str::from_utf8(body).ok()?;
    let request = StreamRequest::deserialize_json_lenient(text).ok()?;
    if request.mode != STT_STREAM {
        return None;
    }
    Some(admit_utterance(shared, caller, &request.model, text))
}

fn admit_utterance(
    shared: &Arc<ServiceShared>,
    caller: &makepad_network::fleet::front::Caller,
    model: &str,
    body: &str,
) -> HttpServerResponse {
    let Some(spec) = shared.registry.find(model) else {
        return error_json(404, format!("unknown model: {model}"));
    };
    if spec.backend != "whisper" {
        return error_json(400, format!("model {} has no streaming speech-to-text", spec.id));
    }
    if let Err(reason) = model_availability(spec, &shared.gpu.get(), shared.residency.reserve_mb) {
        return error_json(503, format!("model {} is unavailable: {reason}", spec.id));
    }
    if let Err(refused) = crate::disk_space::check_model(spec, &shared.cache_dir) {
        return generate_refused(&refused);
    }
    if let Some(refused) = host_never_fits(shared, spec) {
        eprintln!("host memory: refused: {refused}");
        return generate_refused(&refused);
    }
    let stream = match SttStream::from_request(body) {
        Ok(stream) => stream,
        Err(e) => return error_json(400, e.to_string()),
    };
    // The session is there before a worker can take the job or the client can connect.
    let submitted = shared.jobs.with(|store| {
        let params = JobParams::Stt { model: spec.id.clone() };
        let job_id = store.enqueue(params, QueuePolicy::Queue, JobClass::SpeechRealtime, QueueClass::Realtime)?;
        shared.stt_sessions.lock().unwrap().insert(job_id.clone(), Arc::new(SttStreamSession::new(stream)));
        Ok::<_, AssetAiError>(job_id)
    });
    match submitted {
        Ok(job_id) => {
            let kind = crate::control::job_kind(spec.domain.as_str(), &spec.backend, "", false);
            crate::control::note_job(&job_id, &caller.client_id, caller.app.as_deref(), &kind);
            shared.job_owners.lock().unwrap().insert(job_id.clone(), caller.client_id.clone());
            ok_json(RealtimeResponseJson { ws_path: Some(format!("/realtime/{job_id}")), job_id: Some(job_id), error: None }.serialize_json())
        }
        Err(refused @ AssetAiError::Unavailable(_)) => generate_refused(&refused),
        Err(e) => error_json(500, e.to_string()),
    }
}

/// Takes the socket when `path` names an utterance.
pub(super) fn connect(
    shared: &ServiceShared,
    path: &str,
    web_socket_id: u64,
    sender: &mpsc::Sender<WebSocketOut>,
) -> bool {
    let Some(job_id) = path.strip_prefix("/realtime/") else { return false };
    let Some(session) = shared.stt_sessions.lock().unwrap().get(job_id).cloned() else { return false };
    if session.attach(sender.clone()) {
        shared.ws_sessions.lock().unwrap().insert(web_socket_id, job_id.to_string());
    }
    true
}

fn of_socket(shared: &ServiceShared, web_socket_id: u64) -> Option<(String, Arc<SttStreamSession>)> {
    let job_id = shared.ws_sessions.lock().unwrap().get(&web_socket_id).cloned()?;
    let session = shared.stt_sessions.lock().unwrap().get(&job_id).cloned()?;
    Some((job_id, session))
}

/// A frame of an utterance's audio; false when the socket is not an utterance's.
pub(super) fn binary(shared: &Arc<ServiceShared>, web_socket_id: u64, data: &[u8]) -> bool {
    let Some((job_id, session)) = of_socket(shared, web_socket_id) else { return false };
    if let Err(e) = session.push_pcm16(data) {
        refuse(shared, &job_id, &session, e);
    }
    true
}

/// The end marker; false when the socket is not an utterance's.
pub(super) fn text(shared: &Arc<ServiceShared>, web_socket_id: u64, message: &str) -> bool {
    let Some((job_id, session)) = of_socket(shared, web_socket_id) else { return false };
    if message == END_UTTERANCE {
        session.end();
    } else {
        refuse(shared, &job_id, &session, AssetAiError::Params("unknown STT stream message".into()));
    }
    true
}

fn refuse(shared: &Arc<ServiceShared>, job_id: &str, session: &SttStreamSession, error: AssetAiError) {
    session.close(Some(error_message(&error)));
    cancel_job_with_teardown(shared, job_id);
}

fn error_message(error: &AssetAiError) -> String {
    StreamReply { error: Some(error.to_string()), ..Default::default() }.serialize_json()
}

/// A queued utterance that was cancelled has no worker to end it; a running one has to look.
pub(super) fn cancelled(shared: &ServiceShared, job_id: &str, outcome: CancelOutcome) {
    let mut sessions = shared.stt_sessions.lock().unwrap();
    match outcome {
        CancelOutcome::Cancelled => {
            if let Some(session) = sessions.remove(job_id) {
                session.close(None);
            }
        }
        _ => {
            if let Some(session) = sessions.get(job_id) {
                session.wake();
            }
        }
    }
}

/// The speech worker's side of one utterance, to its final or its failure.
pub(super) fn execute(shared: &Arc<ServiceShared>, job_id: &str) -> Result<Vec<ArtifactRefJson>, AssetAiError> {
    let Some(session) = shared.stt_sessions.lock().unwrap().get(job_id).cloned() else {
        return Err(AssetAiError::Cancelled);
    };
    let result = transcribe(shared, job_id, &session);
    shared.stt_sessions.lock().unwrap().remove(job_id);
    session.close(match &result {
        Ok(last) => Some(last.clone()),
        Err(AssetAiError::Cancelled) => None,
        Err(e) => Some(error_message(e)),
    });
    result.map(|_| Vec::new())
}

fn transcribe(shared: &Arc<ServiceShared>, job_id: &str, session: &SttStreamSession) -> Result<String, AssetAiError> {
    let (model, cancel, gate) = shared.jobs.with(|store| {
        (store.model_of(job_id), store.cancel_token(job_id).unwrap_or_else(CancelToken::new), store.preempt_gate.clone())
    });
    let model = model.ok_or_else(|| AssetAiError::Backend(format!("job {job_id} is gone")))?;
    let mut stream = session.take_stream().ok_or_else(|| AssetAiError::Backend(format!("job {job_id} has no stream")))?;
    // A cold model loads exactly as a `/generate` job loads it; audio waits in the session.
    if !with_backends(shared, |backends| backends.get(&model).is_some_and(|b| b.is_resident())) {
        let request = GenerateRequestJson { model: model.clone(), ..Default::default() };
        let mut load = GenerateParams::from_request(&request)?;
        load.control = Some(ModelControl::Load);
        run_generate(shared, job_id, load)?;
    }
    shared.jobs.with(|store| store.set_progress(job_id, "listening", 0.0));
    let mut heard = Instant::now();
    loop {
        cancel.check()?;
        if shared.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(AssetAiError::Cancelled);
        }
        // Everything that arrived during the last decode goes in before the next one, so a
        // busy recognizer skips ahead instead of falling behind.
        let (pcm, end) = session.wait(CANCEL_POLL);
        if !pcm.is_empty() {
            heard = Instant::now();
            for frame in pcm.chunks(FRAME_SAMPLES * 2) {
                stream.push_pcm16(frame)?;
            }
        } else if !end && heard.elapsed() >= SILENT_CLIENT {
            return Err(AssetAiError::Params("no audio from the client".into()));
        }
        if !stream.due(end) {
            continue;
        }
        let reply = with_exclusive_backend(shared, &model, |backend| {
            let reply = {
                let _voice = shared.pacing.speech_burst(&gate);
                backend.stt_stream(&mut stream, end, &cancel, &gate)
            };
            if let Err(error) = &reply {
                if !backend.resident_is_healthy_after_error(error) {
                    let _ = unload_backend(&model, backend);
                    set_model_state(shared, &model, ModelTrack::Ready);
                }
            }
            reply
        })?;
        shared.last_used.lock().unwrap().insert(model.clone(), Instant::now());
        match reply {
            Some(last) if end => return Ok(last),
            Some(partial) => session.send(partial),
            None => {}
        }
    }
}

/// The real routes, socket handling and speech worker under the real fed-PCM client; only
/// the recognizer is a stub.
#[cfg(test)]
mod tests {
    use super::*;
    use super::super::lifecycle_tests::{fixture_shared_serving, with_served};
    use crate::backend::{ArtifactData, ProgressSink};
    use crate::protocol::TranscriptSegmentJson;
    use crate::registry::Domain;
    use crate::speech::{SttConfig, SttEvent, SttSession};
    use crate::whisper_backend::WhisperBackend;
    use std::sync::atomic::Ordering;

    /// Bounds a hang only: a passing run waits for events, not for this.
    const WAIT: Duration = Duration::from_secs(5);
    const MODEL: &str = "whisper-test";

    /// What the recognizer saw while decoding.
    #[derive(Debug, PartialEq)]
    struct Heard {
        samples: usize,
        preempted: bool,
        realtime_active: u32,
        streaming: bool,
    }

    /// `during` runs inside every decode, after the observation is sent.
    fn hub(mut during: impl FnMut() + Send + 'static) -> (Arc<ServiceShared>, mpsc::Receiver<Heard>) {
        let mut shared = fixture_shared_serving(&[], None, false);
        let spec = |id: &str, domain, backend: &str| ModelSpec {
            on_demand: Vec::new(), host_load: None, id: id.into(), domain, backend: backend.into(), available: true,
            gated: false, vram_gb: None, min_vram_gb: None, min_compute_cap: None, note: None, license: None, files: Vec::new(),
        };
        let models = &mut Arc::get_mut(&mut shared).unwrap().registry.models;
        models.push(spec(MODEL, Domain::Stt, "whisper"));
        models.push(spec("testpattern", Domain::Image, "testpattern"));
        shared.models.lock().unwrap().insert(MODEL.into(), ModelTrack::Ready);
        let (seen, heard) = mpsc::channel();
        let weak = Arc::downgrade(&shared);
        let backend = WhisperBackend::with_stub(MODEL, Box::new(move |job| {
            let shared = weak.upgrade().unwrap();
            let gate = shared.jobs.with(|store| store.preempt_gate.clone());
            seen.send(Heard {
                samples: job.samples_16k.len(),
                preempted: gate.is_preempted(),
                realtime_active: shared.pacing.page().realtime_ai_active.load(Ordering::Relaxed),
                streaming: !shared.stt_sessions.lock().unwrap().is_empty(),
            }).unwrap();
            during();
            let text = match job.samples_16k.len() {
                4480 => "Open now",
                8960 => "Open Notes",
                _ => "Open Notes.",
            };
            Ok(vec![TranscriptSegmentJson { start_ms: 0, end_ms: 0, text: text.into() }])
        }));
        with_backends(&shared, |backends| {
            backends.insert(MODEL.into(), Box::new(backend));
        });
        (shared, heard)
    }

    fn serve(shared: &Arc<ServiceShared>, run: impl FnOnce(SttSession, &dyn Fn(&str) -> String, u16)) {
        with_served(shared, |port, exchange| {
            let worker = shared.clone();
            let speech = std::thread::spawn(move || lane_worker_loop(worker, JobClass::SpeechRealtime));
            let session = SttSession::start(SttConfig {
                hubs: vec![format!("http://127.0.0.1:{port}")],
                ..SttConfig::os_voice_control()
            });
            assert!(matches!(session.recv_timeout(WAIT), Some(SttEvent::Loading { .. })));
            assert!(matches!(session.recv_timeout(WAIT), Some(SttEvent::Ready(_))));
            run(session, exchange, port);
            shared.stopped.store(true, Ordering::SeqCst);
            shared.jobs.with(|_| ());
            speech.join().unwrap();
        });
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_released(shared: &ServiceShared) {
        until("the utterance is gone", || {
            !shared.jobs.with(|store| store.is_busy()) && shared.stt_sessions.lock().unwrap().is_empty()
        });
        assert!(!shared.jobs.with(|store| store.preempt_gate.clone()).is_preempted());
        assert_eq!(shared.pacing.page().realtime_ai_active.load(Ordering::Relaxed), 0);
    }

    fn final_text(session: &SttSession, id: u64) -> String {
        match session.recv_timeout(WAIT) {
            Some(SttEvent::Final { utterance, transcript, .. }) if utterance == id => transcript.text(),
            other => panic!("expected the final, got {other:?}"),
        }
    }

    /// A heavy generation that waits for a word, then reaches a step boundary.
    struct Heavy(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl ContentBackend for Heavy {
        fn model_id(&self) -> &str { "testpattern" }
        fn ensure_loaded(&mut self, _: &mut BackendCtx) -> Result<(), AssetAiError> { Ok(()) }
        fn is_resident(&self) -> bool { true }
        fn generate(&mut self, _: &GenerateParams, _: ProgressSink, cancel: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
            self.0.send(()).unwrap();
            self.1.recv_timeout(WAIT).unwrap();
            cancel.yield_if_preempted()?;
            Ok(Vec::new())
        }
    }

    #[test]
    fn advertised_stream_runs_on_the_speech_lane_past_a_busy_heavy_worker() {
        let (step, resume) = mpsc::channel();
        let (ready, entered) = mpsc::channel();
        let (pausing, pause) = mpsc::channel::<Arc<crate::gpu_qos::PreemptGate>>();
        // The first decode sends the heavy worker to its step boundary and sees it pause there.
        let (shared, heard) = hub(move || {
            if let Ok(gate) = pause.try_recv() {
                step.send(()).unwrap();
                crate::gpu_qos::tests::wait_for_pause(&gate);
            }
        });
        with_backends(&shared, |backends| {
            backends.insert("testpattern".into(), Box::new(Heavy(ready, resume)));
        });
        serve(&shared, |session, exchange, port| {
            let health = exchange(&format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
            assert!(health.contains("\"stt_stream\""), "{health}");
            // One heavy job generating, an interactive one queued behind it.
            let submit = |class: &str| {
                let body = GenerateRequestJson { model: "testpattern".into(), queue_class: Some(class.into()), memory_only: Some(true), ..Default::default() };
                assert!(route_post(&shared, "/generate", body.serialize_json().as_bytes()).header.starts_with("HTTP/1.1 200"));
            };
            submit("batch");
            let heavy = shared.jobs.with(|store| store.take_next().unwrap());
            submit("interactive");
            let worker = shared.clone();
            let generation = std::thread::spawn(move || execute_job(&worker, &heavy));
            entered.recv_timeout(WAIT).unwrap();
            pausing.send(shared.jobs.with(|store| store.preempt_gate.clone())).unwrap();

            session.feed(vec![0.25; 4480]);
            assert_eq!(session.recv_timeout(WAIT), Some(SttEvent::Partial("Open now".into())));
            let decode = |samples| Heard { samples, preempted: true, realtime_active: 1, streaming: true };
            assert_eq!(heard.try_recv(), Ok(decode(4480)));
            // Waiting for the speaker holds nothing: the paused generation finishes.
            generation.join().unwrap().unwrap();

            session.feed(vec![0.25; 4480]);
            assert_eq!(session.recv_timeout(WAIT), Some(SttEvent::Partial("Open Notes".into())));
            assert_eq!(heard.try_recv(), Ok(decode(8960)));
            session.feed(vec![0.25; 3]);
            let id = session.end_utterance();
            assert_eq!(final_text(&session, id), "Open Notes.");
            assert_eq!(heard.try_recv(), Ok(decode(8963)));
            assert!(heard.try_recv().is_err(), "no decode through /generate");
            until("only the heavy jobs are left", || shared.stt_sessions.lock().unwrap().is_empty()
                && shared.jobs.with(|store| store.pending_count()) == 2);
            assert_eq!(shared.pacing.page().realtime_ai_active.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn cancel_and_disconnect_release_the_speech_lane_for_the_next_utterance() {
        let (release, held) = mpsc::channel::<()>();
        let (holding, hold) = mpsc::channel::<()>();
        let (shared, heard) = hub(move || {
            if hold.try_recv().is_ok() {
                held.recv_timeout(WAIT).unwrap();
            }
        });
        let open = br#"{"model":"whisper-test","mode":"stt_stream"}"#;
        // Queued, and cancelled before any worker: what a client does when its socket fails.
        assert!(route_post(&shared, "/realtime", open).header.starts_with("HTTP/1.1 200"));
        let queued = shared.stt_sessions.lock().unwrap().keys().next().unwrap().clone();
        assert!(route_post(&shared, &format!("/job/{queued}/cancel"), b"").header.starts_with("HTTP/1.1 200"));
        assert!(shared.stt_sessions.lock().unwrap().is_empty());

        serve(&shared, |session, _, _| {
            // The socket closes between frames.
            session.feed(vec![0.25; 4480]);
            assert_eq!(session.recv_timeout(WAIT), Some(SttEvent::Partial("Open now".into())));
            session.cancel();
            assert_released(&shared);

            // It closes in the middle of a decode.
            holding.send(()).unwrap();
            session.feed(vec![0.25; 4480]);
            heard.recv_timeout(WAIT).unwrap();
            heard.recv_timeout(WAIT).unwrap();
            let job = shared.stt_sessions.lock().unwrap().keys().next().unwrap().clone();
            session.cancel();
            until("the disconnect cancels the job", || {
                shared.jobs.with(|store| store.cancel_token(&job).is_some_and(|cancel| cancel.is_cancelled()))
            });
            release.send(()).unwrap();
            assert_released(&shared);

            session.feed(vec![0.25; 640]);
            let id = session.end_utterance();
            assert_eq!(final_text(&session, id), "Open Notes.");
            assert_eq!(heard.recv_timeout(WAIT).unwrap().samples, 640);
            assert_released(&shared);
        });
    }
}
