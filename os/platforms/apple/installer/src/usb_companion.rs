use crate::{
    host::{read_regular, validate_image},
    sim::{SimPort, USB_PATH},
    staging::atomic_write,
    InstallerError, Result,
};
use makepad_os_core::{
    dtb::DtbView,
    kernel_verify::KEXEC_MAX_BYTES,
    ota::{OtaAck, OtaHeader, OtaStatus, PushKind, OTA_ACK_LEN, OTA_ACK_MAGIC, OTA_FLAG_EXPECT_ACK},
};
use makepad_os_apple_core::{
    apple_adt::{synthesize_apple_fdt, AdtHardwareSummary, AdtView, MAX_FDT_SIZE},
    apple_silicon::ApplePlatformInfo,
};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbPortInfo {
    pub path: PathBuf, // e.g. "/dev/cu.usbmodemMAKEPAD1" or "sim://MAKEPAD1"
    pub label: String, // "MakepadOS Stage-1 (MAKEPAD1)"
    pub is_makepad: bool,
    pub simulated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage1PingInfo {
    pub current_el: u8, // 1 or 2
    pub mmu_on: bool,
    pub hotload_ready: bool,
    pub ap_wdt_ok: bool,
    pub boot_epoch: u32,
    pub raw_detail: u32,
}

pub(crate) const PING_CAP_HOTLOAD_OK: u32 = 1 << 3;
pub(crate) const PING_CAP_REPORTED: u32 = 1 << 4;
pub(crate) const PING_CAP_AP_WDT_OK: u32 = 1 << 5;
const WRITE_CHUNK: usize = 32 * 1024;

fn hotload_ready(detail: u32) -> bool {
    let el_ok = matches!(detail & 7, 2 | 5);
    el_ok && (detail & PING_CAP_REPORTED == 0 || detail & PING_CAP_HOTLOAD_OK != 0)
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

pub fn discover_usb_ports(simulated: bool) -> Vec<UsbPortInfo> {
    if simulated {
        return vec![UsbPortInfo {
            path: USB_PATH.into(),
            label: "MakepadOS Stage-1 (MAKEPAD1)".into(),
            is_makepad: true,
            simulated: true,
        }];
    }
    let mut ports: Vec<_> = std::fs::read_dir("/dev")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.starts_with("cu.usbmodem").then(|| UsbPortInfo {
                path: e.path(),
                is_makepad: name.contains("MAKEPAD1"),
                label: name,
                simulated: false,
            })
        })
        .collect();
    ports.sort_by(|a, b| (!a.is_makepad, &a.label).cmp(&(!b.is_makepad, &b.label)));
    ports
}
impl Read for serial::Port {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> { self.0.read(out) }
}
impl Write for serial::Port {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> { self.0.write(data) }
    fn flush(&mut self) -> std::io::Result<()> { self.0.flush() }
}
impl CdcIo for serial::Port {
    fn readable(&self) -> std::io::Result<bool> { serial::readable(&self.0) }
}
impl CdcIo for SimPort {
    fn readable(&self) -> std::io::Result<bool> { Ok(false) }
}
pub struct UsbSession {
    port: Box<dyn CdcIo>,
    sequence: u32,
    console: Vec<u8>,
}

impl UsbSession {
    pub fn open(port: &UsbPortInfo) -> Result<Self> {
        let port: Box<dyn CdcIo> = if port.simulated {
            if port.path.as_os_str() != USB_PATH {
                return Err(InstallerError::Usb("unknown simulated port".into()));
            }
            Box::new(SimPort::default())
        } else {
            Box::new(serial::open(&port.path, true)?)
        };
        Ok(Self { port, sequence: 0, console: vec![] })
    }
    pub fn poll_console(&mut self, out: &mut Vec<u8>) -> Result<usize> {
        let start = out.len();
        out.append(&mut self.console);
        let mut buf = [0; 4096];
        let count = retry_io(|| self.port.read(&mut buf))?;
        out.extend(&buf[..count]);
        Ok(out.len() - start)
    }
    fn request(&mut self, kind: PushKind, bytes: &[u8], mut progress: impl FnMut(usize)) -> Result<OtaAck> {
        self.sequence = self.sequence.wrapping_add(1);
        let header = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, self.sequence, bytes);
        drain_pending_rx(&mut *self.port, |b| self.console.extend_from_slice(b))?;
        self.port.write_all(&header.to_bytes())?;
        let mut sent = 0;
        let mut early = Vec::new();
        for chunk in bytes.chunks(WRITE_CHUNK) {
            self.port.write_all(chunk)?;
            sent += chunk.len();
            // The final write can complete the frame before write_all returns.
            let dst = if sent == bytes.len() { &mut early } else { &mut self.console };
            drain_pending_rx(&mut *self.port, |b| dst.extend_from_slice(b))?;
            progress(sent);
        }
        retry_io(|| self.port.flush())?;
        let deadline = Instant::now() + Duration::from_secs(10 + bytes.len() as u64 / (512 * 1024));
        let mut early = early.into_iter();
        let mut window = Vec::with_capacity(OTA_ACK_LEN);
        while Instant::now() < deadline {
            let mut byte = [0];
            if let Some(b) = early.next() { byte[0] = b; }
            else if retry_io(|| self.port.read(&mut byte))? == 0 {
                continue;
            }
            window.push(byte[0]);
            while !window.is_empty() && !window.starts_with(&OTA_ACK_MAGIC) && !OTA_ACK_MAGIC.starts_with(&window) {
                self.console.push(window.remove(0));
            }
            if window.len() == OTA_ACK_LEN {
                let ack = OtaAck::from_bytes(window.as_slice().try_into().unwrap());
                if let Some(ack) = ack {
                    window.clear();
                    if ack.seq != self.sequence {
                        continue;
                    }
                    self.console.extend(early.by_ref());
                    if ack.status != OtaStatus::Ok as u16 {
                        return Err(InstallerError::Usb(format!(
                            "stage-1 refused {kind:?}: {:?} ({:#x})",
                            OtaStatus::from_u16(ack.status),
                            ack.detail
                        )));
                    }
                    return Ok(ack);
                }
                self.console.push(window.remove(0));
            }
        }
        self.console.extend(window);
        Err(InstallerError::Usb("stage-1 ACK timed out".into()))
    }
    pub fn ping(&mut self) -> Result<Stage1PingInfo> {
        let a = self.request(PushKind::Ping, &[], |_| {})?;
        Ok(Stage1PingInfo {
            current_el: (a.detail & 3) as u8,
            mmu_on: a.detail & 4 != 0,
            hotload_ready: hotload_ready(a.detail),
            ap_wdt_ok: a.detail & PING_CAP_AP_WDT_OK != 0,
            boot_epoch: a.boot_epoch,
            raw_detail: a.detail,
        })
    }
    pub fn pull_adt(&mut self, save_path: &Path) -> Result<(Vec<u8>, AdtHardwareSummary)> {
        let n = self.request(PushKind::ReadPstore, &[], |_| {})?.detail as usize;
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        let mut last = Instant::now();
        while bytes.len() < n {
            let want = (n - bytes.len()).min(buf.len());
            let got = retry_io(|| self.port.read(&mut buf[..want]))?;
            if got != 0 {
                bytes.try_reserve(got).map_err(|e| InstallerError::Usb(e.to_string()))?;
                bytes.extend(&buf[..got]);
                last = Instant::now()
            } else if last.elapsed() > Duration::from_secs(10) {
                return Err(InstallerError::Usb(format!("ADT reply stopped after {} of {n} bytes", bytes.len())));
            }
        }
        let summary = AdtView::parse(&bytes)
            .and_then(|a| a.summarize())
            .map_err(|e| InstallerError::Usb(format!("invalid ADT: {e:?}")))?;
        atomic_write(save_path, &bytes, false)?;
        Ok((bytes, summary))
    }
    pub fn export_fdt_from_adt(adt_bytes: &[u8], dest_dtb: &Path) -> Result<usize> {
        let adt = AdtView::parse(adt_bytes).map_err(|e| InstallerError::Usb(format!("{e:?}")))?;
        let dram = adt.os_dram_region().ok_or_else(|| InstallerError::Usb("missing or invalid /chosen dram range".into()))?;
        let mut tree = vec![0; MAX_FDT_SIZE];
        let n = synthesize_apple_fdt(&adt, None, dram.base, dram.size, &[], &mut tree)
            .map_err(|e| InstallerError::Usb(format!("FDT export: {e:?}")))?;
        atomic_write(dest_dtb, &tree[..n], false)?;
        Ok(n)
    }
    pub fn hotload(
        &mut self,
        image_path: &Path,
        override_dtb: Option<&Path>,
        mut on_progress: impl FnMut(u8, &str),
    ) -> Result<usize> {
        on_progress(0, "Verifying Image");
        let file = read_regular(image_path)?;
        let (mut image, suffix) = if file.starts_with(&[0x1f, 0x8b]) {
            let mut buf = vec![0; KEXEC_MAX_BYTES];
            let (used, written) = makepad_fast_inflate::gzip_decompress(&file, &mut buf)
                .map_err(|e| InstallerError::InvalidPayload(format!("invalid gzip Image: {e:?}")))?;
            buf.truncate(written);
            (buf, Some(&file[used..]).filter(|s| !s.is_empty()))
        } else {
            (file, None)
        };
        let h = validate_image(&image)?;
        if h.image_size > KEXEC_MAX_BYTES as u64
            || !h.code0_is_branch()
            || !(4..image.len() as i64).contains(&h.branch_target())
        {
            return Err(InstallerError::InvalidPayload("invalid kernel entry or runtime size".into()));
        }
        let replacement = override_dtb.map(read_regular).transpose()?;
        for tree in suffix.into_iter().chain(replacement.as_deref()) {
            let view = DtbView::parse(tree).map_err(|_| InstallerError::InvalidPayload("invalid FDT".into()))?;
            if tree.len() > MAX_FDT_SIZE
                || view.total_size() != tree.len()
                || tree.get(20..24) != Some(&17u32.to_be_bytes())
                || ApplePlatformInfo::from_dtb(&view).is_none()
            {
                return Err(InstallerError::InvalidPayload("expected Apple FDT v17".into()));
            }
        }
        if let Some(tree) = replacement.as_deref().or(suffix) {
            image.resize(h.image_size as usize, 0);
            image.extend(tree)
        }
        let ping = self.ping()?;
        let stage = if ping.raw_detail & 7 == 5 { "Stage-2" } else { "Stage-1" };
        if !ping.hotload_ready {
            return Err(InstallerError::Usb(format!("{stage} reports hotload unavailable")));
        }
        self.request(PushKind::KernelKexec, &image, |sent| {
            on_progress((99 * sent / image.len()) as u8, "Sending kernel")
        })?;
        on_progress(100, &format!("{stage} acknowledged"));
        Ok(image.len())
    }
    pub fn reboot(&mut self) -> Result<()> {
        self.request(PushKind::Reboot, &[], |_| {}).map(|_| ())
    }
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
        assert!(hotload_ready(0x8132_003d));
        assert!(!hotload_ready(0x8132_0035));
        assert!(hotload_ready(0x8132_0005));
        assert!(!hotload_ready(0x8132_003e));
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
        let peer = Peer { replies: VecDeque::from(b"boot".to_vec()), received: vec![], interrupt: true };
        let mut session = UsbSession { port: Box::new(peer), sequence: 0, console: vec![] };
        let mut progress = Vec::new();
        let ack = session.request(PushKind::KernelKexec, &vec![7; 256 * 1024], |n| progress.push(n)).unwrap();
        assert_eq!(ack.boot_epoch, 17);
        assert_eq!(progress, (1..=8).map(|i| i * WRITE_CHUNK).collect::<Vec<_>>());
        let mut console = Vec::new();
        session.poll_console(&mut console).unwrap();
        assert_eq!(console, [b"boot".as_slice(), &b"beat".repeat(8)].concat());
    }
    #[test]
    fn export_fdt_from_adt_selects_os_dram_from_carveout_memory_map() {
        fn node(name: &str, props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
            let mut out = (1 + props.len() as u32).to_le_bytes().to_vec();
            out.extend((children.len() as u32).to_le_bytes());
            let name = [name.as_bytes(), b"\0"].concat();
            for (key, value) in std::iter::once(("name", name.as_slice())).chain(props.iter().copied()) {
                let mut field = [0; 32];
                field[..key.len()].copy_from_slice(key.as_bytes());
                out.extend(field);
                out.extend((value.len() as u32).to_le_bytes());
                out.extend(value);
                out.resize(out.len().next_multiple_of(4), 0);
            }
            for child in children { out.extend(child); }
            out
        }
        let os = makepad_os_core::dtb::DtbMemRegion { base: 0x100_0135_4000, size: 0x3_df63_8000 };
        let pair = [os.base.to_le_bytes(), os.size.to_le_bytes()].concat();
        let map = node("carveout-memory-map", &[("region-id-24", &pair)], &[]);
        let chosen = node("chosen", &[
            ("chip-id", &0x8132u32.to_le_bytes()), ("dram-base", &0x100_0000_0000u64.to_le_bytes()),
            ("dram-size", &0x4_0000_0000u64.to_le_bytes()),
        ], &[map]);
        let dir = crate::TestDir::new();
        let dest = dir.0.join("override.dtb");
        let n = UsbSession::export_fdt_from_adt(&node("device-tree", &[], &[chosen]), &dest).unwrap();
        let bytes = std::fs::read(dest).unwrap();
        let dtb = DtbView::parse(&bytes).unwrap();
        assert_eq!((n, dtb.total_size()), (bytes.len(), bytes.len()));
        assert_eq!(dtb.memory_regions().as_slice(), [os]);
        assert!(dtb.reserved_regions().is_empty());
    }

    #[test]
    fn sim_session_streams_console_pulls_adt_and_hotloads_16k_image() {
        let dir = crate::TestDir::new();
        let mut s = UsbSession::open(&discover_usb_ports(true)[0]).unwrap();
        let p = s.ping().unwrap();
        assert_eq!(
            (p.current_el, p.mmu_on, p.hotload_ready, p.ap_wdt_ok, p.raw_detail),
            (2, false, true, true, 0x8132_003a)
        );
        let mut console = vec![];
        s.poll_console(&mut console).unwrap();
        assert!(console.starts_with(b"MakepadOS"));
        let (adt, summary) = s.pull_adt(&dir.0.join("live.adt")).unwrap();
        assert_eq!(summary.chip_id, 0x8132);
        assert!(summary.aic.is_some() && summary.s5l_uart.is_some() && summary.usb_dfu.is_some());
        let dtb = dir.0.join("export.dtb");
        UsbSession::export_fdt_from_adt(&adt, &dtb).unwrap();
        let fdt = std::fs::read(dtb).unwrap();
        assert_eq!(&fdt[20..24], &17u32.to_be_bytes());
        assert!(DtbView::parse(&fdt).unwrap().machine_is("apple,t8132"));
        let path = dir.0.join("Image");
        let mut image = crate::sim::kernel_image();
        std::fs::write(&path, &image).unwrap();
        let mut progress = vec![];
        assert_eq!(s.hotload(&path, None, |n, _| progress.push(n)).unwrap(), image.len());
        assert_eq!(progress.last(), Some(&100));
        image[24] = 2;
        std::fs::write(&path, image).unwrap();
        assert!(s.hotload(&path, None, |_, _| {}).is_err());
        s.reboot().unwrap();
    }
}
