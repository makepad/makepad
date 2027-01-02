use super::*;
use crate::Url;
use std::sync::mpsc::{channel, Receiver};

fn open(
    protocol: &mut Protocol,
    body: &[u8],
    limits: NetLimits,
) -> Receiver<Result<RawHttpResponse, Failure>> {
    let (reply, result) = channel();
    let req = RawHttpRequest {
        url: Url::parse("https://example.test/a").unwrap(),
        method: if body.is_empty() { "GET" } else { "POST" }.into(),
        headers: vec![],
        body: body.to_vec(),
    };
    protocol.open(&mut Vec::new(), req, limits, reply).unwrap();
    result
}

#[test]
fn retiring_an_inbox_only_retries_requests_without_a_stream_id() {
    let marks = crate::h2::StreamMarks::default();
    let (reply, result) = channel();
    drop(reply);
    assert!(matches!(marks.receive(&result), Err(Failure::Unprocessed)));
    marks.id.store(1, std::sync::atomic::Ordering::Release);
    assert!(matches!(marks.receive(&result), Err(Failure::Error(NetError::Io(e))) if e.kind() == std::io::ErrorKind::UnexpectedEof));
}

#[test]
fn oversized_frame_prefix_sends_frame_size_goaway_before_payload() {
    let mut frames = crate::h2::Frames::default();
    let mut protocol = Protocol::new();
    let mut output = Vec::new();
    let mut pending = Vec::new();
    frames.feed(&[0, 0x40], &mut protocol, &mut output, &mut pending).unwrap();
    assert!(output.is_empty());
    assert!(matches!(
        frames.feed(&[1, 0, 0, 0, 0, 0, 1], &mut protocol, &mut output, &mut pending),
        Err(NetError::InvalidHttp("oversized HTTP/2 frame")),
    ));
    assert_eq!(output, [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6]);
}

#[test]
fn chromium_priority_field_and_headers_weight_agree_on_reused_connection() {
    use crate::{RequestDestination::*, WireProfile};
    let mut protocol = Protocol::with_profile(H2Profile::Chromium);
    let mut decoder = Decoder::default();
    // Each stream goes below the newest one of the nearest weight that is not lower.
    for (destination, priority, weight, parent) in [
        (Document, "u=0, i", 255, 0), (Script, "u=1", 219, 1), (Image, "i", 146, 3), (Style, "u=0", 255, 1),
        (Script, "u=1", 219, 3), (Image, "i", 146, 5),
    ] {
        let req = RawHttpRequest {
            url: Url::parse("https://example.test/a").unwrap(),
            method: "GET".into(),
            headers: vec![("Priority".into(), destination.priority(WireProfile::ChromiumMacOs).into())],
            body: vec![],
        };
        let mut output = Vec::new();
        let (reply, _result) = channel();
        protocol.open(&mut output, req, NetLimits::default(), reply).unwrap();
        assert_eq!(output[3], HEADERS);
        assert_eq!(output[4], END_STREAM | END_HEADERS | PRIORITY_FLAG);
        assert_eq!(output[9..13], [0x80, 0, 0, parent], "{destination:?}");
        assert_eq!(output[13], weight);
        let fields = decoder.decode(&output[14..], 1024, 5).unwrap();
        assert_eq!(fields.iter().map(|(k, _)| k.as_slice()).collect::<Vec<_>>(),
            [b":method".as_slice(), b":authority", b":scheme", b":path", b"priority"]);
        assert_eq!(fields[4].1, priority.as_bytes());
    }
}

#[test]
fn one_stream_opens_the_blockers_before_twenty_waiting_images() {
    use crate::h2::{Client, Event, Request};
    use crate::http::tests::{accept_h2, receive};
    use crate::tls_stream::BrowserStream;
    use crate::{RequestDestination::*, WireProfile};
    use std::time::{Duration, Instant};

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let stream = BrowserStream::connect_plain("127.0.0.1", listener.local_addr().unwrap().port(), Duration::from_secs(2)).unwrap();
    let client = Client::start(stream).unwrap();
    let mut peer = accept_h2(&listener);
    // Hold every request at the peer's stream limit. Once the worker
    // sees the next SETTINGS, all of them are already in its inbox.
    write_frame(&mut peer, SETTINGS, 0, 0, &[0, 3, 0, 0, 0, 0]).unwrap();
    assert_eq!(receive(&mut peer), (SETTINGS, ACK, 0, vec![]));
    let mut replies = Vec::new();
    for (i, dest) in [Image; 20].into_iter().chain([Font, Script, Style, Document]).enumerate() {
        let request = RawHttpRequest {
            url: Url::parse(&format!("https://example.test/{i}")).unwrap(), method: "GET".into(),
            headers: vec![("Priority".into(), dest.priority(WireProfile::SafariMacOs).into())], body: vec![],
        };
        let (reply, result) = channel();
        client.session.events.send(Event::Request(Request {
            request, reply: reply.into(), limits: NetLimits::default(), deadline: None,
            cancel: None, marks: Default::default(),
        })).unwrap();
        replies.push(result);
    }
    let start = Instant::now();
    write_frame(&mut peer, SETTINGS, 0, 0, &[0, 3, 0, 0, 0, 1]).unwrap();
    assert_eq!(receive(&mut peer), (SETTINGS, ACK, 0, vec![]));
    let mut decoder = Decoder::default();
    let mut order = Vec::new();
    for _ in &replies {
        let (kind, _, id, block) = receive(&mut peer);
        assert_eq!(kind, HEADERS);
        let fields = decoder.decode(&block, 1024, 5).unwrap();
        let path = fields.iter().find(|(k, _)| k == b":path").unwrap();
        let n: usize = std::str::from_utf8(&path.1[1..]).unwrap().parse().unwrap();
        if n == 22 { eprintln!("First stylesheet with one HTTP/2 stream {:?}", start.elapsed()); }
        if n < 20 { std::thread::park_timeout(Duration::from_millis(6)); }
        order.push(n);
        write_frame(&mut peer, HEADERS, END_STREAM | END_HEADERS, id, &[0x88]).unwrap();
    }
    for reply in replies { assert_eq!(reply.recv_timeout(Duration::from_secs(1)).unwrap().unwrap().status, 200); }
    assert_eq!(order, [22, 23, 21, 20].into_iter().chain(0..20).collect::<Vec<_>>());
}

#[test]
fn the_header_timeout_applies_through_early_hints_and_continuations() {
    use crate::h2::{mark, Awaited, Waiting};
    use std::time::{Duration, Instant};
    let sent = Instant::now() - Duration::from_secs(1);
    let mut tracked = [Awaited {
        id: 1, sent, head: None, moved: sent, header_timeout: Duration::from_secs(2),
        idle_timeout: Duration::from_secs(60), waiting: Waiting::Head, marks: Default::default(),
    }];
    let deadline = tracked[0].deadline();
    mark(&mut tracked, HEADERS, END_HEADERS, 1, 14);
    mark(&mut tracked, HEADERS, 0, 1, 10);
    mark(&mut tracked, CONTINUATION, 0, 1, 9);
    assert_eq!(tracked[0].deadline(), deadline, "informational heads and partial blocks do not extend the budget");
    let mut p = Protocol::new();
    let result = open(&mut p, &[], NetLimits::default());
    let mut out = Vec::new();
    p.frame(&mut out, SETTINGS, 0, 0, &[]).unwrap();
    p.frame(&mut out, HEADERS, END_HEADERS, 1, b"\x08\x03103").unwrap();
    assert!(matches!(p.waiting_for(1), Some(Waiting::Head)));
    p.frame(&mut out, HEADERS, 0, 1, b"\x88").unwrap();
    assert!(matches!(p.waiting_for(1), Some(Waiting::Head)));
    p.frame(&mut out, CONTINUATION, END_HEADERS, 1, b"").unwrap();
    assert!(matches!(p.waiting_for(1), Some(Waiting::Body)));
    p.frame(&mut out, DATA, END_STREAM, 1, b"done").unwrap();
    assert!(p.waiting_for(1).is_none());
    assert_eq!(result.try_recv().unwrap().unwrap().body, b"done");
}

#[test]
fn a_preflight_is_decided_by_its_response_head() {
    let mut p = Protocol::new();
    let (reply, result) = channel();
    let req = RawHttpRequest {
        url: Url::parse("https://example.test/a").unwrap(),
        method: "OPTIONS".into(),
        headers: vec![("Access-Control-Request-Method".into(), "PUT".into())],
        body: vec![],
    };
    p.open(&mut Vec::new(), req, NetLimits::default(), reply).unwrap();
    p.frame(&mut Vec::new(), SETTINGS, 0, 0, &[]).unwrap();
    let mut output = Vec::new();
    p.frame(&mut output, HEADERS, END_HEADERS, 1, &[0x88]).unwrap();
    assert_eq!(result.try_recv().unwrap().unwrap().status, 200);
    assert_eq!(output, [0, 0, 4, RST_STREAM, 0, 0, 0, 0, 1, 0, 0, 0, CANCEL as u8]);
    // What the peer had already sent of the body is dropped.
    p.frame(&mut output, DATA, 0, 1, b"late").unwrap();
}

#[test]
fn settings_and_stream_windows_resume_the_right_upload() {
    let mut p = Protocol::new();
    let mut output = Vec::new();
    p.frame(
        &mut output,
        SETTINGS,
        0,
        0,
        &[0, 4, 0, 0, 0, 2, 0, 3, 0, 0, 0, 2],
    )
    .unwrap();
    let first = open(&mut p, b"abc", NetLimits::default());
    let second = open(&mut p, b"def", NetLimits::default());
    assert!(!p.can_open(), "peer allows two simultaneous streams");
    output.clear();
    assert!(p.write_data(&mut output).unwrap());
    assert!(p.write_data(&mut output).unwrap());
    assert_eq!(
        &output,
        &[0, 0, 2, DATA, 0, 0, 0, 0, 1, b'a', b'b', 0, 0, 2, DATA, 0, 0, 0, 0, 3, b'd', b'e']
    );
    assert!(
        !p.write_data(&mut output).unwrap(),
        "both stream windows exhausted"
    );
    // Reduce initial credit by two while the streams have zero credit left.
    p.frame(&mut output, SETTINGS, 0, 0, &[0, 4, 0, 0, 0, 0])
        .unwrap();
    p.frame(&mut output, WINDOW_UPDATE, 0, 3, &2u32.to_be_bytes())
        .unwrap();
    assert!(
        !p.write_data(&mut output).unwrap(),
        "negative window was not discarded"
    );
    p.frame(&mut output, WINDOW_UPDATE, 0, 3, &1u32.to_be_bytes())
        .unwrap();
    output.clear();
    assert!(p.write_data(&mut output).unwrap());
    assert_eq!(output, [0, 0, 1, DATA, END_STREAM, 0, 0, 0, 3, b'f']);
    // A malformed frame affects only its stream.
    p.frame(&mut output, WINDOW_UPDATE, 0, 1, &[0; 4]).unwrap();
    assert!(matches!(first.try_recv(), Ok(Err(Failure::Error(_)))));
    p.frame(&mut output, HEADERS, END_STREAM | END_HEADERS, 3, &[0x88])
        .unwrap();
    assert_eq!(second.try_recv().unwrap().unwrap().status, 200);
    assert!(p.can_open());
}

#[test]
fn oversized_stream_keeps_decoder_table_for_other_streams_and_trailers() {
    let mut p = Protocol::new();
    let mut output = vec![];
    p.frame(&mut output, SETTINGS, 0, 0, &[]).unwrap();
    let first = open(
        &mut p,
        &[],
        NetLimits {
            max_headers: 1,
            ..NetLimits::default()
        },
    );
    let second = open(&mut p, &[], NetLimits::default());
    // :status 200, literal incrementally indexed x-note: yes.
    p.frame(
        &mut output,
        HEADERS,
        END_HEADERS,
        1,
        b"\x88\x40\x06x-note\x03yes",
    )
    .unwrap();
    assert!(matches!(
        first.try_recv(),
        Ok(Err(Failure::Error(NetError::HeadersTooLarge)))
    ));
    // The later stream uses index 62 inserted by the rejected response.
    p.frame(&mut output, HEADERS, END_HEADERS, 3, &[0x88, 0xbe])
        .unwrap();
    p.frame(&mut output, DATA, PADDED, 3, &[1, b'x', 0])
        .unwrap();
    p.frame(&mut output, HEADERS, END_HEADERS | END_STREAM, 3, &[0xbe])
        .unwrap();
    let response = second.try_recv().unwrap().unwrap();
    assert_eq!(response.headers, [("x-note".into(), "yes".into())]);
    assert_eq!(response.body, b"x", "DATA padding is not response content");
}

#[test]
fn protocol_errors_end_connection_and_message_errors_reset_stream() {
    let mut p = Protocol::new();
    let mut output = vec![];
    p.frame(&mut output, SETTINGS, 0, 0, &[]).unwrap();
    let first = open(&mut p, &[], NetLimits::default());
    let second = open(&mut p, &[], NetLimits::default());
    // The second pseudo-header appears after a regular response field.
    p.frame(
        &mut output,
        HEADERS,
        END_HEADERS,
        1,
        b"\x88\x0f\x0d\x011\x88",
    )
    .unwrap();
    assert!(matches!(
        first.try_recv(),
        Ok(Err(Failure::Error(NetError::InvalidHttp(_))))
    ));
    output.clear();
    p.frame(&mut output, HEADERS, END_STREAM, 3, &[0x88])
        .unwrap();
    assert!(p.frame(&mut output, PING, 0, 0, &[0; 8]).is_err());
    assert_eq!(
        output[3], GOAWAY,
        "interleaved header block is a connection error"
    );
    assert!(matches!(second.try_recv(), Ok(Err(Failure::Error(_)))));
}

#[test]
fn headers_priority_self_dependency_is_protocol_error() {
    let mut p = Protocol::new();
    let mut output = vec![];
    p.frame(&mut output, SETTINGS, 0, 0, &[]).unwrap();
    let first = open(&mut p, &[], NetLimits::default());
    output.clear();
    // PRIORITY_FLAG payload: 4-byte stream dependency (stream 1 -> self!) + 1-byte weight + `:status 200` (0x88).
    let payload = [0, 0, 0, 1, 16, 0x88];
    assert!(p
        .frame(&mut output, HEADERS, PRIORITY_FLAG | END_HEADERS | END_STREAM, 1, &payload)
        .is_err());
    assert_eq!(output[3], GOAWAY, "HEADERS self-dependency must emit GOAWAY");
    assert!(matches!(first.try_recv(), Ok(Err(Failure::Error(_)))));
}

#[test]
fn header_limit_byte_overflow_resets_stream_without_underflow() {
    let mut p = Protocol::new();
    let mut output = vec![];
    p.frame(&mut output, SETTINGS, 0, 0, &[]).unwrap();
    let first = open(
        &mut p,
        &[],
        NetLimits {
            max_head_bytes: 12,
            ..NetLimits::default()
        },
    );
    // `:status 200` (10 bytes) + literal `x-long: 12345` (> 12 bytes total).
    p.frame(
        &mut output,
        HEADERS,
        END_HEADERS,
        1,
        b"\x88\x00\x06x-long\x0512345",
    )
    .unwrap();
    assert!(matches!(
        first.try_recv(),
        Ok(Err(Failure::Error(NetError::HeadersTooLarge)))
    ));
}

fn response_case(
    p: &mut Protocol, status: &str, length: Option<&str>, data: Option<&[u8]>,
    final_status: Option<&str>, trailer: bool,
) -> Result<RawHttpResponse, Failure> {
    let id = p.next_id;
    let reply = open(p, &[], NetLimits::default());
    let mut out = Vec::new();
    let mut encoder = Encoder::default();
    let mut fields = vec![(b":status".to_vec(), status.as_bytes().to_vec())];
    if let Some(n) = length {
        fields.push((b"content-length".to_vec(), n.as_bytes().to_vec()));
    }
    let end = if data.is_none() && final_status.is_none() && !trailer { END_STREAM } else { 0 };
    p.frame(&mut out, HEADERS, END_HEADERS | end, id, &encoder.encode(&fields)).unwrap();
    if let Some(status) = final_status {
        let block = encoder.encode(&[(b":status".to_vec(), status.as_bytes().to_vec())]);
        p.frame(&mut out, HEADERS, END_HEADERS, id, &block).unwrap();
    }
    if let Some(body) = data {
        p.frame(&mut out, DATA, if trailer { 0 } else { END_STREAM }, id, body).unwrap();
    }
    if trailer {
        let block = encoder.encode(&[(b"content-length".to_vec(), b"0".to_vec())]);
        p.frame(&mut out, HEADERS, END_HEADERS | END_STREAM, id, &block).unwrap();
    }
    reply.try_recv().unwrap()
}

#[test]
fn h2_204_with_zero_content_length_succeeds_and_nonzero_or_data_fails() {
    let mut p = Protocol::new();
    p.frame(&mut Vec::new(), SETTINGS, 0, 0, &[]).unwrap();
    for (length, data, reason) in [
        ("5", None, "204 with nonempty content"),
        ("0", Some(b"x".as_slice()), "DATA exceeds content-length"),
    ] {
        let result = response_case(&mut p, "204", Some(length), data, None, false);
        assert!(matches!(result, Err(Failure::Error(NetError::InvalidHttp(s))) if s == reason), "{result:?}");
    }
    for (length, data) in [("0", None), ("0, 0", Some(b"".as_slice()))] {
        let r = response_case(&mut p, "204", Some(length), data, None, false).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (204, b"".as_slice()));
    }
}

#[test]
fn h2_205_304_1xx_and_trailers_content_length_rules() {
    let mut p = Protocol::new();
    p.frame(&mut Vec::new(), SETTINGS, 0, 0, &[]).unwrap();
    for (status, length, data, trailer, reason) in [
        ("205", Some("3"), None, false, "205 with nonempty content"),
        ("205", None, Some(b"a".as_slice()), false, "DATA exceeds content-length"),
        ("304", Some("1234"), Some(b"a".as_slice()), false, "DATA exceeds content-length"),
        ("100", Some("5"), None, false, "unexpected content-length"),
        ("200", None, Some(b"ok".as_slice()), true, "unexpected content-length"),
        ("103", Some("0"), Some(b"".as_slice()), false, "DATA before final response"),
    ] {
        let result = response_case(&mut p, status, length, data, None, trailer);
        assert!(matches!(result, Err(Failure::Error(NetError::InvalidHttp(s))) if s == reason), "{result:?}");
    }
    for (status, length) in [("205", "0"), ("304", "1234")] {
        let r = response_case(&mut p, status, Some(length), None, None, false).unwrap();
        assert_eq!(r.status.to_string(), status);
        assert!(r.body.is_empty());
    }
    let r = response_case(&mut p, "103", Some("0"), Some(b"ok"), Some("200"), false).unwrap();
    assert_eq!((r.status, r.body.as_slice()), (200, b"ok".as_slice()));
}

#[test]
fn extended_connect_requires_a_valid_monotonic_peer_setting() {
    let enable = [0, 8, 0, 0, 0, 1];
    let disable = [0, 8, 0, 0, 0, 0];
    let mut p = Protocol::new();
    let mut out = vec![];
    p.frame(&mut out, SETTINGS, 0, 0, &disable).unwrap();
    assert!(!p.enable_connect_protocol);
    p.frame(&mut out, SETTINGS, 0, 0, &enable).unwrap();
    p.frame(&mut out, SETTINGS, 0, 0, &[]).unwrap();
    assert!(p.enable_connect_protocol);
    assert!(p.frame(&mut out, SETTINGS, 0, 0, &disable).is_err());
    assert_eq!(&out[out.len() - 4..], &PROTOCOL_ERROR.to_be_bytes());
    assert!(Protocol::new().frame(&mut out, SETTINGS, 0, 0, &[0, 8, 0, 0, 0, 2]).is_err());
}

#[test]
fn extended_connect_uses_http_scheme_and_leaves_both_halves_open() {
    for (scheme, expected, profile) in [
        ("wss", "https", H2Profile::Chromium), ("ws", "http", H2Profile::Safari),
    ] {
        let request = RawHttpRequest {
            url: Url::parse(&format!("{scheme}://example.test:8443/chat?x=1")).unwrap(),
            method: "CONNECT".into(),
            headers: vec![("sec-websocket-version".into(), "13".into())],
            body: vec![],
        };
        let mut p = Protocol::with_profile(profile);
        let mut out = vec![];
        let limits = NetLimits::default();
        assert!(request_fields(&request, &limits, usize::MAX, profile).is_err(), "Fetch cannot tunnel");
        assert!(p.open_websocket(&mut out, request.clone(), limits.clone()).is_err());
        assert!(out.is_empty());
        p.frame(&mut out, SETTINGS, 0, 0, &[0, 8, 0, 0, 0, 1]).unwrap();
        out.clear();
        let id = p.open_websocket(&mut out, request, limits).unwrap();
        assert_eq!(out[3], HEADERS);
        assert_eq!(out[4] & (END_HEADERS | END_STREAM), END_HEADERS);
        let start = if out[4] & PRIORITY_FLAG == 0 { 9 } else { 14 };
        let fields = Decoder::default().decode(&out[start..], 1024, 6).unwrap();
        assert_eq!(fields.len(), 6);
        for (k, v) in [
            (":method", "CONNECT"), (":protocol", "websocket"), (":scheme", expected),
            (":authority", "example.test:8443"), (":path", "/chat?x=1"), ("sec-websocket-version", "13"),
        ] {
            assert!(fields.contains(&(k.as_bytes().to_vec(), v.as_bytes().to_vec())), "{k} {v}");
        }
        p.frame(&mut out, HEADERS, END_HEADERS, id, &[0x88]).unwrap();
        p.frame(&mut out, DATA, END_STREAM, id, &[0x88, 0]).unwrap();
        assert!(p.streams[&id].remote_end);
        assert_eq!(p.streams[&id].response.as_ref().unwrap().body, [0x88, 0]);
        p.frame(&mut out, DATA, 0, id, &[1]).unwrap();
        assert!(!p.active());
    }
}
