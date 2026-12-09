//! End-to-end test: starts the real service on a localhost socket and drives
//! it through the `LocalService` provider (which exercises the same
//! http_client the sandbox will use): health, models, generate with the
//! testpattern backend, job polling, artifact fetch, queue/reject policy.

use makepad_ai_hub::client::{ContentProvider, LocalService};
use makepad_ai_hub::download::Downloader;
use makepad_ai_hub::error::AssetAiError;
use makepad_ai_hub::http_client::{http_fetch, HttpClientRequest};
use makepad_ai_hub::protocol::{GenerateRequestJson, RealtimeRequestJson, RealtimeResponseJson};
use makepad_ai_hub::realtime_wire::{self, FrameHeader, FrameKind};
use makepad_ai_hub::registry::{Domain, Registry};
use makepad_ai_hub::server::{control_post, start_service, ServiceConfig, ServiceHandle};
use makepad_live_id::LiveId;
use makepad_micro_serde::{DeJson, SerJson};
use makepad_network::plain_web_socket::PlainWebSocket;
use makepad_network::{HttpMethod, HttpRequest, WebSocketMessage};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "makepad-asset-ai-e2e-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn peer_off() -> makepad_ai_hub::peer_serve::PeerOptions {
    // Tests must not race on process-global env: pin the peer lane off with
    // explicit options unless a test opts in.
    makepad_ai_hub::peer_serve::PeerOptions {
        serve: Some(false),
        sources: Some(Vec::new()),
        ..Default::default()
    }
}

/// The test-pattern model alone: it needs no files and no GPU.
const TESTPATTERN: &str = r#"{"models":[{"id":"testpattern","domain":"image","backend":"testpattern","available":true,"gated":false,"vram_gb":0.0,"files":[]}]}"#;

/// The shipped registry and the test-pattern model (crate-internal: the shipped one does not
/// advertise it).
fn test_registry() -> Registry {
    let mut r = Registry::embedded().unwrap();
    r.models.extend(Registry::parse(TESTPATTERN).unwrap().models);
    r
}

fn start_test_service(name: &str) -> LocalService {
    start_service_with(name, test_registry())
}

fn start_service_with(name: &str, registry: Registry) -> LocalService {
    let handle = start_test_handle(name, registry);
    let provider = LocalService::new(&format!("http://{}", handle.addr));
    // The service outlives the test; keep the singleton lock with it.
    std::mem::forget(handle);
    provider
}

fn start_test_handle(name: &str, registry: Registry) -> ServiceHandle {
    let handle = start_service(ServiceConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: test_dir(name),
        registry,
        downloader: Downloader::new("http://127.0.0.1:1", None).unwrap(),
        peer: peer_off(),
        fleet: makepad_ai_hub::discovery::DEFAULT_FLEET.to_string(),
    })
    .unwrap();
    host_admits_work(&handle);
    handle
}

/// The test is the service's host, as the window manager is for a real hub:
/// it gives the box to AI work (UI First), so the local-use probe (on
/// Windows: this desktop in use) does not close admission under the tests.
fn host_admits_work(handle: &ServiceHandle) {
    control_post(&handle.shared, "/control/local-use", br#"{"mode":"ui-first"}"#).unwrap();
}

fn poll_until_done(provider: &LocalService, job_id: &str) -> Vec<(String, String)> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = provider.poll(job_id).unwrap();
        match status.state.as_str() {
            "done" => {
                return status
                    .artifacts
                    .iter()
                    .map(|a| (a.id.clone(), a.content_type.clone()))
                    .collect()
            }
            "error" => panic!("job failed: {:?}", status.error),
            _ => {
                assert!(Instant::now() < deadline, "job did not finish in time");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn poll_until_terminal(provider: &LocalService, job_id: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = provider.poll(job_id).unwrap();
        if matches!(status.state.as_str(), "done" | "error" | "cancelled") {
            return status.state;
        }
        assert!(Instant::now() < deadline, "job did not finish in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A timed run on this machine (its lease hub: `"quiet"`) closes admission whatever the mode,
/// a WM report does not reopen it, and its end says what it refused meanwhile.
#[test]
fn a_timed_runs_quiet_refuses_work_and_says_what_it_refused() {
    let handle = start_service(ServiceConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: test_dir("quiet"),
        registry: test_registry(),
        downloader: Downloader::new("http://127.0.0.1:1", None).unwrap(),
        peer: peer_off(),
        fleet: makepad_ai_hub::discovery::DEFAULT_FLEET.to_string(),
    })
    .unwrap();
    host_admits_work(&handle);
    let shared = handle.shared.clone();
    let provider = LocalService::new(&format!("http://{}", handle.addr));
    std::mem::forget(handle);
    let request = || GenerateRequestJson { model: "testpattern".to_string(), prompt: Some("a dot".to_string()), width: Some(8), height: Some(8), ..Default::default() };
    let activity = |said: String| makepad_ai_hub::protocol::ActivityJson::deserialize_json(&said).unwrap();
    let snap = activity(control_post(&shared, "/control/local-use", br#"{"quiet":"timed lease L1 of lanea"}"#).unwrap());
    assert_eq!((snap.reason.as_str(), snap.admission_open, snap.quiet.as_deref()), ("timed-lease", false, Some("timed lease L1 of lanea")));
    let err = provider.try_request(Domain::Image, &request()).unwrap_err();
    assert!(format!("{err:?}").contains("local-use: timed-lease"), "{err:?}");
    // the WM's report (another mode, no game) leaves it closed
    control_post(&shared, "/control/local-use", br#"{"mode":"ai-first","use":""}"#).unwrap();
    assert!(provider.try_request(Domain::Image, &request()).is_err());
    let snap = activity(control_post(&shared, "/control/local-use", br#"{"quiet":""}"#).unwrap());
    assert!(snap.quiet.is_none());
    assert!(snap.refused.is_some_and(|n| n >= 2), "{:?}", snap.refused);
    let said = snap.refused_said.unwrap_or_default();
    assert!(said.len() == 1 && said[0].starts_with("POST /generate from "), "one caller and route, said once: {said:?}");
    // open again once the models it held were let go
    let deadline = Instant::now() + Duration::from_secs(20);
    let job_id = loop {
        match provider.try_request(Domain::Image, &request()) {
            Ok(id) => break id,
            Err(e) => {
                assert!(Instant::now() < deadline, "admission did not open again: {e:?}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    assert_eq!(poll_until_done(&provider, &job_id).len(), 1);
}

#[test]
fn health_and_models() {
    let provider = start_test_service("health");

    let health = provider.health().unwrap();
    assert_eq!(health.service, "makepad-asset-ai");
    assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
    assert!(health.models_loaded.is_empty());

    let models = provider.list_models().unwrap();
    let testpattern = models.iter().find(|m| m.id == "testpattern").unwrap();
    assert!(testpattern.available);
    assert_eq!(testpattern.state, "ready");
    assert_eq!(testpattern.domain, "image");

    // flux1-schnell: registered, no cached files -> absent. Availability
    // requires BOTH the compiled `flux` feature AND real FP8 execution
    // capability (a CUDA device): the canonical combined-FP8 tier has no
    // CPU/Metal fallback, so a mac/CI test run with `--features flux` must
    // still list flux unavailable, fail-closed.
    let expect_flux =
        cfg!(feature = "flux") && makepad_ai_hub::backend::backend_provisioned("flux");
    // On a card too small for it (the box's own GPU), the hub says that instead.
    let schnell = models.iter().find(|m| m.id == "flux1-schnell").unwrap();
    if schnell.state == "too_small" {
        assert!(schnell.note.as_deref().is_some_and(|n| n.contains("this card can free")), "{:?}", schnell.note);
    } else {
        assert_eq!(schnell.state, "absent");
    }
    assert_eq!(schnell.available, expect_flux);

    let dev = models.iter().find(|m| m.id == "flux1-dev").unwrap();
    assert_eq!(dev.available, expect_flux);
    assert!(dev.gated);

    let trellis = models.iter().find(|m| m.id == "trellis-2").unwrap();
    assert_eq!(trellis.domain, "mesh");
    // Availability tracks the compiled backend: the default (stub) build has
    // no mesh feature, a `--features mesh` test run does. On a card that
    // cannot free what it needs (another process holds the box's GPU), the
    // hub says that instead, as for flux.
    if trellis.state == "too_small" {
        assert!(!trellis.available);
        assert!(trellis.note.as_deref().is_some_and(|n| n.contains("this card can free")), "{:?}", trellis.note);
    } else {
        assert_eq!(trellis.available, cfg!(feature = "mesh"), "trellis-2: state {:?}, unavailable: {:?}", trellis.state, trellis.unavailable_reason);
    }
}

#[test]
fn generate_testpattern_end_to_end() {
    let provider = start_test_service("generate");

    let job_id = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("a red fox jumping a fence".to_string()),
                width: Some(64),
                height: Some(48),
                seed: Some(42),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(job_id.starts_with("job-"));

    let artifacts = poll_until_done(&provider, &job_id);
    assert_eq!(artifacts.len(), 1);
    let (artifact_id, content_type) = &artifacts[0];
    assert_eq!(content_type, "image/png");

    let artifact = provider.fetch_artifact(artifact_id).unwrap();
    assert_eq!(artifact.content_type, "image/png");
    assert_eq!(
        &artifact.bytes[..8],
        &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
    );
    let width = u32::from_be_bytes(artifact.bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(artifact.bytes[20..24].try_into().unwrap());
    assert_eq!((width, height), (64, 48));

    // Determinism: the same request renders identical bytes.
    let job2 = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("a red fox jumping a fence".to_string()),
                width: Some(64),
                height: Some(48),
                seed: Some(42),
                ..Default::default()
            },
        )
        .unwrap();
    let artifacts2 = poll_until_done(&provider, &job2);
    let artifact2 = provider.fetch_artifact(&artifacts2[0].0).unwrap();
    assert_eq!(artifact.bytes, artifact2.bytes);

    // Testpattern has no resident runtime: generation must not falsely turn
    // an on-disk/callable model into `loaded` fleet affinity.
    let health = provider.health().unwrap();
    assert!(!health.models_loaded.contains(&"testpattern".to_string()));
    let models = provider.list_models().unwrap();
    assert_eq!(
        models.iter().find(|model| model.id == "testpattern").unwrap().state,
        "ready"
    );
}

#[test]
fn model_picked_by_domain_when_unnamed() {
    // Its own registry, the test-pattern model alone: which shipped models are
    // available depends on the build's features and the platform.
    let provider = start_service_with("bydomain", Registry::parse(TESTPATTERN).unwrap());
    // Empty model + image domain -> the provider picks testpattern.
    let job_id = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                prompt: Some("anything".to_string()),
                width: Some(16),
                height: Some(16),
                ..Default::default()
            },
        )
        .unwrap();
    let artifacts = poll_until_done(&provider, &job_id);
    assert_eq!(artifacts.len(), 1);

    // A domain with no available model -> clean error.
    let err = provider
        .request(Domain::Mesh, &GenerateRequestJson::default())
        .unwrap_err();
    assert!(matches!(err, AssetAiError::Unavailable(_)));
}

#[test]
fn queue_and_reject_policies() {
    let provider = start_test_service("policies");

    // A slow job (the delay_ms test hook) occupies the single GPU slot.
    let slow = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("slow".to_string()),
                width: Some(16),
                height: Some(16),
                delay_ms: Some(1500),
                ..Default::default()
            },
        )
        .unwrap();

    // Wait until it is actually running.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = provider.poll(&slow).unwrap();
        if status.state == "running" {
            break;
        }
        assert!(Instant::now() < deadline, "slow job never started");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Reject policy while busy -> Busy error (http 409).
    let err = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("rejected".to_string()),
                width: Some(16),
                height: Some(16),
                queue_policy: Some("reject".to_string()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err, AssetAiError::Busy);

    // Queue policy while busy -> accepted, runs after the slow one.
    let queued = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("queued".to_string()),
                width: Some(16),
                height: Some(16),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(provider.poll(&queued).unwrap().state, "queued");

    poll_until_done(&provider, &slow);
    poll_until_done(&provider, &queued);
}

#[test]
fn interactive_turn_jobs_take_the_next_heavy_slot() {
    use makepad_ai_hub::backend::GenerateParams;
    use makepad_ai_hub::jobs::{JobClass, JobParams, QueuePolicy};

    let mut registry = Registry::parse(TESTPATTERN).unwrap();
    let mut speech = registry.models[0].clone();
    speech.id = "scripted-speech".into();
    speech.domain = Domain::Speech;
    registry.models.push(speech);
    let handle = start_test_handle("interactive-queue", registry);
    let provider = LocalService::new(&format!("http://{}", handle.addr));
    let jobs = &handle.shared.jobs;
    let image = GenerateRequestJson { model: "testpattern".into(), ..Default::default() };
    // Hold the heavy slot while real /generate requests enter the queue.
    let running = jobs.with(|store| {
        let params = GenerateParams::from_request(&image).unwrap();
        let id = store.submit(JobParams::Generate(params), QueuePolicy::Queue).unwrap();
        assert_eq!(store.take_next().as_ref(), Some(&id));
        id
    });
    let first_image = provider.request(Domain::Image, &image).unwrap();
    let second_image = provider.request(Domain::Image, &image).unwrap();
    let turn = GenerateRequestJson {
        model: "scripted-speech".into(), text: Some("hello".into()),
        queue_class: Some("interactive".into()), ..Default::default()
    };
    let first_turn = provider.request(Domain::Speech, &turn).unwrap();
    let cancelled = provider.request(Domain::Speech, &turn).unwrap();
    provider.cancel(&cancelled).unwrap();
    let next_turn = provider.request(Domain::Speech, &turn).unwrap();

    jobs.with(|store| {
        assert!(store.take_next_of(JobClass::Heavy).is_none(), "the running image keeps its slot");
        store.finish(&running, Vec::new());
        for expected in [&first_turn, &next_turn, &first_image, &second_image] {
            assert_eq!(store.take_next_of(JobClass::Heavy).as_ref(), Some(expected), "queue dispatch order");
            store.finish(expected, Vec::new());
        }
        assert!(store.take_next().is_none());
    });
    let dir = handle.shared.cache_dir.clone();
    handle.stop();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn error_paths() {
    let provider = start_test_service("errors");

    // Unknown model -> http 404 with a message.
    let err = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "does-not-exist".to_string(),
                ..Default::default()
            },
        )
        .unwrap_err();
    match err {
        AssetAiError::Http(message) => assert!(message.contains("unknown model")),
        other => panic!("expected Http error, got {other:?}"),
    }

    // Unavailable model -> http 503. Pick one dynamically so the assertion
    // holds under every feature combination: any model /models reports as
    // unavailable must refuse generation with an explicit 503.
    let models = provider.list_models().unwrap();
    if let Some(unavailable) = models.iter().find(|m| !m.available) {
        let err = provider
            .request(
                Domain::Image,
                &GenerateRequestJson {
                    model: unavailable.id.clone(),
                    ..Default::default()
                },
            )
            .unwrap_err();
        match err {
            AssetAiError::Http(message) => assert!(message.contains("503"), "got: {message}"),
            other => panic!("expected Http error, got {other:?}"),
        }
        // The same model must say WHY on /models.
        assert!(unavailable.unavailable_reason.is_some());
    }

    // Unknown job and artifact ids -> clean 404s.
    assert!(provider.poll("job-999").is_err());
    assert!(provider.fetch_artifact("nope-0").is_err());
}

#[test]
fn pull_only_job_downloads_and_stops() {
    let provider = start_test_service("pull");

    // A pull job prepares artifacts (a no-op for testpattern) and completes
    // before resident loading/generation: done, zero artifacts, still Ready.
    let job_id = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                pull_only: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    let artifacts = poll_until_done(&provider, &job_id);
    assert!(artifacts.is_empty());
    let models = provider.list_models().unwrap();
    assert_eq!(
        models.iter().find(|model| model.id == "testpattern").unwrap().state,
        "ready"
    );
}

#[test]
fn cancelled_generation_keeps_truthful_state_and_next_job_succeeds() {
    let provider = start_test_service("cancel-recover");
    let slow = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("slow".into()),
                width: Some(16),
                height: Some(16),
                delay_ms: Some(2_000),
                ..Default::default()
            },
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if provider.poll(&slow).unwrap().state == "running" {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    provider.cancel(&slow).unwrap();
    assert_eq!(poll_until_terminal(&provider, &slow), "cancelled");
    let models = provider.list_models().unwrap();
    assert_eq!(
        models.iter().find(|model| model.id == "testpattern").unwrap().state,
        "ready"
    );

    let next = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("recovered".into()),
                width: Some(16),
                height: Some(16),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(poll_until_done(&provider, &next).len(), 1);
}

#[test]
fn artifact_handoff_is_hash_verified() {
    let provider = start_test_service("hash");
    let job = provider
        .request(
            Domain::Image,
            &GenerateRequestJson {
                model: "testpattern".to_string(),
                prompt: Some("hash me".into()),
                width: Some(32),
                height: Some(32),
                seed: Some(7),
                ..Default::default()
            },
        )
        .unwrap();
    // Wait for done, then inspect the raw status: every artifact ref must
    // carry its digest and exact length.
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        let status = provider.poll(&job).unwrap();
        match status.state.as_str() {
            "done" => break status,
            "error" => panic!("job failed: {:?}", status.error),
            _ => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    assert!(!status.artifacts.is_empty());
    for artifact in &status.artifacts {
        let sha = artifact.sha256.as_deref().expect("artifact sha256 present");
        assert_eq!(sha.len(), 64);
        assert!(sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let len = artifact.byte_len.expect("artifact byte_len present");
        assert!(len > 0);

        // fetch_artifact verifies the X-Artifact-Sha256 header internally;
        // then the JSON-level verifier must agree on the same bytes.
        let fetched = provider.fetch_artifact(&artifact.id).unwrap();
        assert_eq!(fetched.bytes.len() as u64, len);
        makepad_ai_hub::client::verify_artifact_bytes(&fetched.bytes, artifact).unwrap();

        // A corrupted relay is refused explicitly.
        let mut corrupted = fetched.bytes.clone();
        corrupted[0] ^= 0xff;
        let refused = makepad_ai_hub::client::verify_artifact_bytes(&corrupted, artifact);
        assert!(refused.is_err(), "corrupted bytes must not verify");
    }

    // Job metadata: model + lifecycle timestamps + bounded stage log.
    assert_eq!(status.model.as_deref(), Some("testpattern"));
    let queued = status.queued_ms.expect("queued_ms");
    let started = status.started_ms.expect("started_ms");
    let finished = status.finished_ms.expect("finished_ms");
    assert!(queued <= started && started <= finished);
    let log = status.log.expect("stage log present");
    assert!(!log.is_empty());
    assert!(log.iter().any(|line| line.contains("render") || line.contains("done")));
}

#[test]
fn node_identity_is_durable_and_capabilities_are_honest() {
    // Two service starts over the SAME cache dir: the durable node_key must
    // survive the restart while the per-start node_id rotates.
    let dir = test_dir("identity");
    let start = |dir: &PathBuf| {
        let handle = start_service(ServiceConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            cache_dir: dir.clone(),
            registry: test_registry(),
            downloader: Downloader::new("http://127.0.0.1:1", None).unwrap(),
            peer: peer_off(),
            fleet: makepad_ai_hub::discovery::DEFAULT_FLEET.to_string(),
        })
        .unwrap();
        // Dropping the handle releases the per-cache-dir singleton lock —
        // exactly the "old process gone" restart this test simulates.
        LocalService::new(&format!("http://{}", handle.addr))
    };
    let first = start(&dir).health().unwrap();
    let second = start(&dir).health().unwrap();
    let key_a = first.node_key.expect("node_key present");
    let key_b = second.node_key.expect("node_key present");
    assert_eq!(key_a, key_b, "node_key is durable across restarts");
    assert_eq!(key_a.len(), 32);
    assert_ne!(first.node_id, second.node_id, "node_id rotates per start");
    assert!(first.started_ms.unwrap() > 0);
    assert!(first.vram_reserve_mb.is_some());

    // Capabilities list only what THIS build+machine can serve: the
    // default-feature test build serves image (testpattern) but must not
    // claim e.g. video (backend not compiled).
    let caps = first.capabilities.expect("capabilities present");
    assert!(caps.contains(&"image".to_string()));
    // Domains whose backend is not compiled must not be claimed. (With the
    // video feature on, h3 is compiled and the claim is legitimate.)
    if !cfg!(feature = "video") {
        assert!(!caps.contains(&"video".to_string()));
    }
}

#[test]
fn models_report_revision_and_explicit_unavailable_reason() {
    let provider = start_test_service("reasons");
    let models = provider.list_models().unwrap();

    let testpattern = models.iter().find(|m| m.id == "testpattern").unwrap();
    assert!(testpattern.available);
    assert!(testpattern.unavailable_reason.is_none());

    // The model must say WHY it is unavailable instead of a bare false. The
    // canonical FP8 tier needs the compiled feature AND a CUDA device; the
    // reason names whichever gate failed (feature -> "not compiled",
    // capability -> "not provisioned"). Only a CUDA box with the feature
    // shows it available with no reason.
    let flux = models.iter().find(|m| m.id == "flux1-schnell").unwrap();
    if cfg!(feature = "flux") && makepad_ai_hub::backend::backend_provisioned("flux") {
        assert!(flux.available);
        assert!(flux.unavailable_reason.is_none());
    } else {
        assert!(!flux.available);
        let reason = flux.unavailable_reason.as_deref().expect("explicit reason");
        assert!(
            reason.contains("not compiled") || reason.contains("not provisioned"),
            "got: {reason}"
        );
    }

    // Pinned registry revisions surface for provenance-tracking consumers.
    let trellis = models.iter().find(|m| m.id == "trellis-2").unwrap();
    let revision = trellis.revision.as_deref().expect("trellis revisions pinned");
    assert!(revision.len() >= 40);
}

// ---------------------------------------------------------------------------
// Realtime / live session (POST /realtime + GET /realtime/<id> websocket)
// ---------------------------------------------------------------------------

fn post_realtime(base_url: &str, request: &RealtimeRequestJson) -> (u16, RealtimeResponseJson) {
    let url = format!("{base_url}/realtime");
    let response = http_fetch(&HttpClientRequest::post(
        &url,
        "application/json",
        request.serialize_json().as_bytes(),
    ))
    .unwrap();
    let status = response.status;
    let bytes = response.read_body_to_vec(4 * 1024 * 1024).unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    let parsed = RealtimeResponseJson::deserialize_json_lenient(text)
        .unwrap_or_else(|e| panic!("bad realtime response json {text:?}: {e:?}"));
    (status, parsed)
}

/// Opens a plain-TCP websocket to `<base_url><ws_path>` (base_url is
/// "http://host:port" — rewritten to "ws://host:port" here, matching the
/// scheme `PlainWebSocket::open` accepts).
fn open_realtime_socket(base_url: &str, ws_path: &str) -> (PlainWebSocket, Receiver<WebSocketMessage>) {
    let ws_url = format!("{}{}", base_url.replacen("http://", "ws://", 1), ws_path);
    let (tx, rx) = std::sync::mpsc::channel::<WebSocketMessage>();
    let socket = PlainWebSocket::open(LiveId::empty(), HttpRequest::new(ws_url, HttpMethod::GET), tx);
    (socket, rx)
}

/// Drains `rx` until the socket reports `Closed` (or its channel disconnects
/// — the io thread dropping its sender after `Closed` is also a valid
/// "closed" signal), or `timeout` elapses.
fn wait_for_socket_close(rx: &Receiver<WebSocketMessage>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(WebSocketMessage::Closed) => return true,
            Ok(_) => {} // drain frames/stats/stopped/etc while waiting
            Err(RecvTimeoutError::Disconnected) => return true,
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    return false;
                }
            }
        }
    }
}

fn poll_realtime_terminal(provider: &LocalService, job_id: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = provider.poll(job_id).unwrap();
        if matches!(status.state.as_str(), "done" | "cancelled" | "error") {
            return status.state;
        }
        assert!(
            Instant::now() < deadline,
            "live session did not reach a terminal state in time (state={})",
            status.state
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn realtime_feed_mode_streams_frames_and_stops_cleanly() {
    let provider = start_test_service("realtime-feed");
    let base_url = provider.base_url().to_string();

    let (status, response) = post_realtime(
        &base_url,
        &RealtimeRequestJson {
            model: "testpattern".to_string(),
            width: Some(16),
            height: Some(16),
            prompt: Some("a red fox".to_string()),
            strength: Some(0.7),
            steps: Some(2),
            loop_mode: Some("feed".to_string()),
            output_encoding: Some("raw".to_string()),
            idle_timeout_s: Some(5),
            ..Default::default()
        },
    );
    assert_eq!(status, 200, "realtime response: {response:?}");
    let job_id = response.job_id.clone().expect("job_id");
    let ws_path = response.ws_path.clone().expect("ws_path");
    assert_eq!(ws_path, format!("/realtime/{job_id}"));
    assert!(provider.poll(&job_id).unwrap().state == "queued" || provider.poll(&job_id).unwrap().state == "live");

    let (mut socket, rx) = open_realtime_socket(&base_url, &ws_path);

    // A control update (must not crash/derail the session) ...
    socket
        .send_message(WebSocketMessage::String(
            r#"{"type":"control","prompt":"a blue whale","strength":0.9}"#.to_string(),
        ))
        .unwrap();

    // Then raw RGB8 input frames — sent one at a time, interleaved with
    // receiving, not as an upfront burst: the session mailbox keeps only the
    // LATEST unconsumed frame (see protocol.rs's backpressure law), so a
    // burst sent faster than the worker's loop cadence would mostly
    // coalesce away and starve loop_mode="feed" (which blocks waiting for a
    // genuinely NEW frame each iteration). A real camera-feed client would
    // push continuously the same way. Keep sending fresh frames until at
    // least 5 outputs and one stats message have arrived.
    let mut frames_received = 0usize;
    let mut stats_received = false;
    let mut next_input_index = 0u32;
    let deadline = Instant::now() + Duration::from_secs(15);
    while (frames_received < 5 || !stats_received) && Instant::now() < deadline {
        if next_input_index < 200 {
            let payload = vec![((next_input_index * 37) % 255) as u8; 16 * 16 * 3];
            let header = FrameHeader {
                kind: FrameKind::Raw,
                width: 16,
                height: 16,
                frame_index: next_input_index,
            };
            let bytes = realtime_wire::encode_frame(header, &payload);
            socket.send_message(WebSocketMessage::Binary(bytes)).unwrap();
            next_input_index += 1;
        }
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(WebSocketMessage::Binary(data)) => {
                if realtime_wire::is_frame_message(&data) {
                    let (header, payload) = realtime_wire::decode_frame(&data).unwrap();
                    assert_eq!(header.kind, FrameKind::Raw);
                    assert_eq!((header.width, header.height), (16, 16));
                    assert_eq!(payload.len(), 16 * 16 * 3);
                    frames_received += 1;
                } else {
                    let text = std::str::from_utf8(&data).expect("non-frame push must be utf-8 json");
                    if text.contains("\"type\":\"stats\"") {
                        stats_received = true;
                        assert!(text.contains("\"frames_out\""));
                    }
                }
            }
            Ok(WebSocketMessage::Closed) => panic!("socket closed before {frames_received} frames arrived"),
            Ok(WebSocketMessage::Error(e)) => panic!("websocket error: {e}"),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("socket channel disconnected early"),
        }
    }
    assert!(frames_received >= 5, "only received {frames_received} frames");
    assert!(stats_received, "never received a stats message");

    // GET /job/<id> carries live counters whenever it reports state=live
    // (the counters themselves are only refreshed at ~10 Hz — see
    // `run_live`'s doc — so they may still read frames_out=0 a few ms into
    // the session; only the field's presence is a stable contract here).
    let live_status = provider.poll(&job_id).unwrap();
    if live_status.state == "live" {
        live_status.live.expect("live counters present while state=live");
    }

    socket
        .send_message(WebSocketMessage::String(r#"{"type":"stop"}"#.to_string()))
        .unwrap();

    let state = poll_realtime_terminal(&provider, &job_id);
    assert_eq!(state, "done", "stop must end the session as done, not error/cancelled");

    assert!(wait_for_socket_close(&rx, Duration::from_secs(10)), "socket never closed after stop");
    socket.close();
}

#[test]
fn realtime_feedback_mode_produces_frames_without_any_input_then_cancels() {
    let provider = start_test_service("realtime-feedback");
    let base_url = provider.base_url().to_string();

    let (status, response) = post_realtime(
        &base_url,
        &RealtimeRequestJson {
            model: "testpattern".to_string(),
            // 16 is LiveParams::from_request's clamp floor for width/height.
            width: Some(16),
            height: Some(16),
            loop_mode: Some("feedback".to_string()),
            // Explicit "raw": this test asserts on raw RGB8 payload size;
            // the service-wide default is "h264" when the video codec
            // feature is compiled in (see the dedicated h264 round-trip
            // test below for that path).
            output_encoding: Some("raw".to_string()),
            idle_timeout_s: Some(5),
            ..Default::default()
        },
    );
    assert_eq!(status, 200, "realtime response: {response:?}");
    let job_id = response.job_id.clone().expect("job_id");
    let ws_path = response.ws_path.clone().expect("ws_path");

    let (mut socket, rx) = open_realtime_socket(&base_url, &ws_path);

    // No input frames are ever sent — feedback mode must still produce
    // output (its own previous output, camera-warped, seeds the next step;
    // the very first frame has no previous output either, and testpattern's
    // live_step handles `init: None` by rendering the pure pattern).
    let mut frames_received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(15);
    while frames_received < 3 && Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(WebSocketMessage::Binary(data)) if realtime_wire::is_frame_message(&data) => {
                let (header, payload) = realtime_wire::decode_frame(&data).unwrap();
                assert_eq!((header.width, header.height), (16, 16));
                assert_eq!(payload.len(), 16 * 16 * 3);
                frames_received += 1;
            }
            Ok(WebSocketMessage::Error(e)) => panic!("websocket error: {e}"),
            _ => {}
        }
    }
    assert!(frames_received >= 3, "only received {frames_received} feedback-mode frames");

    // Cancel via the ordinary job-cancel endpoint (not the ws "stop"
    // message) — the live session must honor POST /job/<id>/cancel exactly
    // like a running generate job.
    provider.cancel(&job_id).unwrap();
    let state = poll_realtime_terminal(&provider, &job_id);
    assert_eq!(state, "cancelled");

    assert!(wait_for_socket_close(&rx, Duration::from_secs(10)), "socket never closed after cancel");
    socket.close();
}

#[test]
fn realtime_post_admission_errors_match_generate_semantics() {
    let provider = start_test_service("realtime-admission-errors");
    let base_url = provider.base_url().to_string();

    let (status, response) = post_realtime(
        &base_url,
        &RealtimeRequestJson {
            model: "does-not-exist".to_string(),
            ..Default::default()
        },
    );
    assert_eq!(status, 404, "unknown model: {response:?}");

    // A registered-but-unavailable model 503s before the live-support check
    // even runs — same admission order as POST /generate.
    let expect_flux = cfg!(feature = "flux") && makepad_ai_hub::backend::backend_provisioned("flux");
    let (status, response) = post_realtime(
        &base_url,
        &RealtimeRequestJson {
            model: "flux1-schnell".to_string(),
            ..Default::default()
        },
    );
    if !expect_flux {
        assert_eq!(status, 503, "unavailable model: {response:?}");
    }
}

/// Phase 2: hardware H.264 codec round trip. The test acts as its own
/// client, using the SAME `makepad-video` stream encoder/decoder the
/// service uses internally (VideoToolbox on macOS — this is the only
/// platform this was actually run on; see platform/video's module docs for
/// the Windows MFT path, which is cross-compile-checked only).
#[cfg(feature = "video")]
#[test]
fn realtime_h264_round_trip_input_and_output() {
    use makepad_video::{StreamVideoCodec, VideoStreamDecoder, VideoStreamEncoder, VideoStreamEncoderOptions};

    // At least the Linux hardware encoder's minimum coded extent (160 px wide).
    const WIDTH: u32 = 192;
    const HEIGHT: u32 = 128;

    let provider = start_test_service("realtime-h264");
    let base_url = provider.base_url().to_string();

    let (status, response) = post_realtime(
        &base_url,
        &RealtimeRequestJson {
            model: "testpattern".to_string(),
            width: Some(WIDTH),
            height: Some(HEIGHT),
            loop_mode: Some("feed".to_string()),
            input_encoding: Some("h264".to_string()),
            output_encoding: Some("h264".to_string()),
            idle_timeout_s: Some(5),
            ..Default::default()
        },
    );
    assert_eq!(status, 200, "realtime response: {response:?}");
    let job_id = response.job_id.clone().expect("job_id");
    let ws_path = response.ws_path.clone().expect("ws_path");

    let (mut socket, rx) = open_realtime_socket(&base_url, &ws_path);

    // The client's own encoder/decoder — independent instances of the same
    // hardware codec seam (platform/video), proving the wire round trip
    // rather than any shared in-process state.
    let mut client_encoder = VideoStreamEncoder::new(VideoStreamEncoderOptions {
        codec: StreamVideoCodec::H264,
        width: WIDTH,
        height: HEIGHT,
        fps: 30,
        bitrate_kbps: 2_000,
        keyint: 30,
        low_latency: true, full_chroma: false, constrained_baseline: false,
    })
    .expect("client encoder creation");
    let mut client_decoder = VideoStreamDecoder::new(StreamVideoCodec::H264).expect("client decoder creation");

    let mut decoded_output_frames = 0usize;
    let mut stats_reported_h264 = false;
    let mut next_input_index = 0u32;
    let deadline = Instant::now() + Duration::from_secs(20);
    while decoded_output_frames < 5 && Instant::now() < deadline {
        if next_input_index < 300 {
            // A moving synthetic gradient — the same "must actually move"
            // shape as platform/video's own codec test.
            let shift = (next_input_index * 4) as usize;
            let mut rgb = vec![0u8; (WIDTH * HEIGHT * 3) as usize];
            for (i, px) in rgb.chunks_exact_mut(3).enumerate() {
                px[0] = ((i + shift) % 256) as u8;
                px[1] = (i % 256) as u8;
                px[2] = ((i * 2 + shift) % 256) as u8;
            }
            let pts_100ns = next_input_index as i64 * (10_000_000 / 30);
            let packets = client_encoder.push_frame_rgb8(&rgb, pts_100ns).expect("client encode");
            for packet in packets {
                let header = FrameHeader {
                    kind: FrameKind::H264,
                    width: WIDTH as u16,
                    height: HEIGHT as u16,
                    frame_index: next_input_index,
                };
                let bytes = realtime_wire::encode_frame(header, &packet.data);
                socket.send_message(WebSocketMessage::Binary(bytes)).unwrap();
            }
            next_input_index += 1;
        }
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(WebSocketMessage::Binary(data)) => {
                if realtime_wire::is_frame_message(&data) {
                    let (header, payload) = realtime_wire::decode_frame(&data).unwrap();
                    assert_eq!(header.kind, FrameKind::H264, "server output frame must be h264");
                    let frames = client_decoder
                        .push_packet(payload, header.frame_index as i64)
                        .expect("client decode of server output");
                    for frame in frames {
                        assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
                        let rgb = frame.to_rgb8();
                        assert_eq!(rgb.len(), (WIDTH * HEIGHT * 3) as usize);
                        decoded_output_frames += 1;
                    }
                } else {
                    let text = std::str::from_utf8(&data).expect("non-frame push must be utf-8 json");
                    if text.contains("\"type\":\"stats\"") && text.contains("\"output\":\"h264\"") {
                        stats_reported_h264 = true;
                    }
                }
            }
            Ok(WebSocketMessage::Closed) => panic!("socket closed before {decoded_output_frames} h264 frames decoded"),
            Ok(WebSocketMessage::Error(e)) => panic!("websocket error: {e}"),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("socket channel disconnected early"),
        }
    }
    assert!(decoded_output_frames >= 5, "only decoded {decoded_output_frames} h264 output frames");
    assert!(stats_reported_h264, "stats never reported codec.output = h264");

    socket
        .send_message(WebSocketMessage::String(r#"{"type":"stop"}"#.to_string()))
        .unwrap();
    let state = poll_realtime_terminal(&provider, &job_id);
    assert_eq!(state, "done");
    assert!(wait_for_socket_close(&rx, Duration::from_secs(10)), "socket never closed after stop");
    socket.close();
}

/// The person's cancel on the app's jobs board reaches the node: the tracked generation
/// sends the freeing cancel at its next poll, the node unwinds the job, and the board's job
/// ends as cancelled. Prints the latency from the press to the node's `cancelled`.
#[test]
fn a_board_cancel_stops_the_hub_job_on_its_node() {
    use makepad_ai_hub::board::BoardGen;
    use makepad_ai_hub::job::{process_origin, FixedRouter, GenJob, JobPoll, Want};
    let registry = Registry::parse(TESTPATTERN).unwrap();
    let handle = start_service(ServiceConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: test_dir("board-cancel"),
        registry,
        downloader: Downloader::new("http://127.0.0.1:1", None).unwrap(),
        peer: peer_off(),
        fleet: makepad_ai_hub::discovery::DEFAULT_FLEET.to_string(),
    })
    .unwrap();
    host_admits_work(&handle);
    let base = format!("http://{}", handle.addr);
    let provider = LocalService::new(&base);
    std::mem::forget(handle);
    let mut gen = GenJob::new(std::sync::Arc::new(FixedRouter(base)), process_origin("board-cancel"));
    let request = GenerateRequestJson {
        model: "testpattern".to_string(),
        prompt: Some("slow".into()),
        width: Some(16),
        height: Some(16),
        delay_ms: Some(10_000),
        ..Default::default()
    };
    gen.start(Domain::Image, request, Want::All).unwrap();
    let mut tracked = BoardGen::start("Generating a test pattern");
    let board_id = tracked.handle().unwrap().id();
    let job_id = gen.job_id().expect("submitted").to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    while provider.poll(&job_id).unwrap().state != "running" {
        let _ = tracked.poll(&mut gen);
        assert!(Instant::now() < deadline, "the job never ran");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = tracked.poll(&mut gen);
    let shown = makepad_jobs::board().get(board_id).unwrap();
    // A machine name ("this machine" for this loopback hub), never an address.
    assert_eq!(shown.machine, "this machine", "the board does not say where it runs: {}", shown.machine);
    let pressed = Instant::now();
    assert!(makepad_jobs::board().cancel(board_id));
    // The worker polls on its own cadence; the cancel goes out at the next poll.
    let stopped = loop {
        if let JobPoll::Failed(why) = tracked.poll(&mut gen) {
            break why;
        }
        assert!(pressed.elapsed() < Duration::from_secs(5), "the tracker never sent the cancel");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(stopped, "cancelled");
    tracked.fail(stopped);
    let state = poll_until_terminal(&provider, &job_id);
    println!("board cancel: node says {state} {:.0} ms after the press", pressed.elapsed().as_secs_f64() * 1000.0);
    assert_eq!(state, "cancelled");
    let ended = makepad_jobs::board().get(board_id).unwrap();
    assert_eq!(ended.end, makepad_jobs::JobEnd::Cancelled);
    // A freeing cancel leaves the model off the device.
    let models = provider.list_models().unwrap();
    assert_ne!(models.iter().find(|m| m.id == "testpattern").unwrap().state, "loaded");
}

// ---------------------------------------------------------------------------
// MRT3 live audio and offline accompaniment, on the crate-internal `mrt3-test`
// tier: tiny synthetic weights on the CPU, no files, no download.
// ---------------------------------------------------------------------------

#[cfg(feature = "audio")]
mod mrt3_audio {
    use super::*;
    use makepad_ai_hub::realtime_wire::{AudioControlUpdateJson, AudioFrameHeader, AudioFrameKind, StatsMessageJson};
    use makepad_ai_music::mrt3::pipeline::Mrt3Pipeline;
    use makepad_ai_music::mrt3::{Mrt3Config, Mrt3WeightPrecision};
    // The DeJson derive names its helper types unqualified.
    use makepad_micro_serde::*;

    const MRT3_TEST: &str = r#"{"models":[{"id":"mrt3-test","domain":"music","backend":"mrt3-test","available":true,"gated":false,"vram_gb":0.0,"files":[]}]}"#;
    const PAIRS: usize = 1920;

    /// A 220 Hz tone, left louder than right, continuing across frame indices.
    fn tone_frame(kind: AudioFrameKind, frame_index: u32, pairs: usize) -> Vec<u8> {
        let mut samples = Vec::with_capacity(pairs * 2);
        for i in 0..pairs {
            let t = (frame_index as usize * PAIRS + i) as f32 / 48_000.0;
            let s = 0.25 * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
            samples.extend_from_slice(&[s, 0.5 * s]);
        }
        let header = AudioFrameHeader { kind, channels: 2, frames_per_ch: pairs as u16, sample_rate_hz: 48_000, frame_index };
        realtime_wire::encode_audio_frame(header, &realtime_wire::f32_to_audio_payload(kind, &samples))
    }

    /// The `data` of an MRT3 `aux` push (the fields this test reads).
    #[derive(Clone, Debug, DeJson)]
    struct Mrt3Aux {
        encoder_primed: bool,
        decoder_primed: bool,
        dropped: u64,
        overruns: u64,
        forced_silence: bool,
        role: String,
        output_tokens: Vec<u16>,
    }

    #[derive(DeJson)]
    struct AuxEnvelope {
        data: Mrt3Aux,
    }

    #[derive(Default)]
    struct Seen {
        /// (kind, frame_index) of each output frame, in arrival order.
        frames: Vec<(AudioFrameKind, u32)>,
        aux: Vec<Mrt3Aux>,
        stats: Vec<StatsMessageJson>,
        errors: Vec<String>,
    }

    impl Seen {
        fn record(&mut self, data: &[u8]) {
            if realtime_wire::is_frame_message(data) {
                let (header, payload) =
                    realtime_wire::decode_audio_frame(data).unwrap_or_else(|e| panic!("the hub sent a non-audio frame: {e}"));
                assert_eq!((header.channels, header.frames_per_ch, header.sample_rate_hz), (2, PAIRS as u16, 48_000));
                let samples = realtime_wire::audio_payload_to_f32(header.kind, payload);
                assert!(samples.iter().all(|s| s.is_finite()), "output samples are finite");
                self.frames.push((header.kind, header.frame_index));
                return;
            }
            let text = std::str::from_utf8(data).expect("a non-frame push is utf-8 json");
            if text.starts_with(r#"{"type":"aux""#) {
                let aux = AuxEnvelope::deserialize_json_lenient(text).unwrap_or_else(|e| panic!("bad aux {text}: {e:?}"));
                self.aux.push(aux.data);
            } else if text.starts_with(r#"{"type":"stats""#) {
                self.stats.push(StatsMessageJson::deserialize_json_lenient(text).unwrap_or_else(|e| panic!("bad stats {text}: {e:?}")));
            } else if text.starts_with(r#"{"type":"error""#) {
                self.errors.push(text.to_string());
            }
        }

        /// Receives until `done` holds (stats close each step, after its aux and frame).
        fn drain(&mut self, rx: &Receiver<WebSocketMessage>, what: &str, done: impl Fn(&Seen) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done(self) {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}: {} frames, {} aux, {} stats, errors {:?}",
                    self.frames.len(),
                    self.aux.len(),
                    self.stats.len(),
                    self.errors
                );
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(WebSocketMessage::Binary(data)) => self.record(&data),
                    Ok(WebSocketMessage::String(text)) => self.record(text.as_bytes()),
                    Ok(WebSocketMessage::Closed) => panic!("socket closed while waiting for {what}"),
                    Ok(WebSocketMessage::Error(e)) => panic!("websocket error while waiting for {what}: {e}"),
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => panic!("socket channel disconnected while waiting for {what}"),
                }
            }
        }

        fn steps(&self, n: usize) -> impl Fn(&Seen) -> bool {
            move |seen: &Seen| seen.stats.len() >= n
        }
    }

    fn control(socket: &mut PlainWebSocket, json: &str) {
        socket.send_message(WebSocketMessage::String(json.to_string())).unwrap();
    }

    fn send(socket: &mut PlainWebSocket, frame: Vec<u8>) {
        socket.send_message(WebSocketMessage::Binary(frame)).unwrap();
    }

    #[test]
    fn realtime_audio_mrt3_full_duplex_controls_and_stop() {
        let provider = start_service_with("mrt3-live", Registry::parse(MRT3_TEST).unwrap());
        let base_url = provider.base_url().to_string();
        let realtime = provider.health().unwrap().realtime.unwrap_or_default();
        assert!(realtime.iter().any(|f| f == "audio_stream"), "/health realtime: {realtime:?}");

        // Open-time refusals: a video encoding and an unknown role are 400s.
        let open = |output_encoding: Option<&str>, audio: AudioControlUpdateJson| RealtimeRequestJson {
            model: "mrt3-test".to_string(),
            seed: Some(11),
            loop_mode: Some("feed".to_string()),
            output_encoding: output_encoding.map(str::to_string),
            idle_timeout_s: Some(10),
            audio: Some(audio),
            ..Default::default()
        };
        let (status, response) = post_realtime(&base_url, &open(Some("raw"), AudioControlUpdateJson::default()));
        assert_eq!(status, 400, "raw on an audio session: {response:?}");
        let piano = AudioControlUpdateJson { role: Some("piano".to_string()), ..Default::default() };
        let (status, response) = post_realtime(&base_url, &open(None, piano));
        assert_eq!(status, 400, "unknown role: {response:?}");

        // A lossless queue (0) so every input frame gives one output frame.
        let lossless = AudioControlUpdateJson { max_queue_ms: Some(0), ..Default::default() };
        let (status, response) = post_realtime(&base_url, &open(None, lossless));
        assert_eq!(status, 200, "realtime response: {response:?}");
        let job_id = response.job_id.clone().expect("job_id");
        let (mut socket, rx) = open_realtime_socket(&base_url, &response.ws_path.clone().expect("ws_path"));
        let mut seen = Seen::default();

        // Live controls, then 8 PCM16 frames: 8 PCM16 outputs, the role applied from the first.
        control(
            &mut socket,
            r#"{"type":"control","audio":{"role":"bass+drums","cfg_musiccoca":2.0,"mirror_enabled":true,"mirror_coarse_style":-0.5,"mirror_fine_style":0.25,"mirror_cutoff":2.5,"dad_alpha":0.85,"offset_ms":40.0,"forced_silence":false}}"#,
        );
        for i in 0..8 {
            send(&mut socket, tone_frame(AudioFrameKind::Pcm16, i, PAIRS));
        }
        seen.drain(&rx, "8 pcm16 steps", seen.steps(8));
        assert!(seen.frames.iter().all(|f| f.0 == AudioFrameKind::Pcm16), "default output encoding: {:?}", seen.frames);
        let codec = &seen.stats[7].codec;
        assert_eq!((codec.input.as_str(), codec.output.as_str()), ("pcm16", "pcm16"));
        assert!(seen.aux.iter().all(|a| a.role == "bass+drums" && !a.forced_silence), "live role: {:?}", seen.aux);
        assert!(seen.aux[7].encoder_primed && seen.aux[7].decoder_primed, "primed after 8 frames");

        // Output switches to f32; a video encoding is ignored, not applied.
        control(&mut socket, r#"{"type":"control","output_encoding":"f32"}"#);
        control(&mut socket, r#"{"type":"control","output_encoding":"raw"}"#);
        for i in 8..10 {
            send(&mut socket, tone_frame(AudioFrameKind::Pcm16, i, PAIRS));
        }
        seen.drain(&rx, "2 f32 steps", seen.steps(10));
        assert_eq!(seen.frames[8..10].iter().map(|f| f.0).collect::<Vec<_>>(), [AudioFrameKind::F32; 2]);
        assert_eq!(seen.stats[9].codec.output, "f32");

        // Forced silence emits the model's silence tokens.
        let silence = Mrt3Pipeline::from_synthetic_test(
            Mrt3Config::tiny_test(),
            Mrt3WeightPrecision::F32,
            makepad_ai_hub::mrt3_backend::MRT3_TEST_WEIGHT_SEED,
        )
        .unwrap()
        .silent_tokens_12;
        control(&mut socket, r#"{"type":"control","audio":{"forced_silence":true}}"#);
        for i in 10..12 {
            send(&mut socket, tone_frame(AudioFrameKind::Pcm16, i, PAIRS));
        }
        seen.drain(&rx, "2 silent steps", seen.steps(12));
        for aux in &seen.aux[10..12] {
            assert!(aux.forced_silence);
            assert_eq!(aux.output_tokens, silence, "forced silence tokens");
        }

        // Reset restarts the model stream: the next step primes again.
        control(&mut socket, r#"{"type":"control","reset":true,"audio":{"forced_silence":false}}"#);
        send(&mut socket, tone_frame(AudioFrameKind::Pcm16, 12, PAIRS));
        seen.drain(&rx, "the step after reset", seen.steps(13));
        let after_reset = &seen.aux[12];
        assert!(!after_reset.encoder_primed && !after_reset.decoder_primed && !after_reset.forced_silence, "{after_reset:?}");

        // Catch-up: an 80 ms watermark keeps the newest 2 of a 6-frame burst.
        control(&mut socket, r#"{"type":"control","audio":{"max_queue_ms":80}}"#);
        send(&mut socket, tone_frame(AudioFrameKind::Pcm16, 13, 6 * PAIRS));
        seen.drain(&rx, "the 2 kept burst steps", seen.steps(15));
        for aux in &seen.aux[13..15] {
            assert_eq!((aux.dropped, aux.overruns), (4, 1), "catch-up drop counters");
        }
        assert_eq!(seen.stats[14].dropped, 4);

        // A video frame on an audio session is refused; the session keeps going (f32 input too).
        let video = FrameHeader { kind: FrameKind::Raw, width: 16, height: 16, frame_index: 0 };
        send(&mut socket, realtime_wire::encode_frame(video, &[0u8; 16 * 16 * 3]));
        seen.drain(&rx, "the cross-media error", |s: &Seen| !s.errors.is_empty());
        assert!(seen.errors[0].contains("video frame on an audio session"), "{:?}", seen.errors);
        send(&mut socket, tone_frame(AudioFrameKind::F32, 19, PAIRS));
        seen.drain(&rx, "the step after the refused frame", seen.steps(16));
        assert_eq!(seen.stats[15].codec.input, "pcm16", "input encoding stays as opened; f32 frames are accepted");
        assert_eq!(seen.frames.len(), 16, "one output per kept input");
        assert!(seen.frames.iter().enumerate().all(|(i, f)| f.1 == i as u32), "output frame indices: {:?}", seen.frames);
        assert_eq!(seen.errors.len(), 1);

        control(&mut socket, r#"{"type":"stop"}"#);
        assert_eq!(poll_realtime_terminal(&provider, &job_id), "done");
        assert!(wait_for_socket_close(&rx, Duration::from_secs(10)), "socket never closed after stop");
        socket.close();
    }

    #[test]
    fn generate_mrt3_offline_a2a_wav_roundtrip() {
        let provider = start_service_with("mrt3-offline", Registry::parse(MRT3_TEST).unwrap());
        let decode = |job_id: &str| {
            let artifacts = poll_until_done(&provider, job_id);
            assert_eq!(artifacts.len(), 1);
            assert_eq!(artifacts[0].1, "audio/wav");
            let bytes = provider.fetch_artifact(&artifacts[0].0).unwrap().bytes;
            assert_eq!((&bytes[..4], &bytes[8..12]), (&b"RIFF"[..], &b"WAVE"[..]));
            assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16, "PCM16 samples");
            let (channels, rate) = makepad_ai_hub::wav::decode_wav_channels(&bytes).unwrap();
            assert_eq!((channels.len(), rate), (2, 48_000));
            assert!(channels.iter().flatten().all(|s| s.is_finite()));
            assert_eq!(channels[0].len(), channels[1].len());
            channels
        };

        // A2A: a WAV clip in, the accompaniment as long as the clip out. Twelve frames plus a
        // partial one, so the input reaches the model (step 8) and is heard: the decoder looks one
        // frame ahead, so frames 0..=6 cannot depend on the input and frame 7 on is its answer.
        let pairs = 12 * PAIRS + 500;
        let accompaniment = || Some(AudioControlUpdateJson { role: Some("drums".to_string()), temperature: Some(0.5), ..Default::default() });
        let a2a = |gain: f32| {
            let left: Vec<f32> = (0..pairs).map(|i| gain * (i as f32 * 0.0287).sin()).collect();
            let right: Vec<f32> = left.iter().map(|s| -0.5 * s).collect();
            let wav = makepad_ai_hub::wav::encode_wav_pcm16_stereo(&left, &right, 48_000);
            let b64 = makepad_ai_hub::makepad_base64::base64_encode(&wav, &makepad_ai_hub::makepad_base64::BASE64_STANDARD);
            let job_id = provider
                .request(
                    Domain::Music,
                    &GenerateRequestJson {
                        model: "mrt3-test".to_string(),
                        input_b64: Some(String::from_utf8(b64).unwrap()),
                        input_content_type: Some("audio/wav".to_string()),
                        seed: Some(5),
                        accompaniment: accompaniment(),
                        ..Default::default()
                    },
                )
                .unwrap();
            decode(&job_id)
        };
        let (tone, silence) = (a2a(0.3), a2a(0.0));
        assert_eq!((tone[0].len(), silence[0].len()), (pairs, pairs), "output length matches the input clip");
        let heard = 7 * PAIRS;
        assert!(tone.iter().zip(&silence).all(|(t, s)| t[..heard] == s[..heard]), "frames before the input can reach the output agree");
        // The same request with no input (the input codec masked on every step) is the reference:
        // the clip's tokens reach the model at step 8, so the two agree up to frame 6 and part
        // from frame 7. (The tiny synthetic tier's encoder hears little of a clip's content: a
        // tone and silence encode alike there, so content is checked on real weights, not here.)
        let job_id = provider
            .request(
                Domain::Music,
                &GenerateRequestJson {
                    model: "mrt3-test".to_string(),
                    seconds: Some((12 * PAIRS) as f64 / 48_000.0),
                    seed: Some(5),
                    accompaniment: accompaniment(),
                    ..Default::default()
                },
            )
            .unwrap();
        let masked = decode(&job_id);
        assert_eq!(masked[0].len(), 12 * PAIRS, "0.48 s is exactly twelve frames");
        // The exact boundary: every pair before frame 7 is bit-identical, and frame 7 itself
        // already differs (the clip's first tokens, at step 8, through the one-frame lookahead).
        let first = (0..12 * PAIRS).find(|&i| tone.iter().zip(&masked).any(|(t, m)| t[i] != m[i]));
        assert!(first.is_some_and(|i| i >= heard), "no input is heard before frame 7 (first differing pair {first:?})");
        assert_eq!(first.map(|i| i / PAIRS), Some(7), "the clip conditions the accompaniment from frame 7 exactly (first differing pair {first:?})");

        // Autonomous: no input, `seconds` sets the length, down to one 40 ms frame.
        let job_id = provider
            .request(
                Domain::Music,
                &GenerateRequestJson { model: "mrt3-test".to_string(), seconds: Some(0.04), seed: Some(5), ..Default::default() },
            )
            .unwrap();
        assert_eq!(decode(&job_id)[0].len(), PAIRS, "0.04 s is one frame at 48 kHz, not the wire's 0.5 s floor");

        // A malformed accompaniment block fails the job with the reason.
        let piano = AudioControlUpdateJson { role: Some("piano".to_string()), ..Default::default() };
        let job_id = provider
            .request(
                Domain::Music,
                &GenerateRequestJson { model: "mrt3-test".to_string(), seconds: Some(0.5), accompaniment: Some(piano), ..Default::default() },
            )
            .unwrap();
        assert_eq!(poll_until_terminal(&provider, &job_id), "error");
        let error = provider.poll(&job_id).unwrap().error.unwrap_or_default();
        assert!(error.contains("unknown role"), "{error}");
    }
}
