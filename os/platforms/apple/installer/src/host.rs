use crate::{apfs::*, InstallerError, Result};
use makepad_os_core::{
    arm64::ImageHeader,
    ota::Sha256,
};
use makepad_os_apple_core::{
    apple_macho::{identify_stage1, Stage1Format, STAGE1_HEADER_PAD},
    apple_silicon::{AppleGen, AppleTier, APPLE_SOC_TABLE, PAGE_SIZE_16K},
};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostInfo {
    pub model: String,         // e.g. "Mac16,10"
    pub target: String,        // e.g. "J773gAP"
    pub cpu_brand: String,     // e.g. "Apple M4"
    pub macos_version: String, // e.g. "26.1"
    pub macos_build: String,   // e.g. "25B78"
    pub soc_summary: String,
    pub supported_apple_silicon: bool,
    pub default_boot_device: Option<String>,
    pub boot_volume: VolumeInfo,
    pub containers: Vec<ApfsContainer>,
    pub candidates: Vec<ResolvedTarget>,
    pub container_fingerprint: [u8; 32],
    pub simulated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPayload {
    pub path: PathBuf,
    pub kind: PayloadKind,
    pub len: usize,
    pub sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadKind {
    Stage1Raw,
    Stage1Macho,
    KernelImage16k,
    StoreImage,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredPayloads {
    pub raw: Option<VerifiedPayload>,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub store: Option<VerifiedPayload>,
    pub notes: Vec<String>,
}

pub const DEFAULT_VOLUME: &str = "MakepadOS-Boot";
pub const STORE_IMAGE_LZ4: &str = "store.img.lz4";
pub const STORE_IMAGE_RAW: &str = "store.img";
pub const STAGE1_BIN: &str = "makepad-stage1.bin";
pub const STAGE1_MACHO: &str = "makepad-stage1.macho";
pub const KERNEL_IMAGE: &str = "makepad-m4-kernel.Image";

/// Only these statically selected read operations can reach Command.
fn read_tool(tool: &'static str, args: &[&str]) -> Result<String> {
    let allowed = match (tool, args) {
        ("/usr/sbin/diskutil", ["apfs", "list", "-plist"])
        | ("/usr/sbin/bless", ["--getBoot"])
        | ("/usr/bin/sw_vers", ["-productVersion" | "-buildVersion"])
        | ("/usr/sbin/sysctl", ["-n", "machdep.cpu.brand_string" | "hw.target" | "hw.model"]) => true,
        ("/usr/sbin/diskutil", ["info", "-plist", id]) => {
            *id == "/"
                || id
                    .strip_prefix("disk")
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b's'))
        }
        _ => false,
    };
    if !allowed {
        return Err(InstallerError::ToolFailed { tool, detail: "unexpected inspection operation".into() });
    }
    let out = Command::new(tool)
        .args(args)
        .output()
        .map_err(|e| InstallerError::ToolFailed { tool, detail: e.to_string() })?;
    if !out.status.success() {
        return Err(InstallerError::ToolFailed { tool, detail: String::from_utf8_lossy(&out.stderr).trim().into() });
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim().into())
        .map_err(|_| InstallerError::ToolFailed { tool, detail: "invalid UTF-8".into() })
}
pub(crate) fn disk_info(id: &str) -> Result<VolumeInfo> {
    parse_volume_info(&read_tool("/usr/sbin/diskutil", &["info", "-plist", id])?)
}

pub fn inspect_host(simulated: bool) -> Result<HostInfo> {
    if simulated {
        return crate::sim::host();
    }
    if !cfg!(target_os = "macos") {
        return Err(InstallerError::ToolFailed { tool: "diskutil", detail: "live inspection requires macOS".into() });
    }
    let boot = disk_info("/")?;
    let mut containers = parse_apfs_list(&read_tool("/usr/sbin/diskutil", &["apfs", "list", "-plist"])?)?;
    // Hydrate mount/volume-group metadata on any stub-sized non-boot container too
    // (diskutil apfs list omits APFSVolumeGroupID and MountPoint).
    for stub_c in containers.iter_mut() {
        if stub_c.reference == boot.container || stub_c.ceiling > MAX_STUB_CONTAINER_BYTES || stub_c.volumes.len() > 4 {
            continue;
        }
        for vol in &mut stub_c.volumes {
            if let Ok(info) = disk_info(&vol.device) {
                if info.device == vol.device && info.container == stub_c.reference {
                    if !info.group.is_empty() {
                        vol.group = info.group;
                    }
                    vol.mount_point = info.mount_point;
                    vol.read_only |= info.read_only;
                    vol.sealed |= info.sealed;
                    vol.encrypted |= info.encrypted;
                }
            }
        }
    }
    let c = containers
        .iter_mut()
        .find(|c| c.reference == boot.container)
        .ok_or_else(|| InstallerError::ToolFailed { tool: "diskutil", detail: "boot container missing".into() })?;
    // list omits the mount/volume-group fields on some versions of diskutil.
    for vol in &mut c.volumes {
        let info = disk_info(&vol.device)?;
        if info.device != vol.device
            || info.container != c.reference
            || (!info.uuid.is_empty() && !info.uuid.eq_ignore_ascii_case(&vol.uuid))
        {
            return Err(InstallerError::ToolFailed {
                tool: "diskutil",
                detail: "inventory changed during scan".into(),
            });
        }
        if !info.group.is_empty() {
            vol.group = info.group
        }
        vol.mount_point = info.mount_point;
        vol.read_only |= info.read_only;
        vol.sealed |= info.sealed;
        vol.encrypted |= info.encrypted;
    }
    let candidates = c
        .volumes
        .iter()
        .filter(|v| v.name.to_ascii_lowercase().contains("makepad"))
        .filter_map(|v| resolve_target_volume(c, &boot, &v.name, Path::new("/System/Volumes/Preboot")).ok())
        .collect();
    let fingerprint = container_fingerprint(c, &boot);
    let sysctl = |k| read_tool("/usr/sbin/sysctl", &["-n", k]);
    let cpu_brand = sysctl("machdep.cpu.brand_string")?;
    let hits: Vec<_> = soc_from_brand(&cpu_brand)
        .into_iter()
        .flat_map(|(g, t)| APPLE_SOC_TABLE.iter().filter(move |s| s.gen == g && s.tier == t).map(|s| s.compatible))
        .collect();
    Ok(HostInfo {
        model: sysctl("hw.model")?,
        target: sysctl("hw.target").unwrap_or_default(),
        soc_summary: hits.join(", "),
        supported_apple_silicon: !hits.is_empty(),
        cpu_brand,
        macos_version: read_tool("/usr/bin/sw_vers", &["-productVersion"])?,
        macos_build: read_tool("/usr/bin/sw_vers", &["-buildVersion"])?,
        default_boot_device: read_tool("/usr/sbin/bless", &["--getBoot"]).ok(),
        boot_volume: boot,
        containers,
        candidates,
        container_fingerprint: fingerprint,
        simulated: false,
    })
}
pub(crate) fn open_regular(path: &Path) -> Result<File> {
    let path = if cfg!(target_os = "macos") && path.starts_with("/.vol") { path.to_path_buf() } else { path.canonicalize()? };
    if path.starts_with("/dev") || !path.is_file() {
        return Err(InstallerError::InvalidPayload("expected a regular file".into()));
    }
    let f = File::open(path)?;
    if !f.metadata()?.is_file() {
        return Err(InstallerError::InvalidPayload("input changed file type".into()));
    }
    Ok(f)
}
pub(crate) fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let mut f = open_regular(path)?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    Ok(bytes)
}
pub(crate) fn validate_image(bytes: &[u8]) -> Result<ImageHeader> {
    let h =
        ImageHeader::parse(bytes).map_err(|_| InstallerError::InvalidPayload("invalid ARM64 Image header".into()))?;
    if h.flags & 7 != 4 || h.text_offset % PAGE_SIZE_16K as u64 != 0 || h.image_size < bytes.len() as u64 {
        return Err(InstallerError::InvalidPayload("expected aligned 16 KiB little-endian ARM64 Image".into()));
    }
    Ok(h)
}
pub(crate) fn verify_bytes(bytes: &[u8], kind: PayloadKind) -> Result<()> {
    match kind {
        PayloadKind::StoreImage => crate::store_image::check_header(&mut std::io::Cursor::new(bytes), bytes.len() as u64)?,
        PayloadKind::KernelImage16k => {
            validate_image(bytes)?;
        }
        _ => {
            let expected = if kind == PayloadKind::Stage1Raw { Stage1Format::Raw } else { Stage1Format::Macho };
            if identify_stage1(bytes) != Ok(expected) {
                return Err(InstallerError::InvalidPayload(format!("expected {expected:?} stage-1 image")));
            }
        }
    }
    Ok(())
}

pub fn verify_payload_file(path: &Path, expected: PayloadKind) -> Result<VerifiedPayload> {
    let path = if cfg!(target_os = "macos") && path.starts_with("/.vol") { path.to_path_buf() } else { path.canonicalize()? };
    if expected == PayloadKind::StoreImage {
        let mut file = open_regular(&path)?;
        let size = file.metadata()?.len();
        crate::store_image::check_header(&mut file, size)?;
        std::io::Seek::rewind(&mut file)?;
        let (len, sha256) = crate::store_image::copy_hashed(&mut file, &mut std::io::sink())?;
        if len as u64 != size {
            return Err(InstallerError::InvalidPayload("Store image changed during verification".into()));
        }
        return Ok(VerifiedPayload { path, kind: expected, len, sha256 });
    }
    let bytes = read_regular(&path)?;
    verify_bytes(&bytes, expected)?;
    Ok(VerifiedPayload { path, len: bytes.len(), kind: expected, sha256: Sha256::digest(&bytes) })
}

pub fn verify_raw_macho_pair(raw: &[u8], macho: &[u8]) -> Result<()> {
    verify_bytes(raw, PayloadKind::Stage1Raw)?;
    verify_bytes(macho, PayloadKind::Stage1Macho)?;
    let offset = STAGE1_HEADER_PAD as usize;
    if raw[offset..] != macho[offset..] {
        return Err(InstallerError::InvalidPayload("stage-1 payloads differ after header pad".into()));
    }
    Ok(())
}

pub fn discover_payloads(search_roots: &[PathBuf]) -> DiscoveredPayloads {
    let mut roots = search_roots.to_vec();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(contents) = exe.parent().and_then(Path::parent) {
            roots.push(contents.join("Resources/payloads"))
        }
    }
    roots.extend(["os/platforms/apple/stage1/target/aarch64-unknown-none/release", "local/stage1"].map(PathBuf::from));
    let mut found = DiscoveredPayloads::default();
    for dir in roots {
        for (kind, names, slot) in [
            (PayloadKind::Stage1Raw, [STAGE1_BIN, "stage1.bin"], &mut found.raw),
            (PayloadKind::Stage1Macho, [STAGE1_MACHO, "stage1.macho"], &mut found.macho),
            (PayloadKind::StoreImage, [STORE_IMAGE_LZ4, STORE_IMAGE_RAW], &mut found.store),
            (PayloadKind::KernelImage16k, [KERNEL_IMAGE, "Image"], &mut found.kernel),
        ] {
            for name in names {
                let p = dir.join(name);
                if slot.is_none() && p.is_file() {
                    match verify_payload_file(&p, kind) {
                        Ok(v) => *slot = Some(v),
                        Err(e) => found.notes.push(format!("{}: {e}", p.display())),
                    }
                }
            }
        }
    }
    found
}

pub fn soc_from_brand(brand: &str) -> Option<(AppleGen, AppleTier)> {
    let mut words = brand.split_whitespace().skip_while(|w| *w != "Apple").skip(1);
    let gen = match words.next()? {
        "M1" => AppleGen::M1,
        "M2" => AppleGen::M2,
        "M3" => AppleGen::M3,
        "M4" => AppleGen::M4,
        "M5" => AppleGen::M5,
        _ => return None,
    };
    let tier = match words.next() {
        None => AppleTier::Base,
        Some("Pro") => AppleTier::Pro,
        Some("Max") => AppleTier::Max,
        Some("Ultra") => AppleTier::Ultra,
        Some(_) => return None,
    };
    Some((gen, tier))
}

pub(crate) fn check_url(url: &str, confirmed_url: Option<&str>) -> Result<()> {
    let host = url.strip_prefix("https://").and_then(|u| u.split_once('/')).map(|(h, _)| h);
    let allowed =
        matches!(host, Some("updates.cdn-apple.com" | "secure-appldnld.apple.com")) || Some(url) == confirmed_url;
    if !allowed
        || host.is_none_or(|h| h.is_empty() || h.contains(['@', '?', '#']))
        || !url.is_ascii()
        || url.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'\\')
        || url.contains('#')
    {
        return Err(InstallerError::Network("expected an Apple HTTPS URL or the exact confirmed HTTPS URL".into()));
    }
    Ok(())
}

#[cfg(feature = "ipsw-fetch")]
pub(crate) mod ipsw_http {
    use super::{check_url, InstallerError, Result};
    use crate::ipsw_range::{RangeSource, CHUNK};
    use makepad_network::blocking_http::{self as http, CancelToken, Limits, Request};
    use std::io::Write;
    pub struct HttpRangeSource {
        url: String,
        len: u64,
        etag: Option<String>,
        cancel: CancelToken,
        flag: crate::CancelFlag,
    }
    impl HttpRangeSource {
        pub fn open(url: &str, cancel: CancelToken) -> Result<Self> {
            Self::with_cancel(url, cancel, crate::CancelFlag::default(), None)
        }
        pub(crate) fn with_cancel(
            url: &str,
            cancel: CancelToken,
            flag: crate::CancelFlag,
            confirmed_url: Option<&str>,
        ) -> Result<Self> {
            let mut s = Self { url: url.into(), len: 0, etag: None, cancel, flag };
            for hop in 0..=3 {
                check_url(&s.url, if hop == 0 { confirmed_url } else { None })?;
                let req = s.request(0, 0, 65536)?;
                let r = http::request_no_redirect(req).map_err(network)?;
                if matches!(r.status, 301 | 302 | 303 | 307 | 308) && hop < 3 {
                    s.url = r
                        .header("location")
                        .ok_or_else(|| InstallerError::Network("redirect without Location".into()))?
                        .into();
                    continue;
                }
                if r.status != 206
                    || r.body.len() != 1
                    || r.header("accept-ranges").is_some_and(|s| !s.eq_ignore_ascii_case("bytes"))
                {
                    return Err(InstallerError::Network("server did not honor byte ranges".into()));
                }
                s.len = r
                    .header("content-range")
                    .and_then(|s| s.strip_prefix("bytes 0-0/"))
                    .and_then(|n| n.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| InstallerError::Network("invalid IPSW Content-Range".into()))?;
                s.etag = r.header("etag").filter(|s| !s.starts_with("W/")).map(str::to_owned);
                return Ok(s);
            }
            Err(InstallerError::Network("redirect limit exceeded".into()))
        }
        fn request(&self, start: u64, end: u64, max_body_bytes: usize) -> Result<Request> {
            self.flag.check()?;
            let flag = self.flag.clone();
            let cancel = self.cancel.clone();
            let mut req = Request::get(&self.url)
                .cancel_token(self.cancel.clone())
                .limits(Limits { max_body_bytes, ..Limits::default() })
                .on_body_progress(move |_, _| {
                    if flag.is_cancelled() {
                        cancel.cancel()
                    }
                })
                .header("Range", &format!("bytes={start}-{end}"))
                .map_err(network)?;
            if let Some(tag) = &self.etag {
                req = req.header("If-Match", tag).map_err(network)?
            }
            Ok(req)
        }
    }
    fn network(e: http::Error) -> InstallerError {
        if e == http::Error::Cancelled {
            InstallerError::Cancelled
        } else {
            InstallerError::Network(e.to_string())
        }
    }
    impl RangeSource for HttpRangeSource {
        fn total_len(&self) -> u64 {
            self.len
        }
        fn read_range(&mut self, mut start: u64, end: u64, out: &mut dyn Write) -> Result<()> {
            if start > end || end >= self.len {
                return Err(InstallerError::Network("HTTP range outside archive".into()));
            }
            while start <= end {
                let last = start.saturating_add(CHUNK - 1).min(end);
                let n = (last - start + 1) as usize;
                let mut chunk = Vec::with_capacity(n);
                let r =
                    http::request_to_writer_no_redirect(self.request(start, last, n)?, &mut chunk).map_err(network)?;
                if r.status != 206
                    || chunk.len() != n
                    || r.header("content-range") != Some(&format!("bytes {start}-{last}/{}", self.len))
                    || r.header("content-encoding").is_some_and(|v| v != "identity")
                {
                    return Err(InstallerError::Network("partial response changed extent or encoding".into()));
                }
                self.flag.check()?;
                out.write_all(&chunk)?;
                start = last + 1;
            }
            Ok(())
        }
    }
}
