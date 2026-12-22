use crate::cmd::{Out, Req};
use crate::conn::{Channel, Conn, ConnOptions, Event, Hooks, Io, CLOSE_UNSUPPORTED};
use crate::endpoint::{Endpoint, Factory, ServiceLimits};
use crate::frame::{kind, write_frame, FrameReader, MAX_FRAME};
use crate::hello::{self, Hello};
use crate::link::{Client, Error, Target};
use crate::ring::{Cursor, Kind, Ring};
use crate::stream::{parse_chunk, read_varint, TAG_DROP};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

fn dispatch(req: &Req, out: &mut Out) {
    match req.cmd.as_str() {
        "ping" => out.line("{\"pong\":1}"),
        "big" => {
            let lines = big_lines();
            let (last, rows) = lines.split_last().unwrap();
            for l in rows {
                out.line(l);
            }
            // the last line in two messages, cut inside a character (a relayed reply's chunks)
            let cut = last.find('→').unwrap() + 1;
            out.relay(&last.as_bytes()[..cut]);
            assert!(out.flush());
            out.relay(&last.as_bytes()[cut..]);
            out.relay(b"\n");
        }
        "boom" => panic!("a bug in a command"),
        c => out.err(&format!("unknown command `{c}`")),
    }
}

/// What `big` answers, line by line: far past the 16 KiB a reply was once cut at. Short rows,
/// lines longer than a channel write (64 KiB) and than a frame (1 MiB), multibyte text.
pub(crate) fn big_lines() -> Vec<String> {
    let mut l: Vec<String> = (0..3000).map(|i| format!("{{\"row\":{i}}}")).collect();
    for n in [1, 1000, 12_000, 200_000] {
        l.push(format!("{{\"text\":\"{}\"}}", "é→x".repeat(n)));
    }
    l
}

/// Echoes every message back on its channel.
fn echo() -> Factory {
    Arc::new(|_, open| {
        std::thread::spawn(move || {
            while let Some(ev) = open.channel.recv() {
                match ev {
                    Event::Data(d) => {
                        if open.channel.send(d).is_err() {
                            return;
                        }
                    }
                    Event::Closed(..) => return,
                    Event::Opened(_) => {}
                }
            }
        });
        Ok(())
    })
}

/// Connects a client `Conn` to `ep` over an in-process socket pair.
pub(crate) fn pair(ep: &Endpoint) -> Conn {
    pair_served(ep).0
}

/// As [`pair`], returning the endpoint's side as well: (client, served). The endpoint's accept
/// hook has seen the served side by the time this returns.
pub(crate) fn pair_served(ep: &Endpoint) -> (Conn, Conn) {
    pair_with_options(ep, ConnOptions::default())
}

fn pair_with_options(ep: &Endpoint, options: ConnOptions) -> (Conn, Conn) {
    let (a, b) = UnixStream::pair().unwrap();
    let ep = ep.clone();
    let served = std::thread::spawn(move || {
        let (r, w, s) = (a.try_clone().unwrap(), a.try_clone().unwrap(), a);
        ep.serve_with_options(Io { reader: FrameReader::new(Box::new(r)), writer: Box::new(w), shutdown: Box::new(move || {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }) }, "", 0, options)
    });
    let (r, w, s) = (b.try_clone().unwrap(), b.try_clone().unwrap(), b);
    let mut reader = FrameReader::new(Box::new(r));
    let mut writer: Box<dyn Write + Send> = Box::new(w);
    let ok = hello::client_handshake(&mut reader, &mut *writer, &Hello { name: "test".into(), link_id: "t".into(), ..Hello::default() }).unwrap();
    let client = Conn::start(Io { reader, writer, shutdown: Box::new(move || {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }) }, ok, true, None, Hooks::default());
    (client, served.join().unwrap().unwrap())
}

fn data(ch: &Channel) -> Vec<u8> {
    match ch.recv_timeout(WAIT) {
        Ok(Event::Data(d)) => d,
        other => panic!("expected data, got {other:?}"),
    }
}

#[test]
fn program_service_retries_data_in_order_and_closes_once() {
    use crate::program::ServiceSink;
    use std::{ffi::c_void, sync::mpsc, thread};

    const HANDLE: usize = 7;
    struct Producer {
        sink: Option<(ServiceSink, usize)>,
        offers: Vec<Vec<u8>>,
        taken: Vec<Vec<u8>>,
        closes: Vec<usize>,
        receiver: Option<thread::ThreadId>,
        exited: mpsc::Sender<()>,
    }
    static PRODUCER: Mutex<Option<Producer>> = Mutex::new(None);

    extern "C" fn open(_: *const u8, _: usize, sink: ServiceSink, ctx: *mut c_void) -> usize {
        PRODUCER.lock().unwrap().as_mut().unwrap().sink = Some((sink, ctx as usize));
        HANDLE
    }
    extern "C" fn receive(handle: usize, ptr: *const u8, len: usize) -> bool {
        let mut state = PRODUCER.lock().unwrap();
        let Some(p) = state.as_mut().filter(|_| handle == HANDLE) else { return true };
        p.receiver = Some(thread::current().id());
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        p.offers.push(bytes.to_vec());
        if p.offers.len() == 1 { return false }
        p.taken.push(bytes.to_vec());
        if bytes == b"Ben" {
            let (sink, ctx) = p.sink.unwrap();
            let reply = b"received";
            sink(ctx as *mut c_void, 0, reply.as_ptr(), reply.len());
        }
        true
    }
    extern "C" fn close(handle: usize) {
        let mut state = PRODUCER.lock().unwrap();
        let p = state.as_mut().unwrap();
        p.closes.push(handle);
        if let Some((sink, ctx)) = p.sink.take() {
            sink(ctx as *mut c_void, 1, std::ptr::null(), 0);
        }
    }
    fn exited() {
        if let Some(p) = PRODUCER.lock().unwrap().as_ref() {
            if p.receiver == Some(thread::current().id()) { let _ = p.exited.send(()); }
        }
    }

    let (finished, done) = mpsc::channel();
    *PRODUCER.lock().unwrap() = Some(Producer { sink: None, offers: vec![], taken: vec![], closes: vec![], receiver: None, exited: finished });
    let ep = Endpoint::with_ring("test", 1024);
    ep.set_hooks(Hooks { exit: exited, ..Default::default() });
    ep.register_program("notes", 1, open, close, Some(receive));
    let client = pair(&ep);
    let ch = client.open("notes", "").expect("the client opens the registered program service");
    ch.send(b"Ana".to_vec()).expect("the client sends the first DATA message");
    ch.send(b"Ben".to_vec()).expect("the client sends the second DATA message");
    assert!(matches!(ch.recv(), Some(Event::Data(d)) if d == b"received"), "the producer's sink answer reaches the client");
    ch.close(crate::conn::CLOSE_NORMAL, "");
    done.recv().expect("the service thread exits after the client closes its channel");
    let p = PRODUCER.lock().unwrap().take().unwrap();
    assert_eq!(p.offers, [b"Ana", b"Ana", b"Ben"], "the first refusal retries the same message exactly once");
    assert_eq!(p.taken, [b"Ana", b"Ben"], "the producer takes both DATA messages in send order");
    assert_eq!(p.closes, [HANDLE], "closing the channel calls close exactly once with the producer handle");
    client.close("done");
}

#[test]
fn data_must_fit_the_granted_window() {
    use crate::conn::{CLOSE_PROTOCOL, INITIAL_CREDIT};

    // A fixed input transcript. The service holds its channel without consuming any credit.
    let mut input = Vec::new();
    write_frame(&mut input, 7, kind::OPEN, 0, b"held\n").unwrap();
    write_frame(&mut input, 7, kind::DATA, 0, &vec![0; INITIAL_CREDIT]).unwrap();
    write_frame(&mut input, 7, kind::DATA, 0, &[1]).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let (w, r) = UnixStream::pair().unwrap();
    let io = Io { reader: FrameReader::new(Box::new(std::io::Cursor::new(input))), writer: Box::new(w), shutdown: Box::new(|| {}) };
    let conn = Conn::start(io, Hello::default(), false, Some(Arc::new(move |_, open| {
        tx.send(open.channel).unwrap();
        Ok("held/1".into())
    })), Hooks::default());
    let ch = rx.recv_timeout(WAIT).unwrap();
    let mut frames = FrameReader::new(Box::new(r));
    let mut end = frames.next().unwrap();
    if end.kind == kind::OK {
        end = frames.next().unwrap();
    }
    assert_eq!((end.chan, end.kind), (0, kind::CLOSE));
    assert_eq!(&end.payload[..2], &CLOSE_PROTOCOL.to_le_bytes());
    assert!(String::from_utf8_lossy(&end.payload[2..]).contains("channel 7"));
    assert_eq!(data(&ch).len(), INITIAL_CREDIT, "the exact window reaches the service");
    assert!(matches!(ch.recv_timeout(WAIT), Ok(Event::Closed(CLOSE_PROTOCOL, _))));
    assert!(conn.is_closed());
}

#[test]
fn message_bounds_apply_in_both_directions_and_close_only_the_channel() {
    use crate::conn::{CLOSE_PROTOCOL, INITIAL_CREDIT};

    let ep = Endpoint::with_ring("test", 1024);
    // Two at a time: `other` stays open beside the channel each bound closes, and `dialled` takes
    // the slot `incoming` frees when its CLOSE is sent.
    ep.register_bounded("echo", 1, ServiceLimits { max_message: INITIAL_CREDIT, max_channels: 2 }, echo());
    ep.register_bounded("reply", 1, ServiceLimits { max_message: 3, max_channels: 1 }, Arc::new(|_, open| {
        open.channel.send(b"abcd".to_vec()).unwrap();
        Ok(())
    }));
    // A local link has no ceilings: they would only surface as random failures there.
    let local = pair(&ep);
    let big = local.open("echo", "").unwrap();
    big.send(vec![7; INITIAL_CREDIT * 2 + 1]).unwrap();
    let mut echoed = 0;
    while echoed < INITIAL_CREDIT * 2 + 1 {
        echoed += data(&big).len();
    }
    assert_eq!(echoed, INITIAL_CREDIT * 2 + 1, "a local link carries a message over the service bound whole");
    local.close("done");

    // The strict profile (a peer on another person's machine) applies them.
    let conn = pair_with_options(&ep, ConnOptions::strict()).0;
    let other = conn.open("echo", "").unwrap();
    let incoming = conn.open("echo", "").unwrap();
    // The first continuation fits exactly. The next continuation crosses the service bound.
    incoming.send(vec![0; INITIAL_CREDIT * 2 + 1]).unwrap();
    assert!(matches!(incoming.recv_timeout(WAIT), Ok(Event::Closed(CLOSE_PROTOCOL, why))
        if why.contains(&(INITIAL_CREDIT * 2).to_string())));

    let dialled = conn.open_bounded("echo", "", 3, WAIT).unwrap();
    dialled.send(b"abc".to_vec()).unwrap();
    assert_eq!(data(&dialled), b"abc");
    dialled.send(b"abcd".to_vec()).unwrap();
    assert!(matches!(dialled.recv_timeout(WAIT), Ok(Event::Closed(CLOSE_PROTOCOL, why)) if why.contains("4 bytes")));
    let declared = conn.open("reply", "").unwrap();
    assert!(matches!(declared.recv_timeout(WAIT), Ok(Event::Closed(CLOSE_PROTOCOL, why)) if why.contains("limit is 3")),
        "ordinary OPEN applies the service's declared answer limit");
    other.send(b"still open".to_vec()).unwrap();
    assert_eq!(data(&other), b"still open");
    conn.close("done");
}

#[test]
fn message_limits_interoperate_with_plain_open_and_ok() {
    let (a, mut b) = UnixStream::pair().unwrap();
    let io = Io {
        reader: FrameReader::new(Box::new(a.try_clone().unwrap())),
        writer: Box::new(a.try_clone().unwrap()),
        shutdown: Box::new(move || { let _ = a.shutdown(std::net::Shutdown::Both); }),
    };
    let (hold, held) = std::sync::mpsc::channel();
    let conn = Conn::start(io, Hello::default(), true, Some(Arc::new(move |_, open| {
        hold.send(open.channel).unwrap();
        Ok("legacy/1".into())
    })), Hooks::default());
    let mut frames = FrameReader::new(Box::new(b.try_clone().unwrap()));
    write_frame(&mut b, 2, kind::OPEN, 0, b"legacy\n").unwrap();
    let ok = frames.next().unwrap();
    assert_eq!((ok.kind, ok.flags, ok.payload.as_slice()), (kind::OK, 0, &b"legacy/1"[..]));
    let _held = held.recv_timeout(WAIT).unwrap();

    let dial = conn.clone();
    let opening = std::thread::spawn(move || dial.open_bounded("legacy", "", 3, WAIT).unwrap());
    let open = frames.next().unwrap();
    assert_eq!((open.kind, open.flags), (kind::OPEN, crate::frame::FLAG_MESSAGE_LIMIT));
    write_frame(&mut b, open.chan, kind::OK, 0, b"legacy/1").unwrap();
    let ch = opening.join().unwrap();
    write_frame(&mut b, open.chan, kind::DATA, 0, b"abc").unwrap();
    assert_eq!(data(&ch), b"abc");
    write_frame(&mut b, open.chan, kind::DATA, 0, b"abcd").unwrap();
    assert!(matches!(ch.recv_timeout(WAIT), Ok(Event::Closed(crate::conn::CLOSE_PROTOCOL, _))));
    conn.close("done");
    conn.wait_closed();
}

#[test]
fn peer_registry_echo_and_identity_are_scoped_to_the_authenticated_link() {
    use crate::{PeerEndpoint, PeerIdentity, PeerService};

    fn carrier(socket: UnixStream) -> crate::carrier::Carrier {
        crate::carrier::Carrier {
            reader: FrameReader::new(Box::new(socket.try_clone().unwrap())),
            writer: Box::new(socket.try_clone().unwrap()),
            shutdown: Box::new(move || { let _ = socket.shutdown(std::net::Shutdown::Both); }),
        }
    }
    let mut server = PeerEndpoint::new("peer");
    let dialler = PeerEndpoint::new("same HELLO on both links");
    assert!(dialler.caps().is_empty());
    let (seen, identities) = std::sync::mpsc::channel();
    server.register(PeerService::Ping, move |identity| {
        seen.send(identity.clone()).unwrap();
        Ok(())
    });
    let caps: Vec<_> = PeerService::ALL.iter().map(|s| format!("{}/1", s.name())).collect();
    assert_eq!(server.caps(), caps);
    assert_eq!(caps, ["ping/1"]);
    let mut links = Vec::new();
    for key in [1, 2] {
        let identity = PeerIdentity { device_key: vec![key] };
        let endpoint = server.clone();
        let (a, b) = UnixStream::pair().unwrap();
        let expected = identity.clone();
        let serve = std::thread::spawn(move || endpoint.serve(carrier(a), identity));
        let conn = dialler.connect(carrier(b), PeerIdentity { device_key: vec![3] }).unwrap();
        let served = serve.join().unwrap().unwrap();
        assert_eq!(conn.peer().caps, caps);
        assert_eq!(served.peer().name, "same HELLO on both links");
        for name in ["cmd", "watch", "stream", "app", "unknown"] {
            assert!(matches!(conn.open(name, ""), Err((CLOSE_UNSUPPORTED, _))), "{name}");
        }
        let ping = conn.open("ping", "").unwrap();
        assert_eq!(identities.recv_timeout(WAIT).unwrap(), expected);
        assert!(matches!(conn.open("ping", ""), Err((crate::conn::CLOSE_REFUSED, _))));
        links.push((conn, ping));
    }
    for (conn, ping) in links {
        // Fragmented messages cross a whole window; empty messages keep their places.
        for i in 0..5 {
            let msg = vec![i; 64 << 10];
            ping.send(msg.clone()).unwrap();
            ping.send(Vec::new()).unwrap();
            ping.send(Vec::new()).unwrap();
            assert!(data(&ping) == msg, "echo differs at round {i}");
            assert!(data(&ping).is_empty());
            assert!(data(&ping).is_empty());
        }
        conn.close("done");
        conn.wait_closed();
    }
}

#[test]
fn strict_open_checks_the_service_cap_before_calling_its_factory_and_frees_a_slot_with_its_close() {
    let ep = Endpoint::with_ring("test", 1024);
    let (opened, held) = std::sync::mpsc::channel();
    ep.register_bounded("held", 1, ServiceLimits { max_message: 16, max_channels: 2 }, Arc::new(move |_, open| {
        opened.send(open.channel).unwrap();
        Ok(())
    }));
    let (client, _) = pair_with_options(&ep, ConnOptions::strict());
    let first = client.open("held", "").unwrap();
    let _second = client.open("held", "").unwrap();
    let first_server = held.recv_timeout(WAIT).unwrap();
    let _second_server = held.recv_timeout(WAIT).unwrap();
    assert!(matches!(client.open("held", ""), Err((crate::conn::CLOSE_REFUSED, why)) if why.contains("held")),
        "an OPEN beyond the cap while every slot is live is refused");
    assert!(held.try_recv().is_err(), "a refused OPEN reached the factory");
    // Close and reopen at once, while the service still holds its end of the closed channel: the
    // slot is free once the CLOSE is through, so a well-behaved peer is never refused for it.
    first.close(0, "done");
    let _third = client.open("held", "").expect("an OPEN right after a CLOSE takes the freed slot");
    // kept: dropping the service's end would close the channel and free its slot
    let _third_server = held.recv_timeout(WAIT).expect("the freed slot's OPEN reached the factory");
    assert!(matches!(first_server.recv_timeout(WAIT), Ok(Event::Closed(0, _))), "the service still sees its channel close");
    assert!(matches!(client.open("held", ""), Err((crate::conn::CLOSE_REFUSED, _))), "the cap holds again with two live");
    client.close("done");
}

#[test]
fn frame_round_trip_and_limit() {
    let mut buf = Vec::new();
    write_frame(&mut buf, 7, kind::DATA, 1, b"hello").unwrap();
    write_frame(&mut buf, 9, kind::CLOSE, 0, b"").unwrap();
    let mut r = FrameReader::new(Box::new(std::io::Cursor::new(buf)));
    let f = r.next().unwrap();
    assert_eq!((f.chan, f.kind, f.flags, f.payload.as_slice()), (7, kind::DATA, 1, &b"hello"[..]));
    assert_eq!(r.next().unwrap().kind, kind::CLOSE);
    assert!(r.next().is_err());
    // OPEN carries large JSON arguments without DATA fragmentation.
    let envelope_bytes = "app\ncall editor.replace_source\n{\"source\":\"\"}".len();
    for bytes in [100 * 1024, 192 * 1024, crate::frame::MAX_PAYLOAD - envelope_bytes] {
        let payload = format!("app\ncall editor.replace_source\n{{\"source\":\"{}\"}}", "x".repeat(bytes));
        let mut buf = Vec::new();
        write_frame(&mut buf, 11, kind::OPEN, 0, payload.as_bytes()).unwrap();
        let f = FrameReader::new(Box::new(std::io::Cursor::new(buf))).next().unwrap();
        assert_eq!((f.chan, f.kind, f.flags), (11, kind::OPEN, 0));
        assert_eq!(f.payload, payload.as_bytes());
    }
    // a frame announcing more than 1 MiB is refused
    let mut big = ((MAX_FRAME + 1) as u32).to_le_bytes().to_vec();
    big.extend_from_slice(&[0; 16]);
    let e = FrameReader::new(Box::new(std::io::Cursor::new(big))).next().unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert!(write_frame(&mut Vec::new(), 1, kind::DATA, 0, &vec![0; MAX_FRAME]).is_err());
}

#[test]
fn big_message_is_split_and_reassembled() {
    let ep = Endpoint::new("t");
    ep.register("echo", 1, echo());
    let conn = pair(&ep);
    let oversized = "x".repeat(crate::frame::MAX_PAYLOAD);
    let Err((code, reason)) = conn.open("echo", &oversized) else { panic!("oversized OPEN accepted") };
    assert_eq!(code, crate::conn::CLOSE_REFUSED);
    assert!(reason.contains(&format!("the encoded call is {} bytes", oversized.len() + "echo\n".len())));
    assert!(reason.contains(&format!("one call carries {}", crate::frame::MAX_PAYLOAD)));
    // Refusing OPEN must leave the connection usable for the next call.
    let ch = conn.open("echo", "").unwrap();
    let msg: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    ch.send(msg.clone()).unwrap();
    assert!(data(&ch) == msg, "3 MB echoed back whole");
    assert_eq!(conn.peer().caps, vec!["echo/1".to_string()]);
}

#[test]
fn slow_reader_does_not_block_cmd() {
    let ep = Endpoint::new("t");
    ep.register_cmd(dispatch);
    let held: Arc<Mutex<Vec<Channel>>> = Arc::new(Mutex::new(Vec::new()));
    let h = held.clone();
    // a service that accepts the channel and never reads it
    ep.register("stream", 1, Arc::new(move |_, open| {
        h.lock().unwrap().push(open.channel);
        Ok(())
    }));
    let conn = pair(&ep);
    let slow = conn.open("stream", "").unwrap();
    let tx = slow.tx();
    let sender = std::thread::spawn(move || {
        // 4 MiB cannot be accepted by a receiver that never drains: this call blocks
        let mut sent = 0;
        while tx.send(vec![0u8; 64 << 10]).is_ok() {
            sent += 64 << 10;
            if sent > 4 << 20 {
                break;
            }
        }
        sent
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!sender.is_finished(), "the starved channel is held by credit");
    let cmd = conn.open("cmd", "").unwrap();
    cmd.send(b"ping".to_vec()).unwrap();
    let t = std::time::Instant::now();
    let mut text = String::new();
    while !text.contains("\"end\"") {
        text.push_str(&String::from_utf8(data(&cmd)).unwrap());
    }
    assert!(text.contains("pong") && t.elapsed() < Duration::from_secs(5));
    // the receiver drains: the sender goes on
    let rx_side = held.lock().unwrap().pop().unwrap();
    let drain = std::thread::spawn(move || {
        let mut n = 0;
        while let Some(Event::Data(d)) = rx_side.recv() {
            n += d.len();
            if n >= 4 << 20 {
                break;
            }
        }
        n
    });
    assert!(sender.join().unwrap() > 0);
    assert!(drain.join().unwrap() >= 4 << 20);
}

#[test]
fn strict_handshakes_refuse_oversized_fields_and_cap_lists() {
    fn input(op: u8, fields: &str) -> FrameReader {
        let mut bytes = vec![op];
        bytes.extend_from_slice(b"major=1\n");
        bytes.extend_from_slice(fields.as_bytes());
        let mut wire = Vec::new();
        write_frame(&mut wire, 0, kind::DATA, 0, &bytes).unwrap();
        FrameReader::new(Box::new(std::io::Cursor::new(wire)))
    }
    let h = Hello::default();
    let strict = ConnOptions::strict();
    for fields in [format!("name={}\n", "n".repeat(256)), format!("token={}\n", "t".repeat(256)),
                   "cap=one/1\n".repeat(64), "extra=x\n".repeat(73)] {
        let mut reply = Vec::new();
        assert!(matches!(hello::server_handshake_with_options(&mut input(hello::OP_HELLO, &fields), &mut reply, &h, strict),
            Err(hello::HandshakeError::Mismatch(_))));
        assert_eq!(FrameReader::new(Box::new(std::io::Cursor::new(reply))).next().unwrap().payload[0], hello::OP_GOODBYE);
        assert!(matches!(hello::client_handshake_with_options(&mut input(hello::OP_HELLO_OK, &fields), &mut Vec::new(), &h, strict),
            Err(hello::HandshakeError::Mismatch(_))));
    }
    let valid = format!("name={}\n{}", "n".repeat(255), "cap=one/1\n".repeat(63));
    let peer = hello::server_handshake_with_options(&mut input(hello::OP_HELLO, &valid), &mut Vec::new(), &h, strict).unwrap();
    assert_eq!((peer.name.len(), peer.caps.len()), (255, 63));
}

#[test]
fn different_major_version_is_refused_with_both_versions() {
    let ep = Endpoint::new("t");
    let (a, b) = UnixStream::pair().unwrap();
    let (r, w) = (a.try_clone().unwrap(), a.try_clone().unwrap());
    let h = std::thread::spawn(move || ep.serve(FrameReader::new(Box::new(r)), Box::new(w), Box::new(|| {})).err().map(|e| e.to_string()));
    let mut p = vec![hello::OP_HELLO];
    p.extend_from_slice(b"major=9\nminor=2\nrole=client\nname=x\nlink_id=1\n");
    let mut w = b.try_clone().unwrap();
    write_frame(&mut w, 0, kind::DATA, 0, &p).unwrap();
    let mut rd = FrameReader::new(Box::new(b));
    let f = rd.next().unwrap();
    assert_eq!(f.payload[0], hello::OP_GOODBYE);
    let msg = String::from_utf8(f.payload[1..].to_vec()).unwrap();
    assert!(msg.contains("1.0") && msg.contains("9.2"), "{msg}");
    assert!(h.join().unwrap().unwrap().contains("9.2"));
}

/// A dial learns who answers it: the endpoint's process and when that endpoint began, so a
/// client tells a live endpoint from the one before it (an exec keeps the pid, not the start).
#[test]
fn a_dial_is_told_which_process_answers_it() {
    let before = crate::cmd::wall_ms();
    let ep = Endpoint::new("t");
    let after = crate::cmd::wall_ms();
    let (client, served) = pair_served(&ep);
    let who = client.peer();
    assert_eq!(who.serving_pid, std::process::id());
    assert!((before..=after).contains(&who.serving_since_ms), "{} not in {before}..={after}", who.serving_since_ms);
    // the endpoint's own start, whichever connection asks
    let (again, _) = pair_served(&ep);
    assert_eq!(again.peer().serving_since_ms, who.serving_since_ms);
    // a client claims no process of its own: what the endpoint knows of it is its carrier's
    assert_eq!((served.peer().serving_pid, served.peer().serving_since_ms), (0, 0));
}

#[test]
fn unknown_service_is_refused() {
    let ep = Endpoint::new("t");
    let conn = pair(&ep);
    match conn.open("nope", "") {
        Err((code, why)) => assert!(code == CLOSE_UNSUPPORTED && why.contains("nope"), "{why}"),
        Ok(_) => panic!("opened a service that does not exist"),
    }
}

#[test]
fn cmd_answers_whole_with_end() {
    let ep = Endpoint::new("t");
    ep.register_cmd(dispatch);
    let conn = pair(&ep);
    // the answer's bytes as they arrive, until its end line
    let ask = |line: &str| -> Vec<String> {
        let ch = conn.open("cmd", "").unwrap();
        ch.send(line.as_bytes().to_vec()).unwrap();
        let mut bytes = Vec::new();
        while !(bytes.ends_with(b"\n") && bytes[..bytes.len() - 1].rsplit(|b| *b == b'\n').next().unwrap().starts_with(b"{\"end\":")) {
            bytes.extend(data(&ch));
        }
        String::from_utf8(bytes).unwrap().lines().map(str::to_string).collect()
    };
    let l = ask("ping");
    assert_eq!(l[0], "{\"pong\":1}");
    assert!(l[1].starts_with("{\"end\":\"ping\""));
    // a reply of 1.4 MB arrives byte for byte, then its end line
    let (l, want) = (ask("big"), big_lines());
    assert!(l.len() == want.len() + 1 && l[..want.len()] == want[..], "the big reply arrives whole");
    assert!(l[want.len()].starts_with("{\"end\":\"big\""));
    let l = ask("boom");
    assert!(l[0].starts_with("{\"err\":") && l.last().unwrap().starts_with("{\"end\":\"boom\""));
    // several cmd channels at once
    let a = conn.open("cmd", "").unwrap();
    let b = conn.open("cmd", "").unwrap();
    a.send(b"ping".to_vec()).unwrap();
    b.send(b"ping".to_vec()).unwrap();
    assert!(String::from_utf8(data(&a)).unwrap().contains("pong") && String::from_utf8(data(&b)).unwrap().contains("pong"));
}

#[test]
fn ring_drops_oldest_and_resume_counts_the_loss() {
    let ring = Ring::new(1000);
    let chunk = [7u8; 88]; // 100 bytes with the record header: ten fit
    for _ in 0..25 {
        ring.push_stream(&chunk);
    }
    assert_eq!(ring.last_seq(Kind::Stream), 25);
    let mut cur = ring.after(Kind::Stream, 5);
    let r = ring.read(Kind::Stream, &mut cur, usize::MAX);
    assert_eq!(r.recs.first().map(|x| x.0), Some(16), "oldest still held");
    assert_eq!(r.lost, 10, "records 6..=15 were dropped");
    assert_eq!(r.recs.len(), 10);
    assert_eq!(cur.seq, 25);
    // a reader that is current loses nothing
    let mut cur = ring.after(Kind::Stream, 20);
    let r = ring.read(Kind::Stream, &mut cur, usize::MAX);
    assert_eq!((r.lost, r.recs.len()), (0, 5));
    // the wrap of the buffer keeps record contents intact
    for i in 0..40u8 {
        ring.push_stream(&[i; 61]);
    }
    let mut cur = Cursor { pos: 0, seq: 0 };
    let r = ring.read(Kind::Stream, &mut cur, usize::MAX);
    assert!(r.recs.iter().all(|(s, d)| d.iter().all(|b| *b == (*s - 26) as u8) && d.len() == 61));
    // watch keeps the last 256
    let w = Ring::new(1000);
    for i in 0..300u32 {
        w.push_watch(format!("{{\"n\":{i}}}").as_bytes());
    }
    let mut cur = w.after(Kind::Watch, 10);
    let r = w.read(Kind::Watch, &mut cur, usize::MAX);
    assert_eq!((r.lost, r.recs.len(), r.recs[0].0), (34, 256, 45));
}

#[test]
fn resume_replays_the_ring_with_a_drop_marker() {
    let ep = Endpoint::with_ring("t", 1000);
    let sink = ep.register_stream();
    let watch = ep.register_watch();
    for i in 0..25u8 {
        sink.push(1, &[i; 88 - 3]);
    }
    for i in 0..300 {
        watch.emit(&format!("{{\"n\":{i}}}"));
    }
    let conn = pair(&ep);
    conn.send_control(hello::encode_resume(&hello::Resume { link_id: "t".into(), seqs: vec![("stream".into(), 5), ("watch".into(), 10)] }));
    let s = conn.open("stream", "").unwrap();
    let first = data(&s);
    let seq = u64::from_le_bytes(first[..8].try_into().unwrap());
    let (tag, payload) = parse_chunk(&first[8..]).unwrap();
    assert_eq!(tag, TAG_DROP);
    assert_eq!(read_varint(payload).unwrap().0, 10, "chunks 6..=15");
    assert_eq!(seq, 15);
    let mut last = 0;
    while last < 25 {
        last = u64::from_le_bytes(data(&s)[..8].try_into().unwrap());
    }
    let w = conn.open("watch", "").unwrap();
    let first = data(&w);
    assert_eq!(u64::from_le_bytes(first[..8].try_into().unwrap()), 44);
    assert_eq!(&first[8..], b"{\"event\":\"drop\",\"lost\":34}");
    let next = data(&w);
    assert_eq!(u64::from_le_bytes(next[..8].try_into().unwrap()), 45);
}

/// The tests that emit on [`shared`]'s watch and read its feed take turns: one sees the other's records.
pub(crate) static WATCH_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn shared() -> &'static (Endpoint, crate::watch::WatchSink) {
    static S: OnceLock<(Endpoint, crate::watch::WatchSink)> = OnceLock::new();
    crate::carrier::unix::use_test_root();
    S.get_or_init(|| {
        let ep = Endpoint::new("makepad-remote-test");
        ep.register_cmd(app_dispatch);
        ep.register("frames", 1, fake_frames());
        ep.register("app", 1, fake_app());
        let w = ep.register_watch();
        ep.register_stream();
        ep.listen_unix(",\"extra\":\"x\"").unwrap();
        (ep, w)
    })
}

/// A handler that waits long can see that its client has gone.
#[test]
fn a_request_sees_its_client_go() {
    let ep = Endpoint::new("makepad-remote-client-gone");
    let (told, gone) = std::sync::mpsc::channel();
    let told = std::sync::Mutex::new(told);
    ep.register("slow", 1, crate::lines::service("slow", std::sync::Arc::new(move |_, _| {
        while !crate::lines::client_gone() {
            std::thread::sleep(Duration::from_millis(5));
        }
        told.lock().unwrap().send(()).unwrap();
    })));
    let conn = pair(&ep);
    let ch = conn.open("slow", "").unwrap();
    ch.send(b"wait\n".to_vec()).unwrap();
    assert!(gone.recv_timeout(Duration::from_millis(100)).is_err(), "the client is still there");
    conn.close("client ended");
    gone.recv_timeout(WAIT).unwrap();
    assert!(!crate::lines::client_gone(), "no request on this thread");
    // a peer that keeps its socket open and serves nothing (a process holding a copy of it): a
    // connection with a ping limit is lost once a ping goes that long unanswered, and its call
    // with it; with none, the call waited for good (11-23)
    let (mine, silent) = UnixStream::pair().unwrap();
    let (r, w, s) = (mine.try_clone().unwrap(), mine.try_clone().unwrap(), mine);
    let quiet = Conn::start(Io { reader: FrameReader::new(Box::new(r)), writer: Box::new(w), shutdown: Box::new(move || {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }) }, Hello::default(), true, None, Hooks::default());
    quiet.set_ping_limit(Duration::from_millis(300));
    let t = std::time::Instant::now();
    let lost = quiet.open_timeout("slow", "", WAIT).map(|_| ());
    assert!(matches!(&lost, Err((code, why)) if *code == crate::conn::CLOSE_LINK_LOST && why.contains("answered no ping")), "{lost:?}");
    assert!(t.elapsed() < WAIT / 2 && quiet.is_closed(), "lost at its ping limit, not at the call's own wait: {:?}", t.elapsed());
    drop(silent);
}

/// A handler that waits says so ahead of its answer, on that request's channel only.
#[test]
fn a_request_says_what_it_waits_on_ahead_of_its_answer() {
    let ep = Endpoint::new("makepad-remote-says");
    ep.register("slow", 1, crate::lines::service("slow", std::sync::Arc::new(move |_, out| {
        crate::lines::say_waiting("waits for \"room\"");
        crate::lines::wait_over();
        out.push("{\"answer\":1}".to_string());
    })));
    let conn = pair(&ep);
    let ch = conn.open("slow", "").unwrap();
    ch.send(b"wait\n".to_vec()).unwrap();
    let mut text = String::new();
    while !text.contains("{\"end\":") {
        match ch.recv_timeout(WAIT).unwrap() {
            Event::Data(d) => text.push_str(&String::from_utf8_lossy(&d)),
            Event::Opened(_) => {}
            other => panic!("{other:?}"),
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[..3], ["{\"say\":\"waits for \\\"room\\\"\",\"waiting\":true}", "{\"say\":\"\",\"waiting\":false}", "{\"answer\":1}"]);
    crate::lines::say_waiting("nothing outside a request");
    crate::lines::wait_over();
}

/// A late follower gets what came before it only when it asks from there, and once.
#[test]
fn a_feed_from_a_record_gets_what_came_before_it() {
    let _turn = WATCH_TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (_, watch) = shared();
    let early = watch.emit("{\"event\":\"early\"}");
    let client = Client::connect(&std::process::id().to_string()).unwrap();
    let mut now = client.watch();
    assert!(now.next(Duration::from_millis(100), 3).unwrap().is_none());
    let mut from = client.feed_from("watch", early - 1);
    assert_eq!(from.next(WAIT, 3).unwrap().unwrap().1, b"{\"event\":\"early\"}");
    client.conn().unwrap().close("test drop");
    watch.emit("{\"event\":\"later\"}");
    assert_eq!(from.next(WAIT, 20).unwrap().unwrap().1, b"{\"event\":\"later\"}");
}

#[test]
fn unix_end_to_end_with_discovery_and_reconnect() {
    let _turn = WATCH_TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (_, watch) = shared();
    let me = std::process::id();
    let app = crate::discovery::by_pid(me).expect("discovery file");
    assert_eq!(app.app, "makepad-remote-test");
    assert!(app.serves("cmd") && app.serves("watch") && app.serves("stream"));
    assert_eq!(app.text("extra").as_deref(), Some("x"));
    let client = Client::connect(&std::process::id().to_string()).unwrap();
    assert!(client.caps().contains(&"cmd/1".to_string()));
    // an endpoint file the app published reaches the same instance (it is a path, not a socket)
    let file = crate::carrier::unix::test_root().join(format!("endpoint-{me}"));
    crate::discovery::publish(&file).unwrap();
    let by_file = Client::connect(file.to_str().unwrap()).expect("an endpoint file dials the instance that wrote it");
    assert!(by_file.cmd("ping").unwrap().next().unwrap().unwrap().starts_with("{\"pong\":1"), "the endpoint file's instance answers");
    by_file.conn().unwrap().close("test drop");
    let _ = std::fs::remove_file(&file);
    assert!(crate::discovery::is_socket_path(&app.socket), "the instance's own socket is still dialled as a socket");
    let mut lines = client.cmd("ping").unwrap();
    assert!(lines.next().unwrap().unwrap().starts_with("{\"pong\":1"));
    assert!(lines.next().is_none() && lines.end().unwrap().starts_with("{\"end\":\"ping\""));
    match client.open("nope", "") {
        Err(Error::Refused(c, _)) => assert_eq!(c, CLOSE_UNSUPPORTED),
        _ => panic!("expected a refusal"),
    }
    // a feed continues after the link is dropped: nothing lost, nothing twice
    let mut feed = client.watch();
    let nothing = feed.next(Duration::from_millis(100), 3).unwrap();
    assert!(nothing.is_none(), "{nothing:?}");
    watch.emit("{\"event\":\"a\"}");
    watch.emit("{\"event\":\"b\"}");
    let a = feed.next(WAIT, 3).unwrap().unwrap();
    let b = feed.next(WAIT, 3).unwrap().unwrap();
    assert_eq!(b.0, a.0 + 1);
    client.conn().unwrap().close("test drop");
    watch.emit("{\"event\":\"c\"}");
    watch.emit("{\"event\":\"d\"}");
    let c = feed.next(WAIT, 20).unwrap().unwrap();
    let d = feed.next(WAIT, 20).unwrap().unwrap();
    assert_eq!((c.0, d.0), (b.0 + 1, b.0 + 2));
    assert_eq!(c.1, b"{\"event\":\"c\"}");
    // an in-flight request fails with LinkLost
    let mut lines = client.cmd("ping").unwrap();
    client.conn().unwrap().close("drop again");
    let all: Vec<_> = lines.by_ref().collect();
    assert!(all.iter().all(|l| l.is_ok()) || all.iter().any(|l| matches!(l, Err(Error::LinkLost(_)))));
    let _ = Target::Command(Vec::new());
}

#[test]
fn paired_listeners_bind_lan_or_loopback_only() {
    // `makepad hub --listen`: the wildcard and public addresses are refused (JITSAFE fix 20)
    use crate::carrier::tcp::lan_bind_addr;
    for bad in ["0.0.0.0:7000", "[::]:7000", "8.8.8.8:7000", "[2001:4860::8888]:7000"] {
        let e = lan_bind_addr(bad).expect_err(bad);
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{bad}");
    }
    for ok in ["127.0.0.1:0", "10.77.0.5:7000", "192.168.77.2:7000", "[::1]:0", "[fd00::1]:7000"] {
        lan_bind_addr(ok).expect(ok);
    }
}

#[test]
fn tcp_loopback_with_tls_and_key_proof() {
    use makepad_network::tls::TlsIdentity;
    use makepad_network::tunnel::{ClientCredentials, Psk};
    let dir = std::env::temp_dir().join(format!("makepad-remote-tls-{}", std::process::id()));
    let identity = TlsIdentity::load_or_create(&dir, "makepad-remote-test").unwrap();
    let fp = identity.fingerprint;
    let key = Psk::generate().unwrap();
    let ep = Endpoint::new("tcp-test");
    ep.register_cmd(dispatch);
    let addr = crate::carrier::tcp::listen(&ep, "127.0.0.1:0", identity, { let k = key.clone(); Arc::new(move || vec![k.clone()]) }, None).unwrap();
    let creds = |k: &Psk| ClientCredentials { keys: vec![k.clone()], known_hosts: None, expect: Some(fp) };
    let client = Client::connect_tcp(&addr.to_string(), creds(&key)).unwrap();
    let mut lines = client.cmd("ping").unwrap();
    assert!(lines.next().unwrap().unwrap().starts_with("{\"pong\":1"));
    // the client joins a line a message boundary cut (inside a character, too)
    let big: Vec<String> = client.cmd("big").unwrap().map(Result::unwrap).collect();
    assert!(big == big_lines(), "the big reply arrives whole over TLS");
    // a key the endpoint does not hold never gets a connection
    assert!(Client::connect_tcp(&addr.to_string(), creds(&Psk::generate().unwrap())).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Both ends send 8 MB at once over loopback TLS (32 channels, so far more is in flight than the
/// socket buffers hold) and both must receive all of it.
#[test]
fn tcp_both_ends_send_8mb_at_once() {
    use makepad_network::tls::TlsIdentity;
    use makepad_network::tunnel::{ClientCredentials, Psk};
    const CHANNELS: usize = 32;
    const PER_CHANNEL: usize = (8 << 20) / CHANNELS;
    fn blast(ch: Channel) -> std::thread::JoinHandle<usize> {
        let tx = ch.tx();
        std::thread::spawn(move || {
            let sender = std::thread::spawn(move || {
                let mut sent = 0;
                while sent < PER_CHANNEL {
                    tx.send(vec![0xA5u8; 32 << 10]).unwrap();
                    sent += 32 << 10;
                }
            });
            let mut got = 0;
            while got < PER_CHANNEL {
                match ch.recv_timeout(Duration::from_secs(60)) {
                    Ok(Event::Data(d)) => got += d.len(),
                    _ => break,
                }
            }
            sender.join().unwrap();
            got
        })
    }
    let dir = std::env::temp_dir().join(format!("makepad-remote-tls8-{}", std::process::id()));
    let identity = TlsIdentity::load_or_create(&dir, "makepad-remote-test").unwrap();
    let fp = identity.fingerprint;
    let key = Psk::generate().unwrap();
    let ep = Endpoint::new("tcp-blast");
    let server_side: Arc<Mutex<Vec<std::thread::JoinHandle<usize>>>> = Arc::new(Mutex::new(Vec::new()));
    let s2 = server_side.clone();
    ep.register("blast", 1, Arc::new(move |_, open| {
        s2.lock().unwrap().push(blast(open.channel));
        Ok(())
    }));
    let addr = crate::carrier::tcp::listen(&ep, "127.0.0.1:0", identity, { let k = key.clone(); Arc::new(move || vec![k.clone()]) }, None).unwrap();
    let creds = ClientCredentials { keys: vec![key], known_hosts: None, expect: Some(fp) };
    let client = Client::connect_tcp(&addr.to_string(), creds).unwrap();
    let t = std::time::Instant::now();
    let handles: Vec<_> = (0..CHANNELS).map(|_| blast(client.open("blast", "").unwrap())).collect();
    let got: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(got, CHANNELS * PER_CHANNEL, "client received everything");
    let theirs: Vec<_> = std::mem::take(&mut *server_side.lock().unwrap());
    assert_eq!(theirs.len(), CHANNELS);
    let got: usize = theirs.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(got, CHANNELS * PER_CHANNEL, "server received everything");
    assert!(t.elapsed() < Duration::from_secs(60), "{:?}", t.elapsed());
    eprintln!("8 MB each way over TLS in {:?}", t.elapsed());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The dispatch of the shared endpoint: what an app answers for `makepad-remote app`.
fn app_dispatch(req: &Req, out: &mut Out) {
    match req.cmd.as_str() {
        "ping" => out.line(&format!("{{\"pong\":1,\"pid\":{},\"app\":\"makepad-remote-test\"}}", std::process::id())),
        "status" => out.line("{\"app\":\"x\",\"pid\":1,\"w\":[{\"i\":0,\"t\":\"say \\\"i\\\":9\",\"sz\":[4,3],\"pass_dpi\":2},{\"i\":1,\"t\":\"never drew\",\"pass_dpi\":0},{\"i\":2,\"t\":\"b\",\"pass_dpi\":1.5}],\"closed\":[{\"i\":7}]}"),
        "quit" => out.line("{\"ok\":1}"),
        "echo" => out.line(&format!("{{\"cmd\":{},\"pos\":{},\"t\":{}}}", crate::json_str(&req.cmd), req.pos.len(), crate::json_str(req.get("t").unwrap_or("")))),
        _ => dispatch(req, out),
    }
}

/// A `frames` service that sends `n` fake PNGs of `window` (4x3), or fails for window 99.
fn fake_frames() -> Factory {
    Arc::new(|_, open| {
        let arg = |k: &str| open.args.split_whitespace().find_map(|a| a.strip_prefix(k)?.strip_prefix('=')).map(str::to_string);
        let window: usize = arg("window").and_then(|v| v.parse().ok()).unwrap_or(1);
        let n: usize = if arg("once").is_some() { 1 } else { arg("n").and_then(|v| v.parse().ok()).unwrap_or(1) };
        std::thread::spawn(move || {
            let ch = open.channel;
            if window == 99 {
                ch.close(crate::conn::CLOSE_REFUSED, "no window 99");
                return;
            }
            for i in 0..n {
                let head = format!("{{\"seq\":{i},\"w\":4,\"h\":3,\"window\":{window},\"t_ns\":5,\"codec\":\"png\",\"capture_ms\":1.5,\"encode_ms\":0.5,\"capture_kind\":\"pixels\"}}");
                if ch.send(crate::frames::encode_record(&head, format!("PNG{window}-{i}").as_bytes())).is_err() {
                    return;
                }
            }
            ch.close(crate::conn::CLOSE_NORMAL, "");
        });
        Ok(())
    })
}

/// A tool result with one inline picture (a 1x1 PNG).
const PICTURE_RESULT: &str = "{\"Result\":{\"images\":[\"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg==\"]}}";

/// An `app` service that answers each request with the request it was asked, then ends.
fn fake_app() -> Factory {
    Arc::new(|_, open| {
        std::thread::spawn(move || {
            // a tool whose result carries a picture, as a render's does
            let answer = if open.args.starts_with("call demo.picture") {
                PICTURE_RESULT.to_string()
            } else {
                format!("{{\"asked\":{}}}", crate::json_str(&open.args))
            };
            let _ = open.channel.send(format!("{answer}\n").into_bytes());
            open.channel.close(crate::conn::CLOSE_NORMAL, "");
        });
        Ok(())
    })
}

/// `call` and `tools` are the app's AI tools (its `app` service), not `cmd` commands: a JSON
/// argument keeps its spaces, and a `call` without its tool says how it goes.
#[test]
fn call_and_tools_ask_the_app_service() {
    let (lines, err) = run_app(&["call", "demo.support", "plate", "{\"at\": [1, 2]}"]);
    assert_eq!((lines, err), (vec![r#"{"asked":"call demo.support plate\n{\"at\": [1, 2]}"}"#.to_string()], false));
    assert_eq!(run_app(&["tools"]).0, vec![r#"{"asked":"list"}"#.to_string()]);
    assert_eq!(run_app(&["call"]), (vec![r#"{"err":"call <service>.<tool> [<instance>] [<json args>]"}"#.to_string()], true));
    assert_eq!(run_app(&["call", "demo.picture"]), (vec![PICTURE_RESULT.to_string()], false),
        "a library call keeps the result's inline images: only the printed form writes them to files");
    assert_eq!(crate::app::app_request_of("call demo.x {\"a\": \"b c\"}"), Some(Ok("call demo.x\n{\"a\": \"b c\"}".to_string())));
    assert_eq!(crate::app::app_request_of("call demo.x"), Some(Ok("call demo.x\n{}".to_string())));
    assert_eq!(crate::app::app_request_of("ui tree"), None);
    let typed: Vec<String> = ["call", "demo.x", "{\"t\": \"a = b\"}"].map(String::from).into();
    assert_eq!(crate::app::typed_line(&typed), "call demo.x {\"t\": \"a = b\"}");
}

fn run_app(argv: &[&str]) -> (Vec<String>, bool) {
    shared();
    let client = Client::connect(&std::process::id().to_string()).unwrap();
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let mut lines = Vec::new();
    let err = crate::app::run(&client, &argv, &mut |l| {
        lines.push(l.to_string());
        true
    })
    .unwrap();
    (lines, err)
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("makepad-remote-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn frames_records_round_trip_and_reject_truncation() {
    let head = "{\"seq\":3,\"w\":4,\"codec\":\"png\",\"t\":\"a\\\"b\"}";
    let m = crate::frames::encode_record(head, &[1, 2, 3, 0, 255]);
    assert_eq!(&m[..4], &(head.len() as u32).to_le_bytes());
    let r = crate::frames::decode_record(&m).unwrap();
    assert_eq!(r.bytes, [1, 2, 3, 0, 255]);
    assert_eq!((r.num("seq"), r.num("w"), r.text("codec").as_deref(), r.text("t").as_deref()), (Some(3.0), Some(4.0), Some("png"), Some("a\"b")));
    assert!(r.num("missing").is_none());
    assert!(crate::frames::decode_record(&m[..2]).is_err());
    assert!(crate::frames::decode_record(&m[..20]).is_err());
    let empty = crate::frames::decode_record(&crate::frames::encode_record("{}", &[])).unwrap();
    assert!(empty.bytes.is_empty());
    // a record bigger than a frame is split and put back together by the channel
    let big = vec![7u8; 3 << 20];
    let rec = crate::frames::decode_record(&crate::frames::encode_record("{\"seq\":0}", &big)).unwrap();
    assert_eq!(rec.bytes.len(), big.len());
}

#[test]
fn frames_request_arguments_match_the_services_vocabulary() {
    use crate::frames::Request;
    assert_eq!(Request { window: Some(2), scale: Some(0.5), raw: false, codec: None, full_chroma: false, n: Some(1), fps: None, cap: false, credits: None }.args(), "window=2 scale=0.5 codec=png once=1");
    assert_eq!(Request { window: None, scale: None, raw: true, codec: None, full_chroma: false, n: Some(8), fps: Some(20.0), cap: false, credits: None }.args(), "codec=raw n=8 fps=20");
    assert_eq!(Request::default().args(), "codec=png");
    let mut video = Request { codec: Some("hevc"), cap: true, ..Default::default() };
    assert_eq!(video.args(), "codec=hevc cap=1");
    video.full_chroma = true;
    assert_eq!(video.args(), "codec=hevc cap=1 chroma=444");
}

#[test]
fn app_commands_split_words_from_arguments_and_keep_spaces() {
    let argv: Vec<String> = ["tweak", "apply", "path=a.b", "splash={padding: 20}", "--x=1", "=odd", "all"].iter().map(|s| s.to_string()).collect();
    let (words, kv) = crate::app::split_args(&argv);
    assert_eq!(words, ["tweak", "apply", "=odd", "all"]);
    assert_eq!(kv[1], ("splash".to_string(), "{padding: 20}".to_string()));
    assert_eq!(kv[2].0, "x");
    let line = crate::app::request_line(&words[..2], &kv);
    let req = Req::parse(&line);
    assert_eq!((req.cmd.as_str(), req.pos.as_slice()), ("tweak", &["apply".to_string()][..]));
    assert_eq!(req.get("splash"), Some("{padding: 20}"));
    // control characters survive the JSON request
    let req = Req::parse(&crate::app::request_line(&["text".to_string()], &[("t".to_string(), "a\tb\u{1b}c \"q\"".to_string())]));
    assert_eq!(req.get("t"), Some("a\tb\u{1b}c \"q\""));
    // a window id is told from a window title that mentions one
    assert_eq!(crate::app::drawn_window_ids("{\"app\":\"x\",\"w\":[{\"i\":0,\"t\":\"say \\\"i\\\":9\",\"pass_dpi\":1.5},{\"i\":7,\"pass_dpi\":0},{\"i\":12,\"pass_dpi\":2}],\"closed\":[{\"i\":3,\"pass_dpi\":2}]}"), vec![0, 12]);
    assert!(crate::app::drawn_window_ids("{\"err\":\"x\"}").is_empty());
}

#[test]
fn app_cmd_goes_through_with_words_and_arguments() {
    let (lines, err) = run_app(&["echo", "one", "t=hello world"]);
    assert!(!err);
    assert_eq!(lines, ["{\"cmd\":\"echo\",\"pos\":1,\"t\":\"hello world\"}"]);
    let (lines, err) = run_app(&["nope"]);
    assert!(err && lines[0].contains("unknown command"));
}

#[test]
fn a_routed_capture_gives_each_frame_to_the_callers_writer() {
    shared();
    let client = Client::connect(&std::process::id().to_string()).unwrap();
    for (command, want) in [
        ("grab w=2", vec!["PNG2-0"]),
        ("gseq n=2 w=1", vec!["PNG1-0", "PNG1-1"]),
        ("gq", vec!["PNG0-0", "PNG2-0"]),
        ("tweak grab", vec!["PNG1-0"]),
    ] {
        let words = command.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let mut got = Vec::new();
        let mut lines = Vec::new();
        let failed = crate::app::run_capture(&client, &words, &mut |r| {
            got.push(String::from_utf8(r.bytes.clone()).unwrap());
            Ok(format!("owned-{}.png", got.len()).into())
        }, &mut |line| { lines.push(line.to_owned()); true }).unwrap();
        assert!(!failed, "{command}: {lines:?}");
        assert_eq!(got, want);
        assert!(lines[0].contains("owned-1.png"));
        if command == "gq" { assert!(lines[0].contains(r#""quit":1"#)); }
    }
    let mut why = String::new();
    assert!(crate::app::run_capture(&client, &["w=2".into(), "rec".into()], &mut |_| panic!("unexpected write"),
        &mut |line| { why.push_str(line); true }).unwrap());
    assert!(why.contains("finite frame capture"));
    for args in [["rec", "seconds=NaN"], ["rec", "fps=inf"]] {
        let (lines, err) = run_app(&args);
        assert!(err && lines[0].contains("positive finite"));
    }
}

#[test]
fn grab_writes_the_png_on_the_clients_side() {
    let dir = scratch("grab");
    let file = dir.join("one.png");
    let (lines, err) = run_app(&["grab", "w=2", &format!("out={}", file.display())]);
    assert!(!err, "{lines:?}");
    assert_eq!(std::fs::read(&file).unwrap(), b"PNG2-0");
    assert!(lines[0].contains("\"w\":2") && lines[0].contains("\"sz\":[4,3]") && lines[0].contains("\"capture_ms\":1.500") && lines[0].contains(&file.display().to_string()), "{lines:?}");
    // the default folder is the client's temp dir, app-pid named, numbered past what is there
    let (a, _) = run_app(&["grab"]);
    let (b, _) = run_app(&["tweak", "grab"]);
    let path = |l: &str| l.split("\"png\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    let (pa, pb) = (path(&a[0]), path(&b[0]));
    assert!(pa.contains(&format!("makepad-remote-test-{}", std::process::id())) && pa.ends_with(".png"), "{pa}");
    assert_ne!(pa, pb);
    assert_eq!(std::fs::read(&pa).unwrap(), b"PNG1-0");
    let _ = std::fs::remove_file(&pa);
    let _ = std::fs::remove_file(&pb);
    let _ = std::fs::remove_dir(std::path::Path::new(&pa).parent().unwrap());
    // a failure on the app's side is an error line
    let (lines, err) = run_app(&["grab", "w=99"]);
    assert!(err && lines[0].contains("no window 99"), "{lines:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gseq_writes_n_frames_with_timings_and_validates() {
    let dir = scratch("gseq");
    let (lines, err) = run_app(&["gseq", "n=3", "every_ms=20", &format!("out={}", dir.display())]);
    assert!(!err, "{lines:?}");
    let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["grab-w1-00001.png", "grab-w1-00002.png", "grab-w1-00003.png"]);
    assert_eq!(std::fs::read(dir.join("grab-w1-00003.png")).unwrap(), b"PNG1-2");
    assert!(lines[0].contains("\"n\":3,\"every_ms\":20") && lines[0].contains("\"scheduled_ms\":40,\"pixels_ms\":41.500"), "{lines:?}");
    // later sequences continue the numbering
    let (_, err) = run_app(&["gseq", "n=2", &format!("out={}", dir.display())]);
    assert!(!err);
    assert!(dir.join("grab-w1-00005.png").exists());
    // more than 64 frames, and a span over 60 s, are paced through, never refused; gseq pins
    // every frame it wrote, so all 65 stay on disk
    let expected: Vec<String> = (1..=65).map(|i| format!("grab-w1-{i:05}.png")).collect();
    for every_ms in ["every_ms=20", "every_ms=1000"] {
        let long = scratch("gseq65");
        let (lines, err) = run_app(&["gseq", "n=65", every_ms, &format!("out={}", long.display())]);
        assert!(!err, "{every_ms}: {lines:?}");
        let mut names: Vec<String> = std::fs::read_dir(&long).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, expected, "{every_ms}");
        if every_ms == "every_ms=1000" {
            assert!(lines[0].contains("\"n\":65,\"every_ms\":1000") && lines[0].contains("\"scheduled_ms\":64000"), "{lines:?}");
        }
        let _ = std::fs::remove_dir_all(&long);
    }
    // no frames, too fast or too slow a gap: refused before anything is asked of the app
    for bad in [&["gseq", "n=0"][..], &["gseq", "every_ms=7"], &["gseq", "every_ms=60001"]] {
        let (lines, err) = run_app(bad);
        assert!(err && lines.len() == 1 && lines[0].starts_with("{\"err\":\"gseq "), "{bad:?}: {lines:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gq_grabs_every_window_then_quits() {
    let (lines, err) = run_app(&["gq"]);
    assert!(!err, "{lines:?}");
    assert!(lines[0].starts_with("{\"png\":[") && lines[0].ends_with("],\"quit\":1}"), "{lines:?}");
    // the two windows of `status` that drew (0 and 2), not the title, the one that never drew or the closed one
    assert_eq!(lines[0].matches("grab-w").count(), 2, "{lines:?}");
    let files: Vec<String> = lines[0].split('"').filter(|s| s.contains("grab-w")).map(str::to_string).collect();
    assert!(files[0].contains("grab-w0-") && files[1].contains("grab-w2-"));
    for f in files {
        let _ = std::fs::remove_file(&f);
        // best effort: the folder goes too once the other tests are done with it
        let _ = std::fs::remove_dir(std::path::Path::new(&f).parent().unwrap());
    }
}

#[test]
fn loopback_carrier_requires_its_token_and_end_lines_carry_host_fields() {
    let ep = Endpoint::new("loop-test");
    ep.register_cmd(dispatch);
    ep.set_end_fields(|s| s.push_str(",\"user_seq\":7"));
    let token = crate::carrier::loopback::new_token().unwrap();
    assert_eq!(token.len(), 64);
    let addr = crate::carrier::loopback::serve(&ep, &token).unwrap().to_string();
    let good = Client::new(Target::Loopback(addr.clone(), token.clone()), "good");
    let mut lines = good.cmd("ping").unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), "{\"pong\":1}");
    assert!(lines.next().is_none());
    let end = lines.end().unwrap().to_string();
    assert!(end.starts_with("{\"end\":\"ping\"") && end.ends_with(",\"user_seq\":7}"), "{end}");
    for wrong in [String::new(), "0".repeat(64), token[..63].to_string()] {
        let bad = Client::new(Target::Loopback(addr.clone(), wrong), "bad");
        match bad.cmd("ping") {
            Err(Error::Refused(_, why)) => assert!(why.contains("token"), "{why}"),
            _ => panic!("a peer without the token must be refused"),
        }
    }
    assert!(crate::carrier::loopback::dial("10.77.0.3:80").is_err(), "only loopback is dialled");
}

/// A client of the endpoint's own process over the loopback carrier (Windows' local carrier, with
/// no peer credentials) is known as that process, as over a Unix socket (`asker_pid`): a run's end
/// turns away at once what the ending run asks its own inspect there too. Its HELLO carries the
/// process's own secret, which a client sends only to an address this process serves. A peer with
/// no secret, or another one, is no known process.
#[test]
fn a_loopback_client_of_its_own_process_is_known_as_it() {
    fn asked(req: &Req, out: &mut Out) {
        if req.cmd == "pid" {
            out.line(&crate::cmd::asker_pid().to_string());
        }
    }
    let ep = Endpoint::new("makepad-remote-own-test");
    ep.register_cmd(asked);
    let token = crate::carrier::loopback::new_token().unwrap();
    let addr = crate::carrier::loopback::serve(&ep, &token).unwrap().to_string();
    let own = Client::new(Target::Loopback(addr.clone(), token.clone()), "client");
    assert_eq!(own.cmd("pid").unwrap().next().unwrap().unwrap(), std::process::id().to_string());
    assert_eq!(crate::carrier::loopback::own_secret_for("127.0.0.1:9"), "", "no secret goes to an address this process does not serve");
    for claim in [String::new(), "0".repeat(64)] {
        let (mut car, _keep) = crate::carrier::loopback::dial(&addr).unwrap();
        let hello = Hello { name: "other".into(), link_id: "o".into(), token: token.clone(), own: claim.clone(), ..Hello::default() };
        let ok = hello::client_handshake(&mut car.reader, &mut *car.writer, &hello).unwrap();
        let conn = Conn::start(Io { reader: car.reader, writer: car.writer, shutdown: car.shutdown }, ok, true, None, Hooks::default());
        let ch = conn.open("cmd", "").unwrap();
        ch.send(b"pid".to_vec()).unwrap();
        let answer = String::from_utf8(data(&ch)).unwrap();
        assert_eq!(answer.lines().next(), Some("0"), "a peer that claims {claim:?} is no known process");
    }
}

#[test]
fn an_ask_given_up_closes_its_request_at_the_far_end() {
    // a routed request that answers only `quick` at once and holds anything else open, as a `watch` does
    let ep = Endpoint::new("ask-while-test");
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
    let closed_tx = Arc::new(Mutex::new(closed_tx));
    ep.register("route", 1, Arc::new(move |_, open| {
        let closed = closed_tx.clone();
        std::thread::spawn(move || {
            while let Some(ev) = open.channel.recv() {
                match ev {
                    Event::Data(d) if d == b"quick" => {
                        let _ = open.channel.send(b"{\"fast\":1}\n{\"end\":1}\n".to_vec());
                    }
                    Event::Closed(..) => break,
                    _ => {}
                }
            }
            let _ = closed.lock().unwrap().send(());
        });
        Ok(())
    }));
    let token = crate::carrier::loopback::new_token().unwrap();
    let addr = crate::carrier::loopback::serve(&ep, &token).unwrap().to_string();
    let client = Client::new(Target::Loopback(addr, token), "t");
    let mut lines = Vec::new();
    let answered = crate::hub::ask_while(&client, "box:1", "cmd", "", "quick", &mut |l| { lines.push(l.to_string()); true }, &|| true);
    assert_eq!(answered, Ok(Some(false)));
    assert_eq!(lines, ["{\"fast\":1}"]);
    closed_rx.recv_timeout(WAIT).expect("the answered request closed");
    // the far end holds this one: once `keep` says no the ask ends and the far end sees its close
    let t = std::time::Instant::now();
    let answered = crate::hub::ask_while(&client, "box:1", "cmd", "", "watch", &mut |_| true, &|| t.elapsed() < Duration::from_millis(100));
    assert_eq!(answered, Ok(None));
    assert!(t.elapsed() < Duration::from_secs(2), "gave up after {:?}", t.elapsed());
    closed_rx.recv_timeout(WAIT).expect("the given-up request closed at the far end");
}

#[test]
fn a_request_past_its_timeout_is_closed_and_the_connection_goes_on() {
    let ep = Endpoint::new("timeout-test");
    ep.register_cmd(|req, out| match req.cmd.as_str() {
        "slow" => {
            std::thread::sleep(Duration::from_millis(600));
            out.line("{\"late\":1}");
        }
        _ => out.line("{\"fast\":1}"),
    });
    let token = crate::carrier::loopback::new_token().unwrap();
    let addr = crate::carrier::loopback::serve(&ep, &token).unwrap().to_string();
    let client = Client::new(Target::Loopback(addr, token), "t");
    client.set_timeout(Some(Duration::from_millis(100)));
    let mut lines = client.cmd("slow").unwrap();
    assert!(matches!(lines.next(), Some(Err(Error::Timeout))));
    assert!(lines.next().is_none());
    // the same connection answers the next request in time
    let first = client.cmd("quick").unwrap().next().unwrap().unwrap();
    assert_eq!(first, "{\"fast\":1}");
    // no timeout set: it waits for the slow one
    client.set_timeout(None);
    assert_eq!(client.cmd("slow").unwrap().next().unwrap().unwrap(), "{\"late\":1}");
}

/// The served ends of connections to the Unix socket at `path` this process holds (Linux): an
/// accepted socket carries its listener's path in /proc/net/unix, and this process holds it when
/// one of its descriptors names its inode. A served end closes on its client's EOF: one still
/// open is a descriptor this side kept, or one its client did.
#[cfg(target_os = "linux")]
fn served_on(path: &std::path::Path) -> usize {
    const ACCEPTING: u32 = 1 << 16; // __SO_ACCEPTCON: the listener itself
    let held: std::collections::HashSet<String> = std::fs::read_dir("/proc/self/fd").unwrap().flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok()?.to_str()?.strip_prefix("socket:[")?.strip_suffix(']').map(str::to_string))
        .collect();
    std::fs::read_to_string("/proc/net/unix").unwrap().lines().skip(1).filter(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() >= 8 && f[7] == path.to_str().unwrap() && u32::from_str_radix(f[3], 16).is_ok_and(|flags| flags & ACCEPTING == 0) && held.contains(f[6])
    }).count()
}

/// The master's control socket serves thousands of short requests (a lease client's beat, the
/// CLI): every connection's descriptors must go when the client does. Counted on a socket of its
/// own, never the process's descriptors, which every test running beside it opens and closes:
/// that count failed with no descriptor of this test kept (11-06).
#[cfg(target_os = "linux")]
#[test]
fn served_connections_release_their_descriptors() {
    let ep = Endpoint::new("makepad-remote-fd-test");
    ep.register_cmd(app_dispatch);
    let sock = std::env::temp_dir().join(format!("mpr-fd-{}.sock", std::process::id()));
    crate::carrier::unix::listen_at(&ep, &sock).unwrap();
    let round = |n: usize| {
        for _ in 0..n {
            let c = Client::new(Target::Unix(sock.clone()), "fd-test");
            let mut lines = c.cmd("ping").unwrap();
            assert!(lines.next().unwrap().unwrap().starts_with("{\"pong\":1"));
            drop(lines);
            drop(c);
        }
    };
    let closed = || {
        // the server side closes on the peer's EOF, on its own threads
        let t = std::time::Instant::now();
        while served_on(&sock) > 0 && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50));
        }
        served_on(&sock)
    };
    // a connection held open is counted, and its end goes with it
    let held = Client::new(Target::Unix(sock.clone()), "fd-test");
    assert!(held.cmd("ping").unwrap().next().unwrap().unwrap().starts_with("{\"pong\":1"));
    assert_eq!(served_on(&sock), 1, "an open connection's served end");
    drop(held);
    assert_eq!(closed(), 0, "one request");
    round(3000);
    assert_eq!(closed(), 0, "3000 requests");
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn req_wire_round_trip() {
    use crate::cmd::Req;
    let r = Req { cmd: "ui".into(), pos: vec!["find".into(), "".into()], kv: vec![("app".into(), "a:b 1".into()), ("cmd".into(), "x".into()), ("e".into(), "".into())] };
    let w = r.to_wire();
    let b = Req::from_wire(&w).unwrap();
    assert_eq!((b.cmd.as_str(), b.pos.clone(), b.kv.clone()), (r.cmd.as_str(), r.pos.clone(), r.kv.clone()));
    assert!(Req::from_wire(&w[..w.len() - 1]).is_none());
    assert!(Req::from_wire(b"2:ui").is_none());
}

/// A run whose TMPDIR is deep is still reached: a test's own home under a lease's scratch dir
/// made one 121 bytes long, its socket there could not be bound, and a capture of its JIT waited
/// a jitlegs leg out to twice its time (11-05). A child of this test binary listens with such a
/// TMPDIR and says where.
#[test]
fn a_run_with_a_deep_tmpdir_is_reached() {
    use std::io::BufRead;
    crate::carrier::unix::use_test_root();
    if std::env::var_os("MAKEPAD_REMOTE_DEEP_CHILD").is_some() {
        let ep = Endpoint::new("makepad-remote-deep");
        ep.register_cmd(dispatch);
        let sock = ep.listen_unix("").unwrap();
        println!("deep socket {}", sock.display());
        // serves until the parent says so (a line, or its stdin's end)
        let _ = std::io::stdin().read_line(&mut String::new());
        return;
    }
    let base = std::env::temp_dir().join(format!("makepad-remote-deep-{}", std::process::id()));
    let deep = base.join("lease").join("d".repeat(120)).join("tmp");
    std::fs::create_dir_all(&deep).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::a_run_with_a_deep_tmpdir_is_reached", "--nocapture", "--test-threads=1"])
        .env("MAKEPAD_REMOTE_DEEP_CHILD", "1")
        .env("TMPDIR", &deep)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // every wait on the child has a deadline: a hang is a failure that says where (one held a lane's
    // test lease idle until it was cancelled). Its lines come over a thread of their own.
    let (lines_to, lines) = std::sync::mpsc::channel::<String>();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for l in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if lines_to.send(l).is_err() {
                break;
            }
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let said = loop {
        match lines.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            // (after libtest's "test <name> ... ", on the same line: the child runs with one thread)
            Ok(l) => match l.split_once("deep socket ") {
                Some((_, s)) => break Some(s.to_string()),
                None => continue,
            },
            Err(_) => break None,
        }
    };
    let Some(said) = said else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the child named no socket within 60 s");
    };
    let sock = std::path::PathBuf::from(said);
    assert!(!sock.starts_with(&deep) && sock.starts_with(crate::carrier::unix::socket_dir()), "{}", sock.display());
    let app = crate::discovery::apps().into_iter().find(|a| a.pid == child.id()).expect("its discovery file");
    assert_eq!((app.socket.as_str(), app.unreachable()), (sock.to_str().unwrap(), None));
    let lines: Vec<String> = Client::new(Target::Unix(sock.clone()), "deep-test").cmd("ping").unwrap().map_while(Result::ok).collect();
    assert_eq!(lines.first().map(String::as_str), Some("{\"pong\":1}"));
    // a line ends it, not the pipe's end alone: a process another test spawned meanwhile can hold a
    // copy of the pipe's write end until it execs
    let mut stdin = child.stdin.take().unwrap();
    let _ = writeln!(stdin, "end");
    drop(stdin);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the child still ran 30 s after it was told to end");
    };
    assert!(status.success());
    assert!(!sock.exists(), "its socket goes with it");
    std::fs::remove_dir_all(&base).unwrap();
}

/// A command over the Unix socket names who sent it: the agent its client says it is, and its
/// process, from the socket's credentials (not from anything the client says). A `session
/// relaunch` and a click injected into a window's caption name who asked (three apps
/// restarted for a landing, and apps closed by their caption, and nothing said by whom, 11-06).
/// A client of the endpoint's own process is known as that process (`asker_pid`): a run's end
/// turns away at once what the ending run asks its own inspect.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_command_names_the_agent_that_sent_it() {
    fn asked(req: &Req, out: &mut Out) {
        match req.cmd.as_str() {
            "pid" => out.line(&crate::cmd::asker_pid().to_string()),
            _ => out.line(&crate::cmd::asked_by().unwrap_or_default()),
        }
    }
    let ep = Endpoint::new("makepad-remote-agent-test");
    ep.register_cmd(asked);
    let sock = std::env::temp_dir().join(format!("mpr-agent-{}.sock", std::process::id()));
    crate::carrier::unix::listen_at(&ep, &sock).unwrap();
    let me = crate::procs::said(std::process::id());
    let agent = Client::new(Target::Unix(sock.clone()), &format!("{}LANE7", crate::cmd::AGENT_CLIENT));
    assert_eq!(agent.cmd("who").unwrap().next().unwrap().unwrap(), format!("agent LANE7, {me}"));
    let other = Client::new(Target::Unix(sock.clone()), "client");
    assert_eq!(other.cmd("who").unwrap().next().unwrap().unwrap(), me);
    assert_eq!(other.cmd("pid").unwrap().next().unwrap().unwrap(), std::process::id().to_string());
    assert_eq!(crate::cmd::asked_by(), None, "no command is answered on this thread");
    assert_eq!(crate::cmd::asker_pid(), 0);
    assert!(me.starts_with(&format!("pid {} ", std::process::id())), "{me}");
    drop((agent, other));
    let _ = std::fs::remove_file(&sock);
}

/// Who a process is, natively: its name and its parents' (a quit signal's sender and an inspect
/// client are said so), and a process that is gone says so.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_process_is_said_with_its_parents() {
    let me = crate::procs::process(std::process::id()).expect("this process runs");
    let exe = std::env::current_exe().unwrap();
    let file = exe.file_name().unwrap().to_string_lossy().into_owned();
    // (the kernel's name is the executable's file name, cut to its length)
    assert!(!me.name.is_empty() && file.starts_with(&me.name), "{} is {file}", me.name);
    assert_eq!(me.ppid, std::os::unix::process::parent_id());
    let said = crate::procs::said(std::process::id());
    assert!(said.starts_with(&format!("pid {} {}", std::process::id(), me.name)), "{said}");
    assert!(said.contains(&format!(", from {} ", me.ppid)) || me.ppid <= 1, "its parent is named: {said}");
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let gone = child.id();
    child.wait().unwrap();
    assert_eq!(crate::procs::said(gone), format!("pid {gone} (gone already)"));
}
