//! CDC-ACM transport for the stage-1 middle-port gadget.
mod gpu;

use crate::{input, output, platform, validate_image, Result};
use makepad_os_core::{
    abi::ota::{lz4_frame, APPLE_COLD_RESCUE, APPLE_STAGE2_READY, APPLE_STAGE2_VHE, APPLE_STORE_UNPACKED_MAX, APPLE_STORE_UPLOAD_MAX},
    arm64::{is_valid_ota_key_text, ImageHeader},
    kernel_verify::KEXEC_MAX_BYTES,
    lz4_boot,
    ota::{store_key, OtaAck, OtaHeader, OtaStatus, PushKind, OTA_ACK_LEN, OTA_ACK_MAGIC, OTA_FLAG_EXPECT_ACK, STORE_PUT_MAX_BYTES},
};
use makepad_os_apple_installer::host_assets;
use makepad_os_apple_core::apple_adt::{AdtView, MAX_FDT_SIZE};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PING_CAP_HOTLOAD_OK: u32 = 1 << 3;
const PING_CAP_REPORTED: u32 = 1 << 4;
const PING_CAP_AP_WDT_OK: u32 = 1 << 5;
const PING_CAP_APPLE_HV: u32 = 1 << 6;
const WRITE_CHUNK: usize = 32 * 1024;
const TRACE_PREFIX: &str = "mktrace1 ";
const TRACE_REPLY_MAX: usize = 1984;

fn hotload_ready(detail: u32) -> bool {
    if detail & PING_CAP_REPORTED != 0 && detail & PING_CAP_HOTLOAD_OK == 0 { return false; }
    // EL2 with translation on can also be the tracer or a telemetry-only
    // Stage-1. Require an explicit, unambiguous owner of this regime.
    let owner = detail & (PING_CAP_APPLE_HV | APPLE_STAGE2_VHE);
    is_stage2(detail) || matches!((detail & 7, owner), (2, 0) | (6, PING_CAP_APPLE_HV))
}
fn is_stage2(detail: u32) -> bool {
    match (detail & 7, detail & (PING_CAP_APPLE_HV | APPLE_STAGE2_VHE)) {
        (5, 0) => true, // EL1, including kernels predating capability reporting
        (6, APPLE_STAGE2_VHE) => detail & PING_CAP_REPORTED != 0,
        _ => false,
    }
}
fn stage_label(detail: u32) -> &'static str {
    if detail & PING_CAP_APPLE_HV != 0 {
        "Apple-HV"
    } else if is_stage2(detail) {
        "Stage-2"
    } else {
        "Stage-1"
    }
}
fn retry_io<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    loop {
        match op() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}
pub(crate) trait CdcIo: Read + Write + Send {
    fn readable(&self) -> std::io::Result<bool>;
}
fn drain_pending_rx(port: &mut (impl CdcIo + ?Sized), mut consume: impl FnMut(&[u8])) -> std::io::Result<()> {
    let mut buffer = [0; 4096];
    let mut budget = 64 * 1024;
    while budget != 0 && port.readable()? {
        let want = budget.min(buffer.len());
        let n = retry_io(|| port.read(&mut buffer[..want]))?;
        if n == 0 { break; }
        consume(&buffer[..n]);
        budget -= n;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod serial {
    use std::{
        ffi::OsStr,
        fs::{File, OpenOptions},
        io,
        mem::MaybeUninit,
        os::{fd::AsRawFd, unix::fs::FileTypeExt},
        path::Path,
    };

    // Darwin <sys/termios.h>. speed_t and tcflag_t are unsigned long.
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct Termios {
        flags: [std::ffi::c_ulong; 4],
        cc: [u8; 20],
        speeds: [std::ffi::c_ulong; 2],
    }
    const CS8: std::ffi::c_ulong = 0x0300;
    const CSTOPB: std::ffi::c_ulong = 0x0400;
    const CREAD: std::ffi::c_ulong = 0x0800;
    const PARENB: std::ffi::c_ulong = 0x1000;
    const HUPCL: std::ffi::c_ulong = 0x4000;
    const CLOCAL: std::ffi::c_ulong = 0x8000;
    const CRTSCTS: std::ffi::c_ulong = 0x0003_0000;

    #[repr(C)]
    struct PollFd { fd: i32, events: i16, revents: i16 }
    const POLLIN: i16 = 1;

    pub fn readable(file: &File) -> io::Result<bool> {
        let mut fd = PollFd { fd: file.as_raw_fd(), events: POLLIN, revents: 0 };
        loop {
            let count = unsafe { poll(&mut fd, 1, 0) };
            if count == 0 { return Ok(false); }
            if count > 0 {
                if fd.revents & POLLIN != 0 { return Ok(true); }
                return Err(io::Error::other("CDC serial device disconnected"));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted { return Err(e); }
        }
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
        fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
        fn tcgetattr(fd: i32, t: *mut Termios) -> i32;
        fn cfmakeraw(t: *mut Termios);
        fn tcsetattr(fd: i32, action: i32, t: *const Termios) -> i32;
    }
    pub struct Port(pub File, Termios);
    impl Drop for Port {
        fn drop(&mut self) {
            unsafe {
                self.1.flags[2] |= HUPCL; // Last close must drop DTR to retire partial frames.
                tcsetattr(self.0.as_raw_fd(), 0, &self.1);
            }
        }
    }
    pub fn open(path: &Path, timed: bool) -> io::Result<Port> {
        let path = path.canonicalize()?;
        if path.parent() != Some(Path::new("/dev"))
            || !path.file_name().and_then(OsStr::to_str).is_some_and(|s| s.starts_with("cu.usbmodem"))
        {
            return Err(io::Error::other("expected /dev/cu.usbmodem*"));
        }
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if !file.metadata()?.file_type().is_char_device() {
            return Err(io::Error::other("expected a CDC serial device"));
        }
        let mut saved = MaybeUninit::uninit();
        let fd = file.as_raw_fd();
        unsafe {
            // TIOCEXCL prevents another serial client consuming part of an ACK or ADT.
            if ioctl(fd, 0x2000740d) != 0 || tcgetattr(fd, saved.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let saved = saved.assume_init();
            let mut raw = saved;
            cfmakeraw(&mut raw);
            raw.flags[2] = (raw.flags[2] & !(CSTOPB | PARENB | CRTSCTS)) | CS8 | CREAD | CLOCAL | HUPCL;
            raw.cc[16] = u8::from(!timed); // VMIN
            raw.cc[17] = u8::from(timed); // VTIME in deciseconds
            if tcsetattr(fd, 0, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Port(file, saved))
        }
    }
}
#[cfg(not(target_os = "macos"))]
mod serial {
    pub struct Port(pub std::fs::File);
    pub fn readable(_: &std::fs::File) -> std::io::Result<bool> {
        Err(std::io::Error::other("CDC serial transport requires macOS"))
    }
    pub fn open(_: &std::path::Path, _: bool) -> std::io::Result<Port> {
        Err(std::io::Error::other("CDC serial transport requires macOS"))
    }
}

impl CdcIo for std::fs::File {
    fn readable(&self) -> std::io::Result<bool> { serial::readable(self) }
}

pub(crate) fn payload(file: &[u8], override_dtb: Option<&[u8]>) -> Result<Vec<u8>> {
    let (mut image, suffix) = if file.starts_with(&[0x1f, 0x8b]) {
        let mut bytes = vec![0; KEXEC_MAX_BYTES];
        let (used, written) = makepad_fast_inflate::gzip_decompress(file, &mut bytes)
            .map_err(|e| format!("invalid or oversized gzip Image: {e:?}"))?;
        bytes.truncate(written);
        (bytes, &file[used..])
    } else {
        (file.to_vec(), &[][..])
    };
    validate_image(&image)?;
    let hdr = ImageHeader::parse(&image).map_err(|_| "invalid Image")?;
    if hdr.image_size > KEXEC_MAX_BYTES as u64
        || !hdr.code0_is_branch()
        || !(4..image.len() as i64).contains(&hdr.branch_target())
    {
        return Err("expected a branch into the Image and runtime size at most 16 MiB".into());
    }
    fn check_dtb(dtb: &[u8]) -> Result<()> {
        if dtb.len() > MAX_FDT_SIZE || dtb.get(20..24) != Some(&17u32.to_be_bytes()) {
            return Err("expected one FDT v17 of at most 2 MiB".into());
        }
        platform(dtb).map(|_| ())
    }
    let bundled = (!suffix.is_empty()).then_some(suffix);
    for tree in bundled.into_iter().chain(override_dtb) {
        check_dtb(tree)?;
    }
    if let Some(tree) = override_dtb.or(bundled) {
        image.resize(hdr.image_size as usize, 0);
        image.extend_from_slice(tree);
    }
    Ok(image)
}

pub fn tty(dev: &Path, out: &mut impl Write) -> Result<()> {
    let mut port = serial::open(dev, false).map_err(|e| e.to_string())?;
    stream_console(&mut port.0, false, out)
}

fn stream_console(port: &mut impl CdcIo, timed: bool, out: &mut impl Write) -> Result<()> {
    let mut buf = [0; 4096];
    loop {
        let n = retry_io(|| port.read(&mut buf)).map_err(|e| e.to_string())?;
        if n == 0 {
            if timed && !port.readable().map_err(|e| e.to_string())? { continue; }
            return Ok(());
        }
        out.write_all(&buf[..n]).and_then(|_| out.flush()).map_err(|e| e.to_string())?;
    }
}

fn read_ack(port: &mut impl Read, seq: u32, timeout: Duration) -> Result<OtaAck> {
    let start = Instant::now();
    let mut window = [0; OTA_ACK_LEN];
    while start.elapsed() < timeout {
        let mut byte = [0];
        if retry_io(|| port.read(&mut byte)).map_err(|e| e.to_string())? == 0 {
            continue;
        }
        window.rotate_left(1);
        window[OTA_ACK_LEN - 1] = byte[0];
        if window.starts_with(&OTA_ACK_MAGIC) {
            if let Some(a) = OtaAck::from_bytes(&window).filter(|a| a.seq == seq) {
                if a.status == OtaStatus::Ok as u16 {
                    return Ok(a);
                }
                return Err(format!(
                    "device refused frame: {:?} (detail {:#x})",
                    OtaStatus::from_u16(a.status),
                    a.detail
                ));
            }
        }
    }
    Err("timed out waiting for device ACK".into())
}

fn request_with_reply(port: &mut impl CdcIo, kind: PushKind, data: &[u8]) -> Result<(OtaAck, Vec<u8>)> {
    transfer(port, &request_header(kind, data), data)
}

fn request_header(kind: PushKind, data: &[u8]) -> OtaHeader {
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u32;
    OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, seq, data)
}

fn transfer(port: &mut impl CdcIo, h: &OtaHeader, data: &[u8]) -> Result<(OtaAck, Vec<u8>)> {
    if data.len() != h.payload_len as usize {
        return Err("payload length differs from the USB header".into());
    }
    let mut early = Vec::new();
    let mut writes = data.chunks(WRITE_CHUNK).peekable();
    let send = (|| -> std::io::Result<()> {
        drain_pending_rx(port, |_| {})?;
        port.write_all(&h.to_bytes())?;
        while let Some(chunk) = writes.next() {
            port.write_all(chunk)?;
            if writes.peek().is_none() {
                // Keep bytes that might already include the matching ACK and reply prefix.
                drain_pending_rx(port, |b| early.extend_from_slice(b))?;
            } else {
                drain_pending_rx(port, |_| {})?;
            }
        }
        retry_io(|| port.flush())
    })();
    send.map_err(|e| e.to_string())?;
    let timeout = Duration::from_secs(10 + data.len() as u64 / (512 * 1024));
    let mut stream = early.as_slice().chain(port);
    // A compact frame can expand to a GiB. Flash ACK follows decompression, physical
    // writes, flushes and readback, even for an almost-empty compressed store.
    let timeout = if matches!(h.push_kind(), Some(PushKind::FlashStore | PushKind::RefreshSystem)) { timeout + Duration::from_secs(300) } else { timeout };
    let ack = read_ack(&mut stream, h.seq, timeout)?;
    let want_len = if h.push_kind() == Some(PushKind::ProbeRpc) { ack.detail as usize } else { 0 };
    if want_len > TRACE_REPLY_MAX && (data.starts_with(TRACE_PREFIX.as_bytes()) || data.starts_with(gpu::PREFIX)) {
        return Err(format!("trace reply exceeds {TRACE_REPLY_MAX} bytes (announced {want_len})"));
    }
    let mut reply = Vec::new();
    if want_len != 0 {
        let mut block = [0u8; 8192];
        let mut last = Instant::now();
        while reply.len() < want_len {
            let want = (want_len - reply.len()).min(block.len());
            let count = retry_io(|| stream.read(&mut block[..want])).map_err(|e| e.to_string())?;
            if count != 0 {
                reply.try_reserve(count).map_err(|e| e.to_string())?;
                reply.extend_from_slice(&block[..count]);
                last = Instant::now();
            } else if last.elapsed() > Duration::from_secs(10) {
                return Err(format!("short ProbeRpc reply ({} of {want_len} bytes)", reply.len()));
            }
        }
    }
    Ok((ack, reply))
}

fn request(port: &mut impl CdcIo, kind: PushKind, data: &[u8]) -> Result<OtaAck> {
    request_with_reply(port, kind, data).map(|(ack, _)| ack)
}

pub(crate) fn probe_rpc_on_port(port: &mut impl CdcIo, req_bytes: &[u8]) -> Result<Vec<u8>> {
    request_with_reply(port, PushKind::ProbeRpc, req_bytes).map(|(_, reply)| reply)
}

pub(crate) fn probe_rpc(dev: &Path, req_bytes: &[u8]) -> Result<Vec<u8>> {
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    probe_rpc_on_port(&mut port.0, req_bytes)
}

pub(crate) fn push_guest_blob(dev: &Path, blob: &[u8], out: &mut impl Write) -> Result<()> {
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    let ack = request(&mut port.0, PushKind::GuestBlob, blob)?;
    writeln!(
        out,
        "Apple-HV accepted guest blob ({} bytes, detail={:#x})",
        blob.len(),
        ack.detail
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn ping_summary(detail: u32, epoch: u32) -> String {
    format!("{}: chip=0x{:04x} EL={} MMU={} hotload_ready={} ap_wdt={} epoch={} detail={:#x}",
        stage_label(detail), detail >> 16, detail & 3, detail & 4 != 0, hotload_ready(detail), detail & PING_CAP_AP_WDT_OK != 0, epoch, detail)
}

pub fn ping(dev: &Path, out: &mut impl Write) -> Result<()> {
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    let ack = request(&mut port.0, PushKind::Ping, &[])?;
    writeln!(out, "{}", ping_summary(ack.detail, ack.boot_epoch)).map_err(|e| e.to_string())
}

pub fn trace(dev: &Path, action: &std::ffi::OsStr, out: &mut impl Write) -> Result<()> {
    let Some(action @ ("on" | "off" | "status" | "dump" | "gpu")) = action.to_str() else {
        return Err(crate::USAGE.into());
    };
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    trace_on_port(&mut port.0, action, out)
}

fn trace_on_port(port: &mut impl CdcIo, action: &str, out: &mut impl Write) -> Result<()> {
    let ping = request(port, PushKind::Ping, &[])?;
    if !is_stage2(ping.detail) {
        return Err(format!("trace requires Stage-2, found {}", stage_label(ping.detail)));
    }
    if action == "gpu" {
        return gpu::dump(port, out);
    }
    let reply = probe_rpc_on_port(port, format!("{TRACE_PREFIX}{action}").as_bytes())?;
    let text = std::str::from_utf8(&reply).map_err(|e| format!("invalid UTF-8 in trace reply: {e}"))?;
    if !text.strip_prefix(TRACE_PREFIX).is_some_and(|body| !body.trim().is_empty()) || text.contains('\0') {
        return Err("invalid mktrace1 reply".into());
    }
    writeln!(out, "{}", text.trim_end_matches('\n')).map_err(|e| e.to_string())
}

pub fn reboot(dev: &Path, out: &mut impl Write) -> Result<()> {
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    request(&mut port.0, PushKind::Reboot, &[])?;
    writeln!(out, "Device acknowledged reboot").map_err(|e| e.to_string())
}

/// Wait passively for the Stage-2 banner. Even a Ping makes Stage-1 stay in its loader.
fn stage2_ready(port: &mut impl CdcIo, deadline: Instant) -> std::io::Result<bool> {
    let marker = APPLE_STAGE2_READY;
    let mut matched = 0;
    let mut chunk = [0; 1024];
    while Instant::now() < deadline {
        let n = retry_io(|| port.read(&mut chunk))?;
        for &b in &chunk[..n] {
            if b == marker[matched] {
                matched += 1;
                if matched == marker.len() { return Ok(true); }
            } else {
                matched = usize::from(b == marker[0]);
            }
        }
        // A disconnected tty may repeatedly poll readable and return EOF.
        if n == 0 && port.readable()? { break; }
    }
    Ok(false)
}

fn cold_rescue_target(old: &OtaAck, new: &OtaAck, kind: PushKind) -> bool {
    new.boot_epoch != old.boot_epoch && new.detail >> 16 == old.detail >> 16
        && new.detail & APPLE_COLD_RESCUE == 0 && match kind {
            PushKind::GuestBlob | PushKind::RefreshSystem => is_stage2(new.detail),
            PushKind::KernelKexec => hotload_ready(new.detail),
            _ => false,
        }
}

fn cold_rescue_port(dev: &Path, mut port: serial::Port, ping: OtaAck, kind: PushKind, out: &mut impl Write) -> Result<serial::Port> {
    if ping.detail & APPLE_COLD_RESCUE == 0 { return Ok(port); }
    if !is_stage2(ping.detail) { return Err("cold rescue requires Stage-2".into()); }
    writeln!(out, "Rebooting for a cold USB-C handoff").map_err(|e| e.to_string())?;
    request(&mut port.0, PushKind::Reboot, &[])?;
    drop(port);
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        if let Ok(mut next) = serial::open(dev, true) {
            let needs_stage2 = matches!(kind, PushKind::GuestBlob | PushKind::RefreshSystem);
            let ready = !needs_stage2 || stage2_ready(&mut next.0, deadline).unwrap_or(false);
            if ready {
                if let Ok(hello) = request(&mut next.0, PushKind::Ping, &[]) {
                    if cold_rescue_target(&ping, &hello, kind) { return Ok(next); }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("timed out waiting for cold {kind:?} rescue on {}", dev.display()))
}

pub fn hotload(dev: &Path, image: &Path, dtb: Option<&Path>, out: &mut impl Write) -> Result<()> {
    let (_, bytes) = input(image)?;
    let tree = dtb.map(input).transpose()?;
    let data = payload(&bytes, tree.as_ref().map(|(_, b)| b.as_slice()))?;
    let header = request_header(PushKind::KernelKexec, &data);
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    let ping = request(&mut port.0, PushKind::Ping, &[])?;
    if !hotload_ready(ping.detail) && ping.detail & APPLE_COLD_RESCUE == 0 {
        return Err(format!("{} reports hotload unavailable", stage_label(ping.detail)));
    }
    let mut port = cold_rescue_port(dev, port, ping, PushKind::KernelKexec, out)?;
    transfer(&mut port.0, &header, &data)?;
    writeln!(out, "Device acknowledged {} bytes for chainload", data.len()).map_err(|e| e.to_string())
}

fn check_wire_len(len: u64) -> Result<()> {
    if !(64..=APPLE_STORE_UPLOAD_MAX as u64).contains(&len) {
        return Err("store upload must be 64 bytes to 256 MiB (compress larger images)".into());
    }
    Ok(())
}

fn prepare_store(path: &Path, kind: PushKind) -> Result<Vec<u8>> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if path.starts_with("/dev") || !path.is_file() {
        return Err("expected a regular store file".into());
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() { return Err("store changed file type".into()); }
    check_wire_len(meta.len())?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(meta.len() as usize + 1).map_err(|e| e.to_string())?;
    file.take(meta.len() + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 != meta.len() {
        return Err("store length changed during upload preparation".into());
    }
    // Refresh accepts only MKPLZ401. Keep its system-only update distinct from a full flash.
    let unpacked;
    let raw = if lz4_boot::is_mkplz4(&bytes) {
        unpacked = host_assets::unpack_lz4_store(&bytes).map_err(|e| e.to_string())?.1;
        unpacked.as_slice()
    } else if kind == PushKind::RefreshSystem {
        return Err("refresh-system requires an MKPLZ401 store".into());
    } else if bytes.starts_with(&lz4_frame::MAGIC) {
        unpacked = lz4_frame::decode(&bytes, APPLE_STORE_UNPACKED_MAX, lz4_boot::decompress_lz4_block, || {})?;
        unpacked.as_slice()
    } else {
        bytes.as_slice()
    };
    host_assets::validate_apple_store(raw).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// The `StorePut` wire payload: a little-endian u32 key length, the key, then the value.
/// Stage-2 takes `/firmware/` keys, the Bluetooth pairing database and controller address
/// the pairing codec accepts, and an `/etc/ota.key` of six words or 64 hex digits (which it keeps only on a
/// board holding no other key), over USB-C. Anything else is refused here first.
fn store_put_payload(key: &str, data: &[u8]) -> Result<Vec<u8>> {
    let bluetooth = wireless::bt::pairing::check_restored_key(key.as_bytes(), data);
    if let Some(Err(why)) = bluetooth {
        return Err(format!("{key}: {why}"));
    }
    let ota_key = key == "/etc/ota.key";
    if ota_key && std::str::from_utf8(data).ok().is_none_or(|t| !is_valid_ota_key_text(t)) {
        return Err(format!("{key}: an OTA key is six words or 64 hex digits"));
    }
    if store_key(key.as_bytes()).is_none() || (bluetooth.is_none() && !ota_key && !key.starts_with("/firmware/")) {
        return Err(format!("{key}: USB-C store-put takes /firmware/ keys, /etc/bt/paired.bin, /etc/bt/bd_addr and /etc/ota.key only"));
    }
    if 4 + key.len() + data.len() > STORE_PUT_MAX_BYTES {
        return Err(format!("{key}: store-put exceeds {} MiB including the key", STORE_PUT_MAX_BYTES >> 20));
    }
    let mut payload = (key.len() as u32).to_le_bytes().to_vec();
    payload.extend_from_slice(key.as_bytes());
    payload.extend_from_slice(data);
    Ok(payload)
}

pub fn store_put(dev: &Path, key: &str, file: &Path, out: &mut impl Write) -> Result<()> {
    let data = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let payload = store_put_payload(key, &data)?;
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    let ack = request(&mut port.0, PushKind::StorePut, &payload)?;
    writeln!(out, "Stored {key} ({} bytes) on MakepadOS-Store", ack.detail).map_err(|e| e.to_string())
}

pub fn send_store(dev: &Path, store: &Path, kind: PushKind, follow: bool, out: &mut impl Write) -> Result<()> {
    let bytes = prepare_store(store, kind)?;
    // Hash before opening or rebooting the board so the cold boot window covers only I/O.
    let header = request_header(kind, &bytes);
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    if matches!(kind, PushKind::GuestBlob | PushKind::RefreshSystem) {
        let ping = request(&mut port.0, PushKind::Ping, &[])?;
        port = cold_rescue_port(dev, port, ping, kind, out)?;
    }
    writeln!(out, "Sending {} bytes over USB-C", bytes.len()).map_err(|e| e.to_string())?;
    let (ack, _) = transfer(&mut port.0, &header, &bytes)?;
    if kind == PushKind::RefreshSystem {
        writeln!(out, "System generation {} committed on MakepadOS-Store; rebooting", ack.detail)
    } else if kind == PushKind::FlashStore {
        writeln!(out, "Flashed {} bytes onto verified MakepadOS-Store; rebooting", ack.detail)
    } else {
        writeln!(out, "Stage-2 acknowledged {} bytes for RAM store", ack.detail)
    }.map_err(|e| e.to_string())?;
    drop(bytes);
    // Keep DTR asserted through RAM startup. Reopening while the board is
    // unpacking the image can leave the host waiting on EP0 control requests.
    if follow { stream_console(&mut port.0, true, out)?; }
    Ok(())
}

pub fn pull_adt(dev: &Path, dest: &Path) -> Result<()> {
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    let n = request(&mut port.0, PushKind::ReadPstore, &[])?.detail as usize;
    let mut bytes = Vec::new();
    let mut block = [0; 8192];
    let mut last = Instant::now();
    while bytes.len() < n {
        let want = (n - bytes.len()).min(block.len());
        let count = retry_io(|| port.0.read(&mut block[..want])).map_err(|e| e.to_string())?;
        if count != 0 {
            bytes.try_reserve(count).map_err(|e| e.to_string())?;
            bytes.extend_from_slice(&block[..count]);
            last = Instant::now();
        } else if last.elapsed() > Duration::from_secs(10) {
            return Err(format!("short ADT reply ({} of {n} bytes)", bytes.len()));
        }
    }
    AdtView::parse(&bytes).map_err(|e| format!("invalid ADT reply: {e:?}"))?;
    output(dest, &[], &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_has_atomic = "64")]
    use makepad_os_apple_core::apple_trace::{Command, Trace, FRAME_MAX};

    #[derive(Default)]
    struct TracePeer<'a> {
        stage: u32,
        reply: &'a [u8],
        pages: &'a [&'a [u8]],
        #[cfg(target_has_atomic = "64")]
        trace: Option<&'a Trace<0, 13>>,
        refuse: bool,
        frame: Vec<u8>,
        response: std::io::Cursor<Vec<u8>>,
        requests: Vec<(PushKind, Vec<u8>)>,
    }
    impl CdcIo for TracePeer<'_> {
        fn readable(&self) -> std::io::Result<bool> { Ok(false) }
    }
    impl Read for TracePeer<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.response.read(buf)
        }
    }
    impl Write for TracePeer<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.frame.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let (h, data) = makepad_os_core::ota::verify_frame(&self.frame).unwrap();
            let kind = h.push_kind().unwrap();
            self.requests.push((kind, data.to_vec()));
            #[cfg(target_has_atomic = "64")]
            if let (PushKind::ProbeRpc, Some(trace)) = (kind, self.trace) {
                let mut reply = [0; FRAME_MAX];
                let cmd = Command::parse(data).unwrap();
                let ack = OtaAck::new(OtaStatus::Ok, h.seq, 17, 0);
                let now = self.requests.len() as u64;
                let len = trace.reply(cmd, now, ack, 512, &mut reply);
                self.response = std::io::Cursor::new(reply[..len].to_vec());
                self.frame.clear();
                return Ok(());
            }
            let (status, detail, reply) = match kind {
                PushKind::Ping => (OtaStatus::Ok, self.stage, &[][..]),
                PushKind::ProbeRpc if self.refuse => (OtaStatus::UnsupportedKind, 0, &[][..]),
                PushKind::ProbeRpc => {
                    let reply = match self.pages.split_first() {
                        Some((&page, rest)) => { self.pages = rest; page }
                        None => self.reply,
                    };
                    (OtaStatus::Ok, reply.len() as u32, reply)
                }
                _ => panic!("unexpected trace command {kind:?}"),
            };
            let ack = OtaAck::new(status, h.seq, 17, detail).to_bytes();
            self.response = std::io::Cursor::new([b"console\n".as_slice(), &ack, reply].concat());
            self.frame.clear();
            Ok(())
        }
    }

    #[test]
    fn store_upload_checks_wire_and_unpacked_sizes_before_usb_io() {
        use crate::store_patch::tests::{make_lz4_container, Temp};
        use makepad_os_core::lz4_boot::{crc32_ieee, MKPLZ4_HEADER_LEN};
        use std::fs;

        let dir = Temp::new("upload");
        let path = dir.0.join("store");
        let max = APPLE_STORE_UPLOAD_MAX as u64;
        for len in [64, max] { check_wire_len(len).unwrap(); }
        for len in [0, 63, max + 1, u64::MAX] { assert!(check_wire_len(len).is_err()); }
        fs::File::create(&path).unwrap().set_len(max + 1).unwrap();
        assert!(prepare_store(&path, PushKind::GuestBlob).unwrap_err().contains("256 MiB"));

        let raw = host_assets::format_empty_store_image(16);
        let packed = make_lz4_container(&raw);
        let mut too_big = packed[..MKPLZ4_HEADER_LEN].to_vec();
        too_big[16..24].copy_from_slice(&(APPLE_STORE_UNPACKED_MAX as u64 + 1).to_le_bytes());
        let crc = crc32_ieee(&too_big[..64]);
        too_big[64..68].copy_from_slice(&crc.to_le_bytes());
        fs::write(&path, &too_big).unwrap();
        assert!(prepare_store(&path, PushKind::FlashStore).unwrap_err().contains("OutputTooLarge"));
        let mut corrupt = packed.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        for bytes in [&raw[..raw.len()-1], &raw[..raw.len()-4096], &packed[..packed.len()-1], &corrupt] {
            fs::write(&path, bytes).unwrap();
            assert!(prepare_store(&path, PushKind::GuestBlob).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::write(&path, &raw).unwrap();
        assert_eq!(prepare_store(&path, PushKind::FlashStore).unwrap(), raw);
        assert!(prepare_store(&path, PushKind::RefreshSystem).is_err());
        fs::write(&path, &packed).unwrap();
        assert_eq!(prepare_store(&path, PushKind::RefreshSystem).unwrap(), packed);

        let mut peer = TracePeer::default();
        let header = request_header(PushKind::FlashStore, &packed);
        assert!(transfer(&mut peer, &header, &packed[..packed.len()-1]).is_err());
        assert!(peer.frame.is_empty() && peer.requests.is_empty());
    }

    #[test]
    fn store_upload_rejects_bare_archives_foreign_pools_and_corrupt_packs() {
        use crate::store_patch::tests::{make_lz4_container, pool_archive, Temp};
        use makepad_os_core::{
            jit_cache_pack::{archive_key, Install}, jit_manifest::PoolTarget, mkpos_img::seed_pool_cache_store,
            pool_wire::record::ABI_A64_LSE,
            store::{workspace_len, Store, STORE_BLOCK_SIZE},
        };
        use std::fs;
        let dir = Temp::new("pool-upload");
        let path = dir.0.join("store");
        let lse = PoolTarget::Aarch64LinuxLse;
        for (target, bits) in [(PoolTarget::Aarch64LinuxLlsc, 0), (PoolTarget::X86_64Linux, 0), (lse, ABI_A64_LSE)] {
            let archive = pool_archive(target, "wm", bits, 1);
            fs::write(&path, &archive).unwrap();
            assert!(prepare_store(&path, PushKind::GuestBlob).is_err());
            let mut raw = vec![0; 32 * STORE_BLOCK_SIZE];
            let selector = seed_pool_cache_store(&mut raw, archive.as_slice(), Install::new(target)).unwrap();
            fs::write(&path, &raw).unwrap();
            if target != lse {
                assert!(prepare_store(&path, PushKind::FlashStore).is_err());
                continue;
            }
            assert_eq!(prepare_store(&path, PushKind::GuestBlob).unwrap(), raw);
            let mut ws = vec![0; workspace_len(32)];
            let key = archive_key(&selector.current);
            let file = Store::mount(raw.as_slice(), &mut ws).unwrap().stat_kv(key.as_bytes()).unwrap().unwrap();
            raw[file.start_block as usize * STORE_BLOCK_SIZE + file.byte_len as usize - 1] ^= 1;
            // A valid outer checksum must not hide a damaged archive.
            let packed = make_lz4_container(&raw);
            fs::write(&path, &packed).unwrap();
            assert!(prepare_store(&path, PushKind::RefreshSystem).unwrap_err().contains("invalid Apple WM archive"));
            assert_eq!(fs::read(&path).unwrap(), packed);
        }
    }

    #[test]
    fn trace_sends_exact_requests_after_stage2_ping() {
        for action in ["on", "off", "status", "dump"] {
            let args = ["trace".into(), "nonexistent-device".into(), action.into()];
            assert_ne!(crate::run(&args, &mut Vec::new()).unwrap_err(), crate::USAGE);
            let mut reply = b"mktrace1 active\nframes 12".to_vec();
            if action == "dump" { reply.resize(1984, b'1'); }
            let mut peer = TracePeer { stage: 0x8132_0035 | APPLE_COLD_RESCUE, reply: &reply, ..Default::default() };
            let mut out = Vec::new();
            trace_on_port(&mut peer, action, &mut out).unwrap();
            assert_eq!(peer.requests, [
                (PushKind::Ping, vec![]),
                (PushKind::ProbeRpc, format!("mktrace1 {action}").into_bytes()),
            ]);
            assert_eq!(out, [reply.as_slice(), b"\n"].concat());
        }
        let args = ["trace".into(), "nonexistent-device".into(), "toggle".into()];
        assert_eq!(crate::run(&args, &mut Vec::new()).unwrap_err(), crate::USAGE);
    }

    #[test]
    fn trace_rejects_other_stages_and_malformed_replies() {
        let mut out = Vec::new();
        for stage in [0x8132_003a, 0x8132_007e, 0x8132_0035 | PING_CAP_APPLE_HV] {
            let mut peer = TracePeer { stage, ..Default::default() };
            assert!(trace_on_port(&mut peer, "on", &mut out).unwrap_err().contains("requires Stage-2"));
            assert_eq!(peer.requests, [(PushKind::Ping, vec![])]);
        }
        let mut peer = TracePeer { stage: 0x8132_0035, refuse: true, ..Default::default() };
        assert!(trace_on_port(&mut peer, "status", &mut out).unwrap_err().contains("UnsupportedKind"));
        let mut oversized = b"mktrace1 ".to_vec();
        oversized.resize(1985, b'1');
        for reply in [b"".as_slice(), b"mktrace1 ", b"other reply", b"mktrace1 \xff", b"mktrace1 on\0", &oversized] {
            let mut peer = TracePeer { stage: 0x8132_0035, reply, ..Default::default() };
            assert!(trace_on_port(&mut peer, "dump", &mut out).is_err());
        }
        assert!(out.is_empty());
    }

    fn gpu_page(header: [u64; 5], rows: &[&[u64]]) -> Vec<u8> {
        let mut bytes = b"mkgpu001".to_vec();
        for word in header { bytes.extend_from_slice(&word.to_le_bytes()); }
        for row in rows {
            let mut padded = [u64::MAX; 20];
            padded[..row.len()].copy_from_slice(row);
            for word in padded { bytes.extend_from_slice(&word.to_le_bytes()); }
        }
        bytes
    }

    #[cfg(target_has_atomic = "64")]
    #[test]
    fn gpu_trace_round_trips_the_stage2_ring() {
        let trace = Trace::new();
        let mut peer = TracePeer { stage: 5, trace: Some(&trace), ..Default::default() };
        let mut out = Vec::new();
        assert!(trace_on_port(&mut peer, "gpu", &mut out).unwrap_err().contains("no GPU trace"));
        trace_on_port(&mut peer, "on", &mut Vec::new()).unwrap();
        assert!(trace_on_port(&mut peer, "gpu", &mut out).unwrap_err().contains("running"));
        let epoch = trace.gpu_row(0, &[0; 20]);
        let mut row = [0; 20];
        row[0] = 4;
        for i in 1..=15 {
            row[3] = i;
            trace.gpu_row(epoch, &row);
        }
        trace_on_port(&mut peer, "off", &mut Vec::new()).unwrap();
        trace_on_port(&mut peer, "gpu", &mut out).unwrap();
        let output = String::from_utf8(out).unwrap();
        let mut lines = output.lines();
        assert!(lines.next().unwrap().contains(r#""lost_rows":2,"row_count":13"#));
        for i in 3..=15 {
            assert_eq!(lines.next().unwrap(), format!(r#"{{"type":"stats","sequence":{i},"observed_ns":null,"stats_header_word":0,"count":{i}}}"#));
        }
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn gpu_trace_paginates_after_stage2_and_emits_only_json_lines() {
        let args = ["trace".into(), "nonexistent-device".into(), "gpu".into()];
        assert_ne!(crate::run(&args, &mut Vec::new()).unwrap_err(), crate::USAGE);
        let header = [100, 25, 257, 264, 0];
        let first = gpu_page(header, &[
            &[1, 7, 8, 9, 10, 11, 1, 3840, 2400, 1, 101, 102, 103, 104, 0, 106, 107, 108, 109, 2],
            &[2, 7, 0, 12, 13, 14, 15, 16, 17, 18, 19, 42, u64::MAX],
            &[3, 42, 0, 32, 0, 8, 64, 10, 1, 2, 3, 4],
        ]);
        let last = gpu_page(header, &[
            &[3, u64::MAX, 1, 30, 8, 9, 72, 11, 2, 3, 4, 5],
            &[4, 112, 6, 8],
            &[5, 7, 0, 2, 8, 3, 4],
            &[6, 7, 42, 2, 4096, 0, 1],
        ]);
        let mut peer = TracePeer { stage: 5, pages: &[&first, &last], ..Default::default() };
        let mut out = Vec::new();
        trace_on_port(&mut peer, "gpu", &mut out).unwrap();
        assert_eq!(peer.requests, [
            (PushKind::Ping, vec![]),
            (PushKind::ProbeRpc, b"mkgpu1\0\0\0\0\0\0\0\0".to_vec()),
            (PushKind::ProbeRpc, b"mkgpu1\x04\x01\0\0\0\0\0\0".to_vec()),
        ]);
        let output = String::from_utf8(out).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], concat!(
            r#"{"type":"meta","schema":"mkgpu001","schema_version":1,"running":false,"clock":"hal_monotonic_ns","#,
            r#""capture_start_ns":100,"elapsed_ns":25,"oldest_sequence":257,"next_sequence_exclusive":264,"#,
            r#""lost_rows":256,"row_count":7,"gpu_time_ns":null,"occupancy_pct":null}"#,
        ));
        assert_eq!(lines[1], concat!(
            r#"{"type":"pass","sequence":257,"pass_id":7,"session":8,"frame":9,"target_index":10,"target_gen":11,"#,
            r#""scanout":true,"width":3840,"height":2400,"draw_count":1,"record_start_ns":101,"queued_ns":102,"#,
            r#""submit_begin_ns":103,"submit_return_ns":104,"ta_after_ns":null,"ta_by_ns":106,"frag_after_ns":107,"#,
            r#""frag_by_ns":108,"retired_ns":109,"max_poll_gap_ns":2,"gpu_time_ns":null,"occupancy_pct":null}"#,
        ));
        assert_eq!(lines[2], concat!(
            r#"{"type":"draw","sequence":258,"pass_id":7,"draw_index":0,"pipeline_index":12,"pipeline_gen":13,"#,
            r#""instances":14,"index_count":15,"scissor_min_x":16,"scissor_min_y":17,"scissor_max_x":18,"scissor_max_y":19,"#,
            r#""vertex_hash":"000000000000002a","fragment_hash":"ffffffffffffffff"}"#,
        ));
        assert_eq!(lines[3], concat!(
            r#"{"type":"shader","sequence":259,"hash":"000000000000002a","stage":"vertex","registers":32,"#,
            r#""scratch_bytes":0,"estimated_gpr_warps_per_core":8,"body_bytes":64,"instructions":10,"waits":1,"#,
            r#""texture_samples":2,"device_loads":3,"branches":4,"occupancy_pct":null}"#,
        ));
        assert!(lines[4].contains(r#""hash":"ffffffffffffffff","stage":"fragment""#));
        assert_eq!(lines[5], r#"{"type":"stats","sequence":261,"observed_ns":112,"stats_header_word":6,"count":8}"#);
        assert_eq!(lines[6], r#"{"type":"texture_read","sequence":262,"pass_id":7,"draw_index":0,"slot":2,"texture_session":8,"texture_index":3,"texture_gen":4}"#);
        assert_eq!(lines[7], r#"{"type":"batch","sequence":263,"pass_id":7,"batch_id":42,"passes_in_batch":2,"command_bytes":4096,"stamp_read_errors":0,"doorbell_deferred":true}"#);
        assert!(output.ends_with('\n'));
    }

    #[test]
    fn gpu_trace_rejects_malformed_and_changing_captures_without_partial_output() {
        let mut out = Vec::new();
        let mut peer = TracePeer { stage: 2, ..Default::default() };
        assert!(trace_on_port(&mut peer, "gpu", &mut out).unwrap_err().contains("requires Stage-2"));
        assert_eq!(peer.requests, [(PushKind::Ping, vec![])]);
        let header = [100, 20, 1, 2, 0];
        let valid = gpu_page(header, &[&[4, 101, 0, 1]]);
        let mut bad_magic = valid.clone();
        bad_magic[0] = 0;
        for reply in [
            bad_magic, valid[..47].to_vec(), valid[..valid.len() - 1].to_vec(),
            [valid.as_slice(), &[0]].concat(), vec![0; TRACE_REPLY_MAX + 1],
            gpu_page([0, 0, 1, 1, 0], &[]), gpu_page([100, 20, 1, 1, 1], &[]),
            gpu_page([100, 20, 1, 1, 2], &[]), gpu_page([100, 20, 0, 1, 0], &[]),
            gpu_page([100, 20, 2, 1, 0], &[]), gpu_page(header, &[]),
            gpu_page(header, &[&[4], &[4]]), gpu_page(header, &[&[7]]),
            gpu_page(header, &[&[3, 42, 2]]),
        ] {
            let mut peer = TracePeer { stage: 5, reply: &reply, ..Default::default() };
            assert!(trace_on_port(&mut peer, "gpu", &mut out).is_err());
            assert_eq!(peer.requests.len(), 2);
        }
        let first = gpu_page([100, 20, 1, 3, 0], &[&[4, 101, 0, 1]]);
        for last in [
            gpu_page([101, 20, 1, 3, 0], &[&[4]]), gpu_page([100, 21, 1, 3, 0], &[&[4]]),
            gpu_page([100, 20, 2, 3, 0], &[&[4]]), gpu_page([100, 20, 1, 4, 0], &[&[4]]),
            gpu_page([100, 20, 1, 3, 0], &[]), gpu_page([100, 20, 1, 3, 0], &[&[4], &[4]]),
        ] {
            let mut peer = TracePeer { stage: 5, pages: &[&first, &last], ..Default::default() };
            assert!(trace_on_port(&mut peer, "gpu", &mut out).is_err());
            assert_eq!(peer.requests.len(), 3);
        }
        assert!(out.is_empty());
    }

    #[test]
    fn ping_capability_bits_preserve_legacy_and_reject_refused_v11() {
        let v11 = (0x8132 << 16) | PING_CAP_REPORTED | 2;
        assert!(hotload_ready(2));
        assert!(hotload_ready(v11 | PING_CAP_HOTLOAD_OK));
        assert!(!hotload_ready(v11 | PING_CAP_AP_WDT_OK));
        assert!(!hotload_ready(v11 | PING_CAP_HOTLOAD_OK | 4));
    }

    #[test]
    fn m1_apple_img_hotload_ready_accepts_stage1_el2_and_stage2_el1() {
        for detail in [0x8132_003a, 0x8132_003d, 0x8132_0005] {
            assert!(hotload_ready(detail), "expected ready for {detail:#x}");
        }
        for detail in [0x8132_0035, 0x8132_003e, 0x8132_0039] {
            assert!(!hotload_ready(detail), "expected refusal for {detail:#x}");
        }
        assert!(ping_summary(0x8132_003d, 99).starts_with("Stage-2:"));
        assert!(ping_summary(0x8132_003a, 17).starts_with("Stage-1:"));
    }

    #[test]
    fn stage2_vhe_ping_requires_an_unambiguous_translated_host() {
        let host = 0x8132_003e | APPLE_STAGE2_VHE;
        assert!(is_stage2(host));
        assert!(hotload_ready(host));
        assert_eq!(ping_summary(host, 7),
            "Stage-2: chip=0x8132 EL=2 MMU=true hotload_ready=true ap_wdt=true epoch=7 detail=0x8132013e");
        let blocked = host & !PING_CAP_HOTLOAD_OK;
        assert!(is_stage2(blocked));
        assert!(!hotload_ready(blocked));
        assert!(is_stage2(host | APPLE_COLD_RESCUE));
        let tracer = 0x8132_003e | PING_CAP_APPLE_HV;
        assert!(!is_stage2(tracer));
        assert!(hotload_ready(tracer));
        assert_eq!(stage_label(tracer), "Apple-HV");
        for invalid in [host & !PING_CAP_REPORTED, host & !APPLE_STAGE2_VHE, host | PING_CAP_APPLE_HV,
            host & !4, 0x8132_003d | APPLE_STAGE2_VHE, 0x8132_003d | PING_CAP_APPLE_HV, tracer & !4] {
            assert!(!is_stage2(invalid), "invalid Stage-2 {invalid:#x}");
            assert!(!hotload_ready(invalid), "invalid hotload {invalid:#x}");
        }
    }

    #[test]
    fn cold_rescue_waits_for_the_same_chip_and_a_fresh_eligible_boot() {
        let ping = |epoch, detail| OtaAck::new(OtaStatus::Ok, 1, epoch, detail);
        let cold = 0x8132_003d;
        let old = ping(7, cold | APPLE_COLD_RESCUE);
        let vhe = ping(8, 0x8132_003e | APPLE_STAGE2_VHE);
        for kind in [PushKind::GuestBlob, PushKind::RefreshSystem] {
            assert!(cold_rescue_target(&old, &ping(8, cold), kind));
            assert!(cold_rescue_target(&old, &vhe, kind));
            assert!(!cold_rescue_target(&old, &ping(8, 0x8132_003e | PING_CAP_APPLE_HV), kind));
            assert!(!cold_rescue_target(&old, &ping(8, 0x8132_003e), kind));
            for next in [ping(7, cold), ping(8, cold | APPLE_COLD_RESCUE), ping(8, cold ^ (1 << 16)), ping(8, 0x8132_003a)] {
                assert!(!cold_rescue_target(&old, &next, kind));
            }
        }
        assert!(cold_rescue_target(&old, &ping(8, 0x8132_003a), PushKind::KernelKexec));
        assert!(cold_rescue_target(&old, &vhe, PushKind::KernelKexec));
        assert!(!cold_rescue_target(&old, &ping(8, cold & !PING_CAP_HOTLOAD_OK), PushKind::KernelKexec));
    }

    #[test]
    fn request_drains_interleaved_console_and_handles_large_chunked_payload() {
        use std::{collections::VecDeque, io};
        struct Peer { kind: PushKind, replies: VecDeque<u8>, received: Vec<u8>, interrupt: bool }
        impl CdcIo for Peer {
            fn readable(&self) -> io::Result<bool> { Ok(!self.replies.is_empty()) }
        }
        impl Read for Peer {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.interrupt) { return Err(io::ErrorKind::Interrupted.into()); }
                let n = out.len().min(self.replies.len());
                for (dst, b) in out.iter_mut().zip(self.replies.drain(..n)) { *dst = b; }
                Ok(n)
            }
        }
        impl Write for Peer {
            fn write(&mut self, input: &[u8]) -> io::Result<usize> {
                // Refuse the next chunk if the previous console output is still pending.
                assert!(self.replies.is_empty());
                assert!(input.len() <= WRITE_CHUNK);
                let header = self.received.is_empty();
                self.received.extend_from_slice(input);
                if !header { self.replies.extend(b"beat"); }
                if self.received.len() == makepad_os_core::ota::OTA_HEADER_LEN + 256 * 1024 {
                    let (h, bytes) = makepad_os_core::ota::verify_frame(&self.received).unwrap();
                    assert_eq!(h.push_kind(), Some(self.kind));
                    assert_eq!(bytes.len(), 256 * 1024);
                    self.replies.extend(OtaAck::new(OtaStatus::Ok, h.seq, 17, 0).to_bytes());
                }
                Ok(input.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        for kind in [PushKind::KernelKexec, PushKind::GuestBlob, PushKind::FlashStore, PushKind::RefreshSystem, PushKind::StorePut] {
            let mut peer = Peer { kind, replies: VecDeque::from(b"boot".to_vec()), received: vec![], interrupt: true };
            assert_eq!(request(&mut peer, kind, &vec![7; 256 * 1024]).unwrap().boot_epoch, 17);
        }
        for cmd in ["ram-store", "flash-store", "store-flash", "refresh-system"] {
            let args = [cmd.into(), "unused-device".into(), "nonexistent-store".into()];
            assert_ne!(crate::run(&args, &mut Vec::new()).unwrap_err(), crate::USAGE);
            let mut args = args.to_vec();
            args.push("--follow".into());
            assert_eq!(crate::run(&args, &mut Vec::new()).unwrap_err() != crate::USAGE, cmd == "ram-store");
        }
    }

    #[test]
    fn store_put_payload_carries_one_firmware_or_bluetooth_key() {
        use wireless::bt::pairing::{encode_paired_db, BondTransport, PairedDevice};
        let payload = store_put_payload("/firmware/brcm/a.bin", b"fw").unwrap();
        assert_eq!(makepad_os_core::ota::split_store_put(&payload), Some(("/firmware/brcm/a.bin", &b"fw"[..])));
        let peer = PairedDevice::new([1, 2, 3, 4, 5, 6], BondTransport::BrEdr { link_key: [7; 16], key_type: 4 });
        let bonds = encode_paired_db(&[peer]);
        let key = format!("{}\n", "a1".repeat(32));
        let accepted: [(&str, &[u8]); 4] = [("/etc/ota.key", b"abacus ability above absorb zoology zucchini\n"), ("/etc/bt/paired.bin", &bonds), ("/etc/bt/bd_addr", &[8; 6]), ("/etc/ota.key", key.as_bytes())];
        for (key, value) in accepted {
            let payload = store_put_payload(key, value).unwrap();
            assert_eq!(makepad_os_core::ota::split_store_put(&payload), Some((key, value)));
        }
        let refused: [(&str, &[u8]); 10] = [
            ("/sys/makepad-jit.elf", b"x"), ("/etc/fleet/id.key", b"x"), ("/secrets/bt/paired.bin", &bonds),
            ("/etc/bt/paired.bin", &bonds[1..]), ("/etc/bt/bd_addr", &[8; 5]), ("firmware/a.bin", b"x"), ("", b"x"),
            ("/etc/ota.key", &key.as_bytes()[2..]), ("/secrets/ota.key", key.as_bytes()), ("/home/user/ota.key", key.as_bytes()),
        ];
        for (key, value) in refused {
            assert!(store_put_payload(key, value).is_err(), "{key}");
        }
        let args = ["store-put".into(), "unused-device".into(), "/firmware/brcm/a.bin".into(), "nonexistent-file".into()];
        assert!(crate::run(&args, &mut Vec::new()).unwrap_err().contains("nonexistent-file"));
    }

    #[test]
    fn apple_img_cli_ping_and_reboot_subcommands_wire_cleanly() {
        let detail = (0x8132 << 16) | PING_CAP_REPORTED | PING_CAP_HOTLOAD_OK | PING_CAP_AP_WDT_OK | 2;
        assert_eq!(ping_summary(detail, 17),
            "Stage-1: chip=0x8132 EL=2 MMU=false hotload_ready=true ap_wdt=true epoch=17 detail=0x8132003a");
        struct Peer(std::io::Cursor<Vec<u8>>);
        impl CdcIo for Peer { fn readable(&self) -> std::io::Result<bool> { Ok(false) } }
        impl Read for Peer { fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> { self.0.read(out) } }
        impl Write for Peer {
            fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
                let (h, bytes) = makepad_os_core::ota::verify_frame(input).unwrap();
                assert_eq!(h.push_kind(), Some(PushKind::Reboot));
                assert!(bytes.is_empty());
                self.0 = std::io::Cursor::new(OtaAck::new(OtaStatus::Ok, h.seq, 42, 0).to_bytes().to_vec());
                Ok(input.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        assert_eq!(request(&mut Peer(Default::default()), PushKind::Reboot, &[]).unwrap().boot_epoch, 42);
        for cmd in ["ping", "reboot"] {
            let args = [cmd.into(), "/nonexistent-makepad-device".into()];
            assert_ne!(crate::run(&args, &mut Vec::new()).unwrap_err(), crate::USAGE);
        }
    }
    #[test]
    fn hotload_rejects_4k_image_and_decompresses_gzip_bundle() {
        let (image, tree) = (crate::tests::image(), crate::tests::fdt());
        let bundle = crate::pack(&image, &tree).unwrap();
        let data = payload(&bundle, None).unwrap();
        assert_eq!(&data[..image.len()], image);
        assert!(data[image.len()..0x8000].iter().all(|&b| b == 0));
        assert_eq!(&data[0x8000..], tree);
        assert_eq!(payload(&image, Some(&tree)).unwrap(), data);
        // Verify the exact frame emitted by the host against the device-side decoder.
        struct Peer<'a> {
            expected: &'a [u8],
            frame: Vec<u8>,
            reply: std::io::Cursor<Vec<u8>>,
        }
        impl CdcIo for Peer<'_> { fn readable(&self) -> std::io::Result<bool> { Ok(false) } }
        impl Write for Peer<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.frame.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                let (h, body) = makepad_os_core::ota::verify_frame(&self.frame).unwrap();
                assert_eq!(h.push_kind(), Some(PushKind::KernelKexec));
                assert_eq!(body, self.expected);
                self.reply = std::io::Cursor::new(OtaAck::new(OtaStatus::Ok, h.seq, 11, 0).to_bytes().to_vec());
                Ok(())
            }
        }
        impl Read for Peer<'_> {
            fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
                self.reply.read(data)
            }
        }
        let mut peer = Peer { expected: &data, frame: Vec::new(), reply: std::io::Cursor::default() };
        assert_eq!(request(&mut peer, PushKind::KernelKexec, &data).unwrap().boot_epoch, 11);
        let mut bad = image;
        bad[24] = 2;
        assert!(payload(&bad, None).unwrap_err().contains("16 KiB"));
        let ack = OtaAck::new(OtaStatus::Ok, 27, 0, 0).to_bytes();
        let mixed =
            [b"heartbeat\nMKPA".as_slice(), &OtaAck::new(OtaStatus::BadElf, 26, 0, 0).to_bytes(), &ack].concat();
        assert_eq!(read_ack(&mut mixed.as_slice(), 27, Duration::from_secs(1)).unwrap().seq, 27);
    }
}
