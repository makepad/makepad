//! Codec tests: every message round-trips, framing survives any split, and
//! malformed input is an error, never a panic or an unbounded allocation.

use super::*;
use alloc::string::ToString;
use alloc::vec;

/// One of every message variant, with empty and non-empty fields.
fn every_message() -> Vec<Message> {
    vec![
        Message::ControlPing { seq: 7 },
        Message::ControlPong { seq: u64::MAX, uptime_ms: 123_456 },
        Message::SpawnAgent {
            bin: "codex".to_string(),
            args: vec!["exec".to_string(), "--flag".to_string(), String::new()],
            env: vec![
                ("HTTP_PROXY".to_string(), "http://127.0.0.1:8080".to_string()),
                ("EMPTY".to_string(), String::new()),
            ],
            cwd: "/workspace".to_string(),
            cols: 120,
            rows: 40,
        },
        Message::SpawnAgent {
            bin: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: String::new(),
            cols: 0,
            rows: 0,
        },
        Message::PtyIn { data: b"ls -la\r".to_vec() },
        Message::PtyOut { data: vec![0, 27, b'[', b'1', b'm', 255] },
        Message::PtyOut { data: Vec::new() },
        Message::Resize { cols: 80, rows: 24 },
        Message::Signal { signum: SIGINT },
        Message::Signal { signum: SIGKILL },
        Message::ExitStatus { code: 0, signal: 0 },
        Message::ExitStatus { code: -1, signal: SIGTERM },
        Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 },
        Message::ProxyConnectAck { ok: true, reason: String::new() },
        Message::ProxyConnectAck { ok: false, reason: "host not on the allow-list".to_string() },
        Message::ProxyData { data: (0..=255u8).collect() },
        Message::ProxyClose,
        Message::SurfaceFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: SURFACE_FORMAT_XRGB8888,
            pixels: (0..16u8).collect(),
        },
    ]
}

fn decode_all(decoder: &mut FrameDecoder) -> Vec<Frame> {
    let mut frames = Vec::new();
    while let Some(frame) = decoder.next_frame().expect("valid stream") {
        frames.push(frame);
    }
    frames
}

#[test]
fn round_trip_every_message_variant() {
    for (index, message) in every_message().into_iter().enumerate() {
        let stream_id = 0x1000 + index as u32;
        let bytes = encode_frame(stream_id, &message).expect("encodes");
        assert_eq!(&bytes[..4], b"MAVM", "magic of {message:?}");
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), VERSION);
        assert_eq!(
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize,
            bytes.len() - HEADER_LEN,
            "payload length of {message:?}"
        );
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        let frame = decoder.next_frame().expect("decodes").expect("one frame");
        assert_eq!(frame, Frame { stream_id, message });
        assert_eq!(decoder.next_frame(), Ok(None));
        assert_eq!(decoder.pending(), 0);
    }
}

#[test]
fn partial_one_byte_chunked_decode() {
    let messages = every_message();
    let mut wire = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        encode_frame_into(&mut wire, index as u32, message).expect("encodes");
    }
    let mut decoder = FrameDecoder::new();
    let mut frames = Vec::new();
    for byte in &wire {
        decoder.push(core::slice::from_ref(byte));
        frames.extend(decode_all(&mut decoder));
    }
    assert_eq!(frames.len(), messages.len());
    for (index, (frame, message)) in frames.iter().zip(&messages).enumerate() {
        assert_eq!(frame.stream_id, index as u32);
        assert_eq!(&frame.message, message);
    }
    assert_eq!(decoder.pending(), 0);
}

#[test]
fn coalesced_multi_frame_decode() {
    let messages = every_message();
    let mut wire = Vec::new();
    for message in &messages {
        encode_frame_into(&mut wire, 9, message).expect("encodes");
    }
    // Everything in one push, then again split at an odd place inside a
    // header, so one push ends mid-frame and the next finishes it.
    let mut decoder = FrameDecoder::new();
    decoder.push(&wire);
    let frames = decode_all(&mut decoder);
    assert_eq!(frames.iter().map(|f| f.message.clone()).collect::<Vec<_>>(), messages);

    let split = wire.len() / 2 + 3;
    let mut decoder = FrameDecoder::new();
    decoder.push(&wire[..split]);
    let mut frames = decode_all(&mut decoder);
    assert!(frames.len() < messages.len());
    decoder.push(&wire[split..]);
    frames.extend(decode_all(&mut decoder));
    assert_eq!(frames.iter().map(|f| f.message.clone()).collect::<Vec<_>>(), messages);
}

#[test]
fn oversized_payload_rejection() {
    // Decoder: the header alone is enough to refuse, no payload buffered.
    let mut header = Vec::new();
    header.extend_from_slice(&MAGIC);
    header.extend_from_slice(&VERSION.to_le_bytes());
    header.extend_from_slice(&msg_type::PTY_OUT.to_le_bytes());
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&((MAX_PAYLOAD as u32) + 1).to_le_bytes());
    let mut decoder = FrameDecoder::new();
    decoder.push(&header);
    assert_eq!(decoder.next_frame(), Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 1)));
    // The stream is out of sync from here: later bytes change nothing.
    decoder.push(&encode_frame(0, &Message::ProxyClose).unwrap());
    assert_eq!(decoder.next_frame(), Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 1)));
    assert_eq!(decoder.pending(), 0);

    // Exactly the limit is a valid length.
    let mut header_at_limit = header.clone();
    header_at_limit[12..16].copy_from_slice(&(MAX_PAYLOAD as u32).to_le_bytes());
    let mut decoder = FrameDecoder::new();
    decoder.push(&header_at_limit);
    assert_eq!(decoder.next_frame(), Ok(None));

    // Encoder: refuses, and leaves the output as it was.
    let too_big = Message::PtyOut { data: vec![0u8; MAX_PAYLOAD] };
    let mut out = vec![1, 2, 3];
    assert_eq!(
        encode_frame_into(&mut out, 1, &too_big),
        Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 4))
    );
    assert_eq!(out, vec![1, 2, 3]);
}

#[test]
fn bad_magic_and_version_rejection() {
    let good = encode_frame(3, &Message::ControlPing { seq: 1 }).unwrap();

    let mut bad_magic = good.clone();
    bad_magic[0] = b'X';
    let mut decoder = FrameDecoder::new();
    decoder.push(&bad_magic);
    assert_eq!(decoder.next_frame(), Err(ProtoError::BadMagic(*b"XAVM")));
    assert_eq!(decoder.next_frame(), Err(ProtoError::BadMagic(*b"XAVM")));

    let mut bad_version = good.clone();
    bad_version[4..6].copy_from_slice(&2u16.to_le_bytes());
    let mut decoder = FrameDecoder::new();
    decoder.push(&bad_version);
    assert_eq!(decoder.next_frame(), Err(ProtoError::BadVersion(2)));

    // Plain text on the wire (an HTTP client on the wrong port).
    let mut decoder = FrameDecoder::new();
    decoder.push(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(decoder.next_frame(), Err(ProtoError::BadMagic(*b"GET ")));
}

#[test]
fn malformed_payload_rejection() {
    fn frame_with(msg_type: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&msg_type.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }
    fn decode(bytes: &[u8]) -> Result<Option<Frame>, ProtoError> {
        let mut decoder = FrameDecoder::new();
        decoder.push(bytes);
        decoder.next_frame()
    }

    assert_eq!(decode(&frame_with(999, &[])), Err(ProtoError::UnknownType(999)));
    // A ping needs 8 bytes.
    assert_eq!(decode(&frame_with(msg_type::CONTROL_PING, &[1, 2, 3])), Err(ProtoError::Truncated));
    // A ping followed by junk.
    assert_eq!(
        decode(&frame_with(msg_type::CONTROL_PING, &[0; 9])),
        Err(ProtoError::TrailingBytes(1))
    );
    // A byte run that claims more than the payload holds.
    let mut lying = Vec::new();
    lying.extend_from_slice(&1000u32.to_le_bytes());
    lying.extend_from_slice(b"abc");
    assert_eq!(decode(&frame_with(msg_type::PTY_OUT, &lying)), Err(ProtoError::Truncated));
    // An argument count far above what the payload could hold: refused
    // without allocating for it.
    let mut spawn = Vec::new();
    spawn.extend_from_slice(&0u32.to_le_bytes());
    spawn.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode(&frame_with(msg_type::SPAWN_AGENT, &spawn)), Err(ProtoError::Truncated));
    // A host name that is not UTF-8.
    let mut connect = Vec::new();
    connect.extend_from_slice(&2u32.to_le_bytes());
    connect.extend_from_slice(&[0xff, 0xfe]);
    connect.extend_from_slice(&443u16.to_le_bytes());
    assert_eq!(decode(&frame_with(msg_type::PROXY_CONNECT, &connect)), Err(ProtoError::BadUtf8));
    // A boolean that is neither 0 nor 1.
    let mut ack = vec![2u8];
    ack.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(decode(&frame_with(msg_type::PROXY_CONNECT_ACK, &ack)), Err(ProtoError::BadBool(2)));
}

#[test]
fn surface_geometry_is_checked() {
    let xrgb = SURFACE_FORMAT_XRGB8888;
    assert_eq!(check_surface(2, 2, 8, xrgb, 16), Ok(()));
    // A padded stride: the last row may stop at its last pixel.
    assert_eq!(check_surface(2, 2, 12, SURFACE_FORMAT_RGBA8888, 20), Ok(()));
    assert!(check_surface(2, 2, 12, xrgb, 19).is_err(), "one byte short");
    assert!(check_surface(2, 2, 7, xrgb, 16).is_err(), "stride below a row");
    assert!(check_surface(0, 2, 8, xrgb, 16).is_err(), "no width");
    assert!(check_surface(2, 2, 8, 7, 16).is_err(), "unknown format");
    assert!(check_surface(MAX_SURFACE_DIM + 1, 1, u32::MAX, xrgb, usize::MAX).is_err());
    // Numbers whose product overflows 32 bits are still judged right.
    assert!(check_surface(MAX_SURFACE_DIM, MAX_SURFACE_DIM, u32::MAX, xrgb, 1 << 20).is_err());
}

#[cfg(feature = "std")]
#[test]
fn io_helpers_read_frames_and_report_a_cut_stream() {
    let mut wire = Vec::new();
    io::write_frame(&mut wire, 1, &Message::Resize { cols: 100, rows: 30 }).unwrap();
    io::write_frame(&mut wire, 1, &Message::PtyIn { data: b"x".to_vec() }).unwrap();

    let mut decoder = FrameDecoder::new();
    let mut reader = std::io::Cursor::new(wire.clone());
    let first = io::read_frame(&mut reader, &mut decoder).unwrap().unwrap();
    assert_eq!(first.message, Message::Resize { cols: 100, rows: 30 });
    let second = io::read_frame(&mut reader, &mut decoder).unwrap().unwrap();
    assert_eq!(second.message, Message::PtyIn { data: b"x".to_vec() });
    assert!(io::read_frame(&mut reader, &mut decoder).unwrap().is_none(), "clean end");

    let mut decoder = FrameDecoder::new();
    let mut cut = std::io::Cursor::new(wire[..wire.len() - 1].to_vec());
    io::read_frame(&mut cut, &mut decoder).unwrap().unwrap();
    let err = io::read_frame(&mut cut, &mut decoder).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

/// One of every message type `14..=23`, with empty and non-empty fields.
fn every_s7_message() -> Vec<Message> {
    let mut entropy = [0u8; 64];
    for (i, b) in entropy.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(37) ^ 0xa5;
    }
    vec![
        Message::TemplateReady,
        Message::ResumeSeed { entropy, epoch_ns: 1_765_000_000_123_456_789, generation: 7 },
        Message::ResumeSeed { entropy: [0; 64], epoch_ns: 0, generation: u64::MAX },
        Message::ResumeAck { generation: 7, clock_ok: true, rng_ok: true },
        Message::ResumeAck { generation: 0, clock_ok: false, rng_ok: false },
        Message::ClockSync { epoch_ns: u64::MAX },
        Message::MountWorkspace { tag: "workspace".to_string(), target: "/workspace".to_string(), read_only: true },
        Message::MountWorkspace { tag: String::new(), target: String::new(), read_only: false },
        Message::MountAck { ok: true, reason: String::new() },
        Message::MountAck { ok: false, reason: "session not resumed".to_string() },
        Message::AccelOpen(AccelOpen {
            tool: 1,
            cwd_ino: 42,
            args: vec!["-n".to_string(), "fn main".to_string(), "src".to_string(), String::new()],
            targets: vec![
                AccelTarget { ino: 9, display: "src".to_string() },
                AccelTarget { ino: u64::MAX, display: "ünïcode/путь".to_string() },
            ],
            stdin_is_tty: true,
            stdout_is_tty: false,
            stdin_is_pipe_or_file: true,
            locale: "C.UTF-8".to_string(),
            has_external_ignore_cfg: false,
            initial_credit: 64 * 1024,
        }),
        Message::AccelOpen(AccelOpen {
            tool: 3,
            cwd_ino: 0,
            args: Vec::new(),
            targets: Vec::new(),
            stdin_is_tty: false,
            stdout_is_tty: true,
            stdin_is_pipe_or_file: false,
            locale: String::new(),
            has_external_ignore_cfg: true,
            initial_credit: 0,
        }),
        Message::AccelCredit { bytes: 4096 },
        Message::AccelCancel,
        Message::AccelEvent(AccelEventKind::Stdout(b"src/main.rs:1:fn main() {}\n".to_vec())),
        Message::AccelEvent(AccelEventKind::Stdout(Vec::new())),
        Message::AccelEvent(AccelEventKind::Stderr(b"rg: nope: No such file\n".to_vec())),
        Message::AccelEvent(AccelEventKind::Done(0)),
        Message::AccelEvent(AccelEventKind::Done(-2)),
        Message::AccelEvent(AccelEventKind::Fallback),
    ]
}

#[test]
fn clone_gpu_messages_round_trip_with_their_wire_numbers() {
    for (number, message) in [33u16, 34, 34, 35].into_iter().zip([
        Message::ProbeGpu,
        Message::GpuAck { ok: true, reason: String::new() },
        Message::GpuAck { ok: false, reason: "missing render node".into() },
        Message::ProbePciGpu { vendor: 0x1234, device: 0xabcd },
    ]) {
        let wire = encode_frame(STREAM_CONTROL, &message).unwrap();
        assert_eq!(&wire[6..8], &number.to_le_bytes());
        let mut decoder = FrameDecoder::new();
        decoder.push(&wire);
        assert_eq!(decoder.next_frame().unwrap(), Some(Frame { stream_id: STREAM_CONTROL, message }));
        assert_eq!(decoder.pending(), 0);
    }
}

#[test]
fn s7_messages_round_trip_with_their_wire_numbers() {
    let mut seen = Vec::new();
    for message in every_s7_message() {
        let bytes = encode_frame(STREAM_ACCEL_BASE + 3, &message).expect("encodes");
        let msg_type = u16::from_le_bytes([bytes[6], bytes[7]]);
        assert!((14..=23).contains(&msg_type), "{message:?} has type {msg_type}");
        assert_eq!(msg_type, message.msg_type());
        seen.push(msg_type);
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        let frame = decoder.next_frame().expect("decodes").expect("one frame");
        assert_eq!(frame, Frame { stream_id: STREAM_ACCEL_BASE + 3, message });
        assert_eq!(decoder.pending(), 0);
    }
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen, (14..=23).collect::<Vec<u16>>(), "every type 14..=23 is covered");
    // Wire numbers are part of the protocol: pinned, not just distinct.
    assert_eq!(Message::TemplateReady.msg_type(), 14);
    assert_eq!(Message::AccelEvent(AccelEventKind::Fallback).msg_type(), 23);
    // Accel streams sit above every proxied stream id.
    assert!(STREAM_ACCEL_BASE > STREAM_PROXY_BASE);
    // The S7 messages take part in byte-at-a-time decoding like the rest.
    let mut wire = Vec::new();
    for message in every_s7_message().iter().chain(every_message().iter()) {
        encode_frame_into(&mut wire, 5, message).unwrap();
    }
    let mut decoder = FrameDecoder::new();
    let mut count = 0;
    for byte in &wire {
        decoder.push(core::slice::from_ref(byte));
        count += decode_all(&mut decoder).len();
    }
    assert_eq!(count, every_s7_message().len() + every_message().len());
}

#[test]
fn s7_malformed_payloads_are_refused() {
    fn decode(msg_type: u16, payload: &[u8]) -> Result<Message, ProtoError> {
        Message::decode_payload(msg_type, payload)
    }
    fn payload(message: &Message) -> Vec<u8> {
        let mut out = Vec::new();
        message.encode_payload(&mut out);
        out
    }
    // Every S7 message cut anywhere short of its end is truncated, and one
    // trailing byte is refused.
    for message in every_s7_message() {
        let full = payload(&message);
        for cut in 0..full.len() {
            assert!(
                decode(message.msg_type(), &full[..cut]).is_err(),
                "{message:?} cut at {cut} of {}",
                full.len()
            );
        }
        let mut long = full.clone();
        long.push(0);
        assert_eq!(decode(message.msg_type(), &long), Err(ProtoError::TrailingBytes(1)), "{message:?}");
    }
    // Empty-bodied messages take no payload at all.
    assert_eq!(decode(msg_type::TEMPLATE_READY, &[0]), Err(ProtoError::TrailingBytes(1)));
    assert_eq!(decode(msg_type::ACCEL_CANCEL, &[]), Ok(Message::AccelCancel));
    // A ResumeSeed is 64 + 8 + 8 bytes exactly.
    assert_eq!(decode(msg_type::RESUME_SEED, &[0; 79]), Err(ProtoError::Truncated));
    // Booleans are 0 or 1.
    let mut ack = payload(&Message::ResumeAck { generation: 1, clock_ok: true, rng_ok: true });
    ack[9] = 2;
    assert_eq!(decode(msg_type::RESUME_ACK, &ack), Err(ProtoError::BadBool(2)));
    let mut mount = payload(&Message::MountWorkspace { tag: "t".to_string(), target: "/w".to_string(), read_only: false });
    *mount.last_mut().unwrap() = 7;
    assert_eq!(decode(msg_type::MOUNT_WORKSPACE, &mount), Err(ProtoError::BadBool(7)));
    // A mount target that is not UTF-8.
    let mut bad_target = Vec::new();
    put_str(&mut bad_target, "workspace");
    put_bytes(&mut bad_target, &[0xc3, 0x28]);
    bad_target.push(0);
    assert_eq!(decode(msg_type::MOUNT_WORKSPACE, &bad_target), Err(ProtoError::BadUtf8));
    // Accel event subtags beyond 3.
    assert_eq!(decode(msg_type::ACCEL_EVENT, &[4]), Err(ProtoError::BadSubtag(4)));
    assert_eq!(decode(msg_type::ACCEL_EVENT, &[0xff, 0, 0, 0, 0]), Err(ProtoError::BadSubtag(0xff)));
    assert_eq!(decode(msg_type::ACCEL_EVENT, &[]), Err(ProtoError::Truncated));
    // AccelOpen counts the payload cannot hold are refused before any
    // allocation: arguments, then targets (12 bytes each at least).
    let mut open = vec![1u8];
    open.extend_from_slice(&5u64.to_le_bytes());
    open.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode(msg_type::ACCEL_OPEN, &open), Err(ProtoError::Truncated));
    let mut open = vec![1u8];
    open.extend_from_slice(&5u64.to_le_bytes());
    open.extend_from_slice(&0u32.to_le_bytes());
    open.extend_from_slice(&2u32.to_le_bytes());
    open.extend_from_slice(&[0; 20]);
    assert_eq!(decode(msg_type::ACCEL_OPEN, &open), Err(ProtoError::Truncated));
    // A target display that is not UTF-8.
    let mut open = vec![3u8];
    open.extend_from_slice(&5u64.to_le_bytes());
    open.extend_from_slice(&0u32.to_le_bytes());
    open.extend_from_slice(&1u32.to_le_bytes());
    open.extend_from_slice(&9u64.to_le_bytes());
    put_bytes(&mut open, &[0xff]);
    open.extend_from_slice(&[0, 0, 0]);
    put_str(&mut open, "C");
    open.push(0);
    open.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(decode(msg_type::ACCEL_OPEN, &open), Err(ProtoError::BadUtf8));
    // The decoder turns any of these into a failed stream, never a panic.
    let mut frame = Vec::new();
    frame.extend_from_slice(&MAGIC);
    frame.extend_from_slice(&VERSION.to_le_bytes());
    frame.extend_from_slice(&msg_type::ACCEL_EVENT.to_le_bytes());
    frame.extend_from_slice(&STREAM_ACCEL_BASE.to_le_bytes());
    frame.extend_from_slice(&1u32.to_le_bytes());
    frame.push(9);
    let mut decoder = FrameDecoder::new();
    decoder.push(&frame);
    assert_eq!(decoder.next_frame(), Err(ProtoError::BadSubtag(9)));
    assert_eq!(decode(33, &[]), Ok(Message::ProbeGpu));
    assert!(decode(33, &[1]).is_err());
    assert!(decode(34, &[2, 0, 0, 0, 0]).is_err());
    assert_eq!(decode(35, &[0x34, 0x12, 0xcd, 0xab]), Ok(Message::ProbePciGpu { vendor: 0x1234, device: 0xabcd }));
    assert_eq!(decode(35, &[0; 3]), Err(ProtoError::Truncated));
    assert_eq!(decode(35, &[0; 5]), Err(ProtoError::TrailingBytes(1)));
    assert_eq!(decode(36, &[]), Err(ProtoError::UnknownType(36)));
    // The public entry point refuses a payload above MAX_PAYLOAD itself.
    let huge = vec![0u8; MAX_PAYLOAD + 1];
    assert_eq!(decode(msg_type::PTY_IN, &huge), Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 1)));
    // AccelOpen within the payload limit but above the engine's ingress
    // limits: argument count, target count, total text bytes.
    let open = |args: Vec<String>, targets: Vec<AccelTarget>| {
        payload(&Message::AccelOpen(AccelOpen {
            tool: 1,
            cwd_ino: 7,
            args,
            targets,
            stdin_is_tty: false,
            stdout_is_tty: false,
            stdin_is_pipe_or_file: false,
            locale: "C".to_string(),
            has_external_ignore_cfg: false,
            initial_credit: 1,
        }))
    };
    let at_limit = open(vec![String::new(); MAX_ACCEL_ARGS], vec![AccelTarget { ino: 1, display: String::new() }; MAX_ACCEL_TARGETS]);
    assert!(decode(msg_type::ACCEL_OPEN, &at_limit).is_ok(), "the limits themselves pass");
    let args = open(vec![String::new(); MAX_ACCEL_ARGS + 1], Vec::new());
    assert_eq!(decode(msg_type::ACCEL_OPEN, &args), Err(ProtoError::LimitExceeded("accel arguments")));
    let targets = open(Vec::new(), vec![AccelTarget { ino: 1, display: String::new() }; MAX_ACCEL_TARGETS + 1]);
    assert_eq!(decode(msg_type::ACCEL_OPEN, &targets), Err(ProtoError::LimitExceeded("accel targets")));
    let half = "x".repeat(MAX_ACCEL_ARG_BYTES / 2);
    let exact = open(vec![half.clone()], vec![AccelTarget { ino: 1, display: half.clone() }]);
    assert!(decode(msg_type::ACCEL_OPEN, &exact).is_ok(), "exactly the byte limit passes");
    let over = open(vec![half.clone()], vec![AccelTarget { ino: 1, display: format!("{half}y") }]);
    assert_eq!(decode(msg_type::ACCEL_OPEN, &over), Err(ProtoError::LimitExceeded("accel argument bytes")));
}

/// One of every exec message, with empty and non-empty fields.
fn every_exec_message() -> Vec<Message> {
    vec![
        Message::ExecOpen {
            argv: vec!["git".to_string(), "log".to_string(), "a b;$(x)".to_string(), String::new()],
            cwd: "/workspace/src".to_string(),
            env: vec![("LANG".to_string(), "C.UTF-8".to_string()), ("EMPTY".to_string(), String::new())],
            stdin_open: true,
            stdout_credit: 65_536,
            stderr_credit: 0,
        },
        Message::ExecOpen { argv: Vec::new(), cwd: String::new(), env: Vec::new(), stdin_open: false, stdout_credit: 0, stderr_credit: u32::MAX },
        Message::ExecAck { ok: true, reason: String::new() },
        Message::ExecAck { ok: false, reason: "no such program".to_string() },
        Message::ExecStdin { data: b"in".to_vec() },
        Message::ExecStdinEof,
        Message::ExecOut { port: EXEC_PORT_STDOUT, data: vec![0, 255] },
        Message::ExecOut { port: EXEC_PORT_STDERR, data: Vec::new() },
        Message::ExecCredit { port: EXEC_PORT_STDIN, bytes: 1 },
        Message::ExecCredit { port: EXEC_PORT_STDERR, bytes: u32::MAX },
        Message::ExecEof { port: EXEC_PORT_STDOUT },
        Message::ExecSignal { signum: SIGINT },
        Message::ExecExit { code: 130, signal: SIGINT },
    ]
}

fn payload_of(message: &Message) -> Vec<u8> {
    let mut out = Vec::new();
    message.encode_payload(&mut out);
    out
}

#[test]
fn exec_messages_round_trip_with_their_wire_numbers() {
    let mut seen = Vec::new();
    let mut wire = Vec::new();
    for message in every_exec_message() {
        seen.push(message.msg_type());
        encode_frame_into(&mut wire, STREAM_EXEC_BASE + 1, &message).unwrap();
    }
    seen.dedup();
    assert_eq!(seen, (24..=32).collect::<Vec<u16>>(), "wire numbers are pinned");
    assert!(STREAM_EXEC_BASE > STREAM_ACCEL_BASE);
    let mut decoder = FrameDecoder::new();
    let mut frames = Vec::new();
    for byte in &wire {
        decoder.push(core::slice::from_ref(byte));
        frames.extend(decode_all(&mut decoder));
    }
    assert_eq!(frames.into_iter().map(|f| f.message).collect::<Vec<_>>(), every_exec_message());
}

#[test]
fn exec_cut_extended_and_damaged_payloads_never_panic() {
    for message in every_exec_message() {
        let full = payload_of(&message);
        for cut in 0..full.len() {
            assert!(Message::decode_payload(message.msg_type(), &full[..cut]).is_err(), "{message:?} cut at {cut}");
        }
        let mut long = full.clone();
        long.push(0);
        assert_eq!(Message::decode_payload(message.msg_type(), &long), Err(ProtoError::TrailingBytes(1)));
        // Every byte set to every edge value: an answer, never a panic.
        for at in 0..full.len() {
            for value in [0, 1, 2, 3, 0x7f, 0xff] {
                let mut damaged = full.clone();
                damaged[at] = value;
                let _ = Message::decode_payload(message.msg_type(), &damaged);
            }
        }
    }
}

#[test]
fn exec_ports_signals_and_limits_are_enforced() {
    let decode = |message: &Message| Message::decode_payload(message.msg_type(), &payload_of(message));
    for port in [EXEC_PORT_STDIN, 3, 255] {
        assert_eq!(decode(&Message::ExecOut { port, data: Vec::new() }), Err(ProtoError::BadSubtag(port)));
        assert_eq!(decode(&Message::ExecEof { port }), Err(ProtoError::BadSubtag(port)));
    }
    assert_eq!(decode(&Message::ExecCredit { port: 3, bytes: 1 }), Err(ProtoError::BadSubtag(3)));
    for signum in [0, -1, 65] {
        assert_eq!(decode(&Message::ExecSignal { signum }), Err(ProtoError::LimitExceeded("exec signal number")));
    }

    let chunk = |len| vec![0u8; len];
    assert!(decode(&Message::ExecStdin { data: chunk(MAX_DATA_CHUNK) }).is_ok());
    assert_eq!(decode(&Message::ExecStdin { data: chunk(MAX_DATA_CHUNK + 1) }), Err(ProtoError::LimitExceeded("exec data chunk")));
    let out = Message::ExecOut { port: 1, data: chunk(MAX_DATA_CHUNK + 1) };
    assert_eq!(decode(&out), Err(ProtoError::LimitExceeded("exec data chunk")));
    let reason = Message::ExecAck { ok: false, reason: "r".repeat(MAX_EXEC_REASON + 1) };
    assert_eq!(decode(&reason), Err(ProtoError::LimitExceeded("exec reason")));

    // The sender's check and the decoder agree at and past each limit.
    let check = |argv: Vec<String>, cwd: String, env: Vec<(String, String)>| {
        let checked = check_exec_open(&argv, &cwd, &env);
        let open = Message::ExecOpen { argv, cwd, env, stdin_open: false, stdout_credit: 1, stderr_credit: 1 };
        assert_eq!(decode(&open).map(drop), checked);
        checked
    };
    let pair = || (String::new(), String::new());
    assert_eq!(check(vec![String::new(); MAX_EXEC_ARGS], String::new(), vec![pair(); MAX_EXEC_ENV]), Ok(()));
    assert_eq!(check(vec![String::new(); MAX_EXEC_ARGS + 1], String::new(), Vec::new()), Err(ProtoError::LimitExceeded("exec arguments")));
    assert_eq!(check(Vec::new(), String::new(), vec![pair(); MAX_EXEC_ENV + 1]), Err(ProtoError::LimitExceeded("exec environment")));
    let half = "x".repeat(MAX_EXEC_ARG_BYTES / 2);
    assert_eq!(check(vec![half.clone()], half.clone(), Vec::new()), Ok(()));
    let over = check(vec![half.clone()], half.clone(), vec![("K".to_string(), String::new())]);
    assert_eq!(over, Err(ProtoError::LimitExceeded("exec argument bytes")));

    // A count the payload cannot hold is refused before any allocation.
    assert_eq!(Message::decode_payload(msg_type::EXEC_OPEN, &u32::MAX.to_le_bytes()), Err(ProtoError::Truncated));
}
