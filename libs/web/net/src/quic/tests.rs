use super::{
    crypto::{expand, initial_secrets, retry_tag},
    recovery::Recovery,
    streams::Streams,
    wire::{self, Frame, Header, Kind},
    *,
};
use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use std::collections::VecDeque;

#[test]
fn rfc9001_initial_key_iv_and_hp_material() {
    fn bytes<const N: usize>(s: &str) -> [u8; N] {
        assert_eq!(s.len(), 2 * N);
        std::array::from_fn(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
    }
    let (client, server) = initial_secrets(&bytes::<8>("8394c8f03e515708"));
    for (secret, key, iv, hp) in [
        (
            client,
            "1f369613dd76d5467730efcbe3b1a22d",
            "fa044b2f42a3fd3b46fb255c",
            "9f50449e04a0e810283a1e9933adedd2",
        ),
        (
            server,
            "cf3a5331653c364c88f0f379b6067e37",
            "0ac1493ca1905853b0bba03e",
            "c206b8d9b9f0f37644430b490eeaa314",
        ),
    ] {
        assert_eq!(expand::<16>(&secret, "quic key", &[]), bytes(key));
        assert_eq!(expand::<12>(&secret, "quic iv", &[]), bytes(iv));
        assert_eq!(expand::<16>(&secret, "quic hp", &[]), bytes(hp));
    }
}
#[test]
fn packet_boundaries_coalescing_and_ack_ranges() -> Result<()> {
    for (n, width) in
        [(0, 1), (63, 1), (64, 2), (16383, 2), (16384, 4), ((1 << 30) - 1, 4), (1 << 30, 8), (wire::MAX_VARINT, 8)]
    {
        let mut b = Vec::new();
        wire::put(&mut b, n)?;
        assert_eq!(b.len(), width);
        assert!(wire::varint(&mut &b[..width - 1]).is_err());
        assert_eq!(wire::varint(&mut &b[..])?, n);
    }
    assert!(wire::put(&mut Vec::new(), 1 << 62).is_err());
    assert_eq!(wire::reconstruct(0xa82f30eb, 0x9b32, 2)?, 0xa82f9b32);
    assert_eq!(wire::reconstruct(0x100, 0xff, 1)?, 0xff);
    let mut datagram = Vec::new();
    for kind in [Kind::Initial, Kind::ZeroRtt, Kind::Handshake, Kind::OneRtt] {
        let mut p = wire::header(kind, &[11; 20], &[], &[], 7, 1, 16, false)?;
        p.extend([0; 16]);
        datagram.extend(p);
    }
    let mut input = datagram.as_slice();
    for kind in [Kind::Initial, Kind::ZeroRtt, Kind::Handshake, Kind::OneRtt] {
        let h = Header::parse(input, 20)?;
        assert_eq!(h.kind, kind);
        assert_eq!(h.dcid, [11; 20]);
        assert_eq!(h.packet_len - h.pn_offset, 17);
        input = &input[h.packet_len..];
    }
    assert!(input.is_empty());
    let ack = Frame::Ack { delay: 13, ranges: vec![(1024, 1064), (60, 65), (0, 0)], ecn: Some([10, 22, 3]) };
    let mut coded = Vec::new();
    ack.encode(&mut coded)?;
    assert_eq!(Frame::decode(&mut coded.as_slice())?, ack);
    assert!(Frame::decode(&mut [2, 0, 0, 0, 1].as_slice()).is_err());
    // STREAM with OFF and FIN and implicit length consumes the rest of the packet.
    assert_eq!(
        Frame::decode(&mut [13, 4, 9, 65, 66].as_slice())?,
        Frame::Stream { id: 4, offset: 9, fin: true, data: b"AB".to_vec() }
    );
    Ok(())
}
#[test]
fn stream_final_size_and_credit_after_reset() -> Result<()> {
    let p = TransportParams { max_data: 8, bidi_remote: 8, bidi_streams: 1, ..Default::default() };
    let mut s = Streams::new(true, p);
    let mut control = VecDeque::new();
    assert_eq!(s.receive(0, 4, b"ef".to_vec(), false, None)?, None);
    assert!(s.receive(0, 4, Vec::new(), true, Some(0)).is_err());
    assert!(s.receive(0, 0, b"123456789".to_vec(), false, None).is_err());
    assert_eq!(
        s.receive(0, 0, b"abcd".to_vec(), false, None)?,
        Some(Event::Stream { id: 0, data: b"abcdef".to_vec(), fin: false })
    );
    assert_eq!(s.receive(0, 8, Vec::new(), true, Some(17))?, Some(Event::Reset { id: 0, code: 17 }));
    assert!(s.receive(0, 9, Vec::new(), true, Some(17)).is_err());
    assert_eq!(s.receive(0, 8, Vec::new(), true, Some(17))?, None);
    s.credit(0, 6, false, &mut control);
    s.credit(0, 0, true, &mut control);
    assert_eq!(s.local.max_data, 16);
    assert!(s.stop(0).is_ok_and(|send| !send));
    assert_eq!(s.reset(0, 23)?, Some(Frame::ResetStream { id: 0, code: 23, size: 0 }));
    assert_eq!(s.reset(0, 23)?, None);
    assert!(s.write(0, b"after reset", false).is_err());
    assert!(s.receive(4, 0, b"x".to_vec(), false, None).is_err());
    Ok(())
}
#[test]
fn pacing_accumulates_fractional_spacing_without_banking_idle_ticks() {
    let mtu = recovery::MTU;
    let mut r = Recovery::default();
    for _ in 0..10 {
        assert!(r.available(0));
        r.sent(2, 0, mtu, vec![Frame::Ping], true);
    }
    assert!(!r.available(0));
    r.ack(2, 10, &[(0, 9)], 0).unwrap();
    // At 100 packets per 10 ms window the paced spacing is 80 us.
    r.cwnd = mtu * 100;
    for (tick, packets) in [(10, 13), (11, 12), (100, 13)] {
        for _ in 0..packets {
            assert!(r.available(tick));
            r.sent(2, tick, mtu, vec![Frame::Ping], true);
        }
        assert!(!r.available(tick));
        assert_eq!(r.next_deadline(tick, true), Some(tick + 1));
    }
}

#[test]
fn recovery_thresholds_rtt_and_pto_probe() -> Result<()> {
    let mut r = Recovery::default();
    for t in 0..5 {
        r.sent(2, t, 1000, vec![Frame::MaxData(t)], true);
    }
    assert_eq!(r.next_deadline(4, false), Some(4 + r.pto(2)));
    let retry = r.ack(2, 104, &[(4, 4)], 0)?;
    assert_eq!(r.min_rtt, Some(100));
    assert_eq!((r.smoothed_rtt, r.rttvar), (100, 50));
    assert_eq!(retry, [Frame::MaxData(0), Frame::MaxData(1)]);
    assert_eq!(r.bytes_in_flight, 2000);
    assert_eq!(r.cwnd, r.ssthresh);
    assert_eq!(r.next_deadline(104, false), Some(115), "time threshold before the probe timeout");
    assert_eq!(r.timeout(117), Some((2, vec![Frame::MaxData(2), Frame::MaxData(3)], false)));
    assert_eq!(r.next_deadline(117, false), None, "no periodic wake after the last packet");
    r.sent(1, 120, 100, vec![Frame::Crypto { offset: 0, data: vec![9] }], true);
    assert_eq!(r.next_deadline(120, false), Some(420));
    assert!(r.timeout(419).is_none());
    assert_eq!(r.timeout(420), Some((1, vec![Frame::Crypto { offset: 0, data: vec![9] }], true)));
    assert_eq!(r.bytes_in_flight, 100, "a PTO probe does not declare loss");
    Ok(())
}
#[test]
fn retry_binds_original_cids_and_tls_rejects_an_untrusted_leaf() -> Result<()> {
    let key = p256_key_from_secret(&[3; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let fingerprint = sha256(&cert);
    let server = TlsServerConfig { cert_der: cert, key_x963: key };
    for trusted in [false, true] {
        let mut client = Connection::client(
            TlsClientConfig::pinned(None, if trusted { fingerprint } else { [0; 32] }),
            Default::default(),
        )?;
        let initial = client.transmit(0)?.unwrap();
        let h = Header::parse(&initial, 0)?;
        let retry_id = b"retry id";
        let mut retry = wire::header(Kind::Retry, h.scid, retry_id, b"verified token", 0, 1, 0, false)?;
        retry.extend(retry_tag(h.dcid, &retry)?);
        client.receive(1, &retry)?;
        let second = client.transmit(100)?.unwrap();
        let h2 = Header::parse(&second, 0)?;
        assert_eq!((h2.dcid, h2.token), (retry_id.as_slice(), b"verified token".as_slice()));
        let mut peer = Connection::accept_after_retry(&second, server.clone(), Default::default(), h.dcid)?;
        peer.receive(100, &second)?;
        let mut error = None;
        'pump: for t in 101..3000 {
            while let Some(p) = peer.transmit(t)? {
                if let Err(e) = client.receive(t, &p) {
                    error = Some(e);
                    break 'pump;
                }
            }
            while let Some(p) = client.transmit(t)? {
                peer.receive(t, &p)?;
            }
            if client.connected() && peer.connected() {
                break;
            }
        }
        assert_eq!(error.is_none(), trusted);
        assert_eq!(client.connected() && peer.connected(), trusted);
    }
    Ok(())
}
