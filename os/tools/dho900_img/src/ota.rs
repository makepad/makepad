#![forbid(unsafe_code)]
//! Host half of the RK3399 maintenance protocol. One connected IPv4 UDP socket per
//! request binds replies to the selected peer, including during chunk retransmission.
use crate::{flags::Flags, jit_cache::JitCache, Result};
use dho900_pkg::entries::PoolArchive;
use makepad_os_core::{
    abi::NET_SAFE_UDP_PORT,
    arm64::{authorize_ota_header, kexec_image_size, parse_ota_key, sign_ota_header, KEXEC_MAX_BYTES},
    jit_cache_pack::{is_warm_key, ArchiveError, ArchiveSource, CODEDB_DIR, POOL_DIR, V2_MAGIC},
    jit_manifest::fits_store_put,
    net_proto::{build_chunk, parse_chunk, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA, UDP_MAX_PAYLOAD},
    ota::{pool::{self, Op}, Sha256, store_key, OtaAck, OtaHeader, OtaStatus, PushKind, DEFAULT_JIT_KEY, MAX_JIT_IMAGE_BYTES,
        OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_HEADER_LEN, STORE_PUT_MAX_BYTES},
};
use std::{
    ffi::OsStr,
    io::{self, Read, Seek, Write},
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
/// How long a source patch's answer may take: the app may first attach its front, then compile.
const PATCH_DEADLINE: Duration = Duration::from_secs(300);
const PIPELINE_MAX_WINDOW: usize = 24;
const PIPELINE_MIN_WINDOW: usize = 4;

/// How a request's final ack is taken.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// `Ok`, or the request failed.
    Ok,
    /// The device's answer, whatever its status (a source patch's: text follows), waited for up
    /// to this long.
    Answer(Duration),
}

impl Verdict {
    /// `ack` (of a status other than `ChunkAck`) answers request `seq`: the request's result.
    fn take(self, ack: OtaAck, seq: u32) -> Result<OtaAck> {
        let status = OtaStatus::from_u16(ack.status);
        if status == OtaStatus::Ok || (matches!(self, Verdict::Answer(_)) && ack.seq == seq) {
            return Ok(ack);
        }
        Err(format!("board refused request: {status:?} (detail {})", ack.detail))
    }
}

fn upload_chunked(socket: &UdpSocket, frame: &[u8], seq: u32, start: Instant, verdict: Verdict) -> Result<OtaAck> {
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
    let single_wait = match verdict { Verdict::Answer(wait) if total_chunks == 1 => wait, _ => DEADLINE };
    let ack0 = exchange(socket, &datagram[..n0], seq, Some((0, first_end as u32)), total_chunks == 1, single_wait, verdict)?;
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
                let ack = verdict.take(ack, seq)?;
                eprintln!("{} / {} bytes acknowledged", frame.len(), frame.len());
                return Ok(ack);
            }
        }

        let deadline = match verdict {
            _ if acked_chunks + 1 < total_chunks => DEADLINE,
            Verdict::Answer(wait) => wait,
            Verdict::Ok => COMMIT_DEADLINE,
        };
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
                        let ack = verdict.take(ack, seq)?;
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

fn exchange(socket: &UdpSocket, packet: &[u8], seq: u32, chunk: Option<(u32, u32)>, final_chunk: bool, timeout: Duration,
    verdict: Verdict) -> Result<OtaAck> {
    let deadline = Instant::now() + timeout;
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
                // Only the final ack is an answer: a refused first chunk fails the request.
                let ack = if final_chunk { verdict } else { Verdict::Ok }.take(ack, seq)?;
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

fn lz4_input_limit(key: &str) -> u64 {
    match key {
        DEFAULT_JIT_KEY => MAX_JIT_IMAGE_BYTES,
        _ => STORE_PUT_MAX_BYTES as u64,
    }
}

/// Build the StorePut wire payload, including its length-prefixed key.
fn store_put_payload(key: &str, file: impl Read, lz4: bool) -> Result<Vec<u8>> {
    let key = store_key(key.as_bytes()).ok_or("invalid store key")?;
    let mut payload = (key.len() as u32).to_le_bytes().to_vec();
    payload.extend_from_slice(key.as_bytes());
    let wire_limit = STORE_PUT_MAX_BYTES - payload.len();
    if lz4 {
        let input_limit = lz4_input_limit(key);
        let mut data = Vec::new();
        file.take(input_limit + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
        if data.is_empty() || data.len() as u64 > input_limit {
            return Err(format!("LZ4 input must be non-empty and at most {} MiB", input_limit >> 20));
        }
        let prepacked = makepad_os_core::lz4_boot::is_mkplz4(&data);
        let packed = crate::store_img::maybe_compress_jit(data, true)?;
        // Already-packed input is passed through by maybe_compress_jit.
        let header = makepad_os_core::lz4_boot::parse_header(&packed, input_limit)
            .map_err(|e| format!("invalid compressed input: {e:?}"))?;
        if header.uncompressed_len == 0 { return Err("empty compressed input".into()); }
        if packed.len() > wire_limit { return Err("store upload exceeds 128 MiB including the key".into()); }
        if prepacked && header.flags & makepad_os_core::lz4_boot::MKPLZ4_FLAG_BLOCK_SHA256 != 0 {
            crate::lz4_pack::unpack_mkplz4(&packed, input_limit)?;
        }
        payload.extend_from_slice(&packed);
    } else {
        file.take(wire_limit as u64 + 1).read_to_end(&mut payload).map_err(|e| e.to_string())?;
        if payload.len() > STORE_PUT_MAX_BYTES { return Err("store upload exceeds 128 MiB including the key".into()); }
    }
    Ok(payload)
}

/// An MKPJCP01 table seeds sealed CodeDB generations only: the pool travels as MKPJCP02, and no
/// retired boot file or Relax store is accepted. The whole table is checked before the first put.
fn put_cache(cache: &JitCache, mut send: impl FnMut(PushKind, Vec<u8>) -> Result<()>) -> Result<()> {
    for (path, data) in cache.iter() {
        if path.starts_with(POOL_DIR) { return Err("pool files require MKPJCP02".into()); }
        if !is_warm_key(path) { return Err(format!("{path} is not a JIT cache key: only {CODEDB_DIR} is")); }
        if !fits_store_put(path.as_bytes(), data.len() as u64) {
            return Err(format!("{path}: cache entry exceeds the StorePut limit"));
        }
    }
    if cache.is_empty() { return Err(format!("the cache holds no {CODEDB_DIR} generation")); }
    cache.unpack_selector_last(|path, data| {
        send(PushKind::StorePut, store_put_payload(path, data, false)?).map_err(|e| format!("{path}: {e}"))
    })
}

/// A pool links only into the boot set it is sealed to: this resident JIT, std and source packs,
/// with no local edits. On any other set the device boots cold and recompiles the app on its own
/// cores and RAM, so a pool for another set is refused before its first packet.
pub(crate) fn check_boot_set(pack: &str, words: &[&str]) -> Result<PoolArchive> {
    const NEEDS: &str = "put-cache of an MKPJCP02 pool requires the boot set it is sealed to: --jit-elf FILE --std-bundle FILE|DIR --git-pack FILE, and --commercial-pack FILE for the DSO";
    let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
    let f = Flags::parse(&words, &["--jit-elf", "--std-bundle", "--git-pack", "--commercial-pack"], &[])?;
    let (Some(jit), Some(std_path), Some(base)) = (f.get("--jit-elf"), f.get("--std-bundle"), f.get("--git-pack")) else { return Err(NEEDS.into()) };
    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    let commercial = f.get("--commercial-pack").map(read).transpose()?;
    let std_bundle = crate::store_img::read_std_bundle(std::path::Path::new(std_path))?;
    let pool = PoolArchive::open(read(pack)?, false)?;
    crate::store_img::check_pool_inputs(&pool, &read(jit)?, &std_bundle, &read(base)?, commercial.as_deref())
        .map_err(|e| format!("{pack} is not sealed to this boot set ({e}): rerun jit-prewarm with this --jit-elf and these packs"))?;
    Ok(pool)
}

/// First pass over the same file handle. Bind the second pass to these exact
/// bytes so even a concurrent file replacement cannot commit unchecked input.
struct CheckedInput<'a, R> {
    input: &'a mut R,
    len: u64,
    hash: Sha256,
}

impl<R: Read> ArchiveSource for &mut CheckedInput<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> std::result::Result<usize, ArchiveError> {
        let n = self.input.read(out).map_err(|_| ArchiveError::Io)?;
        self.len = self.len.checked_add(n as u64).filter(|&n| n <= u64::MAX / 8).ok_or(ArchiveError::Io)?;
        self.hash.update(&out[..n]);
        Ok(n)
    }
}

fn pool_udp(socket: &UdpSocket, key: &[u8; 32], request: &[u8]) -> Result<Vec<u8>> {
    let op = pool::decode(key, request).ok_or("invalid pool request")?.op;
    let timeout = if matches!(op, Op::Data | Op::Commit) { COMMIT_DEADLINE } else { DEADLINE };
    let end = Instant::now() + timeout;
    let mut buf = [0; pool::MAX_PACKET + 1];
    while Instant::now() < end {
        if let Err(e) = socket.send(request) {
            if !is_transient_link_err(&e) { return Err(e.to_string()); }
            std::thread::sleep(RETRY);
            continue;
        }
        let until = end.min(Instant::now() + RETRY);
        while let Some(n) = recv(socket, until, &mut buf)? {
            let bytes = &buf[..n];
            let reply = pool::decode(key, bytes).ok_or("expected an authenticated v2 pool reply")?;
            if request.ends_with(&reply.token) { return Ok(bytes.to_vec()); }
        }
    }
    Err("timed out waiting for v2 pool reply".into())
}

fn pool_request(
    key: &[u8; 32], exchange: &mut impl FnMut(&[u8]) -> Result<Vec<u8>>,
    op: Op, token: &[u8; 32], value: u64, body: &[u8],
) -> Result<(u64, Option<[u8; 32]>)> {
    let mut buf = [0; pool::MAX_PACKET];
    let request = pool::encode(&mut buf, key, op, token, value, body).ok_or("invalid pool packet")?;
    let bytes = exchange(request)?;
    let ack = pool::decode(key, &bytes).ok_or("expected an authenticated v2 pool reply")?;
    if !request.ends_with(&ack.token) { return Err("stale pool reply".into()); }
    if ack.op == Op::Refused {
        return Err(format!("pool {op:?} refused: {:?}", OtaStatus::from_u16(ack.value.try_into().unwrap_or(u16::MAX))));
    }
    if ack.op != Op::Ack { return Err("invalid pool reply".into()); }
    let session = if op == Op::Hello {
        Some(ack.body.try_into().map_err(|_| "missing v2 pool challenge")?)
    } else {
        if !ack.body.is_empty() { return Err("unexpected pool reply payload".into()); }
        None
    };
    Ok((ack.value, session))
}

fn send_pool(
    file: &mut (impl Read + Seek), key: &[u8; 32], mut exchange: impl FnMut(&[u8]) -> Result<Vec<u8>>,
) -> Result<u64> {
    file.rewind().map_err(|e| e.to_string())?;
    let mut checked = CheckedInput { input: file, len: 0, hash: Sha256::new() };
    pool::preflight(&mut checked, &mut vec![0; 64 << 10]).map_err(|e| format!("pool preflight: {e}"))?;
    let len = checked.len;
    let digest = checked.hash.finalize();
    file.rewind().map_err(|e| e.to_string())?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
    let nonce = Sha256::digest(&now.as_nanos().to_le_bytes());
    let (generation, Some(token)) = pool_request(key, &mut exchange, Op::Hello, &nonce, len, &digest)?
        else { return Err("missing session".into()) };
    let session: String = token.iter().map(|b| format!("{b:02x}")).collect();
    eprintln!("MKPJCP02 session {session}, {len} bytes");
    let result = (|| -> Result<u64> {
        let mut buf = [0; pool::DATA];
        let mut offset = 0;
        while offset < len {
            let n = (len - offset).min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
            let (received, _) = pool_request(key, &mut exchange, Op::Data, &token, offset, &buf[..n])?;
            offset += n as u64;
            if received != offset { return Err("wrong v2 pool offset".into()); }
        }
        let (selected, _) = pool_request(key, &mut exchange, Op::Commit, &token, len, &[])?;
        if selected == 0 || (selected != generation && Some(selected) != generation.checked_add(1)) {
            return Err("unexpected pool generation".into());
        }
        Ok(selected)
    })();
    if result.is_err() {
        let _ = pool_request(key, &mut exchange, Op::Reset, &token, 0, &[]);
    }
    result
}

struct Request<'a> {
    command: &'a str,
    peer: SocketAddrV4,
    key: Option<[u8; 32]>,
    slot_trial: Option<(u8, u8)>,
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
    let mut request = Request { command, peer, key, slot_trial: None };
    let (kind, payload, dry) = match (command, tail) {
        ("ping", []) => (PushKind::Ping, Vec::new(), false),
        ("reboot-stock", []) => (PushKind::RebootStock, makepad_os_core::ota::REBOOT_STOCK_PAYLOAD.to_vec(), false),
        ("reboot", []) => (PushKind::Reboot, Vec::new(), false),
        ("console", []) => (PushKind::ReadPstore, b"console".to_vec(), false),
        ("threads", []) => (PushKind::ReadPstore, b"threads".to_vec(), false),
        ("pstore", []) => (PushKind::ReadPstore, Vec::new(), false),
        ("commit", []) => (PushKind::CommitSlot, Vec::new(), false),
        ("clear-cache", []) => (PushKind::CacheClear, Vec::new(), false),
        ("clear-overlay-src", []) => (PushKind::ClearOverlaySrc, Vec::new(), false),
        ("patch", [path, file]) => return send_patch(&request, path, file, out),
        ("start-jit", []) => (PushKind::StartJit, Vec::new(), false),
        ("start-jit", [key]) => {
            let key = store_key(key.as_bytes()).ok_or("invalid JIT store key")?;
            (PushKind::StartJit, key.as_bytes().to_vec(), false)
        }
        ("put", [key, path] | [key, path, "--lz4"]) => {
            let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
            if store_key(key.as_bytes()) == Some(DEFAULT_JIT_KEY) {
                eprintln!("note: the device's code pool is sealed to the JIT this replaces; it boots cold until put-cache imports a pool jit-prewarm made from {path}");
            }
            (PushKind::StorePut, store_put_payload(key, file, tail.len() == 3)?, false)
        }
        ("reset-pool", [session]) => {
            let key = request.key.as_ref().ok_or("reset-pool requires --key or MAKEPAD_OTA_KEY")?;
            let token = parse_ota_key(session).ok_or("expected the 64 hexadecimal digits of the pool session")?;
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
            socket.connect(peer).map_err(|e| e.to_string())?;
            let (value, _) = pool_request(key, &mut |b| pool_udp(&socket, key, b), Op::Reset, &token, 0, &[])?;
            if value != 0 { return Err("invalid reset reply".into()); }
            return writeln!(out, "OK reset-pool").map_err(|e| e.to_string());
        }
        ("put-cache", [path, boot_set @ ..]) => {
            let key = request.key.as_ref().ok_or("put-cache requires --key or MAKEPAD_OTA_KEY")?;
            let mut file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
            let mut magic = [0; 8];
            file.read_exact(&mut magic).map_err(|e| format!("{path}: {e}"))?;
            if magic == V2_MAGIC {
                // Upload the exact archive bound to this boot set, even if the
                // caller replaces the path or updates the open file in place.
                let pool = check_boot_set(path, boot_set)?;
                let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
                socket.connect(peer).map_err(|e| e.to_string())?;
                let generation = send_pool(&mut io::Cursor::new(pool.bytes()), key, |bytes| pool_udp(&socket, key, bytes))?;
                return writeln!(out, "OK put-cache MKPJCP02 generation {generation}").map_err(|e| e.to_string());
            }
            if magic != makepad_os_core::lz4_boot::MKPLZ4_MAGIC { return Err("unknown cache transport".into()); }
            if !boot_set.is_empty() { return Err("an MKPJCP01 table carries no pool: the boot set options are for MKPJCP02".into()); }
            let mut bytes = magic.to_vec();
            file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            let cache = JitCache::unpack(&bytes)?;
            drop(bytes);
            put_cache(&cache, |kind, payload| send_request(&request, kind, payload, false, &mut io::sink()))?;
            return writeln!(out, "OK put-cache {} files, {} bytes", cache.len(), cache.value_bytes()).map_err(|e| e.to_string());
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
            request.slot_trial = Some((slot, tries));
            (PushKind::KernelSlotStage, read_kernel_image(path)?, false)
        }
        _ => return Err("expected ping, console, threads, pstore, reboot, reboot-stock, kexec <Image> [--dry-run], put <key> <file> [--lz4], put-cache <jit-cache.pack>, reset-pool <session>, clear-cache, clear-overlay-src, patch <src-path> <file>, start-jit [key], stage <A|B> <Image> [--tries N], or commit".into()),
    };
    send_request(&request, kind, payload, dry, out)
}

/// `JitSourcePatch`'s payload: the path's length (`u16` LE), the path, the source.
fn patch_payload(path: &str, source: &[u8]) -> Result<Vec<u8>> {
    let len = u16::try_from(path.len()).map_err(|_| format!("{path}: path too long"))?;
    Ok([&len.to_le_bytes()[..], path.as_bytes(), source].concat())
}

/// The device's path of a source file: `/src/` and the path in the source tree, as `src_path`
/// gives it with or without the `/src/` lead.
fn device_src_path(src_path: &str) -> Result<String> {
    let path = format!("/src/{}", src_path.strip_prefix("/src/").unwrap_or(src_path).trim_start_matches('/'));
    makepad_os_core::ota_patch::edit_path(&path).map_err(|why| format!("{src_path}: {why}"))?;
    Ok(path)
}

/// Sends `file` as the new text of the device's source file `src_path` and prints the app's
/// answer: patched live, saved for the next launch, or refused with the compiler's words.
fn send_patch(request: &Request<'_>, src_path: &str, file: &str, out: &mut impl Write) -> Result<()> {
    let key = request.key.as_ref().ok_or("patch requires --key or MAKEPAD_OTA_KEY")?;
    let path = device_src_path(src_path)?;
    let source = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    std::str::from_utf8(&source).map_err(|_| format!("{file}: not UTF-8 text"))?;
    let payload = patch_payload(&path, &source)?;
    let start = Instant::now();
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    let mut header = OtaHeader::for_payload(PushKind::JitSourcePatch, OTA_FLAG_EXPECT_ACK, seq, &payload);
    sign_ota_header(key, &mut header);
    let frame = [&header.to_bytes()[..], &payload].concat();
    // One socket throughout: the device knows a repeat of this patch by its sender.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    socket.connect(request.peer).map_err(|e| e.to_string())?;
    let mut ack = upload_chunked(&socket, &frame, seq, start, Verdict::Answer(PATCH_DEADLINE))?;
    // The answer's text follows its ack. When a piece of it is lost, the last chunk again: the
    // device answers a repeat from its record, without applying the patch twice.
    let last = (frame.len() - 1) / CHUNK_MAX_DATA;
    let mut datagram = [0u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
    let h = ChunkHeader { seq: last as u32, offset: (last * CHUNK_MAX_DATA) as u32, total_len: frame.len() as u32 };
    let n = build_chunk(&mut datagram, h, &frame[last * CHUNK_MAX_DATA..]).ok_or("cannot encode chunk")?;
    for _ in 0..4 {
        if let Some(text) = collect_text(&socket, ack.detail as usize)? {
            let text = String::from_utf8_lossy(&text);
            let ms = start.elapsed().as_secs_f64() * 1000.;
            return match OtaStatus::from_u16(ack.status) {
                OtaStatus::Ok => writeln!(out, "OK patch {path} in {ms:.0} ms: live\n{text}").map_err(|e| e.to_string()),
                OtaStatus::Saved => writeln!(out, "OK patch {path} in {ms:.0} ms: saved, not live\n{text}").map_err(|e| e.to_string()),
                OtaStatus::Refused => Err(format!("patch {path} refused: it does not compile\n{text}")),
                status => Err(format!("patch {path}: the device answered {status:?}\n{text}")),
            };
        }
        ack = exchange(&socket, &datagram[..n], seq, Some((last as u32, 0)), true, DEADLINE, Verdict::Answer(DEADLINE))?;
    }
    Err(format!("patch {path}: the device's answer did not arrive whole"))
}

fn send_request(request: &Request<'_>, kind: PushKind, payload: Vec<u8>, dry: bool, out: &mut impl Write) -> Result<()> {
    let command = request.command;
    let start = Instant::now();
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    let mut header = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK | if dry { OTA_FLAG_DRY_RUN } else { 0 }, seq, &payload);
    if let Some((slot, tries)) = request.slot_trial {
        header.target_slot = slot;
        header.pending_tries = tries;
        header.header_crc32 = header.compute_crc32();
    }
    if let Some(key) = &request.key {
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
        socket.connect(request.peer).map_err(|e| e.to_string())?;
        let ack = if !matches!(kind, PushKind::StorePut | PushKind::KernelSlotStage) && frame.len() <= UDP_MAX_PAYLOAD {
            let timeout = if matches!(kind, PushKind::CacheClear | PushKind::ClearOverlaySrc) { COMMIT_DEADLINE } else { DEADLINE };
            exchange(&socket, &frame, seq, None, true, timeout, Verdict::Ok)?
        } else {
            upload_chunked(&socket, &frame, seq, start, Verdict::Ok)?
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
    use crate::jit_cache::TableWriter;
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
    fn put_cache_checks_the_whole_table_before_uploading_only_codedb() {
        let args = ["put-cache".into(), "192.0.2.1".into(), "jit-cache.pack".into()];
        assert!(run_with_env(&args, None, &mut io::sink()).unwrap_err().contains("requires --key"));
        let seal = "ab".repeat(32);
        let (meta, root) = (format!("{CODEDB_DIR}{seal}/{seal}.meta"), format!("{CODEDB_DIR}{seal}/root"));
        let pack = |entries: &[(&str, &[u8])]| {
            let mut table = TableWriter::default();
            for (key, value) in entries { table.push(key, value).unwrap(); }
            JitCache::decode(table.finish().unwrap()).unwrap()
        };
        let cache = pack(&[(&meta, b"meta"), (&root, b"root")]);
        let mut requests = Vec::new();
        put_cache(&cache, |kind, payload| {
            assert_eq!(kind, PushKind::StorePut);
            let (path, data) = makepad_os_core::ota::split_store_put(&payload).unwrap();
            assert_eq!(cache.get(path), Some(data));
            requests.push(path.to_string());
            Ok(())
        }).unwrap();
        assert_eq!(requests, [meta.as_str(), root.as_str()]);
        let err = put_cache(&cache, |_, _| Err("write failed".into())).unwrap_err();
        assert!(err.contains("write failed"));
        let pool = "/cache/code/packs/00112233445566778899aabbccddeeff.pack";
        for retired in [pool, makepad_os_core::jit_manifest::POOL_SELECTOR_KEY, "/cache/jit_boot_manifest.bin", "/cache/jit_code_snap.bin",
            "/cache/jit_baseline.seed", "/cache/jit_provided.bin", "/cache/relax/unit", "/cache/midgard_shaders.bin"] {
            let mut mixed = [(root.as_str(), &b"root"[..]), (retired, b"x")];
            mixed.sort_by_key(|entry| entry.0);
            for table in [pack(&[(retired, b"x")]), pack(&mixed)] {
                let err = put_cache(&table, |_, _| panic!("uploaded before the checks")).unwrap_err();
                assert!(err.contains(if retired.starts_with("/cache/code/") { "MKPJCP02" } else { "not a JIT cache key" }), "{retired}: {err}");
            }
        }
    }

    #[test]
    fn ota_put_lz4_jit_uses_jit_limit_and_preserves_packed_bytes() {
        assert_eq!(lz4_input_limit(DEFAULT_JIT_KEY), 256 << 20);
        assert_eq!(lz4_input_limit("/other"), 128 << 20);
        let image = vec![42; 4096];
        let payload = store_put_payload(DEFAULT_JIT_KEY, &image[..], true).unwrap();
        let (key, packed) = makepad_os_core::ota::split_store_put(&payload).unwrap();
        assert_eq!(key, DEFAULT_JIT_KEY);
        assert!(packed.len() < image.len());
        let mut decoded = vec![0; image.len()];
        let (_, n) = makepad_os_core::lz4_boot::decompress_image(packed, &mut decoded, 256 << 20).unwrap();
        assert_eq!(&decoded[..n], &image[..]);
        assert_eq!(store_put_payload(key, packed, true).unwrap(), payload);
        assert_eq!(store_put_payload(key, packed, false).unwrap(), payload);
    }

    #[test]
    fn ota_put_arm64_elf_matches_the_paged_jit_packer() {
        use makepad_os_core::lz4_boot::{self, ELF_MERKLE_BLOCK_SIZE, MKPLZ4_FLAG_ARM64_BRANCHES, MKPLZ4_FLAG_BLOCK_SHA256};
        let mut elf = dho900_pkg::entries::test_elf(&[]);
        for pc in 0..(ELF_MERKLE_BLOCK_SIZE as u32 / 2) {
            let bl = 0x9400_0000 | (5u32.wrapping_sub(pc) & 0x03ff_ffff);
            elf.extend_from_slice(&bl.to_le_bytes());
        }
        let payload = store_put_payload(DEFAULT_JIT_KEY, &elf[..], true).unwrap();
        let (_, packed) = makepad_os_core::ota::split_store_put(&payload).unwrap();
        assert_eq!(packed, crate::lz4_pack::compress_arm64_jit_verified(&elf).unwrap());
        let header = lz4_boot::parse_header(packed, MAX_JIT_IMAGE_BYTES).unwrap();
        assert_eq!(header.block_size as usize, ELF_MERKLE_BLOCK_SIZE);
        assert_eq!(header.block_count, 3);
        assert_eq!(header.payload_sha256, Sha256::digest(&elf));
        assert_ne!(header.flags & MKPLZ4_FLAG_ARM64_BRANCHES, 0);
        assert_ne!(header.flags & MKPLZ4_FLAG_BLOCK_SHA256, 0);
        let leaves = lz4_boot::block_hashes(packed, &header).unwrap();
        assert_eq!(lz4_boot::elf_merkle_from_table(header.uncompressed_len, header.block_size, leaves),
            Some(lz4_boot::elf_merkle_sha256(&elf)));
        assert_eq!(store_put_payload(DEFAULT_JIT_KEY, packed, true).unwrap(), payload);
        let mut tampered = packed.to_vec();
        tampered[lz4_boot::MKPLZ4_HEADER_LEN + header.block_count as usize * lz4_boot::MKPLZ4_BLOCK_ENTRY_LEN] ^= 1;
        assert!(store_put_payload(DEFAULT_JIT_KEY, &tampered[..], true).unwrap_err().contains("BlockSha256Mismatch"));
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
            ("threads", false, true),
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
            ("clear-cache", false, true),
            ("clear-overlay-src", false, true),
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
                    "console" | "threads" | "pstore" => {
                        assert_eq!(h.push_kind(), Some(PushKind::ReadPstore));
                        assert_eq!(data, if operation == "pstore" { &[][..] } else { operation.as_bytes() });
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
                    "clear-cache" | "clear-overlay-src" => {
                        let kind = if operation == "clear-cache" { PushKind::CacheClear } else { PushKind::ClearOverlaySrc };
                        assert_eq!(h.push_kind(), Some(kind));
                        assert!(data.is_empty() && h.flags & OTA_FLAG_DRY_RUN == 0);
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
            if matches!(cmd, "console" | "threads" | "pstore") {
                assert_eq!(out, text);
            } else {
                assert!(std::str::from_utf8(&out).unwrap().starts_with(&format!("OK {cmd} epoch 3")));
            }
        }
        fs::remove_file(path).unwrap();
        task.join().unwrap();
    }

    /// A source patch's answer as the device sends it: the ack, then the text in chunks, but
    /// for the piece `lose`.
    fn answer_patch(board: &UdpSocket, peer: std::net::SocketAddr, status: OtaStatus, seq: u32, text: &[u8], lose: Option<usize>) {
        let mut buf = [0; UDP_MAX_PAYLOAD + 1];
        board.send_to(&OtaAck::new(status, seq, 3, text.len() as u32).to_bytes(), peer).unwrap();
        for (i, piece) in text.chunks(CHUNK_MAX_DATA).enumerate().filter(|&(i, _)| Some(i) != lose) {
            let head = ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: text.len() as u32 };
            let n = build_chunk(&mut buf, head, piece).unwrap();
            board.send_to(&buf[..n], peer).unwrap();
        }
    }

    #[test]
    fn device_src_paths_take_plain_source_files() {
        assert_eq!(device_src_path("apps/dso/src/app.rs").unwrap(), "/src/apps/dso/src/app.rs");
        assert_eq!(device_src_path("/src/apps/dso/src/app.rs").unwrap(), "/src/apps/dso/src/app.rs");
        assert_eq!(device_src_path("/apps/dso/theme.splash").unwrap(), "/src/apps/dso/theme.splash");
        for bad in ["apps/dso/Cargo.toml", "../etc/x.rs", "apps//a.rs", ""] {
            assert!(device_src_path(bad).is_err(), "{bad}");
        }
        let payload = patch_payload("/src/a.rs", b"fn a() {}").unwrap();
        assert_eq!(makepad_os_core::ota::split_patch_payload(&payload), Some((&b"/src/a.rs"[..], &b"fn a() {}"[..])));
        let args = ["patch".into(), "192.0.2.1".into(), "a.rs".into(), "a.rs".into()];
        assert!(run_with_env(&args, None, &mut io::sink()).unwrap_err().contains("requires --key"));
    }

    #[test]
    fn loopback_patch_prints_the_answer_and_asks_again_for_lost_text() {
        let board = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        board.set_read_timeout(Some(DEADLINE)).unwrap();
        let addr = board.local_addr().unwrap().to_string();
        let key = [0x0c; 32];
        let report: Vec<u8> = (0..3000).map(|i| b'a' + (i % 26) as u8).collect();
        let source: Vec<u8> = (0..3000).map(|i| b'A' + (i % 26) as u8).collect();
        let answers = [(OtaStatus::Refused, b"error: mismatched types".to_vec(), None), (OtaStatus::Ok, report.clone(), Some(1))];
        let task = thread::spawn(move || {
            let mut buf = [0; UDP_MAX_PAYLOAD + 1];
            let mut patches = Vec::new();
            for (status, text, lose) in answers {
                let mut frame = Vec::new();
                let peer = loop {
                    let (n, peer) = board.recv_from(&mut buf).unwrap();
                    let (h, chunk) = parse_chunk(&buf[..n]).expect("a patch arrives as a chunk stream");
                    if frame.len() == h.offset as usize { frame.extend_from_slice(chunk); }
                    if frame.len() < h.total_len as usize {
                        board.send_to(&OtaAck::new(OtaStatus::ChunkAck, h.seq, 3, frame.len() as u32).to_bytes(), peer).unwrap();
                        continue;
                    }
                    break peer;
                };
                let (h, payload) = verify_frame(&frame).unwrap();
                assert_eq!(h.push_kind(), Some(PushKind::JitSourcePatch));
                authorize_ota_header(Some(&key), &h).expect("a signed patch");
                let (path, text_in) = makepad_os_core::ota::split_patch_payload(payload).unwrap();
                patches.push((String::from_utf8(path.to_vec()).unwrap(), text_in.to_vec()));
                answer_patch(&board, peer, status, h.seq, &text, lose);
                if lose.is_some() {
                    // Every repeat of the last chunk gets the whole answer, until the sender is done.
                    board.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
                    while let Ok((n, from)) = board.recv_from(&mut buf) {
                        let (repeat, _) = parse_chunk(&buf[..n]).expect("a repeated chunk");
                        assert_eq!((from, repeat.offset as usize / CHUNK_MAX_DATA), (peer, (frame.len() - 1) / CHUNK_MAX_DATA));
                        answer_patch(&board, peer, status, h.seq, &text, None);
                    }
                }
            }
            patches
        });
        let file = std::env::temp_dir().join(format!("dho900-patch-{}-{}.rs", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::write(&file, &source).unwrap();
        let args = |path: &str| -> Vec<String> {
            vec!["patch".into(), addr.clone(), path.into(), file.to_str().unwrap().into(), "--key".into(), "0c".repeat(32)]
        };
        let refused = run_with_env(&args("apps/x/src/app.rs"), None, &mut io::sink()).unwrap_err();
        assert!(refused.contains("refused") && refused.contains("error: mismatched types"), "{refused}");
        let mut out = Vec::new();
        run_with_env(&args("/src/apps/x/src/view.splash"), None, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("OK patch /src/apps/x/src/view.splash") && out.contains(": live\n"), "{out}");
        assert!(out.contains(std::str::from_utf8(&report).unwrap()));
        fs::remove_file(file).unwrap();
        let patches = task.join().unwrap();
        assert_eq!(patches, [("/src/apps/x/src/app.rs".to_string(), source.clone()), ("/src/apps/x/src/view.splash".to_string(), source)]);
    }

    #[test]
    fn loopback_refuses_unsigned_maintenance_and_wrong_key() {
        let board = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = board.local_addr().unwrap();
        board.set_read_timeout(Some(DEADLINE)).unwrap();
        let image = test_image();
        let cases: [(PushKind, &[u8]); 6] =
            [(PushKind::KernelKexec, &image), (PushKind::ReadPstore, b"console"), (PushKind::ReadPstore, b"threads"),
             (PushKind::ReadPstore, b""), (PushKind::Reboot, b""),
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
            let err = exchange(&client, &frame, seq, None, true, DEADLINE, Verdict::Ok).unwrap_err();
            assert!(err.contains("board refused request: BadSignature"), "{err}");
        }
        let args = ["reboot".to_string(), addr.to_string()];
        let err = run_with_env(&args, Some(OsStr::new(&"0c".repeat(32))), &mut Vec::new()).unwrap_err();
        assert!(err.contains("board refused request: BadSignature"), "{err}");
        task.join().unwrap();

        assert!(run_with_env(&args, None, &mut Vec::new()).unwrap_err().starts_with("BadSignature"));
        for command in ["clear-cache", "clear-overlay-src"] {
            let clear = [command.to_string(), addr.to_string()];
            assert!(run_with_env(&clear, None, &mut Vec::new()).unwrap_err().ends_with(&format!("{command} requires --key or MAKEPAD_OTA_KEY")));
        }
        let err = run_with_env(&args, Some(OsStr::new("malformed-key")), &mut Vec::new()).unwrap_err();
        assert_eq!(err, "OTA key must contain exactly 64 hexadecimal digits");
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;
    use makepad_os_core::{
        abi::{crc32_ieee, StoreHolds, STORE_HOLD_CLAIM, STORE_HOLD_LEASE},
        jit_cache_pack::{read_receiver, V2Entry, V2Head, V2Kind, V2Reader, V2Writer, V2_MIN_CHUNK},
        jit_manifest::{pool_app_digest, PoolTarget, POOL_SELECTOR_KEY},
        pool_wire::{
            frame::PackBuilder,
            index::{encode_index, AppEntry, Binding, FunctionEntry, Identity, PackEntry, Page, Section},
            recipe::{AppKey, AppRecipe, AppSeal, Ordinals},
            record::{DataKind, DataRecord, DiagTail, Record, Table},
            Digest32, FileId16, FrameLocator, GenTuple, LoweringMode, NeverCancel, PoolFeatureFlags, TierRank, TierVerdict,
        },
        store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE},
    };
    use std::collections::VecDeque;

    const KEY: [u8; 32] = [41; 32];
    fn sha(bytes: &[u8]) -> Digest32 { Digest32(Sha256::digest(bytes)) }

    #[derive(PartialEq, Clone, Copy)]
    enum Fault { None, LastFrame, ColdFrame, ColdSlot, Target }

    // Two separately packed records. As in the transport fixtures, the
    // locators exercise frame integrity without executing target code.
    fn archive(seed: u8, fault: Fault) -> Vec<u8> {
        let id = FileId16([seed; 16]);
        let d = Digest32([seed; 32]);
        let mut builder = PackBuilder::new(4096).unwrap();
        let (mut functions, mut bindings, mut ids, mut symbols) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for slot in 0..2u8 {
            let obj = Digest32([slot + 1; 32]);
            builder.cut(None).unwrap();
            let entry = builder.push(&Record::Data(DataRecord {
                data_id: obj, kind: DataKind::Rodata, align: 8, size: 64, init: &[seed; 64],
                syms: Table::new(&[]), relocs: Table::new(&[]), diag: DiagTail::EMPTY,
            })).unwrap();
            let frame_id = if slot == 1 && fault == Fault::ColdFrame { 2 } else { slot as u64 };
            let f = FunctionEntry {
                fn_code_key: obj, cert_digest: d, object_id: obj, dep_summary_digest: d, cert_locator: None,
                locator: FrameLocator { pack_id: id, frame_id, raw_offset: 0, raw_len: entry.len },
                verdict: TierVerdict { rank: TierRank::O3Baseline, mode: LoweringMode::Normal, verified: true, provisional: false,
                    counting_eligible: true, capped: false, profile_present: false, profile_gen: 0 },
            };
            f.encode(&mut functions).unwrap();
            let start = ids.len();
            Identity { namespace: d, tag: 1, payload: &[slot] }.encode(&mut ids).unwrap();
            let symbol = sha(&ids[start..]);
            symbols.push((symbol, slot as u64));
            Binding { symbol, identity_off: start as u64, identity_len: (ids.len() - start) as u64,
                fn_code_key: obj, mode: LoweringMode::Normal, selected: Some(f.selection()) }.encode(&mut bindings).unwrap();
        }
        symbols.sort();
        let symbols: Vec<_> = symbols.iter().flat_map(|(_, i)| i.to_le_bytes()).collect();
        let mut pack = builder.finish(&sha).unwrap();
        if fault == Fault::LastFrame { *pack.last_mut().unwrap() ^= 1; }
        let mut packs = Vec::new();
        PackEntry { pack_id: id, file_len: pack.len() as u64, sha256: sha(&pack), pack_flags: 0 }.encode(&mut packs).unwrap();
        let target = if fault == Fault::Target { PoolTarget::X86_64Linux } else { PoolTarget::Aarch64LinuxLlsc };
        let key = AppKey { app_id_digest: pool_app_digest("wm"), target_triple_digest: target.digest(), profile_digest: sha(b"release") };
        let seal = AppSeal { key, source_seal: d, std_digest: d, abi: d, codegen_id: d, host_provided_abi: d,
            feature_flags: 0, profile_flags: 0, build_env_digest: d };
        let (mut recipes, mut apps) = (Vec::new(), Vec::new());
        let empty = Ordinals::new(&[]);
        AppRecipe { seal, entry: 0, main: 0, lang_item: None, startup: Ordinals::new(&[0]),
            cold: Ordinals::new(if fault == Fault::ColdSlot { &[2] } else { &[1] }),
            data: empty, statics: empty, vtables: empty, ctors: empty, order: empty }.encode(&mut recipes).unwrap();
        AppEntry { key, first_binding: 0, binding_count: 2, recipe_off: 0, recipe_len: recipes.len() as u64 }.encode(&mut apps).unwrap();
        let pages = [(Section::Packs, packs), (Section::Functions, functions), (Section::Bindings, bindings),
            (Section::Symbols, symbols), (Section::Identities, ids), (Section::Apps, apps), (Section::Recipes, recipes)];
        let pages = pages.each_ref().map(|(section, bytes)| Page { section: *section, bytes });
        let mut root = Vec::new();
        encode_index(42, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut root, &NeverCancel).unwrap();
        let tuple = GenTuple { generation: 42, index_id: FileId16([99; 16]), root_len: root.len() as u64, root_sha256: sha(&root) };
        let entries = vec![V2Entry { kind: V2Kind::Index, id: tuple.index_id, len: tuple.root_len, sha256: tuple.root_sha256 },
            V2Entry { kind: V2Kind::Pack, id, len: pack.len() as u64, sha256: sha(&pack) }];
        let mut writer = V2Writer::new(Vec::new(), V2_MIN_CHUNK, tuple, entries).unwrap();
        for bytes in [&root, &pack] { writer.write(bytes).unwrap(); writer.end_entry().unwrap(); }
        writer.finish().unwrap()
    }

    fn packet(op: Op, token: [u8; 32], pos: u64, body: &[u8]) -> Vec<u8> {
        pool::encode(&mut [0; pool::MAX_PACKET], &KEY, op, &token, pos, body).unwrap().to_vec()
    }

    #[derive(Default)]
    struct Mock {
        incoming: VecDeque<Vec<u8>>,
        replies: Vec<Vec<u8>>,
        protected: bool,
    }

    impl pool::Port for Mock {
        fn recv(&mut self, out: &mut [u8; pool::MAX_PACKET]) -> Option<usize> {
            let bytes = self.incoming.pop_front()?;
            out[..bytes.len()].copy_from_slice(&bytes);
            Some(bytes.len())
        }
        fn send(&mut self, bytes: &[u8]) { self.replies.push(bytes.to_vec()); }
        fn progress(&mut self) {}
        fn protect(&mut self) -> std::result::Result<(), ArchiveError> {
            self.protected = true;
            Ok(())
        }
    }

    impl Mock {
        fn deliver(&mut self, session: &mut pool::Session, store: &mut Store<'_, impl BlockDevice>) -> pool::Packet<'_> {
            let bytes = self.incoming.pop_front().unwrap();
            session.handle(store, self, &KEY, pool::decode(&KEY, &bytes).unwrap(), 1, [7; 32], Ok(()), &NeverCancel);
            pool::decode(&KEY, self.replies.last().unwrap()).unwrap()
        }

        fn start(&mut self, session: &mut pool::Session, store: &mut Store<'_, impl BlockDevice>, bytes: &[u8]) -> [u8; 32] {
            self.incoming.clear();
            self.incoming.push_back(packet(Op::Hello, [3; 32], bytes.len() as u64, &sha(bytes).0));
            let ack = self.deliver(session, store);
            assert_eq!(ack.op, Op::Ack);
            let token = ack.body.try_into().unwrap();
            for (i, body) in bytes.chunks(pool::DATA).enumerate() {
                self.incoming.push_back(packet(Op::Data, token, (i * pool::DATA) as u64, body));
            }
            self.incoming.push_back(packet(Op::Commit, token, bytes.len() as u64, &[]));
            token
        }
    }

    fn on_store(mut run: impl FnMut(&mut Store<'_, &mut [u8]>)) {
        let mut disk = vec![0; 64 * STORE_BLOCK_SIZE];
        let mut workspace = vec![0; workspace_len(64)];
        let mut store = Store::format(&mut disk[..], &mut workspace).unwrap();
        run(&mut store);
    }


    #[test]
    fn pool_sender_and_receiver_negotiate_and_retry_without_network() {
        use std::{io::Cursor, sync::mpsc};
        struct Channel {
            rx: mpsc::Receiver<Vec<u8>>,
            tx: mpsc::Sender<Vec<u8>>,
        }
        impl pool::Port for Channel {
            fn recv(&mut self, out: &mut [u8; pool::MAX_PACKET]) -> Option<usize> {
                let b = self.rx.recv().ok()?;
                out[..b.len()].copy_from_slice(&b);
                Some(b.len())
            }
            fn send(&mut self, b: &[u8]) { self.tx.send(b.to_vec()).unwrap(); }
            fn progress(&mut self) {}
            fn protect(&mut self) -> std::result::Result<(), ArchiveError> { Ok(()) }
        }
        let (tx, rx) = mpsc::channel();
        let (reply, responses) = mpsc::channel();
        let mut link = Channel { rx, tx: reply };
        let worker = std::thread::spawn(move || {
            on_store(|store| {
                let mut session = pool::Session::default();
                while let Ok(bytes) = link.rx.recv() {
                    let packet = pool::decode(&KEY, &bytes).unwrap();
                    session.handle(store, &mut link, &KEY, packet, 1, [5; 32], Ok(()), &NeverCancel);
                }
                assert_eq!(store.kv_count(), 3);
                assert!(!store.in_transaction());
            })
        });
        let mut archive = Cursor::new(archive(8, Fault::None));
        for _ in 0..2 {
            let selected = send_pool(&mut archive, &KEY, |bytes| {
                tx.send(bytes.to_vec()).unwrap();
                responses.recv().map_err(|e| e.to_string())
            }).unwrap();
            assert_eq!(selected, 1);
        }
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn pool_sender_refuses_v1_stale_and_wrong_capabilities() {
        let mut file = io::Cursor::new(archive(8, Fault::None));
        let v1 = OtaAck::new(OtaStatus::Ok, 1, 0, 0).to_bytes().to_vec();
        let stale = packet(Op::Ack, [42; 32], 0, &[1; 32]);
        let mut mixed = stale.clone();
        mixed[5] ^= makepad_os_core::ota::OTA_POOL_MERGE;
        for reply in [v1, stale, mixed] {
            assert!(send_pool(&mut file, &KEY, |request| {
                assert_eq!(pool::decode(&KEY, request).unwrap().op, Op::Hello);
                Ok(reply.clone())
            }).is_err());
        }
        let mut ops = Vec::new();
        assert!(send_pool(&mut file, &KEY, |bytes| {
            let request = pool::decode(&KEY, bytes).unwrap();
            ops.push(request.op);
            match request.op {
                Op::Hello => Ok(packet(Op::Ack, request.tag, 0, &[5; 32])),
                Op::Data => Ok(packet(Op::Ack, request.tag, 1, &[])),
                Op::Reset => Ok(packet(Op::Ack, request.tag, 0, &[])),
                _ => panic!("unexpected pool command"),
            }
        }).is_err());
        assert_eq!(ops, [Op::Hello, Op::Data, Op::Reset]);
    }

    #[test]
    fn pool_preflight_bounds_and_bad_cold_content_leave_no_writes() {
        let good = archive(8, Fault::None);
        let reader = V2Reader::open(&good[..]).unwrap();
        let table = |len| {
            let mut rows = reader.entries().to_vec();
            rows[1].len = len;
            let head = V2Head { total_len: rows[0].len.wrapping_add(len), ..*reader.head() };
            let mut out = head.encode().to_vec();
            let start = out.len();
            for row in rows { out.extend(row.encode()); }
            out.extend(crc32_ieee(&out[start..]).to_le_bytes());
            out
        };
        let limit = (STORE_PUT_MAX_BYTES - 4 - reader.entries()[1].key().unwrap().as_bytes().len()) as u64;
        assert!(V2Reader::open(&table(limit)[..]).is_ok());
        let mut bad = vec![table(limit + 1), table(u64::MAX - 1)];
        for fault in [Fault::LastFrame, Fault::ColdFrame, Fault::ColdSlot, Fault::Target] {
            bad.push(archive(8, fault));
        }
        bad.push(good[..good.len() - 1].to_vec());
        bad.push(good[..50].to_vec());
        let mut trailer = good.clone();
        *trailer.last_mut().unwrap() ^= 1;
        bad.push(trailer);
        on_store(|store| {
            let (mut link, mut session) = (Mock::default(), pool::Session::default());
            for bytes in &bad {
                let before = store.superblock().generation;
                assert!(send_pool(&mut io::Cursor::new(bytes), &KEY, |_| panic!("sent before preflight")).is_err());
                link.start(&mut session, store, bytes);
                assert_eq!(link.deliver(&mut session, store).op, Op::Refused);
                assert_eq!(store.superblock().generation, before);
                assert_eq!(store.kv_count(), 0);
                assert!(!link.protected);
                assert!(!store.in_transaction());
            }
        });
    }

    #[test]
    fn pool_interruption_at_every_boundary_and_lost_replies() {
        let first = archive(7, Fault::None);
        let second = archive(8, Fault::None);
        let count = second.len().div_ceil(pool::DATA) + 1;
        for cut in 0..=count {
            on_store(|store| {
                let (mut link, mut session) = (Mock::default(), pool::Session::default());
                link.start(&mut session, store, &first);
                let ack = link.deliver(&mut session, store);
                assert_eq!((ack.op, ack.value), (Op::Ack, 1));
                let old = read_receiver(store).unwrap();
                let before = store.superblock().generation;
                link.start(&mut session, store, &second);
                link.incoming.truncate(cut);
                if cut > 0 { link.deliver(&mut session, store); }
                assert!(!store.in_transaction());
                if cut != count {
                    assert_eq!(read_receiver(store).unwrap(), old);
                    assert_eq!(store.superblock().generation, before);
                }
                link.start(&mut session, store, &second);
                let commit = link.incoming.pop_back().unwrap();
                let repeated: VecDeque<_> = link.incoming.drain(..).flat_map(|p| [p.clone(), p]).collect();
                link.incoming = repeated;
                link.incoming.push_back(commit.clone());
                let ack = link.deliver(&mut session, store);
                assert_eq!((ack.op, ack.value), (Op::Ack, 2));
                link.incoming.push_back(commit);
                let ack = link.deliver(&mut session, store);
                assert_eq!((ack.op, ack.value), (Op::Ack, 2));
                let selected = read_receiver(store).unwrap().selector.unwrap();
                assert_eq!(selected.previous, Some(old.selector.unwrap().current));
                assert_eq!(selected.current.generation, 2);
                assert_eq!(store.superblock().generation, before + 2);
                assert_eq!(store.kv_count(), 5);
            });
        }
    }

    #[test]
    fn pool_import_work_between_packets_is_not_host_silence() {
        use makepad_os_core::pool_wire::Cancel;
        use std::cell::Cell;
        // Each importer step takes the whole silence window on a shared clock; each wait for
        // a packet takes a third of it.
        struct Work<'a>(&'a Cell<u64>);
        impl Cancel for Work<'_> {
            fn cancelled(&self) -> bool {
                self.0.set(self.0.get() + 3);
                false
            }
        }
        struct Clocked<'a> { mock: Mock, now: &'a Cell<u64>, heard: u64 }
        impl pool::Port for Clocked<'_> {
            fn recv(&mut self, out: &mut [u8; pool::MAX_PACKET]) -> Option<usize> {
                if self.now.get() - self.heard >= 3 { return None; }
                self.now.set(self.now.get() + 1);
                self.mock.recv(out)
            }
            fn send(&mut self, bytes: &[u8]) { self.mock.send(bytes); }
            fn progress(&mut self) { self.heard = self.now.get(); }
            fn protect(&mut self) -> std::result::Result<(), ArchiveError> { self.mock.protect() }
        }
        let bytes = archive(7, Fault::None);
        on_store(|store| {
            let now = Cell::new(0);
            let (mut port, mut session) = (Clocked { mock: Mock::default(), now: &now, heard: 0 }, pool::Session::default());
            port.mock.start(&mut session, store, &bytes);
            let first = port.mock.incoming.pop_front().unwrap();
            session.handle(store, &mut port, &KEY, pool::decode(&KEY, &first).unwrap(), 1, [7; 32], Ok(()), &Work(&now));
            let ack = pool::decode(&KEY, port.mock.replies.last().unwrap()).unwrap();
            assert_eq!((ack.op, ack.value), (Op::Ack, 1));
            assert!(now.get() > 3, "the importer polled its liveness hook");
            // A host that only repeats itself is still silent.
            port.mock.start(&mut session, store, &archive(8, Fault::None));
            let first = port.mock.incoming.pop_front().unwrap();
            port.mock.incoming = VecDeque::from(vec![first.clone(); 8]);
            session.handle(store, &mut port, &KEY, pool::decode(&KEY, &first).unwrap(), 1, [7; 32], Ok(()), &Work(&now));
            assert_eq!(pool::decode(&KEY, port.mock.replies.last().unwrap()).unwrap().op, Op::Refused);
            assert_eq!(port.mock.incoming.len(), 5, "the window closed before the repeats ran out");
            assert!(!store.in_transaction());
        });
    }

    #[test]
    fn pool_reset_mixed_packets_and_stale_expectations() {
        let bytes = archive(7, Fault::None);
        on_store(|store| {
            let (mut link, mut session) = (Mock::default(), pool::Session::default());
            let token = link.start(&mut session, store, &bytes);
            let reset = packet(Op::Reset, token, 0, &[]);
            *link.incoming.back_mut().unwrap() = reset.clone();
            let ack = link.deliver(&mut session, store);
            assert_eq!((ack.op, ack.value), (Op::Ack, 0));
            link.incoming.push_back(reset);
            assert_eq!(link.deliver(&mut session, store).op, Op::Ack);
            assert!(!store.in_transaction());
            link.start(&mut session, store, &bytes);
            link.incoming[1] = OtaHeader::for_payload(PushKind::CacheClear, 0, 7, &[]).to_bytes().to_vec();
            assert_eq!(link.deliver(&mut session, store).op, Op::Refused);
            assert_eq!(store.kv_count(), 0);
            link.start(&mut session, store, &bytes);
            store.put_kv(b"/src/main.rs", b"edited").unwrap();
            let before = store.superblock().generation;
            assert_eq!(link.deliver(&mut session, store).op, Op::Refused);
            assert_eq!(store.superblock().generation, before);
            assert!(read_receiver(store).unwrap().selector.is_none());
            link.start(&mut session, store, &bytes);
            let (mut other, mut writer) = (Mock::default(), pool::Session::default());
            other.start(&mut writer, store, &archive(8, Fault::None));
            assert_eq!(other.deliver(&mut writer, store).op, Op::Ack);
            let selected = read_receiver(store).unwrap();
            assert_eq!(link.deliver(&mut session, store).op, Op::Refused);
            assert_eq!(read_receiver(store).unwrap(), selected);
        });
    }

    #[test]
    fn pool_selector_lost_flush_requires_remount_and_reuses_the_generation() {
        use makepad_os_core::hal::HalError;
        struct Disk {
            bytes: Vec<u8>,
            fail_flush: Option<usize>,
        }
        impl BlockDevice for Disk {
            fn block_count(&self) -> u64 { self.bytes[..].block_count() }
            fn read_blocks(&mut self, start: u64, out: &mut [u8]) -> std::result::Result<(), HalError> {
                self.bytes[..].read_blocks(start, out)
            }
            fn write_blocks(&mut self, start: u64, data: &[u8]) -> std::result::Result<(), HalError> {
                self.bytes[..].write_blocks(start, data)
            }
            fn flush(&mut self) -> std::result::Result<(), HalError> {
                if let Some(left) = &mut self.fail_flush {
                    *left -= 1;
                    if *left == 0 { self.fail_flush = None; return Err(HalError::Io); }
                }
                Ok(())
            }
        }
        let mut work = vec![0; workspace_len(64)];
        let disk = Disk { bytes: vec![0; 64 * STORE_BLOCK_SIZE], fail_flush: None };
        let mut store = Store::format(disk, &mut work).unwrap();
        let (mut link, mut session) = (Mock::default(), pool::Session::default());
        let bytes = archive(9, Fault::None);
        link.start(&mut session, &mut store, &bytes);
        // Two dependency flushes, then the selector bitmap and superblock.
        store.device().fail_flush = Some(4);
        let receipt = link.incoming.back().unwrap().clone();
        let ack = link.deliver(&mut session, &mut store);
        assert_eq!((ack.op, ack.value), (Op::Refused, OtaStatus::Indeterminate as u64));
        link.incoming.push_back(receipt);
        assert_eq!(link.deliver(&mut session, &mut store).value, OtaStatus::Indeterminate as u64);
        assert_eq!(store.put_kv(b"/cache/other", b"x"), Err(HalError::Io));
        let mut store = Store::mount(store.into_device(), &mut work).unwrap();
        let before = store.superblock().generation;
        link.start(&mut session, &mut store, &bytes);
        let ack = link.deliver(&mut session, &mut store);
        assert_eq!((ack.op, ack.value), (Op::Ack, 1));
        assert_eq!(store.superblock().generation, before);
    }

    #[test]
    fn pool_protection_survives_the_last_lease() {
        let selector = POOL_SELECTOR_KEY.as_bytes();
        let key = b"/cache/code/packs/immutable";
        let mut holds = StoreHolds::new(Vec::new());
        assert!(holds.ota_can_clear_cache() && holds.ota_pool_idle(selector));
        assert!(!holds.protects(key));
        let lease = holds.hold(STORE_HOLD_LEASE, selector, &[1; 192]).unwrap();
        let claim = holds.hold(STORE_HOLD_CLAIM, selector, key).unwrap();
        assert!(!holds.ota_can_clear_cache() && !holds.ota_pool_idle(selector));
        assert!(holds.protects(key) && holds.protects(selector));
        assert!(!holds.protects(b"/cache/relax/unit"));
        holds.release(claim).unwrap();
        assert!(!holds.ota_pool_idle(selector));
        holds.release(lease).unwrap();
        assert!(holds.ota_pool_idle(selector));
        assert!(!holds.ota_can_clear_cache());
    }
}
