use super::*;
use super::submission::{read_reply, Reply, Transport};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, Barrier, atomic::{AtomicBool, AtomicUsize, Ordering}};
use std::time::{Duration, Instant};

const NODE: &str = "http://fixture:8765";
const GATE: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
fn response(status: u16, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
}
fn refusal(status: u16) -> Vec<u8> { response(status, r#"{"job_id":null,"ws_path":null,"error":"busy: a job is already queued or running"}"#) }
fn accepted() -> Vec<u8> { response(200, r#"{"job_id":"accepted","error":null}"#) }
fn request(seed: u64) -> GenerateRequestJson {
    GenerateRequestJson { model: "minimax-h3".into(), seed: Some(seed), origin_key: Some("fixture-origin".into()),
        origin_epoch: Some(42), chat_session: Some("session-kept".into()), prompt: Some("private prompt".into()),
        input_b64: Some("cHJpdmF0ZSBpbmJvdW5kIHBheWxvYWQ=".into()), ..Default::default() }
}
struct Script {
    now: Instant, replies: VecDeque<Vec<u8>>, posts: Vec<Vec<u8>>,
    cancel_on_sleep: Option<Arc<AtomicBool>>, cancel_on_post: Option<Arc<AtomicBool>>,
    post_elapsed: Duration, io_error: Option<std::io::ErrorKind>,
}
impl Script {
    fn new(replies: impl IntoIterator<Item=Vec<u8>>) -> Self {
        Self { now: Instant::now(), replies: replies.into_iter().collect(), posts: vec![],
            cancel_on_sleep: None, cancel_on_post: None, post_elapsed: Duration::ZERO, io_error: None }
    }
}
impl Transport for Script {
    fn post(&mut self, url: &str, _: &[(String, String)], body: &[u8]) -> Result<Reply, AssetAiError> {
        assert_eq!(url, format!("{NODE}/generate"));
        self.posts.push(body.to_vec());
        self.now += self.post_elapsed;
        if let Some(cancel) = &self.cancel_on_post { cancel.store(true, Ordering::Relaxed); }
        if let Some(kind) = self.io_error { return Err(std::io::Error::from(kind).into()); }
        // Exercise the shipping strict response reader, including fragments.
        struct Fragments(std::io::Cursor<Vec<u8>>);
        impl Read for Fragments {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = buf.len().min(7); self.0.read(&mut buf[..len])
            }
        }
        read_reply(&mut Fragments(std::io::Cursor::new(self.replies.pop_front().expect("unexpected POST replay"))))
    }
    fn now(&self) -> Instant { self.now }
    fn sleep(&mut self, duration: Duration) {
        assert!(duration <= Duration::from_millis(50));
        self.now += duration;
        if let Some(cancel) = &self.cancel_on_sleep { cancel.store(true, Ordering::Relaxed); }
    }
}
fn run(script: &mut Script, cancel: &AtomicBool, notes: &mut Vec<String>) -> Result<String, AssetAiError> {
    LocalService::new(NODE).request_pending_using(Domain::Video, &request(u64::MAX), true,
        &|| cancel.load(Ordering::Relaxed), &mut |note| notes.push(note.into()), script)
}

/// Named by the domain, the model or the route's domain alone, with or without a route, also as
/// an install that brings a picture: nothing is posted.
#[test]
fn a_face_is_never_sent_to_another_machine() {
    let face = GenerateRequestJson { model: "facenet-vggface2".into(), ..request(1) };
    let pull = GenerateRequestJson { pull_only: Some(true), input_b64: None, ..face.clone() };
    let picture = || Some(vec![crate::protocol::NamedInputJson { name: "face".into(), content_type: "image/png".into(), data_b64: "cGljdHVyZQ==".into() }]);
    for (node, domain, request) in [
        (NODE, Domain::Face, request(1)),
        (NODE, Domain::Face, GenerateRequestJson { model: String::new(), ..request(1) }),
        (NODE, Domain::Image, face.clone()),
        (NODE, Domain::Image, GenerateRequestJson { route_domain: Some("face".into()), ..request(1) }),
        (NODE, Domain::Face, GenerateRequestJson { pull_only: Some(true), ..face.clone() }),
        (NODE, Domain::Face, GenerateRequestJson { inputs: picture(), ..pull.clone() }),
        ("http://127.0.0.1.evil.test:8123", Domain::Face, face.clone()),
        ("http://localhost.evil.test:8123", Domain::Face, face.clone()),
        ("http://127.0.0.1:8123", Domain::Face, GenerateRequestJson { route: Some("fleet".into()), ..face.clone() }),
        ("http://127.0.0.1:8123", Domain::Image, GenerateRequestJson { route: Some("fleet".into()), route_domain: Some("face".into()), ..request(1) }),
    ] {
        let mut script = Script::new([]);
        let error = LocalService::new(node).request_pending_using(domain, &request, true, &|| false, &mut |_| {}, &mut script).unwrap_err();
        assert!(matches!(&error, AssetAiError::Params(text) if text.contains("stay on this machine")), "{error}");
        assert!(script.posts.is_empty());
    }
    let mut script = Script::new([accepted()]);
    LocalService::new(NODE).request_pending_using(Domain::Face, &pull, true, &|| false, &mut |_| {}, &mut script).unwrap();
}

/// Transport-level IPv6 numeric loopback submission: `HttpTransport` connects directly using
/// the validated `ParsedUrl::numeric_addr()` (`[::1]`) without DNS resolution.
#[test]
fn face_submission_connects_directly_to_ipv6_loopback() {
    let Ok(listener) = std::net::TcpListener::bind(std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0))) else {
        return;
    };
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, peer) = listener.accept().unwrap();
        assert!(peer.ip().to_canonical().is_loopback());
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
        let body = r#"{"job_id":"ipv6-face-job"}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(reply.as_bytes()).unwrap();
    });
    let face = GenerateRequestJson { model: "facenet-vggface2".into(), ..request(1) };
    let url = format!("http://[::1]:{port}");
    assert!(crate::http_client::parse_url(&url).unwrap().is_loopback());
    assert!(crate::http_client::parse_url("http://[::1]/generate").unwrap().is_loopback());
    let mut transport = crate::client::submission::HttpTransport;
    let job_id = LocalService::new(&url)
        .request_pending_using(Domain::Face, &face, true, &|| false, &mut |_| {}, &mut transport)
        .unwrap();
    assert_eq!(job_id, "ipv6-face-job");
    server.join().unwrap();
}

#[test]
fn disk_refusal_returns_for_fleet_failover_without_reposting_to_full_disk() {
    let mut script = Script::new([response(409,
        r#"{"job_id":null,"error":"model unavailable: disk-space: insufficient on C:"}"#)]);
    let mut notes = Vec::new();
    let error = LocalService::new(NODE).request_pending_using(Domain::Video, &request(42), false,
        &|| false, &mut |s| notes.push(s.to_string()), &mut script).unwrap_err();
    assert!(matches!(error, AssetAiError::Unavailable(ref reason) if reason.starts_with("disk-space:")));
    assert_eq!(script.posts.len(), 1);
    assert!(notes.is_empty());
}

#[test]
fn reject_policy_returns_typed_refusal_without_waiting_or_claiming_a_lease() {
    for (reply, expected) in [
        (response(409, r#"{"job_id":null,"ws_path":null,"error":"busy: a job is already queued or running"}"#), AssetAiError::Busy),
        (response(409, r#"{"job_id":null,"error":"model unavailable: local-use: quiet"}"#), AssetAiError::Unavailable("local-use: quiet".into())),
        (GATE.to_vec(), AssetAiError::Unavailable("admission-overloaded: HTTP server overloaded before job admission".into())),
    ] {
        let service = LocalService::new(NODE);
        let mut wire = request(u64::MAX);
        wire.queue_policy = Some("reject".into());
        let mut script = Script::new([reply, accepted()]);
        let before = script.now;
        let result = service.request_pending_using(Domain::Image, &wire, true, &|| false,
            &mut |_| panic!("reject must return immediately"), &mut script);
        assert_eq!(result, Err(expected));
        assert_eq!(script.posts, vec![wire.serialize_json().into_bytes()]);
        assert_eq!(script.now, before);
        assert!(service.lease_origin.lock().unwrap().is_none());
    }
}

#[test]
fn reject_policy_preserves_accepted_ownership_and_never_invents_busy_from_transport() {
    let mut wire = request(42);
    wire.queue_policy = Some("reject".into());
    for reply in [
        response(409, r#"{"job_id":null,"error":"busy: private prompt"}"#),
        response(409, r#"{"job_id":null,"error":"busy: a job is already queued or running"}"#)[..40].to_vec(),
    ] {
        let mut script = Script::new([reply, accepted()]);
        let result = LocalService::new(NODE).request_pending_using(Domain::Image, &wire, true, &|| false,
            &mut |_| panic!("reject must not back off"), &mut script);
        assert!(matches!(result, Err(AssetAiError::Http(_))), "{result:?}");
        assert!(!result.unwrap_err().to_string().contains("private prompt"));
        assert_eq!(script.posts.len(), 1);
    }
    let service = LocalService::new(NODE);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut script = Script::new([response(503, r#"{"job_id":"owned","error":"busy"}"#)]);
    script.cancel_on_post = Some(cancel.clone());
    assert_eq!(service.request_pending_using(Domain::Image, &wire, true,
        &|| cancel.load(Ordering::Relaxed), &mut |_| {}, &mut script).unwrap(), "owned");
    assert_eq!(script.posts.len(), 1);
    assert!(service.lease_origin.lock().unwrap().is_some());
}

#[test]
fn explicit_queue_policy_waits_for_admission() {
    let mut wire = request(42);
    wire.queue_policy = Some("queue".into());
    let mut script = Script::new([refusal(409), accepted()]);
    let mut notes = Vec::new();
    let result = LocalService::new(NODE).request_pending_using(Domain::Image, &wire, true, &|| false,
        &mut |note| notes.push(note.to_owned()), &mut script).unwrap();
    assert_eq!(result, "accepted");
    assert_eq!(script.posts, vec![wire.serialize_json().into_bytes(); 2]);
    assert_eq!(notes.len(), 1);
}

#[test]
fn quiet_node_keeps_the_same_request_until_admission_reopens() {
    let mut script = Script::new([response(409,
        r#"{"job_id":null,"ws_path":null,"error":"model unavailable: local-use: quiet"}"#), accepted()]);
    let mut notes = Vec::new();
    assert_eq!(run(&mut script, &AtomicBool::new(false), &mut notes).unwrap(), "accepted");
    assert_eq!(script.posts.len(), 2);
    assert_eq!(script.posts[0], script.posts[1]);
    assert!(notes[0].contains("local-use: quiet"));
}

#[test]
fn burst_six_callers_gate_then_json_refusal_accepts_exactly_six_unchanged_requests() {
    let barrier = Barrier::new(6);
    let accepted_count = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for caller in 0..6 {
            let barrier = &barrier;
            let count = &accepted_count;
            scope.spawn(move || {
                let service = LocalService::new(NODE);
                let wire = request(u64::MAX - caller);
                let bytes = wire.serialize_json().into_bytes();
                let mut script = Script::new([GATE.to_vec(), refusal([409, 429, 503][caller as usize % 3]), accepted()]);
                let mut notes = Vec::new();
                barrier.wait();
                let id = service.request_pending_using(Domain::Video, &wire, true, &|| false,
                    &mut |note| notes.push(note.to_string()), &mut script).unwrap();
                assert_eq!(id, "accepted");
                count.fetch_add(1, Ordering::Relaxed);
                assert_eq!(script.posts, vec![bytes; 3]);
                assert_eq!(notes.len(), 2);
                assert!(notes[0].contains(NODE) && notes[0].contains("admission-overloaded:"));
                assert!(notes[1].contains("busy:"));
                assert_eq!(*service.lease_origin.lock().unwrap(), Some(("fixture-origin".into(), 42)));
            });
        }
    });
    assert_eq!(accepted_count.load(Ordering::Relaxed), 6);
}

#[test]
fn pending_cancellation_interrupts_wait_and_never_posts_again() {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut script = Script::new([GATE.to_vec(), accepted()]);
    script.cancel_on_sleep = Some(cancel.clone());
    assert_eq!(run(&mut script, &cancel, &mut vec![]), Err(AssetAiError::Cancelled));
    assert_eq!(script.posts.len(), 1);
    let mut before = Script::new([]);
    assert_eq!(run(&mut before, &cancel, &mut vec![]), Err(AssetAiError::Cancelled));
    assert!(before.posts.is_empty());
}

#[test]
fn cancellation_during_accepted_post_returns_ownership() {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut script = Script::new([accepted()]);
    script.cancel_on_post = Some(cancel.clone());
    assert_eq!(run(&mut script, &cancel, &mut vec![]).unwrap(), "accepted");
    assert_eq!(script.posts.len(), 1);
}

#[test]
fn ambiguous_malformed_truncated_or_unrecognized_responses_never_replay() {
    let gate = String::from_utf8(GATE.to_vec()).unwrap();
    let mut bad = vec![
        b"HTTP/1.1 503".to_vec(),
        gate.replace("Content-Length: 0\r\n", "").into_bytes(),
        gate.replace("Content-Length: 0", "Content-Length: 0\r\nContent-Length: 0").into_bytes(),
        gate.replace("Content-Length: 0", "Transfer-Encoding: chunked\r\nContent-Length: 0").into_bytes(),
        gate.replace("Content-Length: 0", "Content-Length: 1").into_bytes(),
        gate.replace("Connection: close", "Connection: keep-alive").into_bytes(),
        response(500, r#"{"job_id":null,"error":"busy"}"#),
        response(503, "{malformed"), response(503, "null"),
        response(503, r#"{"error":"model inference failed"}"#),
        response(409, r#"{"job_id":42,"error":"busy"}"#),
        response(409, r#"{"job_id":null,"error":"busy","think_open":42}"#),
        response(409, r#"{"job_id":null,"error":"busy","ws_path":"/realtime/owned"}"#),
        response(409, r#"{"job_id":null,"error":"busy","ws_path":42}"#),
        response(409, r#"{"job_id":"","error":"busy"}"#),
        response(409, r#"{"job_id":null,"job_id":null,"error":"busy"}"#),
        response(503, r#"{"job_id":null,"error":"busy","artifacts":[]}"#),
        response(409, r#"{"job_id":null,"error":"busy"} trailing"#),
        response(307, r#"{"job_id":null,"error":"busy"}"#),
    ];
    let mut truncated = refusal(409); truncated.pop(); bad.push(truncated);
    let valid_json = r#"{"job_id":null,"error":"busy"}"#;
    bad.push(format!("HTTP/1.1 409 Conflict\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{valid_json}", valid_json.len() + 1).into_bytes());
    for wire in bad {
        let mut script = Script::new([wire, accepted()]);
        assert!(run(&mut script, &AtomicBool::new(false), &mut vec![]).is_err());
        assert_eq!(script.posts.len(), 1);
    }
    for kind in [std::io::ErrorKind::TimedOut, std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::UnexpectedEof, std::io::ErrorKind::ConnectionRefused] {
        let mut script = Script::new([]); script.io_error = Some(kind);
        assert!(run(&mut script, &AtomicBool::new(false), &mut vec![]).is_err());
        assert_eq!(script.posts.len(), 1);
    }
}

#[test]
fn legacy_provider_default_stays_one_shot_and_preserves_accepted_ownership() {
    struct Legacy { posts: AtomicUsize, cancel: AtomicBool, accept: bool }
    impl ContentProvider for Legacy {
        fn health(&self) -> Result<HealthJson, AssetAiError> { unreachable!() }
        fn list_models(&self) -> Result<Vec<ModelInfoJson>, AssetAiError> { unreachable!() }
        fn request(&self, _: Domain, _: &GenerateRequestJson) -> Result<String, AssetAiError> {
            self.posts.fetch_add(1, Ordering::Relaxed);
            self.cancel.store(true, Ordering::Relaxed);
            if self.accept { Ok("legacy-owned".into()) } else { Err(AssetAiError::Busy) }
        }
        fn poll(&self, _: &str) -> Result<JobStatusJson, AssetAiError> { unreachable!() }
        fn fetch_artifact(&self, _: &str) -> Result<ArtifactBytes, AssetAiError> { unreachable!() }
    }
    for accept in [false, true] {
        let provider = Legacy { posts: AtomicUsize::new(0), cancel: AtomicBool::new(false), accept };
        let result = provider.request_pending(Domain::Video, &request(42),
            &|| provider.cancel.load(Ordering::Relaxed), &mut |_| panic!("legacy provider cannot wait"));
        assert_eq!(result, if accept { Ok("legacy-owned".into()) } else { Err(AssetAiError::Busy) });
        assert_eq!(provider.posts.load(Ordering::Relaxed), 1);
        assert_eq!(provider.request_pending(Domain::Video, &request(42),
            &|| true, &mut |_| {}), Err(AssetAiError::Cancelled));
        assert_eq!(provider.posts.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn any_returned_job_id_precludes_replay_even_on_error_status() {
    let mut script = Script::new([response(503, r#"{"job_id":"owned","error":"busy"}"#)]);
    assert_eq!(run(&mut script, &AtomicBool::new(false), &mut vec![]).unwrap(), "owned");
    assert_eq!(script.posts.len(), 1);
}

#[test]
fn repeated_refusals_outlast_the_old_attempt_and_time_limits() {
    let mut script = Script::new((0..20).map(|_| refusal(429)).chain(std::iter::once(accepted())));
    script.post_elapsed = Duration::from_secs(10);
    let mut notes = Vec::new();
    assert_eq!(run(&mut script, &AtomicBool::new(false), &mut notes).unwrap(), "accepted");
    assert_eq!(script.posts.len(), 21);
    assert!(script.posts.iter().all(|body| body == &script.posts[0]));
    assert_eq!(notes.len(), 20);
}

#[test]
fn progress_and_terminal_errors_redact_payloads_and_bound_server_text() {
    let wire = request(u64::MAX);
    let error = format!("busy: {} {} token-secret {}\n", wire.prompt.unwrap(), wire.input_b64.unwrap(), "é".repeat(2000));
    let body = makepad_strict_json::obj(vec![("job_id", makepad_strict_json::Value::Null),
        ("error", makepad_strict_json::s(error))]).to_json();
    let paused = body.replace("busy: ", "model unavailable: local-use: ");
    let mut script = Script::new([response(409, &paused), response(400, &body)]);
    let mut notes = vec![];
    let error = LocalService::new(NODE).with_secret("token-secret").request_pending_using(Domain::Video,
        &request(u64::MAX), true, &|| false, &mut |note| notes.push(note.to_string()), &mut script).unwrap_err();
    notes.push(error.to_string());
    for note in notes {
        assert!(note.chars().count() < 800);
        assert!(!note.contains("private prompt") && !note.contains("cHJpdmF0") && !note.contains("token-secret"));
        assert!(!note.contains('\n'));
    }
}

// Explicitly run outside restricted sandboxes. Test threads are fixture
// clients/server only; shipping submission never starts a thread or pool.
#[test]
fn loopback_six_real_local_services_accept_once_and_poll_error_never_reposts() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback fixture bind");
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = AtomicBool::new(false);
    let barrier = Barrier::new(6);
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let mut posts = std::collections::HashMap::<Vec<u8>, usize>::new();
            let mut polls = 0;
            while !stop.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { std::thread::sleep(Duration::from_millis(1)); continue; }
                    Err(e) => panic!("fixture accept: {e}"),
                };
                // On macOS and Windows an accepted socket inherits the
                // listener's non-blocking mode; the fixture reads blocking.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut bytes = Vec::new();
                let mut byte = [0];
                while !bytes.ends_with(b"\r\n\r\n") { stream.read_exact(&mut byte).unwrap(); bytes.push(byte[0]); }
                let head = String::from_utf8(bytes).unwrap();
                if head.starts_with("GET /job/") {
                    polls += 1;
                    stream.write_all(&response(500, r#"{"error":"fixture poll failure"}"#)).unwrap();
                    continue;
                }
                assert!(head.starts_with("POST /generate "));
                let length: usize = head.lines().find_map(|line| line.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
                let mut body = vec![0; length]; stream.read_exact(&mut body).unwrap();
                let count = posts.entry(body).or_default(); *count += 1;
                stream.write_all(&match *count { 1 => GATE.to_vec(), 2 => refusal(409), 3 => accepted(), _ => panic!("accepted job replayed") }).unwrap();
            }
            assert_eq!(posts.len(), 6);
            assert!(posts.values().all(|n| *n == 3));
            assert_eq!(polls, 6);
        });
        let clients: Vec<_> = (0..6).map(|i| {
            let url = &url; let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                let service = LocalService::new(url);
                let id = service.request_pending(Domain::Video, &request(u64::MAX - i), &|| false, &mut |_| {}).unwrap();
                assert!(service.poll(&id).unwrap_err().to_string().contains("fixture poll failure"));
            })
        }).collect();
        let results: Vec<_> = clients.into_iter().map(|t| t.join()).collect();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        assert!(results.into_iter().all(|r| r.is_ok()));
    });
}
