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
