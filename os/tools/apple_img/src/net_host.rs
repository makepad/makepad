//! Host side of the Apple stage-2 Ethernet OTA protocol (UDP), and the client of a running
//! image's authenticated TCP OTA service ([`crate::ota_wire`]): `apple-img net <verb>`.
use crate::ota_wire::{self, Frame, Hello, Status, Verb, WireError, FLAG_DISCARD_OVERLAY, FLAG_FORCE, FLAG_KEEP_OVERLAY, KERNEL_ITEM, OTA_TCP_PORT};
use crate::{input, ota_key, store_patch, usb_host, validate_image, Result};
use makepad_os_core::{
    arm64::sign_ota_header,
    jit_cache_pack::{archive_key, install, ArchiveError, ArchiveSource, CodeDb, Install, InstallOutcome, SlabsBundle, RELEASE_SELECTOR_KEY},
    jit_manifest::{overlay_hasher, pool_app_digest, PackIdentity, PoolApp, PoolSealInputs, PoolTarget, SourcePacks, POOL_PROFILE},
    lz4_boot,
    net_proto::{build_chunk, chunk_count, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA},
    ota::{OtaAck, OtaHeader, OtaStatus, PushKind, Sha256, MAX_JIT_IMAGE_BYTES, OTA_ACK_LEN, OTA_FLAG_EXPECT_ACK},
    pool_wire::NeverCancel,
    store::{
        workspace_len, BlockDevice, Bundle, GitPackExtentHeader, Store, GIT_EXTENT_FLAG_THIN_OVERLAY, STORE_BLOCK_SIZE,
        STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_GIT_PACK_APPS, STORE_EXTENT_ID_STD_BUNDLE, STORE_MIN_BLOCKS,
        VM_ROOTFS_EXTENT_ID, VM_TARGET_EXTENT_ID,
    },
    self_update::{shared_resident_key, SHARED_RESIDENT_KEYS},
    store_update::{self, parse_slot_byte, slot_image_key, vm, OtaItem, OtaRecord, OverlayEdits, StagedTarget, AB_ACTIVE_KEY, RESIDENT_ITEM},
};
use makepad_os_vm_img as vm_img;
#[cfg(test)]
#[path = "../../vm_img/tests/support/mod.rs"]
mod vm_fixture;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const RETRY: Duration = Duration::from_millis(150);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const UPLOAD_STALL: Duration = Duration::from_secs(20);
const WINDOW: usize = 8;

/// The variables that hold the operator's OTA key, the first set one counting.
pub(super) const OTA_KEY_ENVS: [&str; 2] = ["MKP_OTA_KEY", "MAKEPAD_OTA_KEY"];

pub(super) fn resolve_ota_key(flag: Option<&OsStr>) -> Result<Option<[u8; 32]>> {
    let given = flag.map(Into::into).or_else(|| ota_key::from_env(OTA_KEY_ENVS));
    given.map(|given| Ok(ota_key::parse(&given)?.key())).transpose()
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
const NET_USAGE: &str = "usage: apple-img net <verb> [--ota-key-file <file> | --ota-key <key>] <ipv4[:port]> ...
       net status <ipv4[:port]>
       net refresh-system <ipv4[:port]> <store.img[.lz4]> [--no-kernel]
       net put-pool <ipv4[:port]> <pool.v3> [--codedb <codedb.bundle>] [--slabs <slabs.bundle>] --jit-elf <file> --std-bundle <file> --git-pack <file>
         [--commercial-pack <file>] [--apps-pack <file>] (a jit-prewarm MKPPOOL3 archive with the WM, its CodeDB and its slabs, checked against the boot set it is sealed to)
       net put-vm <ipv4[:port]> <bundle-directory> [--arch aarch64|x86_64] (stage a verified build guest of the device's
         architecture, aarch64 unless named)
       net put-vm <ipv4[:port]> <name> <file> (lands at /vm/<name>)
       net apply <ipv4[:port]> [--force] [--drain-secs <n>] [--trial-secs <n>] [--keep-overlay | --discard-overlay]
         TCP port 9001 by default. The key is the device's six words (or 64 hex digits), its /etc/ota.key:
         --ota-key-file, --ota-key, MKP_OTA_KEY_FILE, MKP_OTA_KEY or MAKEPAD_OTA_KEY.";

/// The operator's OTA key: `--ota-key-file`, `--ota-key`, then `MKP_OTA_KEY_FILE` and
/// [`OTA_KEY_ENVS`]. Every TCP command needs one.
fn tcp_key(file: Option<&OsStr>, hex: Option<&OsStr>) -> Result<[u8; 32]> {
    let file = file.map(OsString::from).or_else(|| std::env::var_os("MKP_OTA_KEY_FILE").filter(|f| !f.is_empty()));
    if let Some(path) = file {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("OTA key file {}: {e}", Path::new(&path).display()))?;
        return ota_key::parse(text.as_ref()).map(|text| text.key()).map_err(|e| format!("OTA key file {}: {e}", Path::new(&path).display()));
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

/// Verify before opening a connection. Most volumes fit in one Store KV
/// and need no second measurement. Larger ones also need per-part hashes.
fn vm_upload(dir: &Path, arch: vm_img::Arch, part_bytes: u64) -> Result<(OtaRecord, Vec<u8>)> {
    let artifacts = vm_img::verified_artifacts(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !artifacts.iter().any(|(name, _)| name == arch.kernel()) {
        return Err(format!("{}: no {} guest: name the device's architecture with --arch", dir.display(), arch.kernel()));
    }
    let mut record = OtaRecord::new(OverlayEdits::Refuse);
    for (name, sha256) in artifacts {
        let path = dir.join(&name);
        let error = |e| format!("{}: {e}", path.display());
        let mut file = File::open(&path).map_err(error)?;
        let len = file.metadata().map_err(error)?.len();
        let id = match name.as_str() {
            vm_img::ROOT => VM_ROOTFS_EXTENT_ID,
            vm_img::TARGET => VM_TARGET_EXTENT_ID,
            _ => {
                record.items.push(OtaItem { item: format!("vm/{name}"), len, sha256 });
                continue;
            }
        };
        if len <= part_bytes {
            record.items.push(OtaItem { item: vm::part_name(id, 0).ok_or("invalid VM volume")?, len, sha256 });
            continue;
        }
        let mut buf = vec![0; ota_wire::CHUNK_MAX];
        let mut disk = Sha256::new();
        let mut at = 0;
        while at < len {
            let item = vm::part_name(id, at).ok_or("unaligned VM volume part")?;
            let size = part_bytes.min(len - at);
            let mut left = size;
            let mut part = Sha256::new();
            while left != 0 {
                let n = left.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n]).map_err(error)?;
                part.update(&buf[..n]);
                disk.update(&buf[..n]);
                left -= n as u64;
            }
            record.items.push(OtaItem { item, len: size, sha256: part.finalize() });
            at += size;
        }
        if disk.finalize() != sha256 { return Err(format!("{name}: changed after verification")); }
    }
    // Start the replacement with the first root part. Seal it only after
    // the server has verified every part and both boot files it was sent.
    record.items.sort_unstable_by(|a, b| a.item.cmp(&b.item));
    let manifest = record.vm_manifest().map_err(|e| format!("invalid VM bundle: {e:?}"))?;
    Ok((record, manifest))
}

fn put_vm(target: SocketAddrV4, key: [u8; 32], dir: &Path, arch: vm_img::Arch, out: &mut impl Write) -> Result<()> {
    let (record, manifest) = vm_upload(dir, arch, vm::PART_BYTES)?;
    let mut ota = TcpOta::connect(target, key)?;
    for item in &record.items {
        let (name, offset) = match vm::part(&item.item) {
            Some((VM_ROOTFS_EXTENT_ID, at)) => (vm_img::ROOT, at),
            Some((VM_TARGET_EXTENT_ID, at)) => (vm_img::TARGET, at),
            Some(_) => return Err("invalid VM disk part".into()),
            None => (item.item.strip_prefix("vm/").ok_or("invalid VM boot file")?, 0),
        };
        let path = dir.join(name);
        let mut file = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        file.seek(SeekFrom::Start(offset)).map_err(|e| format!("{name}: {e}"))?;
        let reply = ota.stage(&item.item, item.len, item.sha256, &mut file)?;
        writeln!(out, "{reply}").map_err(|e| e.to_string())?;
    }
    let reply = ota.stage_bytes(vm::MANIFEST, &manifest)?;
    writeln!(out, "{reply}").map_err(|e| e.to_string())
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
    let resident = shared_resident_key(&mut store).map_err(|e| failed("resident", e))?;
    let other = |key: &[u8]| SHARED_RESIDENT_KEYS.contains(&key) && resident != Some(key);
    store.for_each_kv(b"", |rec| if store_update::is_system_key(rec.key()) && !other(rec.key()) { keys.push(rec.key().to_vec()) })
        .map_err(|e| failed("keys", e))?;
    let mut items = Vec::new();
    for key in keys {
        let item = if resident == Some(key.as_slice()) { RESIDENT_ITEM.into() } else { String::from_utf8_lossy(&key[1..]).into_owned() };
        if store_update::staged_target(&item) != Some(StagedTarget::Key) {
            return Err(format!("release key {} has a name no OTA item can carry", String::from_utf8_lossy(&key)));
        }
        items.push((item, value(&mut store, &key)?));
    }
    for (item, id) in [("pack/base", STORE_EXTENT_ID_GIT_PACK), ("pack/apps", STORE_EXTENT_ID_GIT_PACK_APPS), ("pack/commercial", STORE_EXTENT_ID_GIT_PACK_COMMERCIAL), ("pack/std", STORE_EXTENT_ID_STD_BUNDLE)] {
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

/// The code pool partition a resident runs: a workstation's own, else the LSE one of Apple Silicon.
fn pool_target(elf: &[u8]) -> PoolTarget {
    const EM_X86_64: [u8; 2] = 62u16.to_le_bytes();
    if elf.get(18..20) == Some(&EM_X86_64) { PoolTarget::X86_64Linux } else { PoolTarget::Aarch64LinuxLse }
}

/// The files a WM pool is sealed to: the resident JIT (an ELF or its `MKPLZ401` container), its
/// std bundle and the source packs.
struct BootSet<'a> {
    jit: &'a Path,
    std: &'a Path,
    base: &'a Path,
    commercial: Option<&'a Path>,
    apps: Option<&'a Path>,
}

/// What a boot set's files say about the seal of a pool built for it.
struct Measured {
    target: PoolTarget,
    packs: SourcePacks,
    std_digest: String,
    binary: [u8; 32],
}

impl BootSet<'_> {
    fn measure(&self) -> Result<Measured> {
        let read = |path: &Path| input(path).map(|(_, bytes)| bytes);
        let jit = read(self.jit)?;
        let elf = if lz4_boot::is_mkplz4(&jit) {
            let bad = |e| format!("{}: {e:?}", self.jit.display());
            let header = lz4_boot::parse_header(&jit, MAX_JIT_IMAGE_BYTES).map_err(bad)?;
            let mut elf = vec![0; header.uncompressed_len as usize];
            lz4_boot::decompress_image(&jit, &mut elf, MAX_JIT_IMAGE_BYTES).map_err(bad)?;
            elf
        } else { jit };
        let bundle = read(self.std)?;
        let bundle = Bundle::parse(&bundle).map_err(|e| format!("{}: not a std bundle: {e:?}", self.std.display()))?;
        // relax-std-tree-v1, in the bundle's checked path order.
        let mut hash = Sha256::new();
        hash.update(b"relax-std-tree-v1\0");
        for i in 0..bundle.len() {
            for part in [bundle.path(i), bundle.data(i)] {
                hash.update(&(part.len() as u64).to_le_bytes());
                hash.update(part);
            }
        }
        let pack = |path: &Path| -> Result<PackIdentity> {
            let bytes = read(path)?;
            let header = GitPackExtentHeader::decode(&bytes, bytes.len() as u64).map_err(|e| format!("{}: not a git pack: {e:?}", path.display()))?;
            if header.flags & GIT_EXTENT_FLAG_THIN_OVERLAY != 0 { return Err(format!("{}: a pool needs a whole pack, not a delta", path.display())); }
            PackIdentity::from_bytes(&bytes).ok_or_else(|| format!("{}: no git index trailer", path.display()))
        };
        let packs = SourcePacks {
            base: pack(self.base)?, commercial: self.commercial.map(pack).transpose()?, apps: self.apps.map(pack).transpose()?,
        };
        Ok(Measured { target: pool_target(&elf), packs, std_digest: ota_wire::hex(&hash.finalize()),
            binary: lz4_boot::elf_merkle_sha256(&elf) })
    }
}

impl Measured {
    /// The WM's seal inputs install media can measure. The resident checks its compiler and PAL itself.
    fn inputs(&self) -> PoolSealInputs<'_> {
        PoolSealInputs {
            app: PoolApp::Wm.id(), target: self.target, profile: POOL_PROFILE, cpu_features: 0, packs: self.packs,
            std_digest: &self.std_digest, cfgs: &[], binary: self.binary, codegen_id: [0; 16], front_id: [0; 16], codegen_opts_hash: 0,
            host_abi: [0; 32], overlay_diff_sha256: overlay_hasher().finalize(),
        }
    }
}

/// A pool archive read from its file.
struct PoolFile(BufReader<File>);

impl ArchiveSource for PoolFile {
    fn read(&mut self, buf: &mut [u8]) -> std::result::Result<usize, ArchiveError> {
        self.0.read(buf).map_err(|_| ArchiveError::Io)
    }
}

/// Stages an archive as the device would hold it had it installed the archive itself: it goes into
/// a private store in memory (about 1.25 times its size) exactly as an installer puts it there,
/// its WM must be sealed to `boot`, and then the archive's file goes to the device, then the
/// CodeDB generations, then the archive's slabs, then the selector that names the archive. The device keeps the archive it
/// runs as the previous one when it commits. Nothing is sent until every check passed.
fn put_pool(target: SocketAddrV4, key: [u8; 32], pool: &Path, (codedb, slabs): (Option<&Path>, Option<&Path>), boot: &BootSet<'_>, out: &mut impl Write) -> Result<()> {
    let measured = boot.measure()?;
    let codedb = codedb.map(|path| input(path).and_then(|(_, bytes)| CodeDb::open(bytes).map_err(|e| format!("{}: {e}", path.display()))))
        .transpose()?;
    let slabs = slabs.map(|path| input(path).and_then(|(_, bytes)| SlabsBundle::open(bytes).map_err(|e| format!("{}: {e}", path.display()))))
        .transpose()?;
    let file = File::open(pool).map_err(|e| format!("{}: {e}", pool.display()))?;
    let len = file.metadata().map_err(|e| format!("{}: {e}", pool.display()))?.len();
    // The archive, plus room for the store's own records.
    let blocks = (len.div_ceil(STORE_BLOCK_SIZE as u64) / 4 * 5 + 1024).max(STORE_MIN_BLOCKS);
    let mut disk = vec![0; usize::try_from(blocks).map_err(|_| "the pool does not fit in memory")? * STORE_BLOCK_SIZE];
    let mut ws = vec![0; workspace_len(blocks)];
    let mut store = Store::format(disk.as_mut_slice(), &mut ws).map_err(|e| format!("private pool store: {e:?}"))?;
    let failed = |e: ArchiveError| format!("{}: {e}", pool.display());
    let bounce = &mut vec![0; 16 * STORE_BLOCK_SIZE];
    let how = Install { len: Some(len), ..Install::new(measured.target) };
    let (tuple, info) = match install(&mut store, PoolFile(BufReader::new(file)), how, bounce, &NeverCancel).map_err(failed)? {
        InstallOutcome::Committed { selector, info } => (selector.current, info),
        outcome => return Err(format!("{}: {outcome:?}", pool.display())),
    };
    let seal = info.app(&pool_app_digest(PoolApp::Wm.id())).ok_or_else(|| format!("{}: holds no WM", pool.display()))?.seal;
    measured.inputs().check_pristine_seal(&seal).map_err(|e| {
        format!("{} is not sealed to this boot set ({e}): rerun jit-prewarm with this --jit-elf and these packs", pool.display())
    })?;
    if let Some(slabs) = &slabs { slabs.check_archive(&info)?; }
    let item = |key: &[u8]| -> Result<String> {
        let item = std::str::from_utf8(&key[1..]).map_err(|_| "a pool key is not UTF-8")?;
        if store_update::staged_target(item) != Some(StagedTarget::Key) { return Err(format!("{item}: not a name an OTA item can carry")); }
        Ok(item.into())
    };
    let held = codedb.as_ref().map(CodeDb::files).unwrap_or_default();
    let slabs = slabs.as_ref().map(SlabsBundle::files).unwrap_or_default();
    let beside = held.iter().chain(&slabs).map(|(key, value)| Ok((item(key.as_bytes())?, *value))).collect::<Result<Vec<_>>>()?;
    let archive = item(archive_key(&tuple).as_bytes())?;
    let selector = item(RELEASE_SELECTOR_KEY.as_bytes())?;
    let mut ota = TcpOta::connect(target, key)?;
    let (mut value, mut bytes) = (Vec::new(), 0u64);
    // The selector names every other file, so it goes last.
    let order = std::iter::once((&archive, None)).chain(beside.iter().map(|(item, value)| (item, Some(*value)))).chain([(&selector, None)]);
    for (item, held) in order {
        let payload = match held {
            Some(payload) => payload,
            None => {
                let key = format!("/{item}");
                let rec = store.stat_kv(key.as_bytes()).ok().flatten().ok_or_else(|| format!("{key}: missing from the private store"))?;
                value.resize(rec.byte_len as usize, 0);
                store.get_kv(key.as_bytes(), &mut value).map_err(|e| format!("{key}: {e:?}"))?;
                bytes += value.len() as u64;
                &value[..]
            }
        };
        writeln!(out, "{}", ota.stage_bytes(item, payload)?).map_err(|e| e.to_string())?;
    }
    writeln!(out, "staged {archive} ({} MiB, {} apps), {} CodeDB files and {} slab files; `apple-img net apply {target}` restarts into them",
        bytes >> 20, info.apps.len(), held.len(), slabs.len()).map_err(|e| e.to_string())
}

/// `apple-img net <verb> ...`: the authenticated TCP OTA client.
pub(super) fn net_cmd(args: &[OsString], out: &mut impl Write) -> Result<()> {
    let [verb, rest @ ..] = args else { return Err(NET_USAGE.into()) };
    let (mut key_file, mut key_hex, mut flags, mut drain, mut trial, mut kernel, mut arch) = (None, None, 0, None, None, true, None);
    let mut files: Vec<(&str, &OsStr)> = Vec::new();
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
            "--arch" => arch = Some(value()?.to_str().unwrap_or("").parse::<vm_img::Arch>()?),
            "--codedb" | "--slabs" | "--jit-elf" | "--std-bundle" | "--git-pack" | "--commercial-pack" | "--apps-pack" => {
                if files.iter().any(|(f, _)| *f == flag) { return Err(format!("{flag} given twice")); }
                files.push((flag, value()?));
            }
            _ => pos.push(word.as_os_str()),
        }
    }
    let applying = verb == "apply";
    if (!applying && (flags != 0 || drain.is_some() || trial.is_some())) || (verb != "refresh-system" && !kernel)
        || (verb != "put-pool" && !files.is_empty()) || (arch.is_some() && (verb != "put-vm" || pos.len() != 2)) {
        return Err(NET_USAGE.into());
    }
    let file = |flag| files.iter().find(|(f, _)| *f == flag).map(|(_, path)| Path::new(path));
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
        (Some("put-pool"), [pool]) => {
            let (Some(jit), Some(std), Some(base)) = (file("--jit-elf"), file("--std-bundle"), file("--git-pack")) else {
                return Err("put-pool needs the boot set its pool is sealed to: --jit-elf <file> --std-bundle <file> --git-pack <file> [--commercial-pack <file>] [--apps-pack <file>]".into());
            };
            let boot = BootSet { jit, std, base, commercial: file("--commercial-pack"), apps: file("--apps-pack") };
            put_pool(target, key, Path::new(pool), (file("--codedb"), file("--slabs")), &boot, out)
        }
        (Some("put-vm"), [dir]) => put_vm(target, key, Path::new(dir), arch.unwrap_or(vm_img::Arch::Aarch64), out),
        (Some("put-vm"), [name, file]) => {
            let name = name.to_str().ok_or("the name is not UTF-8")?;
            if matches!(name, vm_img::ROOT | vm_img::TARGET) {
                return Err("raw disks must be staged together with put-vm <target> <bundle-directory>".into());
            }
            let item = format!("vm/{name}");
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
        self_update::RESIDENT_KEY,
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
        let key = makepad_os_core::arm64::parse_ota_key(TEST_KEY_HEX).unwrap();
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

        let key = makepad_os_core::arm64::parse_ota_key(TEST_KEY_HEX).unwrap();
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
        let key = makepad_os_core::arm64::parse_ota_key(TEST_KEY_HEX).unwrap();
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
        let phrase = tcp_key(None, Some(OsStr::new("Abacus ability above absorb zoology zucchini"))).unwrap();
        fs::write(key_file, "abacus-ability-above-absorb-zoology-zucchini\n").unwrap();
        assert_eq!(tcp_key(Some(OsStr::new(key_file)), None).unwrap(), phrase);
        fs::write(key_file, "secretword").unwrap();
        let err = tcp_key(Some(OsStr::new(key_file)), None).unwrap_err();
        assert!(err.contains("six words") && !err.contains("secretword"), "{err}");
        fs::write(key_file, TEST_KEY_HEX).unwrap();
        let err = net(&["put-vm", "--ota-key-file", key_file, "192.0.2.1", "../lease.conf", path]).unwrap_err();
        assert!(err.contains("not a name"), "{err}");
    }

    #[test]
    fn vm_upload_uses_named_raw_disks_and_a_final_receipt_without_applying() {
        let dir = store_patch::tests::Temp::new("net-vm-bundle");
        for (name, arch, flag) in [("arm", vm_img::Arch::Aarch64, None), ("x86", vm_img::Arch::X86_64, Some("x86_64"))] {
            let base = dir.0.join(name);
            fs::create_dir(&base).unwrap();
            vm_upload_of(&base, arch, flag);
        }
    }

    fn vm_upload_of(base: &Path, arch: vm_img::Arch, flag: Option<&str>) {
        let guest = vm_fixture::guest(base, arch, true);
        let (addr, device) = ota_service(true, |r| (Status::Ok, r.text.clone()));
        let path = guest.to_str().unwrap();
        // The other architecture's name is refused before any connection.
        let (other, wrong) = match arch {
            vm_img::Arch::Aarch64 => ("x86_64", vm_img::Arch::X86_64),
            vm_img::Arch::X86_64 => ("aarch64", vm_img::Arch::Aarch64),
        };
        let err = net(&["put-vm", "192.0.2.1", path, "--arch", other, "--ota-key", TEST_KEY_HEX]).unwrap_err();
        assert!(err.contains("--arch"), "{err}");
        let mut args = vec!["put-vm", &addr, path, "--ota-key", TEST_KEY_HEX];
        args.extend(flag.iter().flat_map(|arch| ["--arch", arch]));
        net(&args).unwrap();
        let seen = device.join().unwrap();
        let kernel = format!("vm/{}", arch.kernel());
        let mut boot = [kernel.as_str(), "vm/initrd"];
        boot.sort_unstable();
        assert_eq!(seen.len(), 5);
        let mut record = OtaRecord::new(OverlayEdits::Refuse);
        for ((request, bytes), name) in seen.iter().zip([
            "disk/MKPVMRT1/0000000000000000", "disk/MKPVMTG1/0000000000000000", boot[0], boot[1], vm::MANIFEST,
        ]) {
            assert_eq!(request.verb, Verb::Stage);
            assert_eq!(request.text, name);
            if name == vm::MANIFEST {
                assert_eq!(bytes, &record.vm_manifest().unwrap());
            } else {
                let file = name.split('/').nth(1).unwrap();
                assert_eq!(*bytes, fs::read(guest.join(file)).unwrap());
                assert_eq!(makepad_os_core::lz4_boot::is_mkplz4(bytes), file == arch.kernel());
            }
            record.upsert(OtaItem { item: name.into(), len: request.payload_len, sha256: request.payload_sha256 });
        }
        assert_eq!(record.check_vm(), Ok(true));
        let (parts, manifest) = vm_upload(&guest, arch, 256 << 10).unwrap();
        assert!(parts.items.len() > 5);
        assert_eq!(manifest, parts.vm_manifest().unwrap());
        for part in parts.items.iter().filter(|i| i.item.starts_with("disk/")) {
            let mut path = part.item.split('/').skip(1);
            let bytes = fs::read(guest.join(path.next().unwrap())).unwrap();
            let at = usize::from_str_radix(path.next().unwrap(), 16).unwrap();
            assert_eq!(Sha256::digest(&bytes[at..at + part.len as usize]), part.sha256);
        }
        fs::write(guest.join(vm_img::TARGET), b"changed").unwrap();
        assert!(vm_upload(&guest, arch, vm::PART_BYTES).is_err());
        assert!(vm_upload(&guest, wrong, vm::PART_BYTES).is_err());
    }

    #[test]
    fn net_put_pool_checks_its_boot_set_and_stages_every_file_with_the_selector_last() {
        use makepad_os_core::pool_wire::record::{ABI_A64_LSE, ABI_X64_BMI2};
        let mut workstation = b"\x7fELF resident".to_vec();
        workstation.resize(64, 0);
        workstation[18] = 62;
        put_pool_of(b"\x7fELF resident", PoolTarget::Aarch64LinuxLse, ABI_A64_LSE);
        put_pool_of(&workstation, PoolTarget::X86_64Linux, ABI_X64_BMI2);
    }

    fn put_pool_of(resident: &[u8], target: PoolTarget, cpu_features: u32) {
        use makepad_os_core::{
            jit_manifest::{pool_app_seal, pristine_pool_source_seal},
            pool_wire::SelectorV2,
            store::{bundle_encode, GIT_IDX_MIN_LEN},
        };
        let dir = store_patch::tests::Temp::new(&format!("net-put-pool-{}", target.tag()));
        let path = |name: &str| dir.0.join(name).to_str().unwrap().to_string();
        let header = GitPackExtentHeader::new([4; 20], [5; 20], 0, 64, GIT_IDX_MIN_LEN, "refs/heads/work").unwrap();
        let len = header.total_len().unwrap() as usize;
        let mut git = vec![9; len.next_multiple_of(STORE_BLOCK_SIZE)];
        header.encode(&mut git).unwrap();
        git.truncate(len);
        let mut bundle = vec![0; STORE_BLOCK_SIZE];
        let n = bundle_encode(&[(&b"core/src/lib.rs"[..], &b"pub fn std() {}"[..])], &mut bundle).unwrap();
        bundle.truncate(n);
        for (name, bytes) in [("jit.elf", resident), ("other.elf", &[resident, b"another"].concat()[..]), ("std.bundle", &bundle[..]),
            ("base.pack", &git[..])] {
            fs::write(path(name), bytes).unwrap();
        }
        let (jit, std_bundle, base) = (path("jit.elf"), path("std.bundle"), path("base.pack"));
        let measured = BootSet { jit: Path::new(&jit), std: Path::new(&std_bundle), base: Path::new(&base), commercial: None, apps: None }.measure().unwrap();
        assert_eq!(measured.target, target);
        // Only the resident can check its compiler and host fields.
        let inputs = PoolSealInputs { cpu_features, codegen_id: [1; 16], front_id: [2; 16], host_abi: [3; 32], ..measured.inputs() };
        let seal = pool_app_seal(&inputs, &pristine_pool_source_seal(&inputs).unwrap()).unwrap();
        fs::write(path("pool.v3"), store_patch::tests::sealed_pool_archive(target, seal)).unwrap();
        let generation = format!("cache/codedb/{}", "ab".repeat(32));
        let (meta, root) = (format!("{generation}/{}.meta", "cd".repeat(32)), format!("{generation}/root"));
        let db = CodeDb::encode(&[(format!("/{root}"), b"root".to_vec()), (format!("/{meta}"), b"meta".to_vec())]).unwrap();
        fs::write(path("codedb.bundle"), db).unwrap();
        let put = |addr: &str, jit: &str| {
            net(&["put-pool", "--ota-key", TEST_KEY_HEX, addr, &path("pool.v3"), "--codedb", &path("codedb.bundle"), "--jit-elf", jit,
                "--std-bundle", &std_bundle, "--git-pack", &base])
        };

        // Refused before any connection: the TEST-NET address is never dialled.
        let err = put("192.0.2.1", &path("other.elf")).unwrap_err();
        assert!(err.contains("not sealed to this boot set"), "{err}");
        let err = net(&["put-pool", "--ota-key", TEST_KEY_HEX, "192.0.2.1", &path("pool.v3")]).unwrap_err();
        assert!(err.contains("needs the boot set"), "{err}");
        assert_eq!(net(&["status", "--jit-elf", &jit, "192.0.2.1"]).unwrap_err(), NET_USAGE, "put-pool's flags only");

        let (addr, device) = ota_service(true, |r| (Status::Ok, format!("staged {}: {} bytes", r.text, r.payload_len)));
        let out = put(&addr, &jit).unwrap();
        let seen = device.join().unwrap();
        assert!(seen.iter().all(|(r, _)| r.verb == Verb::Stage), "no discard: a staged release stays staged");
        let items: Vec<&str> = seen.iter().map(|(r, _)| r.text.as_str()).collect();
        let (selector, rest) = seen.split_last().unwrap();
        assert_eq!(selector.0.text, &RELEASE_SELECTOR_KEY[1..], "{items:?}");
        let current = SelectorV2::decode(&selector.1).unwrap().current;
        let archive = archive_key(&current)[1..].to_string();
        let staged = |item: &str| rest.iter().position(|(r, _)| r.text == item).unwrap_or_else(|| panic!("{item} not in {items:?}"));
        assert_eq!(rest[staged(&archive)].1, fs::read(path("pool.v3")).unwrap(), "the selected archive, byte for byte");
        assert!(staged(&archive) < staged(&meta) && staged(&meta) < staged(&root), "the archive, then CodeDB: {items:?}");
        assert_eq!((rest[staged(&meta)].1.as_slice(), rest[staged(&root)].1.as_slice()), (&b"meta"[..], &b"root"[..]));
        assert!(items.iter().all(|item| store_update::staged_target(item) == Some(StagedTarget::Key)));
        assert!(out.ends_with(&format!("staged {archive} (0 MiB, 1 apps), 2 CodeDB files and 0 slab files; `apple-img net apply {addr}` restarts into them\n")), "{out}");
    }

    #[test]
    fn net_refresh_system_sends_the_release_system_alone_and_apply_its_flags() {
        let mut raw = store_patch::format_empty_store_for_test(256);
        {
            let mut ws = vec![0; workspace_len(raw.block_count())];
            let mut store = Store::mount(raw.as_mut_slice(), &mut ws).unwrap();
            let release: [(&[u8], &[u8]); 8] = [(RESIDENT_KEY, b"jit"), (b"/git/HEAD", b"ref: refs/heads/work\n"),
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
            ("sys/makepad-jit.elf", 3), ("vm/Image-arm64", 2)], "no device key, user file or delta manifest, and the resident under the name every device takes");

        let (addr, device) = ota_service(true, |_| (Status::Busy, "2 lease(s) still running".into()));
        let err = net(&["apply", "--ota-key", TEST_KEY_HEX, "--force", "--discard-overlay", "--drain-secs", "5", "--trial-secs", "90", &addr])
            .unwrap_err();
        assert!(err.contains("Busy") && err.contains("2 lease(s)"), "{err}");
        let [(apply, _)]: [_; 1] = device.join().unwrap().try_into().unwrap();
        assert_eq!((apply.verb, apply.flags, apply.text.as_str()), (Verb::Apply, FLAG_FORCE | FLAG_DISCARD_OVERLAY, "drain=5 trial=90"));
    }
}
