#![forbid(unsafe_code)]
//! Host half of the RK3399 maintenance protocol. One connected IPv4 UDP socket per
//! request binds replies to the selected peer, including during chunk retransmission.
use crate::Result;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, kexec_image_size, parse_ota_key, sign_ota_header, KEXEC_MAX_BYTES},
    net_proto::{build_chunk, parse_chunk, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA, UDP_MAX_PAYLOAD},
    ota::{store_key, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_HEADER_LEN, STORE_PUT_MAX_BYTES},
};
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn target(s: &str) -> Result<SocketAddrV4> {
    s.parse()
        .or_else(|_| s.parse::<Ipv4Addr>().map(|ip| SocketAddrV4::new(ip, NET_SAFE_UDP_PORT)))
        .map_err(|_| format!("invalid IPv4 target {s:?}"))
}

const RETRY: Duration = Duration::from_millis(150);
const DEADLINE: Duration = Duration::from_secs(15);
const COMMIT_DEADLINE: Duration = Duration::from_secs(120);
const PIPELINE_MAX_WINDOW: usize = 24;
const PIPELINE_MIN_WINDOW: usize = 4;

fn upload_chunked(socket: &UdpSocket, frame: &[u8], seq: u32, start: Instant) -> Result<OtaAck> {
    let total_chunks = frame.len().div_ceil(CHUNK_MAX_DATA);
    if total_chunks == 0 {
        return Err("empty upload".into());
    }
    let mut datagram = [0u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
    let send_chunk = |idx: usize, dg: &mut [u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA]| -> Result<()> {
        let offset = idx * CHUNK_MAX_DATA;
        let end = (offset + CHUNK_MAX_DATA).min(frame.len());
        let h = ChunkHeader { seq: idx as u32, offset: offset as u32, total_len: frame.len() as u32 };
        let n = build_chunk(dg, h, &frame[offset..end]).ok_or("cannot encode chunk")?;
        loop {
            match socket.send(&dg[..n]) {
                Ok(_) => return Ok(()),
                Err(e) if is_transient_link_err(&e) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => return Err(e.to_string()),
            }
        }
    };

    // Always complete chunk 0 stop-and-wait so the board authorizes & allocates its staging buffer
    // before we open the sliding window.
    let first_end = CHUNK_MAX_DATA.min(frame.len());
    let h0 = ChunkHeader { seq: 0, offset: 0, total_len: frame.len() as u32 };
    let n0 = build_chunk(&mut datagram, h0, &frame[..first_end]).ok_or("cannot encode chunk")?;
    let ack0 = exchange(socket, &datagram[..n0], seq, Some((0, first_end as u32)), total_chunks == 1)?;
    if total_chunks == 1 {
        return Ok(ack0);
    }

    // Go-Back-N sliding window for chunks 1..total_chunks (compatible with the board's exact
    // in-order ChunkAssembler + cumulative ChunkAck(seq, received) without kernel changes).
    let mut acked_chunks = 1usize;
    let mut next_send = 1usize;
    let mut window = 16usize;
    let mut clean_acks = 0usize;
    let mut last_progress = Instant::now();
    let mut printed = start;
    let mut buf = [0u8; UDP_MAX_PAYLOAD + 1];

    loop {
        while next_send < total_chunks && next_send < acked_chunks + window {
            send_chunk(next_send, &mut datagram)?;
            next_send += 1;
        }

        let wait_end = Instant::now() + RETRY;
        let mut got_any = false;
        let mut rewound = false;
        loop {
            let poll_end = if got_any {
                Instant::now() + Duration::from_micros(200)
            } else {
                wait_end
            };
            let Some(n) = recv(socket, poll_end, &mut buf)? else {
                break;
            };
            let Some(ack) = (&buf[..n]).try_into().ok().and_then(OtaAck::from_bytes) else {
                continue;
            };
            let status = OtaStatus::from_u16(ack.status);
            if status == OtaStatus::ChunkAck {
                got_any = true;
                let rec = ack.detail as usize;
                let rec_chunks = if rec >= frame.len() { total_chunks } else { rec / CHUNK_MAX_DATA };
                if rec_chunks > acked_chunks {
                    acked_chunks = rec_chunks;
                    last_progress = Instant::now();
                    clean_acks += 1;
                    if clean_acks >= window * 2 && window < PIPELINE_MAX_WINDOW {
                        window += 1;
                        clean_acks = 0;
                    }
                    if printed.elapsed() >= Duration::from_millis(200) || rec >= frame.len() {
                        eprintln!("{} / {} bytes acknowledged", rec.min(frame.len()), frame.len());
                        printed = Instant::now();
                    }
                } else if !rewound && (ack.seq as usize) > acked_chunks && rec_chunks == acked_chunks {
                    // Board saw a packet past a dropped chunk: Go-Back-N rewind and back off window.
                    next_send = acked_chunks;
                    window = (window / 2).max(PIPELINE_MIN_WINDOW);
                    clean_acks = 0;
                    rewound = true;
                }
                continue;
            }
            if ack.seq == seq || status != OtaStatus::Ok {
                if status != OtaStatus::Ok {
                    return Err(format!("board refused request: {status:?} (detail {})", ack.detail));
                }
                eprintln!("{} / {} bytes acknowledged", frame.len(), frame.len());
                return Ok(ack);
            }
        }

        let deadline = if acked_chunks + 1 >= total_chunks { COMMIT_DEADLINE } else { DEADLINE };
        if !got_any {
            if last_progress.elapsed() >= deadline {
                return Err(format!("timed out waiting for sequence {seq}"));
            }
            next_send = acked_chunks;
            window = (window / 2).max(PIPELINE_MIN_WINDOW);
            clean_acks = 0;
        } else if next_send == total_chunks && acked_chunks + 1 == total_chunks {
            // Final chunk sent; wait briefly for board's SHA-256 + store commit verdict before retrying.
            if let Some(n) = recv(socket, Instant::now() + RETRY, &mut buf)? {
                if let Some(ack) = (&buf[..n]).try_into().ok().and_then(OtaAck::from_bytes) {
                    let status = OtaStatus::from_u16(ack.status);
                    if status != OtaStatus::ChunkAck && (ack.seq == seq || status != OtaStatus::Ok) {
                        if status != OtaStatus::Ok {
                            return Err(format!("board refused request: {status:?} (detail {})", ack.detail));
                        }
                        eprintln!("{} / {} bytes acknowledged", frame.len(), frame.len());
                        return Ok(ack);
                    }
                }
            }
            if last_progress.elapsed() >= deadline {
                return Err(format!("timed out waiting for final verdict on sequence {seq}"));
            }
            next_send = acked_chunks;
        }
    }
}

fn is_transient_link_err(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(49 | 50 | 51 | 64 | 65 | 100 | 101 | 113)
    ) || matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted)
}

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
            Err(e) if is_transient_link_err(&e) => {
                std::thread::sleep(Duration::from_millis(100));
                return Ok(None);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn exchange(socket: &UdpSocket, packet: &[u8], seq: u32, chunk: Option<(u32, u32)>, final_chunk: bool) -> Result<OtaAck> {
    let deadline = Instant::now() + DEADLINE;
    let mut buf = [0; UDP_MAX_PAYLOAD + 1];
    while Instant::now() < deadline {
        if let Err(e) = socket.send(packet) {
            if is_transient_link_err(&e) {
                std::thread::sleep(RETRY);
                continue;
            }
            return Err(e.to_string());
        }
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

fn read_kernel_image(path: &str) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let mut image = Vec::new();
    file.take(KEXEC_MAX_BYTES as u64 + 1).read_to_end(&mut image).map_err(|e| e.to_string())?;
    if kexec_image_size(&image).is_none() {
        return Err("invalid or oversized little-endian arm64 Image".into());
    }
    Ok(image)
}

/// Build the existing StorePut wire payload, including its length-prefixed key.
fn store_put_payload(key: &str, file: impl Read, lz4: bool) -> Result<Vec<u8>> {
    const MAX_JIT_IMAGE_BYTES: u64 = 128 << 20;
    let key = store_key(key.as_bytes()).ok_or("invalid store key")?.as_bytes();
    let mut payload = (key.len() as u32).to_le_bytes().to_vec();
    payload.extend_from_slice(key);
    let wire_limit = STORE_PUT_MAX_BYTES - payload.len();
    if lz4 {
        let mut data = Vec::new();
        file.take(MAX_JIT_IMAGE_BYTES + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
        if data.is_empty() || data.len() as u64 > MAX_JIT_IMAGE_BYTES {
            return Err("JIT input must be non-empty and at most 128 MiB".into());
        }
        let packed = crate::store_img::maybe_compress_jit(data, true)?;
        // Already-packed input is passed through by maybe_compress_jit.
        let header = makepad_os_core::lz4_boot::parse_header(&packed, MAX_JIT_IMAGE_BYTES)
            .map_err(|e| format!("invalid compressed JIT image: {e:?}"))?;
        if header.uncompressed_len == 0 { return Err("empty compressed JIT image".into()); }
        if packed.len() > wire_limit { return Err("store upload exceeds 128 MiB including the key".into()); }
        payload.extend_from_slice(&packed);
    } else {
        file.take(wire_limit as u64 + 1).read_to_end(&mut payload).map_err(|e| e.to_string())?;
        if payload.len() > STORE_PUT_MAX_BYTES { return Err("store upload exceeds 128 MiB including the key".into()); }
    }
    Ok(payload)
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
    let mut slot_trial = None;
    let (kind, payload, dry) = match (command, tail) {
        ("ping", []) => (PushKind::Ping, Vec::new(), false),
        ("reboot-stock", []) => (PushKind::RebootStock, makepad_os_core::ota::REBOOT_STOCK_PAYLOAD.to_vec(), false),
        ("reboot", []) => (PushKind::Reboot, Vec::new(), false),
        ("console", []) => (PushKind::ReadPstore, b"console".to_vec(), false),
        ("pstore", []) => (PushKind::ReadPstore, Vec::new(), false),
        ("commit", []) => (PushKind::CommitSlot, Vec::new(), false),
        ("start-jit", []) => (PushKind::StartJit, Vec::new(), false),
        ("start-jit", [key]) => {
            let key = store_key(key.as_bytes()).ok_or("invalid JIT store key")?;
            (PushKind::StartJit, key.as_bytes().to_vec(), false)
        }
        ("put", [key, path] | [key, path, "--lz4"]) => {
            let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
            (PushKind::StorePut, store_put_payload(key, file, tail.len() == 3)?, false)
        }
        ("kexec", [path, ..]) if tail.len() == 1 || tail.len() == 2 && tail[1] == "--dry-run" => {
            (PushKind::KernelKexec, read_kernel_image(path)?, tail.len() == 2)
        }
        ("stage", [slot, path, rest @ ..]) => {
            let slot = match *slot { "A" | "a" => 0, "B" | "b" => 1, _ => return Err("expected slot A or B".into()) };
            let tries = match rest {
                [] => 3,
                ["--tries", n] => n.parse::<u8>().ok().filter(|n| (1..=5).contains(n)).ok_or("expected 1 to 5 trial boots")?,
                _ => return Err("expected stage <A|B> <Image> [--tries N]".into()),
            };
            slot_trial = Some((slot, tries));
            (PushKind::KernelSlotStage, read_kernel_image(path)?, false)
        }
        _ => return Err("expected ping, console, pstore, reboot, reboot-stock, kexec <Image> [--dry-run], put <key> <file> [--lz4], start-jit [key], stage <A|B> <Image> [--tries N], or commit".into()),
    };
    let start = Instant::now();
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    let mut header = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK | if dry { OTA_FLAG_DRY_RUN } else { 0 }, seq, &payload);
    if let Some((slot, tries)) = slot_trial {
        header.target_slot = slot;
        header.pending_tries = tries;
        header.header_crc32 = header.compute_crc32();
    }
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
        let ack = if !matches!(kind, PushKind::StorePut | PushKind::KernelSlotStage) && frame.len() <= UDP_MAX_PAYLOAD {
            exchange(&socket, &frame, seq, None, true)?
        } else {
            upload_chunked(&socket, &frame, seq, start)?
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
    fn ota_put_lz4_payload_decodes_to_input() {
        let input = test_image();
        let key = "/sys/makepad-jit.elf";
        let payload = store_put_payload(key, &input[..], true).unwrap();
        let (stored_key, data) = makepad_os_core::ota::split_store_put(&payload).unwrap();
        assert_eq!(stored_key, key);
        assert!(data.starts_with(b"MKPLZ401") && data.len() < input.len());
        let mut decoded = vec![0; input.len()];
        let (_, n) = makepad_os_core::lz4_boot::decompress_image(data, &mut decoded, 128 << 20).unwrap();
        assert_eq!(n, input.len());
        assert_eq!(decoded, input);
        assert_eq!(store_put_payload(key, data, true).unwrap(), payload);
        assert!(store_put_payload(key, &[][..], true).is_err());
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
            ("reboot-stock", false, true),
            ("put", false, true),
            ("stage", false, true),
            ("start-jit", false, true),
            ("start-jit-key", false, true),
            ("commit", false, true),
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
                    "reboot-stock" => {
                        assert_eq!(h.push_kind(), Some(PushKind::RebootStock));
                        assert_eq!(data, makepad_os_core::ota::REBOOT_STOCK_PAYLOAD);
                        None
                    }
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
                    "stage" => {
                        assert_eq!(h.push_kind(), Some(PushKind::KernelSlotStage));
                        assert_eq!((h.target_slot, h.pending_tries), (1, 2));
                        assert!(dropped_first && data == test_image());
                        None
                    }
                    "put" => {
                        assert_eq!(h.push_kind(), Some(PushKind::StorePut));
                        assert!(dropped_first);
                        let (key, bytes) = makepad_os_core::ota::split_store_put(data).unwrap();
                        assert_eq!(key, "/apps/example");
                        assert_eq!(bytes, test_image());
                        None
                    }
                    "start-jit" | "start-jit-key" => {
                        assert_eq!(h.push_kind(), Some(PushKind::StartJit));
                        assert_eq!(data, if operation == "start-jit" { &b""[..] } else { &b"/sys/test.elf"[..] });
                        None
                    }
                    "commit" => {
                        assert_eq!(h.push_kind(), Some(PushKind::CommitSlot));
                        assert!(data.is_empty());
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
            let custom_key = cmd == "start-jit-key";
            let cmd = if custom_key { "start-jit" } else { cmd };
            let mut args = vec![cmd.to_string(), addr.clone()];
            if custom_key {
                args.push("/sys/test.elf".into());
            }
            if cmd == "stage" {
                args.extend(["B".into(), path.to_str().unwrap().into(), "--tries".into(), "2".into()]);
            }
            if cmd == "put" {
                args.extend(["/apps/example".into(), path.to_str().unwrap().into()]);
            }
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
        let cases: [(PushKind, &[u8]); 5] =
            [(PushKind::KernelKexec, &image), (PushKind::ReadPstore, b"console"), (PushKind::ReadPstore, b""), (PushKind::Reboot, b""),
             (PushKind::RebootStock, makepad_os_core::ota::REBOOT_STOCK_PAYLOAD)];
        let request_count = cases.len() + 1;
        let task = thread::spawn(move || {
            let mut buf = [0; UDP_MAX_PAYLOAD];
            // The unsigned packets bypass the client's local check, then one wrong-key CLI request.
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
