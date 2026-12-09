//! Host side of the Apple stage-2 Ethernet OTA protocol.
use crate::{input, usb_host, Result};
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{parse_ota_key, sign_ota_header},
    net_proto::{build_chunk, chunk_count, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA},
    ota::{OtaAck, OtaHeader, OtaStatus, PushKind, OTA_ACK_LEN, OTA_FLAG_EXPECT_ACK},
};
use std::{
    ffi::OsStr,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const RETRY: Duration = Duration::from_millis(150);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const UPLOAD_STALL: Duration = Duration::from_secs(20);
const WINDOW: usize = 8;

pub(super) fn resolve_ota_key(flag: Option<&OsStr>) -> Result<Option<[u8; 32]>> {
    if let Some(raw) = flag {
        let s = raw.to_str().ok_or("invalid --ota-key (expected 64 hex characters)")?;
        return parse_ota_key(s).map(Some).ok_or_else(|| "invalid --ota-key (expected 64 hex characters)".into());
    }
    match std::env::var("MKP_OTA_KEY") {
        Ok(s) if !s.is_empty() => parse_ota_key(&s).map(Some).ok_or_else(|| "invalid MKP_OTA_KEY (expected 64 hex characters)".into()),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err("invalid MKP_OTA_KEY (expected 64 hex characters)".into()),
    }
}

pub(super) fn parse_target(addr: &OsStr) -> Result<SocketAddrV4> {
    let s = addr.to_str().ok_or("expected an IPv4 address with optional port")?;
    s.parse().or_else(|_| s.parse::<Ipv4Addr>().map(|ip| SocketAddrV4::new(ip, NET_SAFE_UDP_PORT)))
        .map_err(|_| format!("invalid IPv4 target {s:?} (expected ipv4[:port])"))
}

#[cfg(target_os = "macos")]
fn bind_interface(socket: &UdpSocket, name: &OsStr) -> Result<()> {
    use std::{
        ffi::{c_char, c_int, c_uint, c_void, CString},
        mem::size_of_val,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    const IPPROTO_IP: c_int = 0;
    const IP_BOUND_IF: c_int = 25;
    extern "C" {
        fn if_nametoindex(name: *const c_char) -> c_uint;
        fn setsockopt(fd: c_int, level: c_int, opt: c_int, val: *const c_void, len: c_uint) -> c_int;
    }
    let cname = CString::new(name.as_bytes()).map_err(|_| "interface name contains a NUL byte")?;
    // Darwin borrows the terminated name and copies the four-byte interface index during the calls.
    let index = unsafe { if_nametoindex(cname.as_ptr()) };
    if index == 0 {
        return Err(format!("cannot resolve interface {name:?}: {}", io::Error::last_os_error()));
    }
    let result = unsafe {
        setsockopt(socket.as_raw_fd(), IPPROTO_IP, IP_BOUND_IF, (&raw const index).cast(), size_of_val(&index) as c_uint)
    };
    if result != 0 {
        return Err(format!("cannot bind UDP to interface {name:?}: {}", io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn bind_interface(_: &UdpSocket, _: &OsStr) -> Result<()> {
    Err("--iface is supported only on macOS".into())
}

fn connect(target: SocketAddrV4, iface: Option<&OsStr>) -> Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| format!("UDP bind: {e}"))?;
    if let Some(name) = iface {
        bind_interface(&socket, name)?;
    }
    socket.connect(target).map_err(|e| format!("UDP connect to {target}: {e}"))?;
    socket.set_write_timeout(Some(RETRY)).map_err(|e| e.to_string())?;
    Ok(socket)
}

fn sequence() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u32
}

fn send(socket: &UdpSocket, packet: &[u8]) -> Result<()> {
    match socket.send(packet) {
        Ok(n) if n == packet.len() => Ok(()),
        Ok(_) => Err("short UDP send".into()),
        // A missed send, or an ICMP reply while the board is starting, is retried by the sender's timer.
        Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused) => Ok(()),
        Err(e) => Err(format!("UDP send: {e}")),
    }
}

fn recv_ack(socket: &UdpSocket, deadline: Instant) -> Result<Option<OtaAck>> {
    // The extra byte prevents a truncated datagram from passing as an exact-length ACK.
    let mut packet = [0; OTA_ACK_LEN + 1];
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Ok(None);
        }
        socket.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
        match socket.recv(&mut packet) {
            Ok(n) => {
                if let Some(ack) = packet[..n].try_into().ok().and_then(OtaAck::from_bytes) {
                    return Ok(Some(ack));
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionRefused) => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(format!("UDP receive: {e}")),
        }
    }
}

fn verdict(ack: OtaAck) -> Result<OtaAck> {
    let status = OtaStatus::from_u16(ack.status);
    if status != OtaStatus::Ok {
        return Err(format!("board refused request: {status:?} ({}, detail {:#x})", ack.status, ack.detail));
    }
    Ok(ack)
}

fn request(target: SocketAddrV4, iface: Option<&OsStr>, ota_key: Option<&[u8; 32]>, kind: PushKind) -> Result<OtaAck> {
    let socket = connect(target, iface)?;
    let seq = sequence();
    let mut header = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, seq, &[]);
    if let Some(key) = ota_key {
        sign_ota_header(key, &mut header);
    }
    let packet = header.to_bytes();
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    while Instant::now() < deadline {
        send(&socket, &packet)?;
        let retry = deadline.min(Instant::now() + RETRY);
        while let Some(ack) = recv_ack(&socket, retry)? {
            if ack.seq == seq && ack.status != OtaStatus::ChunkAck as u16 {
                return verdict(ack);
            }
        }
    }
    Err(format!("timed out waiting for {kind:?} acknowledgement from {target}"))
}

pub(super) fn net_ping(target: SocketAddrV4, iface: Option<&OsStr>, ota_key: Option<&[u8; 32]>, out: &mut impl Write) -> Result<()> {
    let ack = request(target, iface, ota_key, PushKind::Ping)?;
    writeln!(out, "{}", usb_host::ping_summary(ack.detail, ack.boot_epoch)).map_err(|e| e.to_string())
}

pub(super) fn net_reboot(target: SocketAddrV4, iface: Option<&OsStr>, ota_key: Option<&[u8; 32]>, out: &mut impl Write) -> Result<()> {
    let ack = request(target, iface, ota_key, PushKind::Reboot)?;
    writeln!(out, "reboot acknowledged (epoch {})", ack.boot_epoch).map_err(|e| e.to_string())
}

fn upload(socket: &UdpSocket, frame: &[u8], seq: u32) -> Result<OtaAck> {
    let total_len = u32::try_from(frame.len()).map_err(|_| "OTA frame exceeds wire length")?;
    let chunks = chunk_count(frame.len());
    let mut packet = [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
    let mut base = 0; // first chunk the board has not cumulatively acknowledged
    let mut next = 0;
    let mut rewound_at = None;
    let mut stall = Instant::now() + UPLOAD_STALL;
    let mut retry = Instant::now() + RETRY;
    loop {
        if Instant::now() >= stall {
            return Err(format!("hotload stalled at chunk {base}/{chunks} waiting for sequence {seq}"));
        }
        // Only chunk zero may be in flight until the board has allocated its staging buffer.
        let limit = if base == 0 { 1 } else { chunks.min(base + WINDOW) };
        while next < limit {
            let offset = next * CHUNK_MAX_DATA;
            let end = (offset + CHUNK_MAX_DATA).min(frame.len());
            let h = ChunkHeader { seq: next as u32, offset: offset as u32, total_len };
            let n = build_chunk(&mut packet, h, &frame[offset..end]).ok_or("cannot encode OTA chunk")?;
            send(socket, &packet[..n])?;
            next += 1;
        }
        let Some(ack) = recv_ack(socket, retry.min(stall))? else {
            // Repeat the last chunk if all bytes are in but its frame verdict was lost.
            next = base.min(chunks - 1);
            retry = Instant::now() + RETRY;
            continue;
        };
        if ack.status != OtaStatus::ChunkAck as u16 {
            if ack.seq == seq && (ack.status != OtaStatus::Ok as u16 || next == chunks) {
                return verdict(ack);
            }
            continue;
        }
        let received = ack.detail as usize;
        if ack.seq as usize >= next || received > frame.len() || (received != frame.len() && received % CHUNK_MAX_DATA != 0) {
            continue;
        }
        let acknowledged = chunk_count(received);
        if acknowledged < base || acknowledged > next {
            continue;
        }
        if acknowledged > base {
            base = acknowledged;
            let now = Instant::now();
            stall = now + UPLOAD_STALL;
            retry = now + RETRY;
        }
        // A packet past the first missing chunk elicited this ACK. Rewind once for that gap,
        // so duplicate ACKs from the original window do not trigger another burst.
        if ack.seq as usize > base && rewound_at != Some(base) {
            next = base;
            rewound_at = Some(base);
            retry = Instant::now() + RETRY;
        }
    }
}

pub(super) fn net_hotload(
    target: SocketAddrV4,
    iface: Option<&OsStr>,
    ota_key: Option<&[u8; 32]>,
    image: &Path,
    dtb: Option<&Path>,
    out: &mut impl Write,
) -> Result<()> {
    let (_, image_bytes) = input(image)?;
    let dtb_bytes = dtb.map(input).transpose()?.map(|(_, bytes)| bytes);
    let payload = usb_host::payload(&image_bytes, dtb_bytes.as_deref())?;
    let seq = sequence();
    let mut header = OtaHeader::for_payload(PushKind::KernelKexec, OTA_FLAG_EXPECT_ACK, seq, &payload);
    if let Some(key) = ota_key {
        sign_ota_header(key, &mut header);
    }
    let frame = [header.to_bytes().as_slice(), &payload].concat();
    let socket = connect(target, iface)?;
    let start = Instant::now();
    let ack = upload(&socket, &frame, seq)?;
    writeln!(out, "hotload acknowledged: {} bytes in {:.2?} (epoch {})", payload.len(), start.elapsed(), ack.boot_epoch)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{
        arm64::authorize_ota_header,
        net_proto::{parse_chunk, ChunkAssembler, ChunkStep},
        ota::{verify_frame, OTA_FLAG_SIGNED, OTA_HEADER_LEN},
    };
    use std::{ffi::OsString, fs, net::SocketAddr, path::PathBuf, thread};

    const TEST_KEY_HEX: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    fn mock_board() -> (UdpSocket, OsString) {
        let board = UdpSocket::bind("127.0.0.1:0").unwrap();
        board.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let addr = board.local_addr().unwrap().to_string().into();
        (board, addr)
    }

    fn control_request(board: &UdpSocket, kind: PushKind, key: Option<&[u8; 32]>) -> (SocketAddr, u32) {
        let mut buf = [0; OTA_HEADER_LEN + 1];
        let (n, peer) = board.recv_from(&mut buf).unwrap();
        assert_eq!(n, OTA_HEADER_LEN);
        let (h, payload) = verify_frame(&buf[..n]).unwrap();
        assert_eq!(h.push_kind(), Some(kind));
        assert_eq!(authorize_ota_header(key, &h), Ok(()));
        if key.is_some() {
            assert_eq!(h.flags, OTA_FLAG_EXPECT_ACK | OTA_FLAG_SIGNED);
        } else {
            assert_eq!(h.flags, OTA_FLAG_EXPECT_ACK);
            assert_eq!(h.signature, [0; 64]);
        }
        assert!(payload.is_empty());
        (peer, h.seq)
    }

    #[test]
    fn net_ping_retries_and_prints_usb_summary() {
        assert_eq!(parse_target(OsStr::new("127.0.0.1")).unwrap().port(), NET_SAFE_UDP_PORT);
        let (board, addr) = mock_board();
        let peer = thread::spawn(move || {
            let (src, seq) = control_request(&board, PushKind::Ping, None);
            assert_eq!(control_request(&board, PushKind::Ping, None), (src, seq), "ping retry changed request");
            let reply = OtaAck::new(OtaStatus::Ok, seq, 7, 0x8132_003d).to_bytes();
            let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
            stranger.send_to(&OtaAck::new(OtaStatus::BadPayload, seq, 0, 0).to_bytes(), src).unwrap();
            board.send_to(&OtaAck::new(OtaStatus::BadPayload, seq.wrapping_add(1), 0, 0).to_bytes(), src).unwrap();
            board.send_to(&reply[..OTA_ACK_LEN - 1], src).unwrap();
            board.send_to(&reply, src).unwrap();
        });
        let mut out = Vec::new();
        #[cfg(target_os = "macos")]
        let args = ["net-ping".into(), "--iface".into(), "lo0".into(), addr];
        #[cfg(not(target_os = "macos"))]
        let args = ["net-ping".into(), addr];
        crate::run(&args, &mut out).unwrap();
        peer.join().unwrap();
        assert_eq!(out, b"Stage-2: chip=0x8132 EL=1 MMU=true hotload_ready=true ap_wdt=true epoch=7 detail=0x8132003d\n");
    }

    #[test]
    fn net_reboot_reports_the_board_verdict() {
        let key = parse_ota_key(TEST_KEY_HEX).unwrap();
        let (board, addr) = mock_board();
        let peer = thread::spawn(move || {
            for status in [OtaStatus::Ok, OtaStatus::UnsupportedKind] {
                let (src, seq) = control_request(&board, PushKind::Reboot, Some(&key));
                board.send_to(&OtaAck::new(status, seq, 42, 23).to_bytes(), src).unwrap();
            }
        });
        let args = ["net-reboot".into(), "--ota-key".into(), TEST_KEY_HEX.into(), addr];
        let mut out = Vec::new();
        crate::run(&args, &mut out).unwrap();
        assert_eq!(out, b"reboot acknowledged (epoch 42)\n");
        out.clear();
        let err = crate::run(&args, &mut out).unwrap_err();
        assert!(err.contains("UnsupportedKind") && err.contains("0x17"), "{err}");
        assert!(out.is_empty());
        peer.join().unwrap();
    }

    #[test]
    fn net_hotload_recovers_a_dropped_chunk_and_verifies_the_padded_image() {
        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }
        let path = std::env::temp_dir().join(format!("apple-img-net-{}-{}", std::process::id(), sequence()));
        fs::create_dir(&path).unwrap();
        let dir = TestDir(path);
        let image_path = dir.0.join("Image.gz");
        let dtb_path = dir.0.join("tree.dtb");
        let mut image = crate::tests::image();
        image.extend((0..10 * CHUNK_MAX_DATA).map(|i| (i / CHUNK_MAX_DATA + i) as u8));
        let dtb = crate::tests::fdt();
        fs::write(&image_path, makepad_fast_inflate::gzip_compress(&image, 6)).unwrap();
        fs::write(&dtb_path, &dtb).unwrap();
        image.resize(0x8000, 0);
        image.extend_from_slice(&dtb);
        let payload_len = image.len();

        let key = parse_ota_key(TEST_KEY_HEX).unwrap();
        let (board, addr) = mock_board();
        let peer = thread::spawn(move || {
            let mut assembler = ChunkAssembler::new();
            let mut frame = vec![0; OTA_HEADER_LEN + payload_len];
            let mut packet = [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA + 1];
            let mut lost_first_ack = false;
            let mut dropped_chunk = false;
            let mut saw_gap = false;
            loop {
                let (n, src) = board.recv_from(&mut packet).unwrap();
                let (h, data) = parse_chunk(&packet[..n]).unwrap();
                assert_eq!(h.total_len as usize, frame.len());
                if assembler.received() <= CHUNK_MAX_DATA as u32 && !lost_first_ack {
                    assert_eq!(h.seq, 0, "another chunk preceded the staging ACK");
                }
                if h.seq == 2 && !dropped_chunk {
                    dropped_chunk = true;
                    continue;
                }
                match assembler.push(h, data, &mut frame) {
                    ChunkStep::Progress { received } => {
                        if !lost_first_ack {
                            lost_first_ack = true;
                            // Withhold the first ACK. Only chunk zero may be retried.
                            let (n, from) = board.recv_from(&mut packet).unwrap();
                            assert_eq!((from, parse_chunk(&packet[..n]).unwrap().0), (src, h));
                        }
                        saw_gap |= h.seq > 2 && received == 2 * CHUNK_MAX_DATA as u32;
                        board.send_to(&OtaAck::new(OtaStatus::ChunkAck, h.seq, 9, received).to_bytes(), src).unwrap();
                    }
                    ChunkStep::Complete { total } => {
                        assert!(dropped_chunk && saw_gap, "the sender never pipelined past the missing chunk");
                        let (header, bytes) = verify_frame(&frame[..total as usize]).expect("full frame CRC and SHA-256");
                        assert_eq!(header.push_kind(), Some(PushKind::KernelKexec));
                        assert_eq!(header.flags, OTA_FLAG_EXPECT_ACK | OTA_FLAG_SIGNED);
                        assert_eq!(authorize_ota_header(Some(&key), &header), Ok(()));
                        assert_eq!(authorize_ota_header(None, &header), Err(OtaStatus::BadSignature));
                        assert_eq!(bytes, image, "decompressed Image, runtime padding and DTB");
                        board.send_to(&OtaAck::new(OtaStatus::Ok, header.seq, 9, 0).to_bytes(), src).unwrap();
                        break; // The board can leave immediately after this ACK.
                    }
                    ChunkStep::Rejected(status) => panic!("assembler refused transfer: {status:?}"),
                }
            }
        });
        let mut out = Vec::new();
        crate::run(&["net-hotload".into(), "--ota-key".into(), TEST_KEY_HEX.into(), addr, image_path.into(), dtb_path.into()], &mut out).unwrap();
        peer.join().unwrap();
        let line = String::from_utf8(out).unwrap();
        assert!(line.starts_with(&format!("hotload acknowledged: {payload_len} bytes in ")));
        assert!(line.ends_with(" (epoch 9)\n"));
    }

    #[test]
    fn single_chunk_hotload_waits_for_matching_frame_verdict() {
        let image = crate::tests::image();
        let seq = 27;
        let header = OtaHeader::for_payload(PushKind::KernelKexec, OTA_FLAG_EXPECT_ACK, seq, &image);
        let frame = [header.to_bytes().as_slice(), &image].concat();
        let (board, addr) = mock_board();
        let peer = thread::spawn(move || {
            let mut packet = [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
            let (n, src) = board.recv_from(&mut packet).unwrap();
            let (chunk, data) = parse_chunk(&packet[..n]).unwrap();
            assert_eq!(verify_frame(data).unwrap().0, header);
            board.send_to(&OtaAck::new(OtaStatus::Ok, seq + 1, 0, 0).to_bytes(), src).unwrap();
            board.send_to(&OtaAck::new(OtaStatus::ChunkAck, chunk.seq, 0, chunk.total_len).to_bytes(), src).unwrap();
            let (n, from) = board.recv_from(&mut packet).unwrap();
            assert_eq!((from, parse_chunk(&packet[..n]).unwrap().0), (src, chunk));
            board.send_to(&OtaAck::new(OtaStatus::BadPayload, seq, 9, 11).to_bytes(), src).unwrap();
        });
        let socket = connect(parse_target(&addr).unwrap(), None).unwrap();
        let err = upload(&socket, &frame, seq).unwrap_err();
        assert!(err.contains("BadPayload") && err.contains("0xb"), "{err}");
        peer.join().unwrap();
    }
}
