//! CDC-ACM transport for the stage-1 middle-port gadget.
use crate::{input, output, platform, validate_image, Result};
use makepad_os_core::{
    apple_adt::{AdtView, MAX_FDT_SIZE},
    arm64::ImageHeader,
    kernel_verify::KEXEC_MAX_BYTES,
    ota::{OtaAck, OtaHeader, OtaStatus, PushKind, OTA_ACK_LEN, OTA_ACK_MAGIC, OTA_FLAG_EXPECT_ACK},
};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PING_CAP_HOTLOAD_OK: u32 = 1 << 3;
const PING_CAP_REPORTED: u32 = 1 << 4;
const PING_CAP_AP_WDT_OK: u32 = 1 << 5;
const WRITE_CHUNK: usize = 32 * 1024;

fn hotload_ready(detail: u32) -> bool {
    let el_ok = matches!(detail & 7, 2 | 5);
    el_ok && (detail & PING_CAP_REPORTED == 0 || detail & PING_CAP_HOTLOAD_OK != 0)
}
fn stage_label(detail: u32) -> &'static str {
    if detail & 7 == 5 { "Stage-2" } else { "Stage-1" }
}
fn retry_io<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    loop {
        match op() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}
trait CdcIo: Read + Write + Send {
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
    let mut buf = [0; 4096];
    loop {
        let n = retry_io(|| port.0.read(&mut buf)).map_err(|e| e.to_string())?;
        if n == 0 {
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
                    "stage-1 refused frame: {:?} (detail {:#x})",
                    OtaStatus::from_u16(a.status),
                    a.detail
                ));
            }
        }
    }
    Err("timed out waiting for stage-1 ACK".into())
}

fn request(port: &mut impl CdcIo, kind: PushKind, data: &[u8]) -> Result<OtaAck> {
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u32;
    let h = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, seq, data);
    let mut early = Vec::new();
    let mut writes = data.chunks(WRITE_CHUNK).peekable();
    let send = (|| -> std::io::Result<()> {
        drain_pending_rx(port, |_| {})?;
        port.write_all(&h.to_bytes())?;
        while let Some(chunk) = writes.next() {
            port.write_all(chunk)?;
            if writes.peek().is_none() {
                // Keep bytes that might already include the matching ACK.
                drain_pending_rx(port, |b| early.extend_from_slice(b))?;
            } else {
                drain_pending_rx(port, |_| {})?;
            }
        }
        retry_io(|| port.flush())
    })();
    send.map_err(|e| e.to_string())?;
    let timeout = Duration::from_secs(10 + data.len() as u64 / (512 * 1024));
    read_ack(&mut early.as_slice().chain(port), seq, timeout)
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

pub fn reboot(dev: &Path, out: &mut impl Write) -> Result<()> {
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    request(&mut port.0, PushKind::Reboot, &[])?;
    writeln!(out, "Stage-1 acknowledged reboot").map_err(|e| e.to_string())
}

pub fn hotload(dev: &Path, image: &Path, dtb: Option<&Path>, out: &mut impl Write) -> Result<()> {
    let (_, bytes) = input(image)?;
    let tree = dtb.map(input).transpose()?;
    let data = payload(&bytes, tree.as_ref().map(|(_, b)| b.as_slice()))?;
    let mut port = serial::open(dev, true).map_err(|e| e.to_string())?;
    let ping = request(&mut port.0, PushKind::Ping, &[])?;
    let stage = stage_label(ping.detail);
    if !hotload_ready(ping.detail) {
        return Err(format!("{stage} reports hotload unavailable"));
    }
    request(&mut port.0, PushKind::KernelKexec, &data)?;
    writeln!(out, "{stage} acknowledged {} bytes for chainload", data.len()).map_err(|e| e.to_string())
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
    fn request_drains_interleaved_console_and_handles_large_chunked_payload() {
        use std::{collections::VecDeque, io};
        struct Peer { replies: VecDeque<u8>, received: Vec<u8>, interrupt: bool }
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
                    assert_eq!(h.push_kind(), Some(PushKind::KernelKexec));
                    assert_eq!(bytes.len(), 256 * 1024);
                    self.replies.extend(OtaAck::new(OtaStatus::Ok, h.seq, 17, 0).to_bytes());
                }
                Ok(input.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let mut peer = Peer { replies: VecDeque::from(b"boot".to_vec()), received: vec![], interrupt: true };
        assert_eq!(request(&mut peer, PushKind::KernelKexec, &vec![7; 256 * 1024]).unwrap().boot_epoch, 17);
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
