//! What one packet or record of a warm connection may allocate.
use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256, x25519_public, Aes128};
use makepad_os_net::tcp::RawTx;
use makepad_os_net::tls13::{TlsClientConfig, TlsConn, TlsServerConfig, TlsStream};
use makepad_os_net::wifi_ccmp::{ccmp_decrypt, ccmp_decrypt_in_place, ccmp_encrypt, ccmp_encrypt_in_place, derive_ptk_sha1, hmac_sha1, wpa2_pmk};
use makepad_os_net::wifi_wpa::{SupplicantAction, SupplicantState, WifiAkm, WifiSupplicant};
use makepad_os_net::wireguard::{CidrV4, WgAction, WgConfig, WgOutput, WgPeerConfig, WireGuardDevice};
use makepad_os_net::{NetConfig, NetStack};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex};

thread_local!(static COUNT: Cell<usize> = const { Cell::new(0) });

struct Counting;

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.alloc(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations(f: impl FnOnce()) -> usize {
    let before = COUNT.get();
    f();
    COUNT.get() - before
}

/// Moves what `from` has for the wire to `to`. Returns whether there was any.
fn carry(from: &mut TlsConn, to: &mut TlsConn, wire: &mut Vec<u8>) -> bool {
    wire.clear();
    from.take_wire(wire);
    to.feed_wire(wire).unwrap();
    !wire.is_empty()
}

#[test]
fn a_warm_tls_connection_carries_records_without_allocating() {
    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cfg = TlsServerConfig { cert_der: build_p256_x509_cert(&key, "makepados", None), key_x963: key };
    let pinned = TlsClientConfig::pinned(None, sha256(&cfg.cert_der));
    let mut client = TlsConn::new_client(pinned, [1; 32], [2; 32], [3; 32]).unwrap();
    let mut server = TlsConn::new_server(cfg, [4; 32], [5; 32], [6; 32]).unwrap();
    let (mut up, mut down) = (Vec::new(), Vec::new());
    while carry(&mut client, &mut server, &mut up) | carry(&mut server, &mut client, &mut down) {}

    let data: Vec<u8> = (0..4096u32).map(|i| (i * 7) as u8).collect();
    let mut got = vec![0; data.len()];
    let mut round = || {
        client.write_app(&data).unwrap();
        assert!(carry(&mut client, &mut server, &mut up));
        assert_eq!(server.read_app(&mut got).unwrap(), data.len());
        assert_eq!(got, data);
    };
    for _ in 0..4 {
        round();
    }
    assert_eq!(allocations(|| (0..8).for_each(|_| round())), 0);
}

/// One direction of a socket in memory.
type Pipe = Arc<(Mutex<VecDeque<u8>>, Condvar)>;

struct Socket {
    from: Pipe,
    to: Pipe,
}

impl Read for Socket {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut bytes = self.from.1.wait_while(self.from.0.lock().unwrap(), |bytes| bytes.is_empty()).unwrap();
        let n = out.len().min(bytes.len());
        out.iter_mut().zip(bytes.drain(..n)).for_each(|(o, b)| *o = b);
        Ok(n)
    }
}

impl Write for Socket {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.to.0.lock().unwrap().extend(data);
        self.to.1.notify_one();
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_warm_tls_stream_reads_and_writes_without_allocating() {
    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cfg = TlsServerConfig { cert_der: build_p256_x509_cert(&key, "makepados", None), key_x963: key };
    let pinned = TlsClientConfig::pinned(None, sha256(&cfg.cert_der));
    let (up, down) = (Pipe::default(), Pipe::default());
    let far = Socket { from: up.clone(), to: down.clone() };
    let server = std::thread::spawn(move || TlsStream::accept(far, cfg, &[4; 96]).unwrap());
    let mut client = TlsStream::connect(Socket { from: down, to: up }, pinned, &[1; 96]).unwrap();
    let mut server = server.join().unwrap();

    // More than two records each way.
    let data: Vec<u8> = (0..40_000u32).map(|i| (i * 7) as u8).collect();
    let mut got = vec![0; data.len()];
    let mut round = || {
        client.write_all(&data).unwrap();
        server.read_exact(&mut got).unwrap();
        assert_eq!(got, data);
        got.fill(0);
        server.write_all(&data).unwrap();
        client.read_exact(&mut got).unwrap();
        assert_eq!(got, data);
    };
    for _ in 0..4 {
        round();
    }
    assert_eq!(allocations(|| (0..8).for_each(|_| round())), 0);
}

#[test]
fn a_warm_wireguard_session_carries_packets_without_allocating() {
    let keys = [[0x11; 32], [0x22; 32]];
    let device = |own: usize, peer: usize| {
        WireGuardDevice::new(WgConfig {
            private_key: keys[own],
            listen_port: 51820,
            tunnel_ip: [10, 99, 0, own as u8],
            peers: vec![WgPeerConfig {
                public_key: x25519_public(&keys[peer]),
                preshared_key: [0xaa; 32],
                endpoint: Some(([203, 0, 113, peer as u8], 51820)),
                allowed_ips: vec![CidrV4 { network: [10, 99, 0, peer as u8], prefix_len: 32 }],
                persistent_keepalive_secs: 0,
            }],
        })
    };
    let (mut a, mut b) = (device(0, 1), device(1, 0));
    let mut inner = vec![0; 1405];
    inner[0] = 0x45;
    inner[2..4].copy_from_slice(&1405u16.to_be_bytes());
    inner[12..20].copy_from_slice(&[10, 99, 0, 0, 10, 99, 0, 1]);
    let sent = |actions: Vec<WgAction>| match actions.into_iter().next() {
        Some(WgAction::SendUdp { payload, .. }) => payload,
        other => panic!("{other:?}"),
    };
    let utc = 1_796_601_600_000_000_000;
    let hello = sent(a.encapsulate(&inner, 1000, utc, &[0x33; 64]));
    let answer = sent(b.on_udp([203, 0, 113, 0], 51820, &hello, 1000, utc, &[0x44; 64]));
    let first = sent(a.on_udp([203, 0, 113, 1], 51820, &answer, 1000, utc, &[0x33; 64]));
    assert_eq!(b.on_udp([203, 0, 113, 0], 51820, &first, 1000, utc, &[0x44; 64]), [WgAction::DeliverInnerIp(inner.clone())]);

    // Payloads that are done with are the buffers of the next ones.
    let mut spare: Vec<Vec<u8>> = Vec::new();
    let (mut actions, mut now) = (Vec::new(), 1000);
    let mut carry = || {
        now += 1;
        a.encapsulate_into(&inner, now, utc, &[0x33; 64], &mut WgOutput { actions: &mut actions, buffer: &mut || spare.pop().unwrap_or_default() });
        let Some(WgAction::SendUdp { payload: wire, .. }) = actions.pop() else { panic!("not sealed") };
        b.on_udp_into(([203, 0, 113, 0], 51820), &wire, now, utc, &[0x44; 64], &mut WgOutput { actions: &mut actions, buffer: &mut || spare.pop().unwrap_or_default() });
        let Some(WgAction::DeliverInnerIp(got)) = actions.pop() else { panic!("not opened") };
        assert!(got == inner && actions.is_empty());
        for mut done in [wire, got] {
            done.clear();
            spare.push(done);
        }
    };
    for _ in 0..4 {
        carry();
    }
    assert_eq!(allocations(|| (0..8).for_each(|_| carry())), 0);
}

#[test]
fn a_datagram_through_a_warm_tunnel_allocates_nothing() {
    let keys = [[0x41; 32], [0x42; 32]];
    let stack = |own: usize, peer: usize| {
        let mac = |n: usize| [2, 0, 0, 0, 0, n as u8];
        let net = NetStack::new(NetConfig::static_ipv4(mac(own), [192, 0, 2, 10 + own as u8], mac(peer), [192, 0, 2, 10 + peer as u8]), [own as u8; 32]);
        net.install_wireguard(WgConfig {
            private_key: keys[own],
            listen_port: 51820,
            tunnel_ip: [198, 51, 100, own as u8],
            peers: vec![WgPeerConfig {
                public_key: x25519_public(&keys[peer]),
                preshared_key: [0x77; 32],
                endpoint: Some(([192, 0, 2, 10 + peer as u8], 51820)),
                allowed_ips: vec![CidrV4 { network: [198, 51, 100, peer as u8], prefix_len: 32 }],
                persistent_keepalive_secs: 0,
            }],
        });
        net
    };
    let (a, b) = (stack(0, 1), stack(1, 0));
    let (from, to) = (a.open(2, 2, 0) as u32, b.open(2, 2, 0) as u32);
    let addr = u32::from_ne_bytes([198, 51, 100, 1]);
    assert_eq!(b.bind(to, addr, 9999), 0);
    let (mut a_tx, mut b_tx) = (RawTx::default(), RawTx::default());
    let data: Vec<u8> = (0..1300).map(|i| i as u8).collect();
    let (mut got, mut now) = ([0; 1400], 1_000_000_000);
    let mut round = || {
        assert_eq!(a.send(from, &data, Some((addr, 9999))), 1300);
        // Enough for the first round's handshake.
        for _ in 0..3 {
            now += 1_000_000;
            a.flush_tx(&mut a_tx, 1 << 20, |frame| { b.receive_frame(frame, now); 0 });
            b.flush_tx(&mut b_tx, 1 << 20, |frame| { a.receive_frame(frame, now); 0 });
        }
        assert_eq!(b.recv(to, &mut got, 0, &mut (0, 0)), 1300);
        assert_eq!(got[..1300], data);
    };
    for _ in 0..4 {
        round();
    }
    assert_eq!(allocations(|| (0..8).for_each(|_| round())), 0);
}

const STA: [u8; 6] = [2, 0, 0, 0, 0, 1];
const AP: [u8; 6] = [2, 0, 0, 0, 0, 2];
const HOST: [u8; 6] = [2, 0, 0, 0, 0, 3];

fn mac_header(kind: u8, flags: u8, a1: [u8; 6], a3: [u8; 6]) -> Vec<u8> {
    [&[kind, flags, 0, 0][..], &a1, &AP, &a3, &[0, 0]].concat()
}

/// A key frame of the access point.
fn key_frame(info: u16, replay: u8, data: &[u8], kck: Option<&[u8; 16]>) -> Vec<u8> {
    let mut p = vec![0; 99];
    p[..2].copy_from_slice(&[2, 3]);
    p[2..4].copy_from_slice(&((95 + data.len()) as u16).to_be_bytes());
    p[4] = 2;
    p[5..7].copy_from_slice(&info.to_be_bytes());
    (p[8], p[16]) = (16, replay);
    p[17..49].fill(0x22);
    p[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
    p.extend_from_slice(data);
    if let Some(kck) = kck {
        let mic = hmac_sha1(kck, &[&p]);
        p[81..97].copy_from_slice(&mic[..16]);
    }
    [&mac_header(8, 2, STA, AP)[..], &[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e], &p].concat()
}

/// RFC 3394, the direction no station needs.
fn wrap(kek: &[u8; 16], mut data: Vec<u8>) -> Vec<u8> {
    let aes = Aes128::new(kek);
    let (mut iv, n) = ([0xa6; 8], data.len() / 8);
    for j in 0..6 {
        for (i, slot) in data.chunks_exact_mut(8).enumerate() {
            let out = aes.encrypt_block(&[&iv[..], slot].concat().try_into().unwrap());
            iv = (u64::from_be_bytes(out[..8].try_into().unwrap()) ^ (j * n + i + 1) as u64).to_be_bytes();
            slot.copy_from_slice(&out[8..]);
        }
    }
    [&iv[..], &data].concat()
}

/// A station connected with WPA2, and its temporal key.
fn wpa2_station() -> (WifiSupplicant, [u8; 16]) {
    const RSNE: [u8; 22] = [48, 20, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 2, 0, 0];
    let mut random = |out: &mut [u8; 32]| out.fill(0x11);
    let mut sta = WifiSupplicant::new(STA);
    sta.connect(b"IEEE", b"password", AP, WifiAkm::Wpa2PskSha1, &mut random);
    let beacon = [&mac_header(0x80, 0, [0xff; 6], AP)[..], &[0, 0, 0, 0, 0, 0, 0, 0, 100, 0, 17, 0, 0, 4], b"IEEE", &[1, 1, 0x8c], &RSNE].concat();
    let auth = [&mac_header(0xb0, 0, STA, AP)[..], &[0, 0, 2, 0, 0, 0]].concat();
    let associated = [&mac_header(0x10, 0, STA, AP)[..], &[17, 0, 0, 0, 1, 0xc0]].concat();
    let ptk = derive_ptk_sha1(&wpa2_pmk(b"password", b"IEEE"), AP, STA, &[0x22; 32], &[0x11; 32]);
    let keys = [&RSNE[..], &[221, 22, 0, 15, 172, 1, 1, 0], &[0xa5; 16], &[221, 0]].concat();
    for frame in [beacon, auth, associated, key_frame(0x8a, 1, &[], None), key_frame(0x13ca, 2, &wrap(&ptk.1, keys), Some(&ptk.0))] {
        sta.on_rx_80211(&frame, &mut random).unwrap();
    }
    assert_eq!(sta.state(), SupplicantState::Connected);
    (sta, ptk.2)
}

#[test]
fn a_warm_wifi_connection_carries_frames_without_allocating() {
    let (mut sta, tk) = wpa2_station();
    let payload: Vec<u8> = (0..1500u32).map(|i| (i * 7) as u8).collect();
    let snap = [0xaa, 0xaa, 3, 0, 0, 0, 8, 0];
    let clear = [&snap[..], &payload].concat();
    let outbound = [&HOST[..], &STA, &[8, 0], &payload].concat();
    let inbound = [&STA[..], &HOST, &[8, 0], &payload].concat();

    // Frames as the access point receives and sends them.
    for pn in 1..=2 {
        let mpdu = sta.wrap_tx_ethernet(&outbound).unwrap();
        assert_eq!((mpdu.len(), ccmp_decrypt(&tk, &mpdu[..24], &mpdu[24..], pn - 1)), (24 + 16 + clear.len(), Some((pn, clear.clone()))));
        assert_eq!(mpdu[24..], ccmp_encrypt(&tk, 0, pn, &mpdu[..24], &clear));
    }
    let header = mac_header(8, 0x42, STA, HOST);
    let frames: Vec<Vec<u8>> = (1..=12).map(|pn| [&header[..], &ccmp_encrypt(&tk, 0, pn, &header, &clear)].concat()).collect();

    let (mut mpdu, mut raw, mut spare, mut actions) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut random = |_: &mut [u8; 32]| panic!("no key is made");
    let mut round = |frame: &[u8]| {
        sta.wrap_tx_ethernet_into(&outbound, &mut mpdu).unwrap();
        raw.clear();
        raw.extend_from_slice(frame);
        sta.on_rx_80211_into(&mut raw, &mut random, &mut spare, &mut actions).unwrap();
        let Some(SupplicantAction::RxEthernet(eth)) = actions.pop() else { panic!("no frame") };
        assert!(eth == inbound && actions.is_empty());
        spare = eth;
    };
    frames[..4].iter().for_each(|frame| round(frame));
    assert_eq!(allocations(|| frames[4..].iter().for_each(|frame| round(frame))), 0);
    // The last of the frames sent into the kept buffer.
    assert_eq!(ccmp_decrypt(&tk, &mpdu[..24], &mpdu[24..], 13), Some((14, clear.clone())));

    // The cipher alone, and what it refuses.
    let mut body = [&[0; 8][..], &clear].concat();
    let mut mic = [0; 8];
    assert_eq!(allocations(|| mic = ccmp_encrypt_in_place(&tk, 0, 1, &header, &mut body).unwrap()), 0);
    body.extend_from_slice(&mic);
    assert_eq!(body, frames[0][24..]);
    assert_eq!(allocations(|| assert!(ccmp_decrypt_in_place(&tk, &header, &mut body, 0).is_some_and(|(pn, plain)| pn == 1 && *plain == clear[..]))), 0);
    body.copy_from_slice(&frames[0][24..]);
    assert!(ccmp_decrypt_in_place(&tk, &header, &mut body, 1).is_none());
    body[20] ^= 1;
    assert!(ccmp_decrypt_in_place(&tk, &header, &mut body, 0).is_none());
    assert!(body[8..body.len() - 8].iter().all(|&b| b == 0));
    for (key_id, pn) in [(4, 1), (0, 0), (0, 1 << 48)] {
        assert!(ccmp_encrypt_in_place(&tk, key_id, pn, &header, &mut body).is_none());
    }
}
