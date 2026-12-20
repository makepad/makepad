use super::*;
use makepad_network::tls::from_hex;

fn parse_server_hello(input: &[u8]) -> hs::Parsed<[u8; 32]> {
    hs::negotiated_server_hello(input, false).map(|(random, _)| random)
}

#[test]
fn dtls12_known_handshake_vector() {
    let secret = from_hex::<16>("9bbe436ba940f017b17652849a71db35").unwrap();
    let seed = from_hex::<16>("a0ba9f936cda311827a6f796ffd5198c").unwrap();
    let mut output = [0; 100];
    prf(&secret, b"test label", &seed, &mut output);
    assert_eq!(
        output,
        from_hex(concat!(
            "e3f229ba727be17b8d122620557cd453c2aab21d07c3d495329b52d4e61edb5a",
            "6b301791e90d35c9c9a46b4e14baf9af0fa022f7077def17abfd3797c0564bab",
            "4fbc91666e9def9b97fce34f796789baa48082d122ee42c5a72e5a5110fff701",
            "87347b66"
        ))
        .unwrap(),
        "P_SHA256, including the partial fourth block"
    );

    let pms = Secret(std::array::from_fn(|i| i as u8));
    let client = [0x43; 32];
    let server = [0x53; 32];
    let transcript = b"DTLS 1.2 fixed transcript through ClientKeyExchange";
    let master = master_secret(&pms, &client, &server, transcript, true);
    let keys = key_block(&master, &client, &server);
    let verify = finished(&master, false, transcript);
    let mut through_client = transcript.to_vec();
    hs::fragment(&mut through_client, hs::FINISHED, 2, &verify, 0, 12);
    let server_verify = finished(&master, true, &through_client);
    assert_eq!(
        master.0,
        from_hex(concat!(
            "c22132a5c2b044db87cd308524458da5eb68035b14caf529",
            "940bbc12544853646c5a33fbab3422b45e71db23ab663b04"
        ))
        .unwrap(),
        "EMS master secret"
    );
    assert_eq!(
        keys.0,
        from_hex(concat!("6248632a490cbea04d4dcdf489bef5842f3b04db5316bbb5", "7b959f95c3b95e66d273dffd4063067d"))
            .unwrap(),
        "key block"
    );
    assert_eq!(verify, from_hex("2b424b460a62158c2d77d797").unwrap(), "client Finished");
    assert_eq!(
        server_verify,
        from_hex("16f22d3c07028c851cf03847").unwrap(),
        "server Finished includes client Finished"
    );
    let mut from = record::Records::new();
    let mut to = record::Records::new();
    from.install(&keys, false).unwrap();
    to.install(&keys, true).unwrap();
    to.read_epoch = 1;
    let packet = from.encode(1, record::HANDSHAKE, &verify).unwrap();
    let mut input = packet.as_slice();
    let wire = record::Wire::take(&mut input).unwrap();
    assert!(input.is_empty(), "record length consumes precisely one record");
    assert_eq!(to.open(&wire).unwrap().as_ref(), verify, "client write key and IV match server read keys");
    assert!(to.open(&wire).is_none(), "replay window commits after authentication");

    // A peer can choose an explicit nonce distinct from its record number.
    // Its plaintext can also exceed our outgoing MTU.
    let plaintext = vec![0xab; 1 << 14];
    let explicit = [0x91; 8];
    let mut nonce = [0; 12];
    nonce[..4].copy_from_slice(&keys.0[32..36]);
    nonce[4..].copy_from_slice(&explicit);
    let mut cipher = makepad_network::p2p::gcm::Gcm128::new(keys.0[..16].try_into().unwrap()).unwrap();
    let aad = [0, 1, 0, 0, 0, 0, 0, 1, 23, 0xfe, 0xfd, 0x40, 0];
    let mut datagram = vec![23, 0xfe, 0xfd, 0, 1, 0, 0, 0, 0, 0, 1, 0x40, 24];
    datagram.extend(explicit);
    datagram.extend(cipher.seal(&nonce, &aad, &plaintext).unwrap());
    let wire = record::Wire::take(&mut datagram.as_slice()).unwrap();
    assert_eq!(to.open(&wire).unwrap().as_ref(), plaintext, "explicit nonce from peer, AAD from header");
}

fn check_handshake_messages(id: &ServerIdentity) {
    use handshake::*;
    let mut hello = client_hello(&[7; 32]);
    pad_client_hello(&mut hello, 1413);
    let mut parts = Reassembly::default();
    let mut wire = Vec::new();
    for (start, end) in [(800, 1150), (100, 900), (0, 100), (1000, hello.len())] {
        fragment(&mut wire, CLIENT_HELLO, 0, &hello, start, end - start);
    }
    let mut input = wire.as_slice();
    while !input.is_empty() {
        let f = Fragment::take(&mut input).unwrap();
        assert!(parts.insert(&f), "overlapping ClientHello fragments agree");
        let conflict = vec![0xff; f.data.len()];
        assert!(!parts.insert(&Fragment { data: &conflict, ..f }), "inconsistent overlap leaves prior bytes intact");
        assert!(!parts.insert(&Fragment { total: f.total + 1, ..f }), "changed message length");
        assert!(!parts.insert(&Fragment { total: MAX_MESSAGE + 1, ..f }), "oversized declaration");
    }
    let (kind, body) = parts.take(0).unwrap();
    assert_eq!((kind, &body), (CLIENT_HELLO, &hello), "fragmented ClientHello");
    let chain = vec![0x5a; 256 * 1024];
    for start in (0..chain.len()).step_by(1024).rev() {
        let f = Fragment { kind: 11, seq: 1, total: chain.len(), offset: start, data: &chain[start..start + 1024] };
        assert!(parts.insert(&f));
    }
    assert_eq!(parts.take(1), Some((11, chain)));
    let offer = parse_client_hello(&body).unwrap();
    assert_eq!(offer.random, [7; 32]);
    assert_eq!(parse_server_hello(&server_hello(&offer, &[8; 32])), Ok([8; 32]));
    for (at, bytes, alert) in [
        (38, [0, 1], 40), // replace the only offered suite
        (0, [0xfe, 0xff], 70),
        (client_hello(&[0; 32]).len(), [0, 0x17], 50), // second EMS extension
    ] {
        let mut bad = hello.clone();
        bad[at..at + 2].copy_from_slice(&bytes);
        let mut whole = Vec::new();
        fragment(&mut whole, CLIENT_HELLO, 0, &bad, 0, bad.len());
        let packet = record::Records::new().encode(0, record::HANDSHAKE, &whole).unwrap();
        let mut home = DtlsServer::new(id, 0).unwrap();
        assert!(matches!(home.receive(&packet, 0), Err(DtlsClose::Refused(_))));
        let reply = home.transmit().unwrap();
        assert_eq!(reply[0], record::ALERT);
        assert_eq!(&reply[13..], &[2, alert], "ClientHello fatal alert {alert}");
        assert_eq!(home.transmit(), None);
    }
    let mut point = [6; 65];
    point[0] = 4;
    let params = server_params(&point);
    let signed = signed_exchange(params.clone(), &[1, 2]);
    let exchange = parse_exchange(&signed).unwrap();
    assert_eq!(exchange.params, params);
    assert_eq!(exchange.point, &point);
    assert_eq!(exchange.signature, [1, 2]);
    assert_eq!(parse_client_key_exchange(&client_key_exchange(&point)), Ok(&point));
    assert_eq!(leaf(&certificate(&[1, 2, 3])), Ok(&[1, 2, 3][..]));
}

fn drain(mut transmit: impl FnMut() -> Option<Vec<u8>>) -> Vec<Vec<u8>> {
    std::iter::from_fn(&mut transmit)
        .inspect(|packet| {
            assert!(!packet.is_empty() && packet.len() <= MTU, "dtls_datagrams_fit_mtu: {} bytes", packet.len());
        })
        .collect()
}

fn only_epoch_one(mut datagram: &[u8]) {
    while !datagram.is_empty() {
        let w = record::Wire::take(&mut datagram).unwrap();
        assert_eq!(w.epoch, 1, "after Open, data and alerts use epoch 1");
    }
}

const PLAIN_SERVER_EXTENSIONS: &[u8] = &[0, 15, 0xff, 1, 0, 1, 0, 0, 0x17, 0, 0, 0, 0x0b, 0, 2, 1, 0];
const SRTP_SERVER_EXTENSIONS: &[u8] = &[0, 24, 0xff, 1, 0, 1, 0, 0, 0x17, 0, 0, 0, 0x0b, 0, 2, 1, 0, 0, 14, 0, 5, 0, 2, 0, 1, 0];

fn hello_body(datagram: &[u8], kind: u8) -> &[u8] {
    assert_eq!(datagram[0], record::HANDSHAKE);
    let hello = hs::Fragment::take(&mut &datagram[record::HEADER..]).unwrap();
    assert_eq!((hello.kind, hello.offset, hello.data.len()), (kind, 0, hello.total));
    hello.data
}

// Complete the four flights and retain the ServerHello extension block from the wire.
fn open_pair(home: &mut DtlsServer, phone: &mut Client) -> Vec<u8> {
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    let replies = drain(|| home.transmit());
    let server_hello = hello_body(&replies[0], hs::SERVER_HELLO);
    assert_eq!(server_hello[34], 0, "empty session ID");
    let extensions = server_hello[38..].to_vec();
    for d in replies {
        phone.receive(&d, 0).unwrap();
    }
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 0).unwrap();
    }
    assert_eq!((home.state(), phone.state()), (DtlsEvent::Open, DtlsEvent::Open));
    extensions
}

#[test]
fn the_plain_client_hello_is_unchanged() {
    let mut client = Client::new([0; 32], 0).unwrap();
    let datagram = client.transmit().unwrap();
    let hello = hello_body(&datagram, hs::CLIENT_HELLO);
    assert_eq!(&hello[..2], &[0xfe, 0xfd]);
    assert_eq!(&hello[34..], &[
        0, 0, 0, 2, 0xc0, 0x2b, 1, 0, 0, 31,
        0xff, 1, 0, 1, 0, 0, 0x17, 0, 0, 0, 10, 0, 4, 0, 2, 0, 23,
        0, 13, 0, 4, 0, 2, 4, 3, 0, 11, 0, 2, 1, 0,
    ], "all bytes after the client random");

    let mut client = Client::with_srtp([0; 32], 0).unwrap();
    let offering = client.transmit().unwrap();
    let offering = hello_body(&offering, hs::CLIENT_HELLO);
    assert_eq!(&offering[34..42], &hello[34..42]);
    assert_eq!(&offering[42..44], &[0, 40], "nine extra bytes of extensions");
    assert_eq!(&offering[44..hello.len()], &hello[44..]);
    assert_eq!(&offering[hello.len()..], &[0, 14, 0, 5, 0, 2, 0, 1, 0], "the only offered SRTP profile and empty MKI");
}

#[test]
fn a_hello_without_use_srtp_handshakes_as_before() {
    let id = ServerIdentity::generate().unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut phone = Client::new(id.fingerprint(), 0).unwrap();
    assert_eq!(open_pair(&mut home, &mut phone), PLAIN_SERVER_EXTENSIONS);
    assert!(home.srtp_keys().is_none() && phone.srtp_keys().is_none());
}

#[test]
fn use_srtp_is_answered_only_when_offered() {
    let id = ServerIdentity::generate().unwrap();
    for (case, offer, expected) in [
        ("profiles 7 and 1", &[0, 4, 0, 7, 0, 1, 0][..], SRTP_SERVER_EXTENSIONS),
        ("profile 7 only", &[0, 2, 0, 7, 0], PLAIN_SERVER_EXTENSIONS),
        ("non-empty MKI", &[0, 2, 0, 1, 2, 0xaa, 0xbb], SRTP_SERVER_EXTENSIONS),
        ("odd profile list", &[0, 3, 0, 1, 7, 0], PLAIN_SERVER_EXTENSIONS),
        ("empty profile list", &[0, 0, 0], PLAIN_SERVER_EXTENSIONS),
        ("truncated MKI", &[0, 2, 0, 1, 2, 0xaa], PLAIN_SERVER_EXTENSIONS),
        ("trailing byte", &[0, 2, 0, 1, 0, 0], PLAIN_SERVER_EXTENSIONS),
    ] {
        let mut phone = Client::offer_srtp(id.fingerprint(), 0, offer).unwrap();
        let mut home = DtlsServer::new(&id, 0).unwrap();
        assert_eq!(open_pair(&mut home, &mut phone), expected, "{case}");
        let selected = expected == SRTP_SERVER_EXTENSIONS;
        assert_eq!((home.srtp_keys().is_some(), phone.srtp_keys().is_some()), (selected, selected), "{case}");
    }
}

#[test]
fn both_ends_export_the_same_keys() {
    let id = ServerIdentity::generate().unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut phone = Client::with_srtp(id.fingerprint(), 0).unwrap();
    assert_eq!(open_pair(&mut home, &mut phone), SRTP_SERVER_EXTENSIONS);
    let home = home.srtp_keys().unwrap();
    let phone = phone.srtp_keys().unwrap();
    assert!(home.local() == phone.remote() && home.remote() == phone.local(), "both keys and both salts agree");
    assert!(home.local().0 != home.remote().0 && home.local().1 != home.remote().1, "independent directions");

    // Swapping both roles or moving both salts would still round-trip between our two ends.
    let numbered = std::array::from_fn(|i| i as u8);
    let split = SrtpKeys::split(Secret(numbered), true);
    assert!(split.remote().0[..] == numbered[..16] && split.local().0[..] == numbered[16..32], "client then server keys");
    assert!(split.remote().1[..] == numbered[32..46] && split.local().1[..] == numbered[46..], "client then server salts");
}

#[test]
fn srtp_keys_exist_only_when_open() {
    let id = ServerIdentity::generate().unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut phone = Client::with_srtp(id.fingerprint(), 0).unwrap();
    assert!(home.srtp_keys().is_none() && phone.srtp_keys().is_none());
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 0).unwrap();
    }
    assert!(phone.srtp_keys().is_none(), "client has its master secret and still awaits Finished");
    for d in drain(|| phone.transmit()) {
        let mut rest = d.as_slice();
        while !rest.is_empty() {
            let start = rest;
            record::Wire::take(&mut rest).unwrap();
            assert!(home.srtp_keys().is_none(), "before the server authenticates the client's Finished");
            home.receive(&start[..start.len() - rest.len()], 0).unwrap();
        }
    }
    assert_eq!(home.state(), DtlsEvent::Open);
    assert!(home.srtp_keys().is_some() && phone.srtp_keys().is_none());
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 0).unwrap();
    }
    assert_eq!(phone.state(), DtlsEvent::Open);
    assert!(phone.srtp_keys().is_some());
    phone.close();
    home.close();
    assert!(home.srtp_keys().is_none() && phone.srtp_keys().is_none(), "closed endpoints release exported keys");
}

#[test]
fn dtls_server_handshake_and_echo() {
    let id = ServerIdentity::generate().unwrap();
    check_handshake_messages(&id);
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut phone = Client::new(id.fingerprint(), 0).unwrap();
    assert_eq!(home.write(b"early"), Err(WriteError::NotOpen));
    let mut unauthenticated = record::Records::new();
    let mut early = unauthenticated.encode(0, record::CCS, &[1]).unwrap();
    // Use a distinct record sequence so this early CCS cannot replay the real hello.
    early[10] = 24;
    home.receive(&early, 0).unwrap();
    assert_eq!(home.dropped(), 1, "early CCS");
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 0).unwrap();
    }
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    assert_eq!(home.state(), DtlsEvent::Open);
    assert_eq!(phone.state(), DtlsEvent::Handshaking);
    assert_eq!(phone.write(b"early"), Err(WriteError::NotOpen));
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 0).unwrap();
    }
    assert_eq!(phone.state(), DtlsEvent::Open);
    assert_eq!((home.next_timeout(), phone.next_timeout()), (None, None));
    let records = [b"one".to_vec(), vec![0x55; MAX_RECORD], b"three".to_vec()];
    assert_eq!(home.write(&vec![0; MAX_RECORD + 1]), Err(WriteError::TooLong));
    for data in &records {
        phone.write(data).unwrap();
    }
    let mut sent = drain(|| phone.transmit());
    for packet in &sent {
        only_epoch_one(packet);
        home.receive(packet, 1).unwrap();
    }
    for data in &records {
        let got = home.read().unwrap();
        assert_eq!(&got, data);
        home.write(&got).unwrap();
    }
    let before = home.dropped();
    home.receive(&sent.remove(0), 2).unwrap();
    assert_eq!(home.dropped(), before + 1, "dtls_replayed_record_dropped");
    phone.write(b"authentic").unwrap();
    let fresh = phone.transmit().unwrap();
    let mut corrupt = fresh.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    home.receive(&corrupt, 3).unwrap();
    assert_eq!(home.dropped(), before + 2, "bad GCM tag counted");
    assert_eq!(home.read(), None);
    home.receive(&fresh, 3).unwrap();
    assert_eq!(home.read().as_deref(), Some(&b"authentic"[..]), "bad tag leaves replay window unchanged");
    for packet in drain(|| home.transmit()) {
        only_epoch_one(&packet);
        phone.receive(&packet, 4).unwrap();
    }
    for data in records {
        assert_eq!(phone.read(), Some(data));
    }
    phone.write(&[]).unwrap();
    home.receive(&phone.transmit().unwrap(), 5).unwrap();
    assert_eq!(home.read(), None);
    assert_eq!(home.dropped(), before + 2, "empty authenticated data ignored");
    for (kind, body) in [(record::APPLICATION, &b"plaintext"[..]), (record::ALERT, &[2, 40][..])] {
        let mut d = unauthenticated.encode(0, kind, body).unwrap();
        d[10] += 30;
        home.receive(&d, 5).unwrap();
    }
    assert_eq!(home.dropped(), before + 4, "plaintext data and alert dropped after Open");
    assert_eq!(home.state(), DtlsEvent::Open);
    assert_eq!(home.read(), None);
    phone.close();
    phone.close();
    let alert = phone.transmit().unwrap();
    only_epoch_one(&alert);
    assert_eq!(home.receive(&alert, 6), Err(DtlsClose::PeerClosed));
    assert_eq!(phone.transmit(), None);
    assert_eq!(phone.timeout(10), Err(DtlsClose::Local));
    assert_eq!(home.write(b"late"), Err(WriteError::Closed(DtlsClose::PeerClosed)));
}

#[test]
fn dtls_wrong_fingerprint_fails_client() {
    let id = ServerIdentity::generate().unwrap();
    let mut wrong = id.fingerprint();
    wrong[31] ^= 1;
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut phone = Client::new(wrong, 0).unwrap();
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    let mut verdict = Ok(());
    for d in drain(|| home.transmit()) {
        verdict = phone.receive(&d, 0);
    }
    assert_eq!(verdict, Err(DtlsClose::BadPin));
    assert_eq!(phone.state(), DtlsEvent::Closed(DtlsClose::BadPin));
    assert_eq!(phone.timeout(1000), Err(DtlsClose::BadPin));
    assert_eq!(phone.transmit(), None, "no reply to an unpinned certificate");
    assert_eq!((phone.read(), home.read()), (None, None), "zero application bytes");
    home.close();
    assert_eq!(home.transmit(), None, "close during handshake clears pending output");
}

#[test]
fn server_rejects_client_without_ems() {
    let id = ServerIdentity::generate().unwrap();
    let mut hello = hs::client_hello(&[7; 32]);
    let at = hello.windows(4).position(|w| w == [0, 0x17, 0, 0]).expect("our hello offers EMS");
    hello.drain(at..at + 4);
    // The extension block starts at byte 42 of our hello; it lost four bytes.
    let size = u16::from_be_bytes([hello[42], hello[43]]) - 4;
    hello[42..44].copy_from_slice(&size.to_be_bytes());
    assert!(!hs::parse_client_hello(&hello).unwrap().ems, "otherwise well formed, without EMS");
    let mut whole = Vec::new();
    hs::fragment(&mut whole, hs::CLIENT_HELLO, 0, &hello, 0, hello.len());
    let packet = record::Records::new().encode(0, record::HANDSHAKE, &whole).unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    assert_eq!(home.receive(&packet, 0), Err(DtlsClose::Refused("extended master secret required")));
    assert_eq!(&home.transmit().unwrap()[record::HEADER..], &[2, 40], "fatal handshake_failure");
    assert_eq!(home.transmit(), None, "no ServerHello");
}

// The records of some datagrams, each as its own datagram: (kind, epoch, bytes).
fn split_records(datagrams: &[Vec<u8>]) -> Vec<(u8, u16, Vec<u8>)> {
    let mut out = Vec::new();
    for datagram in datagrams {
        let mut rest = datagram.as_slice();
        while !rest.is_empty() {
            let before = rest;
            let wire = record::Wire::take(&mut rest).unwrap();
            out.push((wire.kind, wire.epoch, before[..before.len() - rest.len()].to_vec()));
        }
    }
    out
}

#[test]
fn late_epoch0_retransmit_does_not_resend_server_flight() {
    let id = ServerIdentity::generate().unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut phone = Client::new(id.fingerprint(), 0).unwrap();
    for d in drain(|| phone.transmit()) {
        home.receive(&d, 0).unwrap();
    }
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 0).unwrap();
    }
    // The client's key exchange, CCS and Finished, then the same flight again.
    let first = split_records(&drain(|| phone.transmit()));
    phone.timeout(1000).unwrap();
    let again = split_records(&drain(|| phone.transmit()));
    let kinds = [(record::HANDSHAKE, 0), (record::CCS, 0), (record::HANDSHAKE, 1)];
    for flight in [&first, &again] {
        assert_eq!(flight.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(), kinds, "client's final flight");
    }
    home.receive(&first[0].2, 1000).unwrap();
    home.receive(&first[1].2, 1000).unwrap();
    assert_eq!((home.state(), home.transmit()), (DtlsEvent::Handshaking, None));
    home.receive(&again[0].2, 1001).unwrap();
    assert_eq!(home.transmit(), None, "after CCS an old key exchange brings no ServerHello or certificate");

    home.receive(&first[2].2, 1002).unwrap();
    assert_eq!(home.state(), DtlsEvent::Open);
    assert!(!drain(|| home.transmit()).is_empty(), "server's final flight");
    // That flight is lost: the client's retransmitted Finished still brings it back.
    home.receive(&again[2].2, 1003).unwrap();
    for d in drain(|| home.transmit()) {
        phone.receive(&d, 1003).unwrap();
    }
    assert_eq!(phone.state(), DtlsEvent::Open);
}

#[test]
fn dtls_survives_loss_and_reorder() {
    let id = ServerIdentity::generate().unwrap();
    let mut phone = Client::padded(id.fingerprint(), 0).unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut sent = [0; 4];
    let mut now = 0;
    let mut rng = makepad_fuzz::Rng::new(0x1200);
    let mut timer_expirations = 0;
    let mut reactive_resends = 0;
    loop {
        let mut progress = false;
        let mut client_retried_final_flight = false;
        for from_client in [true, false] {
            let mut packets = if from_client { drain(|| phone.transmit()) } else { drain(|| home.transmit()) };
            if packets.is_empty() {
                continue;
            }
            progress = true;
            let idx = match (from_client, packets[0][0], packets[0].get(13)) {
                (true, record::HANDSHAKE, Some(&hs::CLIENT_HELLO)) => 0,
                (false, record::HANDSHAKE, Some(&hs::SERVER_HELLO)) => 1,
                (true, record::HANDSHAKE, Some(&hs::CLIENT_KEY_EXCHANGE)) => 2,
                (false, record::CCS, _) => 3,
                _ => panic!("unexpected flight"),
            };
            sent[idx] += 1;
            if idx == 3 && client_retried_final_flight {
                // Each server final flight starts with ChangeCipherSpec.
                reactive_resends += packets.iter().filter(|d| d[0] == record::CCS).count();
            }
            if sent[idx] == 1 {
                packets.remove(0);
            } else if idx == 0 {
                assert_eq!(
                    packets.iter().map(Vec::len).collect::<Vec<_>>(),
                    [1200, 263],
                    "fragmented 1,413-byte ClientHello body"
                );
                packets.swap(0, 1);
            }
            for packet in packets {
                // Deterministic network transit time. The clock never sleeps.
                now += rng.below(4) as u64;
                if from_client {
                    client_retried_final_flight |= idx == 2 && home.state() == DtlsEvent::Open;
                    home.receive(&packet, now).unwrap();
                } else {
                    phone.receive(&packet, now).unwrap();
                }
            }
        }
        if phone.state() == DtlsEvent::Open && home.state() == DtlsEvent::Open {
            break;
        }
        if !progress {
            now = [phone.next_timeout(), home.next_timeout()].into_iter().flatten().min().expect("a flight is timed");
            if phone.next_timeout() == Some(now) {
                phone.timeout(now).unwrap();
                timer_expirations += 1;
            }
            if home.next_timeout() == Some(now) {
                home.timeout(now).unwrap();
                timer_expirations += 1;
            }
        }
        assert!(now < 60_000, "handshake must recover on a simulated clock");
    }
    assert!(sent.iter().all(|&n| n >= 2), "each flight's first datagram was lost");
    assert!(timer_expirations <= 4, "at most four timer expirations: got {timer_expirations}");
    assert_eq!(reactive_resends, 1, "exactly one reactive resend of the server's final flight");
}

// An SRTP-offering client, built the same way for the seeds and for the
// harness: a saved server flight verifies only against the very ClientHello
// it answered, so both must produce the same bytes from the same random.
fn srtp_client(pin: [u8; 32], random: [u8; 32]) -> Client {
    let mut client = Client::with_random(pin, 0, random, |body| {
        hs::offer_srtp(body, hs::SRTP_SELECTION);
        hs::pad_client_hello(body, 1413);
    })
    .unwrap();
    client.0.srtp = true;
    client
}

// A case carries a receiver and length-prefixed UDP payloads. Client cases
// carry the public pin and ClientHello random as well, so a saved server
// flight still verifies when replayed in a different process. Receiver bit 0
// chooses the client; bit 1 makes that client offer SRTP.
fn dtls_fuzz_seeds(out: &mut Vec<Vec<u8>>) {
    let append = |case: &mut Vec<u8>, datagram: &[u8]| {
        case.extend_from_slice(&(datagram.len() as u16).to_be_bytes());
        case.extend_from_slice(datagram);
    };
    let id = ServerIdentity::generate().unwrap();
    let mut phone = Client::padded(id.fingerprint(), 0).unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut to_server = vec![0];
    for datagram in drain(|| phone.transmit()) {
        home.receive(&datagram, 0).unwrap();
        append(&mut to_server, &datagram);
    }
    let mut to_client = vec![1];
    to_client.extend_from_slice(&id.fingerprint());
    to_client.extend_from_slice(&phone.0.client_random);
    for datagram in drain(|| home.transmit()) {
        append(&mut to_client, &datagram);
    }
    out.extend([to_server, to_client]);

    // The same two cases with the use_srtp hello.
    let mut phone = srtp_client(id.fingerprint(), [0x5a; 32]);
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let mut srtp_to_server = vec![0];
    for datagram in drain(|| phone.transmit()) {
        home.receive(&datagram, 0).unwrap();
        append(&mut srtp_to_server, &datagram);
    }
    let mut srtp_to_client = vec![3];
    srtp_to_client.extend_from_slice(&id.fingerprint());
    srtp_to_client.extend_from_slice(&phone.0.client_random);
    for datagram in drain(|| home.transmit()) {
        append(&mut srtp_to_client, &datagram);
    }
    assert!(
        dtls_receive_steps(&srtp_to_client).is_ok(),
        "the SRTP client seed's saved server flight verifies through the harness's own steps"
    );
    out.extend([srtp_to_server, srtp_to_client]);
}

// Err when a datagram was refused: a seed's flight must not be.
fn dtls_receive_steps(bytes: &[u8]) -> Result<(), ()> {
    let Some((&receiver, mut input)) = bytes.split_first() else { return Ok(()) };
    let mut session = if receiver & 1 == 0 {
        static IDENTITY: std::sync::OnceLock<ServerIdentity> = std::sync::OnceLock::new();
        let identity = IDENTITY.get_or_init(|| ServerIdentity::generate().unwrap());
        DtlsServer::new(identity, 0).unwrap().0
    } else {
        let Some((params, rest)) = input.split_at_checked(64) else { return Ok(()) };
        input = rest;
        let pin = params[..32].try_into().unwrap();
        let random = params[32..].try_into().unwrap();
        if receiver & 2 != 0 {
            srtp_client(pin, random).0
        } else {
            Client::with_random(pin, 0, random, |body| hs::pad_client_hello(body, 1413)).unwrap().0
        }
    };
    while !input.is_empty() {
        let Some((size, rest)) = input.split_at_checked(2) else {
            return session.receive(input, 0).map(|_| ()).map_err(|_| ());
        };
        let len = u16::from_be_bytes([size[0], size[1]]) as usize;
        let (datagram, next) = rest.split_at(len.min(rest.len()));
        if session.receive(datagram, 0).is_err() {
            return Err(());
        }
        input = next;
    }
    Ok(())
}

fn fuzz_dtls_receive(bytes: &[u8]) {
    let _ = dtls_receive_steps(bytes);
}

static DTLS_RECEIVE: makepad_fuzz::Target = makepad_fuzz::Target {
    name: "dtls_garbage_never_panics",
    run: fuzz_dtls_receive,
    seeds: dtls_fuzz_seeds,
    max_len: u16::MAX as usize,
    ..makepad_fuzz::Target::BASE
};

#[test]
fn dtls_garbage_never_panics() {
    makepad_fuzz::run(&DTLS_RECEIVE, &[]);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn our_export_equals_openssls() {
    use crate::openssl_interop::{Certificate, Dtls, State};

    let id = ServerIdentity::generate().unwrap();
    let mut home = DtlsServer::new(&id, 0).unwrap();
    let cert = Certificate::generate().unwrap();
    let mut phone = Dtls::client(&cert, id.fingerprint()).unwrap();
    let mut exported = None;
    for _ in 0..2 {
        for d in phone.transmit() {
            home.receive(&d, 0).unwrap();
        }
        for d in drain(|| home.transmit()) {
            if let Some(keys) = phone.receive(&d).unwrap() {
                exported = Some(keys);
            }
        }
    }
    assert_eq!((home.state(), phone.state()), (DtlsEvent::Open, State::Connected));
    let openssl = exported.expect("OpenSSL exported SRTP material");
    let ours = home.srtp_keys().expect("the server exported SRTP material");
    assert!(ours.remote() == openssl.local() && ours.local() == openssl.remote(), "all 60 exporter bytes agree with OpenSSL");
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn dtls12_against_openssl() {
    use crate::openssl_interop::{Dtls, DtlsError, State};

    let identity = ServerIdentity::generate().unwrap();
    let pin = identity.fingerprint();
    let handshake = |pin| -> Result<_, DtlsError> {
        let mut home = DtlsServer::new(&identity, 0).unwrap();
        let mut client = Dtls::plain_client(pin)?;
        // No loss or timers. ClientHello and the server's flight, then the
        // client's key exchange and the server's encrypted Finished.
        for _ in 0..2 {
            let requests = client.transmit();
            assert!(!requests.is_empty(), "OpenSSL produced a handshake flight");
            for packet in requests {
                assert!(packet.len() <= MTU, "dtls_datagrams_fit_mtu");
                home.receive(&packet, 0).unwrap();
            }
            let replies = drain(|| home.transmit());
            assert!(!replies.is_empty(), "the server answered OpenSSL");
            for packet in replies {
                client.plain_handshake(&packet)?;
            }
        }
        assert_eq!(home.state(), DtlsEvent::Open);
        assert_eq!(client.state(), State::Connected);
        Ok((client, home))
    };
    let (mut client, mut home) = handshake(pin).unwrap();
    client.plain_write(b"from OpenSSL").unwrap();
    for datagram in client.transmit() {
        home.receive(&datagram, 0).unwrap();
    }
    assert_eq!(home.read().as_deref(), Some(&b"from OpenSSL"[..]));
    assert_eq!(home.read(), None);

    home.write(b"from Makepad").unwrap();
    let packet = home.transmit().unwrap();
    assert!(packet.len() <= MTU && home.transmit().is_none());
    let mut recovered = [0; MTU];
    let n = client.plain_read(&packet, &mut recovered).unwrap();
    assert_eq!(&recovered[..n], b"from Makepad");

    let mut wrong = pin;
    wrong[0] ^= 1;
    assert!(matches!(handshake(wrong), Err(DtlsError::Fingerprint)), "OpenSSL checks the certificate pin");
}
