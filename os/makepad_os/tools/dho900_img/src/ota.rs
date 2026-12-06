//! Host half of the RK3399 maintenance protocol. One connected IPv4 UDP socket per
//! request binds replies to the selected peer, including during chunk retransmission.
use crate::Result;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, kexec_image_size, parse_ota_key, sign_ota_header, KEXEC_MAX_BYTES},
    net_proto::{build_chunk, parse_chunk, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA, UDP_MAX_PAYLOAD},
    ota::{OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_HEADER_LEN},
};
use std::{
    ffi::OsStr,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn target(s: &str) -> Result<SocketAddrV4> {
    s.parse()
        .or_else(|_| s.parse::<Ipv4Addr>().map(|ip| SocketAddrV4::new(ip, NET_SAFE_UDP_PORT)))
        .map_err(|_| format!("invalid IPv4 target {s:?}"))
}

const RETRY: Duration = Duration::from_millis(150);
const DEADLINE: Duration = Duration::from_secs(3);

fn recv(socket: &UdpSocket, end: Instant, buf: &mut [u8]) -> Result<Option<usize>> {
    loop {
        let wait = end.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Ok(None);
        }
        socket.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
        match socket.recv(buf) {
            Ok(n) => return Ok(Some(n)),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn exchange(socket: &UdpSocket, packet: &[u8], seq: u32, chunk: Option<(u32, u32)>, final_chunk: bool) -> Result<OtaAck> {
    let deadline = Instant::now() + DEADLINE;
    let mut buf = [0; UDP_MAX_PAYLOAD + 1];
    while Instant::now() < deadline {
        socket.send(packet).map_err(|e| e.to_string())?;
        let end = deadline.min(Instant::now() + RETRY);
        while let Some(n) = recv(socket, end, &mut buf)? {
            let Some(ack) = (&buf[..n]).try_into().ok().and_then(OtaAck::from_bytes) else { continue };
            let status = OtaStatus::from_u16(ack.status);
            if status == OtaStatus::ChunkAck {
                if !final_chunk && chunk == Some((ack.seq, ack.detail)) {
                    return Ok(ack);
                }
                continue;
            }
            if ack.seq == seq || (chunk.is_some_and(|(s, _)| s == ack.seq) && status != OtaStatus::Ok) {
                if status != OtaStatus::Ok {
                    return Err(format!("board refused request: {status:?} (detail {})", ack.detail));
                }
                if final_chunk {
                    return Ok(ack);
                }
            }
        }
    }
    Err(format!("timed out waiting for sequence {seq}"))
}

fn collect_text(socket: &UdpSocket, size: usize) -> Result<Option<Vec<u8>>> {
    if size > 0xe0000 {
        return Err("snapshot exceeds the board's pstore area".into());
    }
    let mut out = vec![0; size];
    let mut seen = vec![false; size.div_ceil(CHUNK_MAX_DATA)];
    let mut count = 0;
    let mut buf = [0; UDP_MAX_PAYLOAD + 1];
    // Permit reordering and duplicates, but print only one complete snapshot.
    let mut end = Instant::now() + RETRY;
    while count < seen.len() {
        let Some(n) = recv(socket, end, &mut buf)? else { return Ok(None) };
        let Some((h, data)) = parse_chunk(&buf[..n]) else { continue };
        let index = h.seq as usize;
        let off = h.offset as usize;
        if h.total_len as usize != size
            || index >= seen.len()
            || off != index * CHUNK_MAX_DATA
            || data.len() != (size - off).min(CHUNK_MAX_DATA)
        {
            return Ok(None);
        }
        if !seen[index] {
            out[off..off + data.len()].copy_from_slice(data);
            seen[index] = true;
            count += 1;
            end = Instant::now() + RETRY;
        }
    }
    Ok(Some(out))
}

pub fn run(args: &[String], out: &mut impl Write) -> Result<()> {
    run_with_env(args, std::env::var_os("MAKEPAD_OTA_KEY").as_deref(), out)
}

fn run_with_env(args: &[String], env_key: Option<&OsStr>, out: &mut impl Write) -> Result<()> {
    let mut positional = Vec::new();
    let mut key_arg = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--key" {
            if key_arg.is_some() {
                return Err("duplicate --key".into());
            }
            key_arg = Some(OsStr::new(args.next().ok_or("--key requires 64 hexadecimal digits")?));
        } else {
            positional.push(arg);
        }
    }
    // An explicit key takes precedence. Diagnostics never interpolate the supplied value.
    let key = key_arg
        .or(env_key)
        .map(|s| s.to_str().and_then(parse_ota_key).ok_or("OTA key must contain exactly 64 hexadecimal digits"))
        .transpose()?;
    let (command, peer, tail) = match positional.as_slice() {
        [cmd, peer, tail @ ..] => (*cmd, target(peer)?, tail),
        _ => return Err("ota requires a command and IPv4 address".into()),
    };
    let (kind, payload, dry) = match (command, tail) {
        ("ping", []) => (PushKind::Ping, Vec::new(), false),
        ("reboot", []) => (PushKind::Reboot, Vec::new(), false),
        ("console", []) => (PushKind::ReadPstore, b"console".to_vec(), false),
        ("pstore", []) => (PushKind::ReadPstore, Vec::new(), false),
        ("kexec", [path, ..]) if tail.len() == 1 || tail.len() == 2 && tail[1] == "--dry-run" => {
            use io::Read;
            let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
            let mut image = Vec::new();
            file.take(KEXEC_MAX_BYTES as u64 + 1).read_to_end(&mut image).map_err(|e| e.to_string())?;
            if kexec_image_size(&image).is_none() {
                return Err("invalid or oversized little-endian arm64 Image".into());
            }
            (PushKind::KernelKexec, image, tail.len() == 2)
        }
        _ => return Err("expected ping, console, pstore, reboot, or kexec <Image> [--dry-run]".into()),
    };
    let start = Instant::now();
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    let mut header = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK | if dry { OTA_FLAG_DRY_RUN } else { 0 }, seq, &payload);
    if let Some(key) = &key {
        sign_ota_header(key, &mut header);
    } else {
        authorize_ota_header(None, &header).map_err(|status| format!("{status:?}: {command} requires --key or MAKEPAD_OTA_KEY"))?;
    }
    let mut frame = Vec::with_capacity(OTA_HEADER_LEN + payload.len());
    frame.extend_from_slice(&header.to_bytes());
    frame.extend_from_slice(&payload);
    drop(payload);
    let deadline = start + DEADLINE;
    loop {
        // A new port for a new snapshot keeps delayed chunks of a previous read out.
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
        socket.connect(peer).map_err(|e| e.to_string())?;
        let ack = if frame.len() <= UDP_MAX_PAYLOAD {
            exchange(&socket, &frame, seq, None, true)?
        } else {
            let mut datagram = [0; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
            let mut last = None;
            let mut printed = start;
            for (i, piece) in frame.chunks(CHUNK_MAX_DATA).enumerate() {
                let offset = i * CHUNK_MAX_DATA;
                let end = offset + piece.len();
                let h = ChunkHeader { seq: i as u32, offset: offset as u32, total_len: frame.len() as u32 };
                let n = build_chunk(&mut datagram, h, piece).ok_or("cannot encode chunk")?;
                last = Some(exchange(&socket, &datagram[..n], seq, Some((h.seq, end as u32)), end == frame.len())?);
                if printed.elapsed() >= Duration::from_millis(200) || end == frame.len() {
                    eprintln!("{} / {} bytes acknowledged", end, frame.len());
                    printed = Instant::now();
                }
            }
            last.ok_or("empty upload")?
        };
        if kind == PushKind::ReadPstore {
            if let Some(text) = collect_text(&socket, ack.detail as usize)? {
                return out.write_all(&text).map_err(|e| e.to_string());
            }
            if Instant::now() >= deadline {
                return Err("incomplete log snapshot".into());
            }
        } else {
            return writeln!(
                out,
                "OK {command} epoch {} detail {} in {:.2} ms",
                ack.boot_epoch,
                ack.detail,
                start.elapsed().as_secs_f64() * 1000.
            )
            .map_err(|e| e.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{
        arm64::{branch_to, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE},
        ota::{verify_frame, OTA_FLAG_SIGNED},
    };
    use std::{fs, thread};

    fn test_image() -> Vec<u8> {
        let mut bytes = vec![0; 4096];
        bytes[..64].copy_from_slice(
            &ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 8192, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode(),
        );
        bytes
    }

    #[test]
    fn loopback_commands_retry_chunks_and_reassemble_logs() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let addr = socket.local_addr().unwrap().to_string();
        let text: Vec<u8> = (0..4003).map(|i| b'a' + (i % 26) as u8).collect();
        let log = text.clone();
        let key = [0x0b; 32];
        let hex = "0b".repeat(32);
        // Exercise unsigned public operations as well as a signature on every command.
        let cases = [
            ("ping", false, false),
            ("ping", false, true),
            ("console", false, true),
            ("pstore", false, true),
            ("kexec", true, false),
            ("kexec", true, true),
            ("kexec", false, true),
            ("reboot", false, true),
        ];
        let task = thread::spawn(move || {
            let mut buf = [0; UDP_MAX_PAYLOAD + 1];
            for (operation, dry_run, signed) in cases {
                let mut frame = Vec::new();
                let mut dropped_first = false;
                let peer = loop {
                    let (n, peer) = socket.recv_from(&mut buf).unwrap();
                    if let Some((h, chunk)) = parse_chunk(&buf[..n]) {
                        if h.seq == 0 {
                            let header = OtaHeader::from_bytes(chunk.first_chunk().unwrap());
                            authorize_ota_header(Some(&key), &header).expect("authorized before staging");
                        }
                        if frame.len() == h.offset as usize {
                            frame.extend_from_slice(chunk);
                        }
                        if h.seq == 0 && !dropped_first {
                            dropped_first = true;
                            continue;
                        }
                        if frame.len() < h.total_len as usize {
                            socket.send_to(&OtaAck::new(OtaStatus::ChunkAck, h.seq, 3, frame.len() as u32).to_bytes(), peer).unwrap();
                            continue;
                        }
                    } else {
                        frame.extend_from_slice(&buf[..n]);
                    }
                    break peer;
                };
                let (h, data) = verify_frame(&frame).unwrap();
                assert_eq!(h.flags & OTA_FLAG_SIGNED != 0, signed, "{operation} signature");
                authorize_ota_header(Some(&key), &h).expect("authorized after reassembly");
                let snapshot = match operation {
                    "ping" => {
                        assert_eq!(h.push_kind(), Some(PushKind::Ping));
                        None
                    }
                    "console" | "pstore" => {
                        assert_eq!(h.push_kind(), Some(PushKind::ReadPstore));
                        assert_eq!(data, if operation == "console" { &b"console"[..] } else { &[][..] });
                        Some(&log)
                    }
                    "kexec" => {
                        assert_eq!(h.push_kind(), Some(PushKind::KernelKexec));
                        assert!(dropped_first && kexec_image_size(data).is_some());
                        assert_eq!(h.flags & OTA_FLAG_DRY_RUN != 0, dry_run);
                        None
                    }
                    _ => {
                        assert_eq!(h.push_kind(), Some(PushKind::Reboot));
                        None
                    }
                };
                socket.send_to(&OtaAck::new(OtaStatus::Ok, h.seq, 3, snapshot.map_or(3, |v| v.len() as u32)).to_bytes(), peer).unwrap();
                if let Some(v) = snapshot {
                    for (i, chunk) in v.chunks(CHUNK_MAX_DATA).enumerate().rev() {
                        let head = ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: v.len() as u32 };
                        let n = build_chunk(&mut buf, head, chunk).unwrap();
                        socket.send_to(&buf[..n], peer).unwrap();
                    }
                }
            }
        });
        let path = std::env::temp_dir().join(format!(
            "dho900-ota-{}-{}.Image",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::write(&path, test_image()).unwrap();
        for (cmd, dry_run, signed) in cases {
            let mut args = vec![cmd.to_string(), addr.clone()];
            if cmd == "kexec" {
                args.push(path.to_str().unwrap().into());
                if dry_run {
                    args.push("--dry-run".into());
                }
            }
            let mut env = None;
            if signed && cmd == "pstore" {
                env = Some(OsStr::new(&hex));
            } else if signed {
                args.extend(["--key".into(), hex.clone()]);
                env = Some(OsStr::new("an explicit key overrides this invalid environment value"));
            }
            let mut out = Vec::new();
            run_with_env(&args, env, &mut out).unwrap();
            if matches!(cmd, "console" | "pstore") {
                assert_eq!(out, text);
            } else {
                assert!(std::str::from_utf8(&out).unwrap().starts_with(&format!("OK {cmd} epoch 3")));
            }
        }
        fs::remove_file(path).unwrap();
        task.join().unwrap();
    }

    #[test]
    fn loopback_refuses_unsigned_maintenance_and_wrong_key() {
        let board = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = board.local_addr().unwrap();
        board.set_read_timeout(Some(DEADLINE)).unwrap();
        let image = test_image();
        let cases: [(PushKind, &[u8]); 4] =
            [(PushKind::KernelKexec, &image), (PushKind::ReadPstore, b"console"), (PushKind::ReadPstore, b""), (PushKind::Reboot, b"")];
        let request_count = cases.len() + 1;
        let task = thread::spawn(move || {
            let mut buf = [0; UDP_MAX_PAYLOAD];
            // Four unsigned packets bypass the client's local check, then one wrong-key CLI request.
            for _ in 0..request_count {
                let (n, peer) = board.recv_from(&mut buf).unwrap();
                let header = if let Some((chunk, data)) = parse_chunk(&buf[..n]) {
                    assert_eq!(chunk.offset, 0);
                    let header = OtaHeader::from_bytes(data.first_chunk().unwrap());
                    assert_eq!(header.compute_crc32(), header.header_crc32);
                    header
                } else {
                    verify_frame(&buf[..n]).unwrap().0
                };
                let status = authorize_ota_header(Some(&[0x0b; 32]), &header).unwrap_err();
                assert_eq!(status, OtaStatus::BadSignature);
                board.send_to(&OtaAck::new(status, header.seq, 0, 0).to_bytes(), peer).unwrap();
            }
        });
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        client.connect(addr).unwrap();
        for (i, (kind, data)) in cases.into_iter().enumerate() {
            let seq = i as u32 + 10;
            let mut frame = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, seq, data).to_bytes().to_vec();
            frame.extend_from_slice(data);
            if kind == PushKind::KernelKexec {
                let mut packet = [0; UDP_MAX_PAYLOAD];
                let h = ChunkHeader { seq: 0, offset: 0, total_len: frame.len() as u32 };
                let n = build_chunk(&mut packet, h, &frame[..CHUNK_MAX_DATA]).unwrap();
                frame = packet[..n].to_vec();
            }
            let err = exchange(&client, &frame, seq, None, true).unwrap_err();
            assert!(err.contains("board refused request: BadSignature"), "{err}");
        }
        let args = ["reboot".to_string(), addr.to_string()];
        let err = run_with_env(&args, Some(OsStr::new(&"0c".repeat(32))), &mut Vec::new()).unwrap_err();
        assert!(err.contains("board refused request: BadSignature"), "{err}");
        task.join().unwrap();

        assert!(run_with_env(&args, None, &mut Vec::new()).unwrap_err().starts_with("BadSignature"));
        let err = run_with_env(&args, Some(OsStr::new("malformed-key")), &mut Vec::new()).unwrap_err();
        assert_eq!(err, "OTA key must contain exactly 64 hexadecimal digits");
    }
}
