//! Host side of the Apple stage-2 Ethernet OTA protocol (UDP), and the client of a running
//! image's authenticated TCP OTA service ([`crate::ota_wire`]): `apple-img net <verb>`.
use crate::ota_wire::{self, Frame, Hello, Status, Verb, WireError, FLAG_DISCARD_OVERLAY, FLAG_FORCE, FLAG_KEEP_OVERLAY, KERNEL_ITEM, OTA_TCP_PORT};
use crate::{input, store_patch, usb_host, validate_image, Result};
use makepad_os_core::{
    arm64::{parse_ota_key, sign_ota_header},
    net_proto::{build_chunk, chunk_count, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA},
    ota::{OtaAck, OtaHeader, OtaStatus, PushKind, Sha256, OTA_ACK_LEN, OTA_FLAG_EXPECT_ACK},
    store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE},
    store_update::{self, parse_slot_byte, slot_image_key, StagedTarget, AB_ACTIVE_KEY},
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket},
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

/// An IPv4 address, with `port` unless it names its own.
pub(super) fn parse_target(addr: &OsStr, port: u16) -> Result<SocketAddrV4> {
    let s = addr.to_str().ok_or("expected an IPv4 address with optional port")?;
    s.parse().or_else(|_| s.parse::<Ipv4Addr>().map(|ip| SocketAddrV4::new(ip, port)))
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

const TCP_CONNECT: Duration = Duration::from_secs(5);
/// How long a reply may take: a payload's last chunk to land in the store, or a status.
const TCP_REPLY: Duration = Duration::from_secs(120);
/// How long an apply lets running leases finish unless told otherwise.
const DRAIN_DEFAULT_S: u64 = 30;
const NET_USAGE: &str = "usage: apple-img net <verb> [--ota-key-file <file> | --ota-key <64-hex>] <ipv4[:port]> ...
       net status <ipv4[:port]>
       net refresh-system <ipv4[:port]> <store.img[.lz4]> [--no-kernel]
       net put-cache <ipv4[:port]> <name> <file> (lands at /cache/code/<name>)
       net put-vm <ipv4[:port]> <name> <file> (lands at /vm/<name>)
       net apply <ipv4[:port]> [--force] [--drain-secs <n>] [--trial-secs <n>] [--keep-overlay | --discard-overlay]
         TCP port 9001 by default. The key is the device's /etc/ota.key (64 hex digits): --ota-key-file,
         --ota-key, MKP_OTA_KEY_FILE or MKP_OTA_KEY.";

/// The operator's OTA key: `--ota-key-file`, `--ota-key`, then `MKP_OTA_KEY_FILE` and
/// `MKP_OTA_KEY`. Every TCP command needs one.
fn tcp_key(file: Option<&OsStr>, hex: Option<&OsStr>) -> Result<[u8; 32]> {
    let file = file.map(OsString::from).or_else(|| std::env::var_os("MKP_OTA_KEY_FILE").filter(|f| !f.is_empty()));
    if let Some(path) = file {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("OTA key file {}: {e}", Path::new(&path).display()))?;
        return parse_ota_key(text.trim()).ok_or_else(|| format!("OTA key file {}: expected 64 hex characters", Path::new(&path).display()));
    }
    resolve_ota_key(hex)?.ok_or_else(|| "an OTA key is required: --ota-key-file <file> (the device's /etc/ota.key)".into())
}

/// One authenticated session with a running image's OTA service.
struct TcpOta {
    stream: TcpStream,
    key: [u8; 32],
    nonce: [u8; 32],
    seq: u64,
}

/// The text of an `Ok` answer, else why the device refused.
fn granted(answer: Frame) -> Result<String> {
    match answer.status {
        Status::Ok => Ok(answer.text),
        status => Err(format!("the device refused {:?}: {status:?}: {}", answer.verb, answer.text)),
    }
}

impl TcpOta {
    fn connect(target: SocketAddrV4, key: [u8; 32]) -> Result<Self> {
        let mut stream = TcpStream::connect_timeout(&target.into(), TCP_CONNECT).map_err(|e| format!("TCP connect to {target}: {e}"))?;
        stream.set_read_timeout(Some(TCP_REPLY)).map_err(|e| e.to_string())?;
        stream.set_write_timeout(Some(TCP_REPLY)).map_err(|e| e.to_string())?;
        let _ = stream.set_nodelay(true);
        let hello = Hello::read(&mut stream).map_err(|e| format!("{target}: {e}"))?;
        if !hello.keyed {
            return Err(format!("{target} holds no OTA key (/etc/ota.key): it refuses every command"));
        }
        Ok(Self { stream, key, nonce: hello.nonce, seq: 0 })
    }

    fn reply(&mut self) -> Result<Frame> {
        match Frame::read_sealed(&mut self.stream, &self.key, &self.nonce) {
            Ok(Some(answer)) if answer.response && answer.seq == self.seq => Ok(answer),
            Ok(Some(_)) => Err("the device answered out of sequence".into()),
            Ok(None) => Err("the device closed the session".into()),
            Err(WireError::BadMac) => Err("the answer is not sealed with this key: it is not the device's /etc/ota.key".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn send(&mut self, verb: Verb, flags: u8, text: &str, payload: Option<(u64, [u8; 32])>) -> Result<Frame> {
        self.seq += 1;
        let request = Frame::request(verb, self.seq, flags, text);
        let request = match payload { Some((len, sha256)) => request.with_payload(len, sha256), None => request };
        request.write_sealed(&mut self.stream, &self.key, &self.nonce).map_err(|e| e.to_string())?;
        self.reply()
    }

    fn call(&mut self, verb: Verb, flags: u8, text: &str) -> Result<String> {
        let answer = self.send(verb, flags, text, None)?;
        granted(answer)
    }

    /// Sends `len` bytes of `payload` as `item`, once the device is ready for them.
    fn stage(&mut self, item: &str, len: u64, sha256: [u8; 32], payload: &mut impl Read) -> Result<String> {
        let ready = self.send(Verb::Stage, 0, item, Some((len, sha256)))?;
        match ready.status {
            Status::Ready => {}
            Status::Ok => return Err(format!("{item}: the device did not ask for the payload")),
            _ => return granted(ready),
        }
        let mut buf = vec![0; ota_wire::CHUNK_MAX.min(1 << 20)];
        let mut left = len;
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            payload.read_exact(&mut buf[..n]).map_err(|e| format!("{item}: {e}"))?;
            self.stream.write_all(&buf[..n]).map_err(|e| format!("{item}: {e}"))?;
            left -= n as u64;
        }
        granted(self.reply()?)
    }

    fn stage_bytes(&mut self, item: &str, bytes: &[u8]) -> Result<String> {
        self.stage(item, bytes.len() as u64, Sha256::digest(bytes), &mut &bytes[..])
    }

    /// A file as `item`: read once for its digest, then again as it is sent.
    fn stage_file(&mut self, item: &str, path: &Path) -> Result<String> {
        let open = || File::open(path).map_err(|e| format!("{}: {e}", path.display()));
        let (sha256, len) = ota_wire::digest_stream(&mut open()?).map_err(|e| format!("{}: {e}", path.display()))?;
        self.stage(item, len, sha256, &mut open()?)
    }
}

/// The system a release store carries, as OTA items: every system key ([`store_update::is_system_key`]),
/// its packs, and the kernel of its active slot unless `kernel` is false.
fn release_items(raw: &mut [u8], kernel: bool) -> Result<Vec<(String, Vec<u8>)>> {
    fn failed(what: &str, e: impl std::fmt::Debug) -> String { format!("release store {what}: {e:?}") }
    fn value(store: &mut Store<'_, &mut [u8]>, key: &[u8]) -> Result<Vec<u8>> {
        let name = String::from_utf8_lossy(key);
        let len = store.stat_kv(key).map_err(|e| failed(&name, e))?.ok_or_else(|| format!("the release has no {name}"))?.byte_len;
        let mut bytes = vec![0; len as usize];
        store.get_kv(key, &mut bytes).map_err(|e| failed(&name, e))?;
        Ok(bytes)
    }
    let mut ws = vec![0; workspace_len(raw.block_count())];
    let mut store = Store::mount(raw, &mut ws).map_err(|e| failed("mount", e))?;
    let mut keys = Vec::new();
    store.for_each_kv(b"", |rec| if store_update::is_system_key(rec.key()) { keys.push(rec.key().to_vec()) })
        .map_err(|e| failed("keys", e))?;
    let mut items = Vec::new();
    for key in keys {
        let item = String::from_utf8_lossy(&key[1..]).into_owned();
        if store_update::staged_target(&item) != Some(StagedTarget::Key) {
            return Err(format!("release key {} has a name no OTA item can carry", String::from_utf8_lossy(&key)));
        }
        items.push((item, value(&mut store, &key)?));
    }
    for (item, id) in [("pack/base", STORE_EXTENT_ID_GIT_PACK), ("pack/commercial", STORE_EXTENT_ID_GIT_PACK_COMMERCIAL), ("pack/std", STORE_EXTENT_ID_STD_BUNDLE)] {
        let Some(ext) = store.find_extent(id).map_err(|e| failed("extents", e))? else { continue };
        let mut bytes = vec![0; ext.block_count as usize * STORE_BLOCK_SIZE];
        store.read_extent(&ext, 0, &mut bytes).map_err(|e| failed(item, e))?;
        bytes.truncate(ext.byte_len as usize);
        items.push((item.into(), bytes));
    }
    if kernel {
        let active = value(&mut store, AB_ACTIVE_KEY)?;
        let slot = parse_slot_byte(&active).ok_or("the release names no active kernel slot")?;
        let image = value(&mut store, slot_image_key(slot))?;
        validate_image(&image).map_err(|e| format!("the release kernel: {e}"))?;
        items.push((KERNEL_ITEM.into(), image));
    }
    Ok(items)
}

/// `apple-img net <verb> ...`: the authenticated TCP OTA client.
pub(super) fn net_cmd(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let [verb, rest @ ..] = args else { return Err(NET_USAGE.into()) };
    let (mut key_file, mut key_hex, mut flags, mut drain, mut trial, mut kernel) = (None, None, 0, None, None, true);
    let mut pos = Vec::new();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let flag = word.to_str().unwrap_or("");
        let mut value = || words.next().map(OsString::as_os_str).ok_or_else(|| format!("{flag} needs a value"));
        match flag {
            "--ota-key-file" => key_file = Some(value()?),
            "--ota-key" => key_hex = Some(value()?),
            "--force" => flags |= FLAG_FORCE,
            "--keep-overlay" => flags |= FLAG_KEEP_OVERLAY,
            "--discard-overlay" => flags |= FLAG_DISCARD_OVERLAY,
            "--drain-secs" | "--trial-secs" => {
                let secs = value()?.to_str().and_then(|v| v.parse::<u64>().ok()).ok_or_else(|| format!("{flag} takes whole seconds"))?;
                if flag == "--drain-secs" { drain = Some(secs) } else { trial = Some(secs) }
            }
            "--no-kernel" => kernel = false,
            _ => pos.push(word.as_os_str()),
        }
    }
    let applying = verb == "apply";
    if (!applying && (flags != 0 || drain.is_some() || trial.is_some())) || (verb != "refresh-system" && !kernel) {
        return Err(NET_USAGE.into());
    }
    if flags & (FLAG_KEEP_OVERLAY | FLAG_DISCARD_OVERLAY) == FLAG_KEEP_OVERLAY | FLAG_DISCARD_OVERLAY {
        return Err("keep or discard the overlay edits, not both".into());
    }
    let [target, args @ ..] = pos.as_slice() else { return Err(NET_USAGE.into()) };
    let target = parse_target(target, OTA_TCP_PORT)?;
    let key = tcp_key(key_file, key_hex)?;
    let say = |out: &mut dyn Write, line: &str| writeln!(out, "{line}").map_err(|e| e.to_string());
    match (verb.to_str(), args) {
        (Some("status"), []) => {
            let status = TcpOta::connect(target, key)?.call(Verb::Status, 0, "")?;
            say(out, &status)
        }
        (Some("refresh-system"), [image]) => {
            let (_, mut raw) = store_patch::unpack_store(Path::new(image))?;
            let items = release_items(&mut raw, kernel)?;
            drop(raw);
            let mut ota = TcpOta::connect(target, key)?;
            ota.call(Verb::Discard, 0, "")?;
            for (item, bytes) in &items { say(out, &ota.stage_bytes(item, bytes)?)?; }
            say(out, &format!("staged {} items from {}; `apple-img net apply {target}` drains the leases and restarts into them",
                items.len(), Path::new(image).display()))
        }
        (Some(verb @ ("put-cache" | "put-vm")), [name, file]) => {
            let name = name.to_str().ok_or("the name is not UTF-8")?;
            let item = format!("{}/{name}", if verb == "put-cache" { "cache/code" } else { "vm" });
            if store_update::staged_target(&item) != Some(StagedTarget::Key) {
                return Err(format!("{item}: not a name an OTA item can carry"));
            }
            let staged = TcpOta::connect(target, key)?.stage_file(&item, Path::new(file))?;
            say(out, &staged)
        }
        (Some("apply"), []) => {
            let drain = drain.unwrap_or(DRAIN_DEFAULT_S);
            let mut text = format!("drain={drain}");
            if let Some(trial) = trial { text += &format!(" trial={trial}"); }
            let mut ota = TcpOta::connect(target, key)?;
            ota.stream.set_read_timeout(Some(TCP_REPLY + Duration::from_secs(drain))).map_err(|e| e.to_string())?;
            say(out, &ota.call(Verb::Apply, flags, &text)?)
        }
        _ => Err(NET_USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{
        abi::NET_SAFE_UDP_PORT,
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
        assert_eq!(parse_target(OsStr::new("127.0.0.1"), NET_SAFE_UDP_PORT).unwrap().port(), NET_SAFE_UDP_PORT);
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
        let socket = connect(parse_target(&addr, NET_SAFE_UDP_PORT).unwrap(), None).unwrap();
        let err = upload(&socket, &frame, seq).unwrap_err();
        assert!(err.contains("BadPayload") && err.contains("0xb"), "{err}");
        peer.join().unwrap();
    }

    /// A scripted OTA service for one session: answers each request with `respond`, taking a
    /// stage's payload after its `Ready`, and hands back what it was sent. Like the device, it
    /// answers a frame sealed under another key with a `BadMac` and closes.
    fn ota_service(keyed: bool, mut respond: impl FnMut(&Frame) -> (Status, String) + Send + 'static)
        -> (String, thread::JoinHandle<Vec<(Frame, Vec<u8>)>>) {
        let key = parse_ota_key(TEST_KEY_HEX).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let device = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let nonce = [0x3c; 32];
            Hello { nonce, keyed }.write(&mut stream).unwrap();
            let mut seen = Vec::new();
            loop {
                let request = match Frame::read_sealed(&mut stream, &key, &nonce) {
                    Ok(Some(request)) => request,
                    Ok(None) => return seen,
                    Err(WireError::BadMac) => {
                        let probe = Frame::request(Verb::Status, 0, 0, "");
                        Frame::answer(&probe, Status::BadMac, "").write_sealed(&mut stream, &key, &nonce).unwrap();
                        return seen;
                    }
                    Err(e) => panic!("{e}"),
                };
                assert_eq!((request.response, request.seq), (false, seen.len() as u64 + 1), "sequenced requests");
                let mut payload = vec![0; request.payload_len as usize];
                if request.verb == Verb::Stage {
                    Frame::answer(&request, Status::Ready, "").write_sealed(&mut stream, &key, &nonce).unwrap();
                    stream.read_exact(&mut payload).unwrap();
                    assert_eq!(Sha256::digest(&payload), request.payload_sha256);
                }
                let (status, text) = respond(&request);
                Frame::answer(&request, status, &text).write_sealed(&mut stream, &key, &nonce).unwrap();
                seen.push((request, payload));
            }
        });
        (addr, device)
    }

    fn net(args: &[&str]) -> Result<String> {
        let args: Vec<OsString> = ["net"].iter().chain(args).map(OsString::from).collect();
        let mut out = Vec::new();
        crate::run(&args, &mut out).map(|()| String::from_utf8(out).unwrap())
    }

    #[test]
    fn net_status_seals_its_request_and_refuses_a_keyless_or_foreign_device() {
        let (addr, device) = ota_service(true, |_| (Status::Ok, r#"{"hub_rev":"abc"}"#.into()));
        assert_eq!(net(&["status", "--ota-key", TEST_KEY_HEX, &addr]).unwrap(), "{\"hub_rev\":\"abc\"}\n");
        let [(status, _)]: [_; 1] = device.join().unwrap().try_into().unwrap();
        assert_eq!((status.verb, status.flags, status.text.as_str()), (Verb::Status, 0, ""));

        let (addr, device) = ota_service(false, |_| unreachable!());
        let err = net(&["status", "--ota-key", TEST_KEY_HEX, &addr]).unwrap_err();
        assert!(err.contains("holds no OTA key"), "{err}");
        assert!(device.join().unwrap().is_empty());

        let (addr, device) = ota_service(true, |_| unreachable!());
        let err = net(&["status", "--ota-key", &"ff".repeat(32), &addr]).unwrap_err();
        assert!(err.contains("not sealed with this key"), "{err}");
        assert!(device.join().unwrap().is_empty(), "the device takes no frame sealed under another key");

        // Refused before any connection: the TEST-NET address is never dialled.
        if std::env::var_os("MKP_OTA_KEY_FILE").is_none() && std::env::var_os("MKP_OTA_KEY").is_none() {
            assert!(net(&["status", "192.0.2.1"]).unwrap_err().contains("an OTA key is required"));
        }
        assert_eq!(net(&["status", "--force", "192.0.2.1"]).unwrap_err(), NET_USAGE, "apply's flags only");
        assert_eq!(net(&["apply", "--no-kernel", "192.0.2.1"]).unwrap_err(), NET_USAGE);
        assert!(net(&["apply", "--keep-overlay", "--discard-overlay", "192.0.2.1"]).unwrap_err().contains("not both"));
        assert!(net(&["apply", "--drain-secs", "soon", "192.0.2.1"]).unwrap_err().contains("whole seconds"));
    }

    #[test]
    fn net_put_vm_streams_a_file_under_its_digest_with_the_key_file() {
        let dir = store_patch::tests::Temp::new("net-put-vm");
        let key_file = dir.0.join("ota.key");
        fs::write(&key_file, format!("{TEST_KEY_HEX}\n")).unwrap();
        let key_file = key_file.to_str().unwrap();
        let image: Vec<u8> = (0..3 * (1 << 20) + 5).map(|i| (i % 251) as u8).collect();
        let path = dir.0.join("linux.img");
        fs::write(&path, &image).unwrap();
        let path = path.to_str().unwrap();
        let (addr, device) = ota_service(true, |r| (Status::Ok, format!("staged {}: {} bytes", r.text, r.payload_len)));
        let out = net(&["put-vm", "--ota-key-file", key_file, &addr, "linux.img", path]).unwrap();
        assert_eq!(out, format!("staged vm/linux.img: {} bytes\n", image.len()));
        let [(stage, payload)]: [_; 1] = device.join().unwrap().try_into().unwrap();
        assert_eq!((stage.verb, stage.text.as_str(), payload == image), (Verb::Stage, "vm/linux.img", true));
        let err = net(&["put-cache", "--ota-key-file", key_file, "192.0.2.1", "../lease.conf", path]).unwrap_err();
        assert!(err.contains("not a name"), "{err}");
    }

    #[test]
    fn net_refresh_system_sends_the_release_system_alone_and_apply_its_flags() {
        let mut raw = store_patch::format_empty_store_for_test(256);
        {
            let mut ws = vec![0; workspace_len(raw.block_count())];
            let mut store = Store::mount(raw.as_mut_slice(), &mut ws).unwrap();
            let release: [(&[u8], &[u8]); 8] = [(b"/sys/makepad-jit.elf", b"jit"), (b"/git/HEAD", b"ref: refs/heads/work\n"),
                (b"/vm/Image-arm64", b"vm"), (b"/etc/ota.key", b"release"), (b"/etc/devhub.conf", b"release"),
                (b"/home/user/notes.txt", b"release"), (b"/git/packs/manifest.bin", b"delta"), (AB_ACTIVE_KEY, b"A")];
            for (key, value) in release {
                store.put_kv(key, value).unwrap();
            }
            store.put_kv(slot_image_key(b'A'), &crate::tests::image()).unwrap();
            let pack = store.alloc_extent(STORE_EXTENT_ID_GIT_PACK, 5000, false, makepad_os_core::store::EXTENT_KIND_GIT_PACK).unwrap();
            store.write_extent(&pack, 0, &[7; 2 * STORE_BLOCK_SIZE]).unwrap();
        }
        let dir = store_patch::tests::Temp::new("net-refresh");
        let release = dir.0.join("store.img");
        fs::write(&release, &raw).unwrap();
        let (addr, device) = ota_service(true, |r| (Status::Ok, format!("staged {}", r.text)));
        let out = net(&["refresh-system", "--ota-key", TEST_KEY_HEX, &addr, release.to_str().unwrap()]).unwrap();
        assert!(out.ends_with(&format!("staged 5 items from {}; `apple-img net apply {addr}` drains the leases and restarts into them\n",
            release.display())), "{out}");
        let seen = device.join().unwrap();
        assert_eq!(seen[0].0.verb, Verb::Discard, "a fresh staging area first");
        let mut sent: Vec<_> = seen[1..].iter().map(|(r, p)| (r.text.as_str(), p.len())).collect();
        sent.sort();
        assert_eq!(sent, [("git/HEAD", 21), (KERNEL_ITEM, crate::tests::image().len()), ("pack/base", 5000),
            ("sys/makepad-jit.elf", 3), ("vm/Image-arm64", 2)], "no device key, user file or delta manifest");

        let (addr, device) = ota_service(true, |_| (Status::Busy, "2 lease(s) still running".into()));
        let err = net(&["apply", "--ota-key", TEST_KEY_HEX, "--force", "--discard-overlay", "--drain-secs", "5", "--trial-secs", "90", &addr])
            .unwrap_err();
        assert!(err.contains("Busy") && err.contains("2 lease(s)"), "{err}");
        let [(apply, _)]: [_; 1] = device.join().unwrap().try_into().unwrap();
        assert_eq!((apply.verb, apply.flags, apply.text.as_str()), (Verb::Apply, FLAG_FORCE | FLAG_DISCARD_OVERLAY, "drain=5 trial=90"));
    }
}
