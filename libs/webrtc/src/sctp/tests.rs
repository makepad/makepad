use super::*;

const PORT: u16 = 5000;
const PEER: u16 = 5010;
const KEY: [u8; 32] = [9; 32];

fn responder() -> Sctp {
    Sctp::responder(PORT, KEY, 0)
}

#[test]
fn sctp_initiator_opens() {
    let mut client = Sctp::initiator(PEER, PORT, [0; 8], 0);
    let mut server = responder();
    for (start, kind) in [(0, "INIT"), (1000, "COOKIE ECHO")] {
        assert_eq!(client.next_timeout(), Some(0), "{kind} ready");
        let lost = client.transmit(start).unwrap();
        assert_eq!(client.next_timeout(), Some(start + 1000), "{kind} T1");
        assert!(client.transmit(start + 999).is_none());
        let retry = client.transmit(start + 1000).unwrap();
        assert_eq!(retry, lost, "{kind} retransmission");
        assert_eq!(client.next_timeout(), Some(start + 3000), "{kind} backoff");
        assert_eq!(client.poll(), None, "wait for COOKIE ACK");
        server.receive(&retry, start + 1000);
        let reply = server.transmit(start + 1000).unwrap();
        client.receive(&reply, start + 1000);
    }
    assert_eq!(server.poll(), Some(SctpEvent::Open));
    assert_eq!(client.poll(), Some(SctpEvent::Open));
    fn deliver(sender: &mut Sctp, receiver: &mut Sctp, bytes: &[u8]) {
        sender.send(0, true, bytes).unwrap();
        while let Some(packet) = sender.transmit(2000) {
            receiver.receive(&packet, 2000);
        }
        assert_eq!(receiver.poll(), Some(SctpEvent::Message { stream: 0, binary: true, bytes: bytes.to_vec() }));
    }
    deliver(&mut client, &mut server, b"request");
    deliver(&mut server, &mut client, b"answer");
}

fn init(params: &[u8]) -> Init<'_> {
    Init {
        tag: 1234,
        tsn: u32::MAX - 99,
        outbound: u16::MAX,
        inbound: 8,
        window: RECEIVE_WINDOW as u32,
        params,
    }
}

fn initiate(server: &mut Sctp, i: Init<'_>, now: u64) -> (Cookie, Vec<u8>) {
    server.receive(&packet(PEER, PORT, 0, &[Chunk::Init(i)]), now);
    let wire = server.transmit(now).unwrap();
    let ack = Packet::parse(&wire).unwrap();
    assert_eq!(
        (ack.src, ack.dst, ack.tag),
        (PORT, PEER, i.tag),
        "INIT ACK header"
    );
    let Some(Chunk::InitAck(reply)) = ack.chunks().next() else {
        panic!("expected INIT ACK");
    };
    assert_eq!(
        (reply.inbound, reply.outbound, reply.window),
        (u16::MAX, i.inbound, RECEIVE_WINDOW as u32)
    );
    let state = Records(reply.params).next().unwrap().unwrap();
    assert_eq!(state.kind, 7, "state cookie");
    let initiator = Cookie {
        local_tag: i.tag,
        peer_tag: reply.tag,
        local_tsn: i.tsn,
        peer_tsn: reply.tsn,
        peer_window: reply.window,
        outbound: i.outbound.min(reply.inbound),
        peer_outbound: reply.outbound,
        local_port: PEER,
        peer_port: PORT,
        created: now,
    };
    (initiator, state.value.to_vec())
}

#[test]
fn sctp_cookie_handshake_keeps_no_state_before_echo() {
    let mut server = responder();
    // Two large reports fit. The next report overflows, a smaller one fits,
    // and the overflowing stop-and-report parameter ends processing.
    let large = [0x55; 497];
    let mut offered = Vec::new();
    for (kind, value) in [
        (0xc001, large.as_slice()),
        (0xc002, &large),
        (0xc003, &[3; 32]),
        (0xc004, b"x"),
        (0x4005, &[5; 32]),
        (0xc006, b"y"),
    ] {
        put_tlv(&mut offered, kind, value);
    }
    server.receive(&packet(PEER, PORT, 0, &[Chunk::Init(init(&offered))]), 0);
    let wire = server
        .transmit(0)
        .expect("oversized reports still get an INIT ACK");
    assert!(wire.len() <= PATH_MTU, "padded INIT ACK fits path MTU");
    let ack = Packet::parse(&wire).unwrap();
    let Some(Chunk::InitAck(reply)) = ack.chunks().next() else {
        panic!("expected INIT ACK");
    };
    let mut returned = Records(reply.params).map(Result::unwrap);
    let cookie = returned.next().expect("state cookie");
    assert_eq!(cookie.kind, 7);
    let reports: Vec<_> = returned.map(|p| (p.kind, p.value)).collect();
    let expected: Vec<_> = Records(&offered)
        .map(Result::unwrap)
        .filter(|p| matches!(p.kind, 0xc001 | 0xc002 | 0xc004))
        .map(|p| (8, p.raw))
        .collect();
    assert_eq!(
        reports, expected,
        "every fitting report contains the whole original parameter"
    );
    assert_eq!(server.dropped(), 2, "only the two omitted reports count");
    let echo = packet(PEER, PORT, reply.tag, &[Chunk::CookieEcho(cookie.value)]);
    let mut params = Vec::new();
    for k in [5, 6, 9, 11, 12, 0x8008, 0x8001, 0xc000, 0x4003, 0xc002] {
        put_tlv(&mut params, k, &[]);
    }
    for n in 1..1000 {
        let i = Init {
            tag: n,
            ..init(&params)
        };
        server.receive(&packet(PEER, PORT, 0, &[Chunk::Init(i)]), n as u64);
        let wire = server.transmit(n as u64).unwrap();
        let ack = Packet::parse(&wire).unwrap();
        let Some(Chunk::InitAck(i)) = ack.chunks().next() else {
            panic!("expected INIT ACK");
        };
        let reports: Vec<_> = Records(i.params)
            .flatten()
            .skip(1)
            .map(|p| (p.kind, u16_at(p.value, 0)))
            .collect();
        assert_eq!(
            reports,
            [(8, 0xc000), (8, 0x4003)],
            "skip, stop and report parameter actions"
        );
        assert!(
            server.assoc.is_none() && server.poll().is_none(),
            "no per-INIT state"
        );
    }
    for expected in [Some(SctpEvent::Open), None] {
        server.receive(&echo, 1000);
        assert_eq!(server.poll(), expected, "first cookie opens once");
        assert!(matches!(
            Packet::parse(&server.transmit(1000).unwrap())
                .unwrap()
                .chunks()
                .next(),
            Some(Chunk::CookieAck)
        ));
    }
    server.receive(&packet(PEER, PORT, 0, &[Chunk::Init(init(&[]))]), 1001);
    assert!(server.transmit(1001).is_none(), "restart ignored");
}

#[test]
fn sctp_bad_cookie_ignored() {
    let mut server = responder();
    let (peer, cookie) = initiate(&mut server, init(&[]), 20);
    let mut corrupt = cookie.clone();
    corrupt[3] ^= 1;
    for (port, tag, body, now) in [
        (PEER, peer.peer_tag, &corrupt, 20),
        (PEER, !peer.peer_tag, &cookie, 20),
        (PEER + 1, peer.peer_tag, &cookie, 20),
        (PEER, peer.peer_tag, &cookie, 60_020),
        (PEER, peer.peer_tag, &cookie, 19),
    ] {
        server.receive(&packet(port, PORT, tag, &[Chunk::CookieEcho(body)]), now);
        assert!(
            server.transmit(now).is_none() && server.poll().is_none() && server.assoc.is_none(),
            "bad cookie has no effects"
        );
    }
    assert_eq!(server.dropped(), 5);
}

impl Sctp {
    fn from_init_ack(c: Cookie) -> Self {
        let mut s = Self::responder(c.local_port, KEY, c.created);
        s.assoc = Some(Association::new(c, c.created));
        s
    }
}

fn pair() -> (Sctp, Sctp) {
    let mut receiver = responder();
    let (peer, cookie) = initiate(&mut receiver, init(&[]), 0);
    receiver.receive(
        &packet(PEER, PORT, peer.peer_tag, &[Chunk::CookieEcho(&cookie)]),
        0,
    );
    assert_eq!(receiver.poll(), Some(SctpEvent::Open));
    assert!(matches!(
        Packet::parse(&receiver.transmit(0).unwrap())
            .unwrap()
            .chunks()
            .next(),
        Some(Chunk::CookieAck)
    ));
    (Sctp::from_init_ack(peer), receiver)
}

#[test]
fn sctp_message_round_trip_sizes() {
    let (mut left, mut right) = pair();
    for (index, n) in [0, 1, 1150, 16000, 65536].into_iter().enumerate() {
        for binary in [false, true] {
            let bytes: Vec<_> = (0..n).map(|i| (i * 17) as u8).collect();
            let (sender, receiver) = if binary {
                (&mut left, &mut right)
            } else {
                (&mut right, &mut left)
            };
            let stream = index as u16;
            sender.send(stream, binary, &bytes).unwrap();
            let mut now = index as u64 * 10000 + u64::from(binary) * 5000;
            while sender.writable() != SEND_BUFFER {
                while let Some(p) = sender.transmit(now) {
                    assert!(p.len() <= PATH_MTU, "DATA fits DTLS payload");
                    receiver.receive(&p, now);
                    if let Some(sack) = receiver.transmit(now) {
                        assert!(sack.len() <= PATH_MTU, "SACK fits DTLS payload");
                        sender.receive(&sack, now);
                    }
                }
                now += 200;
                if let Some(sack) = receiver.transmit(now) {
                    sender.receive(&sack, now);
                }
                assert!(now < (index as u64 + 1) * 10000, "round trip made progress");
            }
            assert_eq!(
                receiver.poll(),
                Some(SctpEvent::Message {
                    stream,
                    binary,
                    bytes
                })
            );
            assert_eq!(receiver.poll(), None, "delivered only once");
        }
    }
    assert_eq!(
        right.send(8, true, b"x"),
        Err(SendError::Invalid),
        "negotiated outbound limit"
    );
    assert_eq!(
        left.send(0, false, &[0; MAX_MESSAGE + 1]),
        Err(SendError::Invalid),
        "SDP size limit"
    );
}

#[test]
fn sctp_loss_reorder_duplicate() {
    use makepad_fuzz::Rng;
    use std::collections::BTreeMap;
    let (mut sender, mut receiver) = pair();
    for s in [&mut sender, &mut receiver] {
        s.assoc.as_mut().unwrap().set_sequences(0, u16::MAX - 1);
    }
    let expected: Vec<Vec<u8>> = (0..64)
        .map(|msg| (0..16 * 1024).map(|i| (i ^ msg) as u8).collect())
        .collect();
    for msg in &expected {
        sender.send(0, true, msg).unwrap();
    }
    assert_eq!(
        sender.send(0, true, &[]),
        Err(SendError::Full),
        "whole queue stays intact"
    );
    let mut received = 0;
    let mut rng = Rng::new(9260);
    let mut net = BTreeMap::new();
    let mut serial = 0;
    let mut now = 1u64;
    let mut cum = receiver.assoc.as_ref().unwrap().rx.cum;
    let mut lost = 0;
    let mut duplicated = 0;
    let mut reordered = false;
    let mut highest_arrived = 0;
    while received < expected.len() || sender.writable() != SEND_BUFFER || !net.is_empty() {
        for (to_receiver, side) in [(true, &mut sender), (false, &mut receiver)] {
            while let Some(wire) = side.transmit(now) {
                if rng.one_in(10) {
                    lost += 1;
                    continue;
                }
                let due = now + 1 + rng.below(9) as u64;
                if rng.one_in(16) {
                    duplicated += 1;
                    serial += 1;
                    net.insert((due + 1, serial), (to_receiver, wire.clone()));
                }
                serial += 1;
                net.insert((due, serial), (to_receiver, wire));
            }
        }
        now = [
            net.first_key_value().map(|(k, _)| k.0),
            sender.next_timeout(),
            receiver.next_timeout(),
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("association remains live")
        .max(now);
        while net.first_key_value().is_some_and(|(k, _)| k.0 <= now) {
            let ((_, index), (to_receiver, p)) = net.pop_first().unwrap();
            reordered |= index < highest_arrived;
            highest_arrived = highest_arrived.max(index);
            if to_receiver {
                receiver.receive(&p, now);
            } else {
                sender.receive(&p, now);
            }
            let next = receiver.assoc.as_ref().expect("receiver stays open").rx.cum;
            assert!(next >= cum, "cumulative TSN never moves backward");
            cum = next;
            assert!(
                sender
                    .assoc
                    .as_ref()
                    .expect("sender stays open")
                    .tx
                    .buffered
                    <= SEND_BUFFER,
                "queued bytes never exceed SEND_BUFFER"
            );
        }
        while let Some(e) = receiver.poll() {
            let SctpEvent::Message {
                stream: 0,
                binary: true,
                bytes,
            } = e
            else {
                panic!("unexpected event");
            };
            assert!(
                expected.get(received) == Some(&bytes),
                "message {received} delivered whole, once and in order"
            );
            received += 1;
        }
        assert!(
            now < 3_600_000,
            "transfer completes under deterministic loss"
        );
    }
    assert!(cum > u64::from(u32::MAX), "transfer crosses TSN wrap");
    assert!(
        lost > 0 && duplicated > 0 && reordered,
        "all network faults exercised"
    );
    assert_eq!(received * 16 * 1024, 1 << 20, "one MiB delivered");
}

#[test]
fn sctp_zero_window_recovers() {
    let (mut sender, mut receiver) = pair();
    let msg = vec![1; MAX_MESSAGE];
    for _ in 0..RECEIVE_WINDOW / MAX_MESSAGE {
        sender.send(0, true, &msg).unwrap();
    }
    let mut now = 0;
    let mut last_window = u32::MAX;
    while sender.writable() != SEND_BUFFER {
        while let Some(p) = sender.transmit(now) {
            receiver.receive(&p, now);
            if let Some(ack) = receiver.transmit(now) {
                let decoded = Packet::parse(&ack).unwrap();
                if let Some(Chunk::Sack(s)) = decoded.chunks().next() {
                    last_window = s.window;
                }
                sender.receive(&ack, now);
            }
        }
        now += 200;
        if let Some(ack) = receiver.transmit(now) {
            let decoded = Packet::parse(&ack).unwrap();
            if let Some(Chunk::Sack(s)) = decoded.chunks().next() {
                last_window = s.window;
            }
            sender.receive(&ack, now);
        }
        assert!(now < 120_000, "all receive credit consumed");
    }
    assert_eq!(last_window, 0, "unpolled messages close advertised window");
    sender.send(0, true, b"after").unwrap();
    assert!(sender.transmit(now).is_none(), "zero window waits one RTO");
    for _ in 0..MAX_RETRANS + 2 {
        now = sender.assoc.as_ref().unwrap().tx.t3.unwrap();
        let probe = sender.transmit(now).unwrap();
        assert!(
            matches!(
                Packet::parse(&probe).unwrap().chunks().next(),
                Some(Chunk::Data(_))
            ),
            "one probe"
        );
        receiver.receive(&probe, now);
        let ack = receiver.transmit(now).unwrap();
        sender.receive(&ack, now);
        // HEARTBEATs may be due after a backed-off RTO.
        while let Some(p) = sender.transmit(now) {
            assert!(
                !matches!(
                    Packet::parse(&p).unwrap().chunks().next(),
                    Some(Chunk::Data(_))
                ),
                "only one probe per RTO"
            );
            receiver.receive(&p, now);
            if let Some(ack) = receiver.transmit(now) {
                sender.receive(&ack, now);
            }
        }
        assert!(
            sender.assoc.is_some(),
            "answered zero-window probe keeps association alive"
        );
    }
    assert!(matches!(receiver.poll(), Some(SctpEvent::Message { .. })));
    assert!(receiver.transmit(now).is_none(), "a polled message still holds its receive credit");
    receiver.release(MAX_MESSAGE);
    let update = receiver
        .transmit(now)
        .expect("release immediately owes a window-update SACK");
    let decoded = Packet::parse(&update).unwrap();
    assert!(
        matches!(decoded.chunks().next(), Some(Chunk::Sack(Sack { window, .. })) if window == MAX_MESSAGE as u32),
        "freed receive credit advertised"
    );
    sender.receive(&update, now);
    // The window update also releases the outstanding, previously refused probe.
    let retry = sender.transmit(now).unwrap();
    receiver.receive(&retry, now);
    for _ in 1..RECEIVE_WINDOW / MAX_MESSAGE {
        assert!(matches!(receiver.poll(), Some(SctpEvent::Message { .. })));
        receiver.release(MAX_MESSAGE);
    }
    assert_eq!(
        receiver.poll(),
        Some(SctpEvent::Message {
            stream: 0,
            binary: true,
            bytes: b"after".to_vec()
        }),
        "sending resumes"
    );
    receiver.release(5);
    assert_eq!(receiver.poll(), None);

    // The peer can also close its window *after* we put DATA on the wire.
    // It can answer each old-TSN probe without accepting any new bytes.
    let c = fixture_cookie();
    let mut s = Sctp::from_init_ack(c);
    s.send(0, true, &[9; 2 * DATA_PAYLOAD]).unwrap();
    assert!(s.transmit(20).is_some() && s.transmit(20).is_some());
    let closed_window = packet(
        PEER,
        PORT,
        c.local_tag,
        &[Chunk::Sack(Sack {
            cum: c.local_tsn - 1,
            window: 0,
            gaps: &[],
            duplicates: &[],
        })],
    );
    s.receive(&closed_window, 21);
    for _ in 0..MAX_RETRANS + 2 {
        let due = s.assoc.as_ref().unwrap().tx.t3.unwrap();
        let wire = s
            .transmit(due)
            .expect("retry outstanding data as zero-window probe");
        assert!(
            matches!(Packet::parse(&wire).unwrap().chunks().next(), Some(Chunk::Data(d)) if d.tsn == c.local_tsn)
        );
        s.receive(&closed_window, due);
        assert!(
            s.transmit(due).is_none(),
            "answered probe does not release a second DATA at zero window"
        );
    }
}

#[test]
fn sctp_heartbeat_keeps_alive_and_times_out() {
    let (mut left, mut right) = pair();
    let mut now = 0;
    for _ in 0..MAX_RETRANS + 2 {
        let due = left.next_timeout().unwrap();
        assert_eq!(due, now + HEARTBEAT_MS);
        assert!(left.transmit(due - 1).is_none());
        let beat = left.transmit(due).unwrap();
        right.receive(&beat, due);
        let ack = right.transmit(due).unwrap();
        assert!(
            matches!(Packet::parse(&ack).unwrap().chunks().next(), Some(Chunk::HeartbeatAck(info)) if info == due.to_be_bytes())
        );
        now = due + 2;
        left.receive(&ack, now);
    }
    for _ in 0..=MAX_RETRANS {
        now = left.next_timeout().unwrap();
        assert!(
            left.transmit(now).is_some(),
            "heartbeat retries through Association.Max.Retrans"
        );
    }
    now = left.next_timeout().unwrap();
    assert!(left.transmit(now).is_none());
    assert_eq!(left.poll(), Some(SctpEvent::Closed(SctpClose::TimedOut)));
    assert_eq!(left.poll(), None);
    assert_eq!(left.next_timeout(), None);
    assert_eq!(left.send(0, true, b"x"), Err(SendError::Closed));
}

fn fixture_cookie() -> Cookie {
    Cookie {
        local_tag: 333,
        peer_tag: 444,
        local_tsn: 300,
        peer_tsn: 400,
        peer_window: RECEIVE_WINDOW as u32,
        outbound: 8,
        peer_outbound: 8,
        local_port: PORT,
        peer_port: PEER,
        created: 10,
    }
}

fn data(tsn: u32, ssn: u16, bytes: &[u8]) -> Data<'_> {
    Data {
        flags: 3,
        tsn,
        ssn,
        stream: 0,
        ppid: 53,
        bytes,
    }
}

fn fuzz_seeds(out: &mut Vec<Vec<u8>>) {
    let c = fixture_cookie();
    out.push(packet(PEER, PORT, 0, &[Chunk::Init(init(&[]))]));
    out.push(packet(
        PEER,
        PORT,
        c.local_tag,
        &[
            Chunk::CookieEcho(&c.encode(&KEY)),
            Chunk::Data(data(c.peer_tsn, 0, b"chat")),
        ],
    ));
    out.push(packet(
        PEER,
        PORT,
        c.local_tag,
        &[Chunk::Sack(Sack {
            cum: c.local_tsn - 1,
            window: 65536,
            gaps: &[0, 2, 0, 3],
            duplicates: &[0, 0, 1, 45],
        })],
    ));
}

fn fuzz_receive(input: &[u8]) {
    let c = fixture_cookie();
    let mut open = Sctp::from_init_ack(c);
    open.send(0, true, &[1; DATA_PAYLOAD * 3]).unwrap();
    while open.transmit(10).is_some() {}
    for mut endpoint in [responder(), open] {
        endpoint.receive(input, 20);
        while let Some(p) = endpoint.transmit(20) {
            assert!(p.len() <= PATH_MTU && Packet::parse(&p).is_ok());
        }
        while endpoint.poll().is_some() {}
    }
}

static SCTP_PACKETS: makepad_fuzz::Target = makepad_fuzz::Target {
    name: "webrtc_sctp_packets",
    run: fuzz_receive,
    seeds: fuzz_seeds,
    fixup: Some(|p| fix_crc(p)),
    max_len: 65_535,
    smoke_execs: 400,
    ..makepad_fuzz::Target::BASE
};

#[test]
fn sctp_garbage_never_panics() {
    makepad_fuzz::run(&SCTP_PACKETS, &[]);
}

#[test]
fn sctp_control_chunks_and_close_order() {
    let c = fixture_cookie();
    let put =
        |s: &mut Sctp, tag, chunks: &[Chunk<'_>]| s.receive(&packet(PEER, PORT, tag, chunks), 20);
    // Ordered, unordered and unsupported messages in the same TSN space.
    let mut s = responder();
    put(
        &mut s,
        c.local_tag,
        &[
            Chunk::CookieEcho(&c.encode(&KEY)),
            Chunk::Data(data(400, 0, b"a")),
        ],
    );
    let ack = s.transmit(20).unwrap();
    assert!(matches!(
        Packet::parse(&ack).unwrap().chunks().next(),
        Some(Chunk::CookieAck)
    ));
    assert_eq!(s.poll(), Some(SctpEvent::Open));
    let mut expect = vec![b"a".to_vec()];
    for (hi, report, skip) in [
        (0x00, false, false),
        (0x40, true, false),
        (0x80, false, true),
        (0xc0, true, true),
    ] {
        let mut unknown = Vec::new();
        put_tlv(&mut unknown, ((hi | 31) as u16) << 8, b"?");
        let tlv = Records(&unknown).next().unwrap().unwrap();
        let seq = expect.len() as u16;
        put(
            &mut s,
            c.local_tag,
            &[
                Chunk::Data(data(400 + u32::from(seq), seq, b"first")),
                Chunk::Unknown(tlv),
                Chunk::Data(data(401 + u32::from(seq), seq + 1, b"last")),
            ],
        );
        expect.push(b"first".to_vec());
        if skip {
            expect.push(b"last".to_vec());
        }
        let mut reported = false;
        while let Some(wire) = s.transmit(20) {
            let p = Packet::parse(&wire).unwrap();
            if let Chunk::Error(causes) = p.chunks().next().unwrap() {
                let cause = Records(causes).next().unwrap().unwrap();
                assert_eq!(
                    (cause.kind, cause.value),
                    (6, tlv.raw),
                    "unknown chunk echoed in error cause"
                );
                reported = true;
            };
        }
        assert_eq!(reported, report, "unknown chunk report bit");
    }
    put(&mut s, c.local_tag, &[Chunk::Abort(1, &[])]);
    assert!(s.assoc.is_some(), "reflected ABORT requires peer tag");
    put(&mut s, c.peer_tag, &[Chunk::Abort(1, &[])]);
    for bytes in expect {
        assert_eq!(
            s.poll(),
            Some(SctpEvent::Message {
                stream: 0,
                binary: true,
                bytes
            })
        );
    }
    assert_eq!(
        s.poll(),
        Some(SctpEvent::Closed(SctpClose::PeerAbort)),
        "old deliveries precede close"
    );
    assert!(s.transmit(20).is_none());

    let mut s = Sctp::from_init_ack(c);
    put(
        &mut s,
        c.local_tag,
        &[Chunk::ShutdownAck, Chunk::Error(&[])],
    );
    assert_eq!(s.dropped(), 2, "unexpected shutdown ack and ERROR counted");
    put(&mut s, c.local_tag, &[Chunk::ShutdownComplete(0)]);
    assert!(s.assoc.is_some(), "premature SHUTDOWN COMPLETE ignored");
    s.send(0, true, b"last write").unwrap();
    put(&mut s, c.local_tag, &[Chunk::Shutdown(c.local_tsn - 1)]);
    assert_eq!(s.send(0, true, b"later"), Err(SendError::Closed));
    assert!(matches!(
        Packet::parse(&s.transmit(20).unwrap())
            .unwrap()
            .chunks()
            .next(),
        Some(Chunk::Data(_))
    ));
    put(
        &mut s,
        c.local_tag,
        &[Chunk::Sack(Sack {
            cum: c.local_tsn,
            window: 2048,
            gaps: &[],
            duplicates: &[],
        })],
    );
    for t in [20, 1020] {
        assert!(
            matches!(
                Packet::parse(&s.transmit(t).unwrap())
                    .unwrap()
                    .chunks()
                    .next(),
                Some(Chunk::ShutdownAck)
            ),
            "shutdown ack sent and retried"
        );
    }
    put(&mut s, c.peer_tag, &[Chunk::ShutdownComplete(1)]);
    assert_eq!(s.poll(), Some(SctpEvent::Closed(SctpClose::PeerShutdown)));
    assert!(s.transmit(2000).is_none());

    let sack = Sack {
        cum: c.local_tsn - 1,
        window: 2048,
        gaps: &[],
        duplicates: &[],
    };
    let future = c.local_tsn + 2;
    for (invalid, code) in [
        (Chunk::Data(data(c.peer_tsn, 0, &[])), 9),
        (
            Chunk::Sack(Sack {
                cum: future,
                ..sack
            }),
            13,
        ),
        (
            Chunk::Sack(Sack {
                gaps: &[0, 2, 0, 3],
                ..sack
            }),
            13,
        ),
    ] {
        let mut s = Sctp::from_init_ack(c);
        s.send(0, true, &[1; 3 * DATA_PAYLOAD]).unwrap();
        // Two TSNs have been sent. The third fragment is still queued.
        for _ in 0..2 {
            s.transmit(20).unwrap();
        }
        put(
            &mut s,
            c.local_tag,
            &[Chunk::Sack(Sack {
                cum: sack.cum - 1,
                gaps: &[0, 2, 0, 4],
                ..sack
            })],
        );
        assert!(
            s.poll().is_none() && s.dropped() == 0,
            "stale cumulative ACK is ignored before gap processing"
        );
        put(&mut s, c.local_tag, &[invalid]);
        assert_eq!(
            s.poll(),
            Some(SctpEvent::Closed(SctpClose::Violation)),
            "{invalid:?}"
        );
        let wire = s.transmit(20).expect("violation queues an ABORT");
        let p = Packet::parse(&wire).unwrap();
        assert_eq!(p.tag, c.peer_tag, "ABORT uses the peer verification tag");
        assert!(
            matches!(p.chunks().next(), Some(Chunk::Abort(0, causes)) if u16_at(causes, 0) == code),
            "{invalid:?}"
        );
        assert!(
            s.poll().is_none() && s.transmit(20).is_none(),
            "violation closes and sends ABORT once"
        );
    }
}

#[test]
fn sctp_fast_retransmit_and_t3() {
    let (mut sender, mut receiver) = pair();
    let msg = vec![5; 4 * DATA_PAYLOAD];
    sender.send(0, true, &msg).unwrap();
    let first = sender.transmit(0).unwrap();
    let later: Vec<_> = std::iter::from_fn(|| sender.transmit(0)).collect();
    assert_eq!(later.len(), 3);
    for (i, p) in later.iter().enumerate() {
        receiver.receive(p, 1);
        let sack = receiver.transmit(1).expect("SACK throughout gap");
        sender.receive(&sack, 2);
        if i < 2 {
            sender.receive(&sack, 2);
            assert!(
                sender.transmit(2).is_none(),
                "repeated SACK is not a new miss indication"
            );
        }
    }
    assert_eq!(
        sender.transmit(2),
        Some(first.clone()),
        "third new gap report retransmits before T3"
    );
    receiver.receive(&first, 3);
    sender.receive(
        &receiver
            .transmit(3)
            .expect("closing gap immediately SACKed"),
        4,
    );
    assert_eq!(
        receiver.poll(),
        Some(SctpEvent::Message {
            stream: 0,
            binary: true,
            bytes: msg
        })
    );

    sender.send(0, true, b"timeout").unwrap();
    let unacked = sender.transmit(5).unwrap();
    let mut interval = 1_000;
    let mut last = 5;
    for _ in 0..MAX_RETRANS {
        let t = sender.assoc.as_ref().unwrap().tx.t3.unwrap();
        assert_eq!(t - last, interval, "T3 doubles up to 60 seconds");
        assert_eq!(sender.transmit(t), Some(unacked.clone()));
        assert!(
            sender.transmit(t).is_none(),
            "only one packet leaves at T3 expiry"
        );
        interval = (2 * interval).min(60_000);
        last = t;
    }
    assert!(sender.transmit(last + interval).is_none());
    assert_eq!(sender.poll(), Some(SctpEvent::Closed(SctpClose::TimedOut)));
}
