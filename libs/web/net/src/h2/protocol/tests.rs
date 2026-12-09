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
