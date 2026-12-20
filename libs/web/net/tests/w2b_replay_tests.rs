#![forbid(unsafe_code)]

use makepad_web_net::{
    replay::{RecordingTransport, ReplayCassette, ReplayMissPolicy, ReplayTransport},
    CancelToken, IncomingBody, MockTransport, NetError, NetLimits, NetTransport, OutgoingBody,
    RawHttpRequest, RawHttpResponse, StreamHead, StreamRequest, StreamResponse, Url,
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn request() -> RawHttpRequest {
    RawHttpRequest {
        method: "POST".into(),
        url: Url::parse("https://example.test/a?token=secret123#fragment").unwrap(),
        headers: vec![
            ("aUTHorization".into(), "Bearer secret123".into()),
            ("Proxy-Authorization".into(), "Basic proxy-token".into()),
            ("Cookie".into(), "sid=xyz".into()),
            ("X-Api-Key".into(), "api-token".into()),
            ("X-Csrf-Token".into(), "csrf-token".into()),
            ("accept".into(), " application/json ".into()),
        ],
        body: b"upload-secret".to_vec(),
    }
}

fn assert_clean(bytes: &[u8]) {
    for secret in ["secret123", "sid=xyz", "api-token", "csrf-token", "proxy-token", "response-cookie",
        "upload-secret", "reason-secret", "header-secret", "trailer-secret", "eyJhbGci", "signature", "chunk-secret"] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "leaked {secret}");
    }
}

#[test]
fn w2b_deterministic_replay_and_secret_redaction() {
    let req = request();
    let mut origin = MockTransport::default();
    let mut response = RawHttpResponse::new(201, br#"{"created":true}"#);
    response.status_text = Some("Created".into());
    response.headers = vec![
        ("Content-Type".into(), "application/json".into()),
        ("sEt-CoOkIe".into(), "response-cookie=yes; Secure".into()),
        ("x-api-key".into(), "api-token".into()),
        ("X-Echo".into(), "Bearer header-secret".into()),
    ];
    origin.insert("POST", &req.url, response.clone());
    let live = RecordingTransport::new(origin);
    let limits = NetLimits::default();
    let (observed, timing) = live.round_trip_timed(&req, &limits).unwrap();
    assert_eq!(observed.headers, response.headers, "observation must not edit live traffic");
    let mut pull = StreamRequest::new("POST", req.url.clone());
    pull.window = 3;
    pull.headers = req.headers.clone();
    pull.body = OutgoingBody::Bytes(req.body.clone().into());
    let mut stream = live.round_trip_stream(pull, CancelToken::new()).unwrap();
    assert_eq!(stream.body.collect_bounded(32).unwrap(), observed.body);
    let tape = live.cassette();
    assert_eq!(tape.len(), 2);
    assert_eq!(live.skipped(), 0);
    let bytes = tape.to_bytes();
    assert_clean(&bytes);
    assert_eq!(ReplayMissPolicy::default(), ReplayMissPolicy::Fail);
    let run = || {
        let tape = ReplayCassette::from_bytes(&bytes).unwrap();
        assert_eq!(tape.to_bytes(), bytes);
        assert_eq!(tape.timing(0).unwrap().0, timing);
        assert_eq!(tape.timing(1).unwrap().1[0].end, 3);
        let offline = ReplayTransport::new(tape);
        let mut clean = req.clone();
        clean.method = "post".into();
        clean.url = Url::parse("https://EXAMPLE.test:443/a?token=secret123").unwrap();
        clean.headers = vec![("Accept".into(), "application/json".into())];
        let mut wrong = clean.clone();
        wrong.body.push(1);
        assert!(matches!(offline.round_trip(&wrong, &limits), Err(NetError::NoMockRoute)));
        wrong = clean.clone();
        wrong.headers.clear();
        assert!(matches!(offline.round_trip(&wrong, &limits), Err(NetError::NoMockRoute)));
        wrong = clean.clone();
        wrong.url = Url::parse("https://unrecorded.invalid/").unwrap();
        assert!(matches!(offline.round_trip(&wrong, &limits), Err(NetError::NoMockRoute)));
        let (first, replayed_timing) = offline.round_trip_timed(&clean, &limits).unwrap();
        assert_eq!(timing, replayed_timing);
        assert_eq!(first.status, observed.status);
        assert_eq!(first.body, observed.body);
        assert_eq!(first.headers.len(), 2);
        assert_eq!(first.headers[0], observed.headers[0]);
        let mut chunks = Vec::new();
        let (second, _) = offline.round_trip_streaming(&clean, &limits, &mut |b| chunks.push(b.to_vec())).unwrap();
        assert_eq!(chunks.concat(), observed.body);
        assert_eq!(chunks[0].len(), 3);
        assert_eq!(second.body, observed.body);
        assert_eq!(second.status, observed.status);
        assert!(matches!(offline.round_trip(&clean, &limits), Err(NetError::NoMockRoute)));
        assert_eq!(offline.replay_hits(), 2);
        let mut entropy = [0; 32];
        makepad_network::os_random(&mut entropy).unwrap();
        entropy
    };
    assert_ne!(run(), run());
}

// A worker that only accepts streaming uploads. The two responses complete
// in the opposite order to dispatch and carry different status codes.
#[derive(Default)]
struct Origin(AtomicUsize);

impl NetTransport for Origin {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        panic!("buffered path used")
    }

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        let OutgoingBody::Stream(mut upload) = req.body else { panic!("upload was buffered") };
        assert_eq!(upload.collect_bounded(20)?, b"upload-secret");
        let (mut writer, body) = IncomingBody::pipe(128, cancel)?;
        writer.write(b"ok Bear")?;
        writer.write(b"er chunk-secret eyJhbGciOiJub25lIn0.e30.")?;
        writer.write(b"signature sid=xyz")?;
        writer.finish(vec![("X-End".into(), "yes".into()), ("Cookie".into(), "trailer-secret".into())])?;
        let head = StreamHead {
            status: 201 + self.0.fetch_add(1, Ordering::Relaxed) as u16,
            status_text: Some("Bearer reason-secret".into()),
            headers: vec![("X-Echo".into(), "secret123".into())],
            peer_ip: Some("192.0.2.1".parse().unwrap()),
        };
        Ok(StreamResponse { head, body })
    }
}

fn upload() -> StreamRequest {
    let raw = request();
    let mut req = StreamRequest::new(raw.method, raw.url);
    req.headers = raw.headers;
    let (mut writer, body) = IncomingBody::pipe(16, CancelToken::new()).unwrap();
    writer.write(b"upload-").unwrap();
    writer.write(b"secret").unwrap();
    writer.finish(vec![]).unwrap();
    req.body = OutgoingBody::Stream(body);
    req
}

#[test]
fn pull_preserves_dispatch_order_boundaries_trailers_and_cancellation() {
    let live = RecordingTransport::new(Origin::default());
    let mut first = live.round_trip_stream(upload(), CancelToken::new()).unwrap();
    let mut second = live.round_trip_stream(upload(), CancelToken::new()).unwrap();
    assert_eq!(&*first.body.next_chunk().unwrap().unwrap(), b"ok Bear");
    assert!(live.cassette().is_empty());
    let original = second.body.collect_bounded(128).unwrap();
    assert_eq!(live.cassette().len(), 1);
    first.body.collect_bounded(128).unwrap();
    let abort = CancelToken::new();
    let mut dropped = live.round_trip_stream(upload(), abort.clone()).unwrap();
    dropped.body.next_chunk().unwrap();
    drop(dropped);
    assert!(abort.is_cancelled());
    let tape = live.cassette();
    assert_eq!(tape.len(), 2);
    let bytes = tape.to_bytes();
    assert_clean(&bytes);
    let restored = ReplayCassette::from_bytes(&bytes).unwrap();
    assert_eq!(restored.to_bytes(), bytes);
    let offline = ReplayTransport::new(restored);
    assert!(matches!(offline.round_trip_stream(upload(), abort), Err(NetError::Aborted)));
    for status in [201, 202] {
        let mut req = upload();
        req.window = 4;
        let mut res = offline.round_trip_stream(req, CancelToken::new()).unwrap();
        assert_eq!(res.head.status, status);
        assert_eq!(res.head.peer_ip, Some("192.0.2.1".parse().unwrap()));
        assert!(res.body.trailers().is_none());
        let mut seen = Vec::new();
        while let Some(bytes) = res.body.next_chunk().unwrap() {
            assert!((1..=4).contains(&bytes.len()));
            seen.extend_from_slice(&bytes);
        }
        assert_eq!(seen.len(), original.len());
        assert_eq!(&seen[..3], b"ok ");
        assert_clean(&seen);
        assert_eq!(res.body.trailers().unwrap(), &[("X-End".into(), "yes".into())]);
    }
    assert_eq!(offline.replay_hits(), 2);
}

#[test]
fn compressed_secrets_corrupt_input_and_buffer_limits() {
    let req = request();
    let mut origin = MockTransport::default();
    let body = b"before Bearer secret123 after";
    let mut response = RawHttpResponse::new(200, makepad_fast_inflate::gzip_compress(body, 6));
    response.headers.push(("Content-Encoding".into(), "gzip".into()));
    origin.insert("POST", &req.url, response);
    let live = RecordingTransport::new(origin);
    live.round_trip(&req, &NetLimits::default()).unwrap();
    let bytes = live.cassette().to_bytes();
    assert_clean(&bytes);
    for end in 0..bytes.len() { assert!(ReplayCassette::from_bytes(&bytes[..end]).is_err()); }
    let mut bad = bytes.clone();
    bad[8..16].fill(0xff);
    assert!(ReplayCassette::from_bytes(&bad).is_err());
    let tape = ReplayCassette::from_bytes(&bytes).unwrap();
    let offline = ReplayTransport::new(tape);
    let small = NetLimits { max_body_bytes: 2, ..NetLimits::default() };
    assert!(matches!(offline.round_trip(&req, &small), Err(NetError::ResponseTooLarge)));
    let replayed = offline.round_trip(&req, &NetLimits::default()).unwrap();
    assert!(replayed.headers.is_empty());
    assert_eq!(replayed.body, b"before **************** after");

    let live = RecordingTransport::new(Origin::default());
    let mut req = upload();
    req.limits = small;
    let mut res = live.round_trip_stream(req, CancelToken::new()).unwrap();
    assert!(res.body.collect_bounded(128).unwrap().len() > 2);
    assert!(live.cassette().is_empty());
    assert_eq!(live.skipped(), 1);
}

#[test]
fn shared_handles_preserve_benign_script_and_empty_responses() {
    let req = request();
    let mut origin = MockTransport::default();
    let script = b"const name = key.value.name; let info = news.site.info;";
    origin.insert("POST", &req.url, RawHttpResponse::new(200, script));
    origin.insert("HEAD", &req.url, RawHttpResponse::new(204, []));
    let live = RecordingTransport::new(origin);
    let worker = live.clone();
    let limits = NetLimits::default();
    worker.round_trip(&req, &limits).unwrap();
    let head = RawHttpRequest { method: "HEAD".into(), ..req.clone() };
    worker.round_trip(&head, &limits).unwrap();
    let tape = ReplayCassette::from_bytes(&live.cassette().to_bytes()).unwrap();
    let offline = ReplayTransport::with_miss_policy(tape, ReplayMissPolicy::RepeatLast);
    let worker = offline.clone();
    assert_eq!(worker.round_trip(&head, &limits).unwrap().status, 204);
    for _ in 0..2 {
        assert_eq!(worker.round_trip(&req, &limits).unwrap().body, script);
    }
    assert_eq!(offline.replay_hits(), 3);
}

#[test]
fn import_refuses_to_republish_unredacted_credentials() {
    let req = request();
    let mut origin = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"public payload");
    response.headers.push(("X-Allowed".into(), "visible".into()));
    origin.insert("POST", &req.url, response);
    let live = RecordingTransport::new(origin);
    live.round_trip(&req, &NetLimits::default()).unwrap();
    let bytes = live.cassette().to_bytes();
    assert!(ReplayCassette::from_bytes(&bytes).is_ok());
    for (original, injected) in [("X-Allowed", "x-aPi-KeY"), ("public payload", "Bearer payload")] {
        let mut bad = bytes.clone();
        let start = bad.windows(original.len()).position(|field| field == original.as_bytes()).unwrap();
        bad[start..start + original.len()].copy_from_slice(injected.as_bytes());
        assert!(ReplayCassette::from_bytes(&bad).is_err());
    }
}
