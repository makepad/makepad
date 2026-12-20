pub use crate::scripts::{
    format_1tr_qr_payload, generate_go_trampoline, generate_install_1tr_script, generate_step2_script,
    ScriptParams, Step2Params, GO_SCRIPT, INSTALL_SCRIPT, SHORT_1TR,
};
use crate::{
    apfs::*,
    hex,
    host::*,
    stub::{BootOutcome, InstallPlan},
    CancelFlag, InstallerError, Result,
};
use makepad_os_core::ota::Sha256;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivationSummary {
    pub volume_name: String,
    pub staging_dir: PathBuf,
    pub short_1tr_cmd_raw: String,   // `sh /Volumes/*/MakepadOS/go.sh`
    pub short_1tr_cmd_macho: String, // `sh /Volumes/*/MakepadOS/go.sh macho`
    pub exact_1tr_cmd_raw: String,   // `sh "/Volumes/<DataOrVol>/MakepadOS/go.sh"`
    pub exact_1tr_cmd_macho: String,
    pub kmutil_raw: String,
    pub kmutil_macho: String,
    pub qr_payload_raw: String,   // Guaranteed <= 213 bytes!
    pub qr_payload_macho: String, // Guaranteed <= 213 bytes!
    pub manifest_text: String,
    pub simulated: bool,
}

pub(crate) struct TempFile {
    pub path: PathBuf,
    pub file: File,
}

impl TempFile {
    pub(crate) fn sibling(dest: &Path) -> io::Result<Self> {
        let dir = dest.parent().unwrap_or(Path::new("."));
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path =
                dir.join(format!(".makepad-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            let mut opts = OpenOptions::new();
            opts.write(true).read(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(file) => return Ok(Self { path, file }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
    pub(crate) fn publish(self, dest: &Path, executable: bool) -> Result<()> {
        self.publish_mode(dest, if executable { 0o755 } else { 0o644 })
    }
    pub(crate) fn publish_mode(mut self, dest: &Path, mode: u32) -> Result<()> {
        #[cfg(not(unix))]
        let _ = mode;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            self.file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        self.file.sync_all()?;
        fs::rename(&self.path, dest)?;
        self.path.clear();
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    // Darwin volfs (/.vol/<dev>/<ino>) pins a directory without supporting realpath(3).
    let dir = if cfg!(target_os = "macos") && parent.starts_with("/.vol") {
        if !fs::metadata(parent)?.is_dir() {
            return Err(InstallerError::InvalidTargetPath(path.display().to_string()));
        }
        parent.to_path_buf()
    } else {
        parent.canonicalize()?
    };
    if dir.starts_with("/dev") || fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(InstallerError::InvalidTargetPath(path.display().to_string()));
    }
    let mut tmp = TempFile::sibling(path)?;
    tmp.file.write_all(bytes)?;
    tmp.publish(path, executable)
}
pub(crate) fn checked_bytes(p: &VerifiedPayload, expected: PayloadKind, simulated: bool) -> Result<Vec<u8>> {
    let bytes = if simulated && p.path.to_str().is_some_and(|s| s.starts_with("sim://")) {
        crate::sim::payload_bytes(p)?
    } else {
        read_regular(&p.path)?
    };
    verify_bytes(&bytes, expected)?;
    if p.kind != expected || p.len != bytes.len() || p.sha256 != Sha256::digest(&bytes) {
        return Err(InstallerError::InvalidPayload(format!("reviewed payload changed: {}", p.path.display())));
    }
    Ok(bytes)
}
pub(crate) fn activation(p: &ScriptParams, plan: &InstallPlan) -> ActivationSummary {
    let t = &p.target;
    let stage = t.staging_dir.display();
    let raw=format!("kmutil configure-boot -v \"{}\" -c \"{stage}/{STAGE1_BIN}\" --raw --entry-point 2048 --lowest-virtual-address 0",t.system_mount.display());
    let macho = format!("kmutil configure-boot -v \"{}\" -c \"{stage}/{STAGE1_MACHO}\"", t.system_mount.display());
    let exact = format!("sh \"{stage}/{GO_SCRIPT}\"");
    let mut manifest = format!(
        "MakepadOS install manifest\nVolume: {}\nSystem UUID: {}\nGroup UUID: {}\n",
        t.volume_name, t.system_uuid, t.group_uuid
    );
    for (name, file) in
        [(STAGE1_BIN, Some(&plan.raw)), (STAGE1_MACHO, plan.macho.as_ref()), (KERNEL_IMAGE, plan.kernel.as_ref())]
    {
        if let Some(file) = file {
            manifest += &format!("{name}: {} bytes, sha256 {}\n", file.len, hex(&file.sha256))
        }
    }
    manifest += &raw;
    ActivationSummary {
        volume_name: t.volume_name.clone(),
        staging_dir: t.staging_dir.clone(),
        short_1tr_cmd_raw: SHORT_1TR.into(),
        short_1tr_cmd_macho: format!("{SHORT_1TR} macho"),
        exact_1tr_cmd_macho: format!("{exact} macho"),
        exact_1tr_cmd_raw: exact,
        kmutil_raw: raw,
        kmutil_macho: macho,
        qr_payload_raw: format_1tr_qr_payload(&t.volume_name, BootOutcome::Raw),
        qr_payload_macho: format_1tr_qr_payload(&t.volume_name, BootOutcome::Macho),
        manifest_text: manifest,
        simulated: plan.simulated,
    }
}
pub(crate) fn stage_files(
    dest: &Path,
    plan: &InstallPlan,
    p: &ScriptParams,
    a: &ActivationSummary,
    cancel: &CancelFlag,
) -> Result<()> {
    let raw = checked_bytes(&plan.raw, PayloadKind::Stage1Raw, plan.simulated)?;
    let mut files = vec![];
    if let Some(m) = &plan.macho {
        let bytes = checked_bytes(m, PayloadKind::Stage1Macho, plan.simulated)?;
        verify_raw_macho_pair(&raw, &bytes)?;
        files.push((STAGE1_MACHO, bytes, false))
    }
    files.push((STAGE1_BIN, raw, false));
    if let Some(k) = &plan.kernel {
        files.push((KERNEL_IMAGE, checked_bytes(k, PayloadKind::KernelImage16k, plan.simulated)?, false))
    }
    let readme = format!(
        "{}\nExact command: {}\nMach-O fallback (when supplied): {}\n",
        a.qr_payload_raw, a.exact_1tr_cmd_raw, a.exact_1tr_cmd_macho
    );
    files.extend([
        ("README-1TR.txt", readme.into_bytes(), false),
        ("makepad-install-manifest.txt", a.manifest_text.as_bytes().into(), false),
        (INSTALL_SCRIPT, generate_install_1tr_script(p).into_bytes(), true),
        (GO_SCRIPT, crate::scripts::GO_LEGACY_TRAMPOLINE.as_bytes().into(), true),
    ]);
    let mut pending = Vec::new();
    for (name, bytes, exec) in files {
        cancel.check()?;
        let path = dest.join(name);
        let mut tmp = TempFile::sibling(&path)?;
        tmp.file.write_all(&bytes)?;
        pending.push((tmp, path, exec));
    }
    cancel.check()?;
    // Publish activation after all payloads. An interrupted update fails the 1TR hash check.
    for (tmp, path, exec) in pending {
        tmp.publish(&path, exec)?
    }
    Ok(())
}

pub(crate) struct PinnedDir {
    pub(crate) path: PathBuf,
    #[cfg(target_os = "macos")]
    handle: File,
}
pub(crate) enum PinError {
    Permission,
    Other(InstallerError),
}

impl PinError {
    pub(crate) fn installer(self) -> InstallerError {
        match self {
            Self::Permission => InstallerError::Io("staging directory is not writable".into()),
            Self::Other(e) => e,
        }
    }
}

impl From<io::Error> for PinError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::PermissionDenied {
            Self::Permission
        } else {
            Self::Other(e.into())
        }
    }
}

#[cfg(target_os = "macos")]
impl PinnedDir {
    pub(crate) fn open(path: &Path, dev: u64) -> std::result::Result<Self, PinError> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let handle = OpenOptions::new().read(true).custom_flags(0x100000 | 0x100).open(path)?;
        let m = handle.metadata()?;
        if m.dev() != dev {
            return Err(PinError::Other(InstallerError::InvalidTargetPath("staging mount changed device".into())));
        }
        // Darwin's volfs resolves a directory by filesystem ID and inode. Keeping
        // its fd open pins that identity throughout writes, even across a rename.
        let path = Path::new("/.vol").join(dev.to_string()).join(m.ino().to_string());
        let meta = fs::metadata(&path)?;
        if (meta.dev(), meta.ino()) != (dev, m.ino()) {
            return Err(PinError::Other(InstallerError::InvalidTargetPath("cannot pin APFS directory".into())));
        }
        Ok(Self { handle, path })
    }
    pub(crate) fn child(&self, name: &str) -> std::result::Result<Self, PinError> {
        use std::os::unix::fs::MetadataExt;
        let path = self.path.join(name);
        match fs::create_dir(&path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        Self::open(&path, self.handle.metadata()?.dev())
    }
}

#[cfg(all(not(target_os = "macos"), feature = "ipsw-fetch"))]
impl PinnedDir {
    pub(crate) fn child(&self, _name: &str) -> std::result::Result<Self, PinError> {
        Err(PinError::Other(InstallerError::Io("live APFS requires macOS".into())))
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn pinned_staging_dir(t: &ResolvedTarget) -> std::result::Result<PinnedDir, PinError> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    let dev = fs::metadata(Path::new("/dev").join(t.data_device.as_ref().unwrap_or(&t.system_device)))?.rdev();
    let root = PinnedDir::open(t.data_mount.as_ref().unwrap_or(&t.system_mount), dev)?;
    let dir = root.child("MakepadOS")?;
    // Check access before any writes. A permission failure can be retried after
    // staging a verified transfer for the privileged helper.
    drop(TempFile::sibling(&dir.path.join("go.sh"))?);
    if unsafe { flock(dir.handle.as_raw_fd(), 2 | 4) } != 0 {
        return Err(PinError::Other(InstallerError::Io("another installer holds the staging directory".into())));
    }
    Ok(dir)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn pinned_staging_dir(_t: &ResolvedTarget) -> std::result::Result<PinnedDir, PinError> {
    Err(PinError::Other(InstallerError::Io("live APFS requires macOS".into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_install_plan, execute_install, InstallRequest, StubMode};
    #[test]
    fn generates_verified_1tr_script_short_alias_and_qr_under_213_bytes() {
        let dir = crate::TestDir::new();
        let h = crate::sim::host().unwrap();
        let files = crate::sim::payloads();
        let plan = build_install_plan(
            &h,
            InstallRequest {
                mode: StubMode::ExistingStub,
                volume_name: DEFAULT_VOLUME.into(),
                min_free_gib: 0,
                raw: files.raw.unwrap(),
                macho: files.macho,
                kernel: files.kernel,
                ipsw_url: None,
            },
        )
        .unwrap();
        let mut events = vec![];
        let a = execute_install(&plan, &CancelFlag::default(), |e| events.push(e.percent)).unwrap();
        assert_eq!((events[0], events.last()), (0, Some(&100)));
        assert!(events.windows(2).all(|p| p[0] <= p[1]));
        let p = ScriptParams::for_target(&h, &h.candidates[0], &plan).unwrap();
        stage_files(&dir.0, &plan, &p, &a, &CancelFlag::default()).unwrap();
        let script = fs::read_to_string(dir.0.join(INSTALL_SCRIPT)).unwrap();
        assert!(script.contains(&hex(&plan.raw.sha256)) && script.contains(&hex(&plan.macho.as_ref().unwrap().sha256)));
        assert!(script.contains("configure-boot -v \"$SYS_VOL\" -c \"$IMG\""));
        assert!(a.kmutil_raw.contains("-v \"/Volumes/MakepadOS-Boot\" -c \"/Volumes/MakepadOS-Boot - Data/MakepadOS/"));
        assert_eq!(a.exact_1tr_cmd_raw, r#"sh "/Volumes/MakepadOS-Boot - Data/MakepadOS/go.sh""#);
        assert!(a.exact_1tr_cmd_macho.ends_with(r#"/go.sh" macho"#));
        let readme = fs::read_to_string(dir.0.join("README-1TR.txt")).unwrap();
        assert!(readme.contains(GO_SCRIPT) && !readme.contains(INSTALL_SCRIPT));
        assert_eq!(a.short_1tr_cmd_raw, "sh /Volumes/*/MakepadOS/go.sh");
        assert!(fs::read_to_string(dir.0.join("go.sh")).unwrap().contains("/install-1tr.sh\" \"${1:-raw}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for n in ["go.sh", INSTALL_SCRIPT] {
                assert_eq!(fs::metadata(dir.0.join(n)).unwrap().permissions().mode() & 0o777, 0o755)
            }
        }
        for name in [DEFAULT_VOLUME, &"X".repeat(64)] {
            for outcome in [BootOutcome::Raw, BootOutcome::Macho] {
                assert!(format_1tr_qr_payload(name, outcome).len() <= 213)
            }
        }
        let mut stale = plan.clone();
        stale.raw.sha256[0] ^= 1;
        assert!(stage_files(&dir.0, &stale, &p, &a, &CancelFlag::default()).is_err());
        let cancel = CancelFlag::default();
        cancel.cancel();
        assert_eq!(stage_files(&dir.0, &plan, &p, &a, &cancel), Err(InstallerError::Cancelled));
        assert_eq!(fs::read_to_string(dir.0.join(INSTALL_SCRIPT)).unwrap(), script);
        assert!(!fs::read_dir(&dir.0).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".tmp")));
    }
}

/// The caller supplies privately mounted destinations and an already read-only Recovery source.
/// Both Preboot and Recovery roots identify one volume group.
#[derive(Clone, Debug)]
pub struct FirmwareRoots {
    pub system: PathBuf,
    pub preboot: PathBuf,
    pub recovery: PathBuf,
}

#[cfg(unix)]
pub(crate) struct FirmwareDir {
    pub(crate) handle: File,
    pub(crate) path: PathBuf,
}
#[cfg(unix)]
impl FirmwareDir {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        #[cfg(target_os = "macos")]
        let flags = 0x100000 | 0x100;
        #[cfg(not(target_os = "macos"))]
        let flags = 0o200000 | 0o400000;
        let handle = OpenOptions::new().read(true).custom_flags(flags).open(path)?;
        let m = handle.metadata()?;
        #[cfg(target_os = "macos")]
        let pinned = Path::new("/.vol").join(m.dev().to_string()).join(m.ino().to_string());
        #[cfg(not(target_os = "macos"))]
        let pinned = {
            use std::os::fd::AsRawFd;
            Path::new("/proc/self/fd").join(handle.as_raw_fd().to_string())
        };
        let check = fs::metadata(&pinned)?;
        if (m.dev(), m.ino()) != (check.dev(), check.ino()) {
            return Err(InstallerError::InvalidTargetPath(path.display().to_string()));
        }
        Ok(Self { handle, path: pinned })
    }
    pub(crate) fn sub(&self, leaf: &str) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let child = Self::open(&self.path.join(leaf))?;
        if self.handle.metadata()?.dev() != child.handle.metadata()?.dev() {
            return Err(InstallerError::InvalidTargetPath("cross-device firmware directory".into()));
        }
        Ok(child)
    }
    fn descend(&self, path: &str) -> Result<Self> {
        let mut parts = path.split('/');
        let mut dir = self.sub(parts.next().unwrap())?;
        for part in parts {
            dir = dir.sub(part)?;
        }
        Ok(dir)
    }
    pub(crate) fn file(&self, name: &str) -> Result<File> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        #[cfg(target_os = "macos")]
        let flags = 0x100 | 4;
        #[cfg(not(target_os = "macos"))]
        let flags = 0o400000 | 0o4000;
        let f = OpenOptions::new().read(true).custom_flags(flags).open(self.path.join(name))?;
        let m = f.metadata()?;
        if !m.is_file() || m.nlink() != 1 || m.dev() != self.handle.metadata()?.dev() {
            return Err(InstallerError::InvalidTargetPath(format!("invalid firmware file {name}")));
        }
        Ok(f)
    }
}

pub(crate) fn excluded_firmware(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with('.')
        || matches!(n.as_str(), "var" | "private" | "library" | "prelogindata" | "etc" | "users" | "dslocal")
        || ["adminuserrecoveryinfo", "cryptouserinfo", "allusersinfo", "encryptedroot", "secureaccesstoken"]
            .iter()
            .any(|p| n.starts_with(p))
        || (n.starts_with("apticket.") && n.ends_with(".im4m") && n.split('.').count() != 3)
}

#[cfg(unix)]
fn copy_firmware_file(dir: &FirmwareDir, name: &str, dest: &Path) -> Result<()> {
    let mut input = dir.file(name)?;
    let mut tmp = TempFile::sibling(dest)?;
    io::copy(&mut input, &mut tmp.file)?;
    tmp.publish(dest, false)
}

#[cfg(unix)]
fn copy_firmware_tree(source: &FirmwareDir, dest: &Path, cancel: &CancelFlag) -> Result<()> {
    fs::create_dir(dest)?;
    for item in fs::read_dir(&source.path)? {
        cancel.check()?;
        let entry = item?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| InstallerError::InvalidPayload("non-UTF8 firmware name".into()))?;
        if excluded_firmware(&name) {
            continue;
        }
        let ty = entry.file_type()?;
        if ty.is_file() {
            copy_firmware_file(source, &name, &dest.join(&name))?;
        }
        if ty.is_dir() {
            copy_firmware_tree(&source.sub(&name)?, &dest.join(&name), cancel)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn core_services(source: &FirmwareDir, dest: &Path) -> Result<()> {
    let rel = "System/Library/CoreServices";
    let dir = source.descend(rel)?;
    fs::create_dir_all(dest.join(rel))?;
    for name in ["SystemVersion.plist", "RestoreVersion.plist", "PlatformSupport.plist"] {
        copy_firmware_file(&dir, name, &dest.join(rel).join(name))?;
    }
    atomic_write(&dest.join(rel).join("boot.efi"), &[], false)?;
    fs::create_dir_all(dest.join("usr/standalone"))?;
    copy_firmware_file(
        &source.descend("usr/standalone")?,
        "bootcaches.plist",
        &dest.join("usr/standalone/bootcaches.plist"),
    )
}

#[cfg(unix)]
fn copy_restore_tree(restore: &FirmwareDir, dest: &Path, target_board: &str, cancel: &CancelFlag) -> Result<()> {
    use std::collections::BTreeSet;
    use std::io::Read;
    if !target_board.is_empty() {
        if let Ok(mut mf) = restore.file("BuildManifest.plist") {
            let mut text = String::new();
            if mf.read_to_string(&mut text).is_ok() {
                if let Ok(plist) = crate::parse_plist(&text) {
                    let mut paths = BTreeSet::new();
                    for id in plist.array("BuildIdentities") {
                        let dc = id.get("Info").and_then(|i| i.str("DeviceClass"));
                        if !dc.is_some_and(|s| s.eq_ignore_ascii_case(target_board)) {
                            continue;
                        }
                        if let Some(crate::Plist::Dict(manifest)) = id.get("Manifest") {
                            for (_, entry) in manifest {
                                if let Some(p) = entry.get("Info").and_then(|i| i.str("Path")) {
                                    paths.insert(p.to_owned());
                                }
                            }
                        }
                    }
                    if !paths.is_empty() {
                        fs::create_dir(dest)?;
                        let board_ticket = format!("apticket.{}.im4m", target_board.to_ascii_lowercase());
                        for name in ["BuildManifest.plist", "RestoreVersion.plist", "SystemVersion.plist", board_ticket.as_str()] {
                            cancel.check()?;
                            if restore.file(name).is_ok() {
                                copy_firmware_file(restore, name, &dest.join(name))?;
                            }
                        }
                        for dir_name in ["Bootability", "usr"] {
                            cancel.check()?;
                            if let Ok(sub) = restore.sub(dir_name) {
                                copy_firmware_tree(&sub, &dest.join(dir_name), cancel)?;
                            }
                        }
                        for rel in paths {
                            cancel.check()?;
                            if rel.starts_with('/') || rel.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
                                continue;
                            }
                            let (parent_dir, leaf) = match rel.rsplit_once('/') {
                                Some((dir, leaf)) => match restore.descend(dir) {
                                    Ok(d) => (Some(d), leaf),
                                    Err(_) => continue,
                                },
                                None => (None, rel.as_str()),
                            };
                            let src = parent_dir.as_ref().unwrap_or(restore);
                            if src.file(leaf).is_err() {
                                continue;
                            }
                            let dst_file = dest.join(&rel);
                            if let Some(p) = dst_file.parent() {
                                fs::create_dir_all(p)?;
                            }
                            copy_firmware_file(src, leaf, &dst_file)?;
                        }
                        return Ok(());
                    }
                }
            }
        }
    }
    copy_firmware_tree(restore, dest, cancel)
}

#[cfg(unix)]
pub fn populate_from_local_host(
    source: &FirmwareRoots,
    dest: &FirmwareRoots,
    active_nsih: &str,
    cancel: &CancelFlag,
) -> Result<()> {
    populate_from_local_host_for_target(source, dest, active_nsih, "", cancel)
}

#[cfg(unix)]
pub fn populate_from_local_host_for_target(
    source: &FirmwareRoots,
    dest: &FirmwareRoots,
    active_nsih: &str,
    target_board: &str,
    cancel: &CancelFlag,
) -> Result<()> {
    populate_host_boot(source, dest, active_nsih, cancel)?;
    copy_restore_tree(&FirmwareDir::open(&source.preboot)?.sub("restore")?, &dest.preboot.join("restore"), target_board, cancel)?;
    copy_firmware_tree(&FirmwareDir::open(&source.recovery)?, &dest.recovery, cancel)
}

#[cfg(unix)]
pub(crate) fn populate_host_boot(
    source: &FirmwareRoots,
    dest: &FirmwareRoots,
    active_nsih: &str,
    cancel: &CancelFlag,
) -> Result<()> {
    use std::io::Read;
    cancel.check()?;
    let pb = FirmwareDir::open(&source.preboot)?;
    let boot = pb.sub("boot")?;
    let mut active = String::new();
    boot.file("active")?.take(98).read_to_string(&mut active)?;
    if active.trim_end_matches('\n') != active_nsih || !crate::dedicated_stub::valid_nsih(active_nsih) {
        return Err(InstallerError::InvalidPayload("active manifest changed".into()));
    }
    let tree = boot.sub(active_nsih)?;
    // This signed ticket and kernelcache live beneath System/Library/Caches on Tahoe.
    // Open just that firmware directory explicitly. Never walk a general Library tree.
    let caches = tree.descend("System/Library/Caches")?;
    let ticket = caches.file("apticket.der")?;
    if crate::ticket_sha384(ticket)? != active_nsih {
        return Err(InstallerError::InvalidPayload("SHA-384 of the active ticket differs from boot/active".into()));
    }

    let system = FirmwareDir::open(&source.system)?;
    core_services(&system, &dest.system)?;
    core_services(&system, &dest.preboot)?;
    for path in ["System/Library/PrelinkedKernels", "System/Library/KernelCollections"] {
        fs::create_dir_all(dest.system.join(path))?;
    }
    let active_dest = dest.preboot.join("boot").join(active_nsih);
    fs::create_dir_all(active_dest.parent().unwrap())?;
    copy_firmware_tree(&tree, &active_dest, cancel)?;
    fs::create_dir(active_dest.join("System/Library"))?;
    copy_firmware_tree(&caches, &active_dest.join("System/Library/Caches"), cancel)?;
    if crate::ticket_sha384(File::open(active_dest.join("System/Library/Caches/apticket.der"))?)? != active_nsih {
        return Err(InstallerError::InvalidPayload("boot ticket changed during copy".into()));
    }
    atomic_write(&dest.preboot.join("boot/active"), active_nsih.as_bytes(), false)?;
    // Apple's 1TR `bputil` and `kmutil` read `<Preboot>/<VG>/var/db/AdminUserRecoveryInfo.plist`
    // (a non-secret username -> GeneratedUID map) to authenticate the Machine Owner via ACM.
    if let Ok(var_db) = pb.descend("var/db") {
        if var_db.file("AdminUserRecoveryInfo.plist").is_ok() {
            let dst_db = dest.preboot.join("var/db");
            fs::create_dir_all(&dst_db)?;
            copy_firmware_file(&var_db, "AdminUserRecoveryInfo.plist", &dst_db.join("AdminUserRecoveryInfo.plist"))?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn read_stub_marker(stub: &StubContainerInfo) -> Result<String> {
    use std::{io::Read, os::unix::fs::MetadataExt};
    let info = crate::parse_plist(&crate::dedicated_stub::diskutil_read(&["info", "-plist", &stub.system_device])?)?;
    if info.get("GlobalPermissionsEnabled") != Some(&crate::Plist::Bool(true))
        || info.str("VolumeUUID") != Some(&stub.system_uuid)
        || info.str("APFSContainerReference") != Some(&stub.container_ref)
    {
        return Err(crate::dedicated_stub::refused("ownership enforcement or marker volume identity changed"));
    }
    let dev = fs::metadata(Path::new("/dev").join(&stub.system_device))?.rdev();
    let pin = PinnedDir::open(&stub.system_mount, dev).map_err(PinError::installer)?;
    let dir = FirmwareDir::open(&pin.path)?.sub("MakepadOS")?;
    let f = dir.file(".makepados-stub-container")?;
    let m = f.metadata()?;
    if m.uid() != 0 || m.mode() & 0o022 != 0 {
        return Err(crate::dedicated_stub::refused("untrusted stub ownership record"));
    }
    let mut record = String::new();
    (&f).read_to_string(&mut record)?;
    Ok(record)
}

pub(crate) struct DedicatedStubFiles {
    pub summary: ActivationSummary,
    pub root: std::collections::BTreeMap<String, Vec<u8>>,
}

pub(crate) fn prepare_dedicated_files(
    plan: &crate::DedicatedStubPlan,
    h: &HostInfo,
    stub: &StubContainerInfo,
    record: &str,
    cancel: &CancelFlag,
) -> Result<DedicatedStubFiles> {
    let mut prepared = dedicated_metadata(plan, &h.boot_volume.group, &stub.system_uuid, &stub.stub_vg_uuid, record);
    let files = &mut prepared.root;
    for (name, p, kind) in [
        (STAGE1_BIN, Some(&plan.raw), PayloadKind::Stage1Raw),
        (STAGE1_MACHO, plan.macho.as_ref(), PayloadKind::Stage1Macho),
        (KERNEL_IMAGE, plan.kernel.as_ref(), PayloadKind::KernelImage16k),
    ] {
        cancel.check()?;
        if let Some(p) = p {
            let bytes = checked_bytes(p, kind, plan.simulated)?;
            files.insert(format!("MakepadOS/{name}"), bytes);
        }
    }
    if let Some(macho) = files.get("MakepadOS/makepad-stage1.macho") {
        verify_raw_macho_pair(&files["MakepadOS/makepad-stage1.bin"], macho)?;
    }
    Ok(prepared)
}

pub(crate) fn dedicated_metadata(
    plan: &crate::DedicatedStubPlan,
    host_group: &str,
    sys_uuid: &str,
    group: &str,
    record: &str,
) -> DedicatedStubFiles {
    use std::collections::BTreeMap;
    let script = Step2Params {
        system_uuid: sys_uuid.into(),
        stub_vg_uuid: group.into(),
        host_vg_uuid: host_group.into(),
        raw_sha256: plan.raw.sha256,
        macho_sha256: plan.macho.as_ref().map(|p| p.sha256),
    };
    let mount = Path::new("/Volumes").join(&plan.stub_name);
    let stage = mount.join("MakepadOS");
    let command = format!("sh {}/go.sh", mount.display());
    let guide =
        format!("Shut down (not Restart). Wait 5s. Hold Power for Options > Utilities > Terminal.\n{command}");
    let kmutil = format!("kmutil configure-boot -v \"{}\" -c \"{}", mount.display(), stage.display());
    let mut files = BTreeMap::new();
    let mut manifest = format!("System UUID: {}\nGroup UUID: {}\n", sys_uuid, group);
    for (name, p) in
        [(STAGE1_BIN, Some(&plan.raw)), (STAGE1_MACHO, plan.macho.as_ref()), (KERNEL_IMAGE, plan.kernel.as_ref())]
    {
        if let Some(p) = p {
            manifest += &format!("{name}: {} bytes, sha256 {}\n", p.len, hex(&p.sha256));
        }
    }
    for (path, text) in [
        ("go.sh", generate_go_trampoline().into()),
        ("MakepadOS/step2.sh", generate_step2_script(&script)),
        ("MakepadOS/README-1TR.txt", format!(
            "{guide}\nAfter go.sh verifies the policy, it counts down 3…2…1 and reboots into Stage-1.\n\
             Hold Power at startup to choose macOS. For Console / Hotload, connect the DFU USB-C port \
             and use the installer's USB-C Console or apple-img with /dev/cu.usbmodemMAKEPAD1*.\n"
        )),
        ("MakepadOS/makepad-install-manifest.txt", manifest.clone()),
        ("MakepadOS/.makepados-stub-container", record.into()),
    ] {
        files.insert(path.into(), text.into_bytes());
    }
    let summary = ActivationSummary {
        volume_name: plan.stub_name.clone(),
        staging_dir: stage,
        short_1tr_cmd_raw: command.clone(),
        exact_1tr_cmd_raw: command.clone(),
        short_1tr_cmd_macho: format!("{command} macho"),
        exact_1tr_cmd_macho: format!("{command} macho"),
        kmutil_raw: format!("{kmutil}/{STAGE1_BIN}\" --raw --entry-point 2048 --lowest-virtual-address 0"),
        kmutil_macho: format!("{kmutil}/{STAGE1_MACHO}\""),
        qr_payload_raw: guide.clone(),
        qr_payload_macho: format!("{guide} macho"),
        manifest_text: manifest,
        simulated: plan.simulated,
    };
    DedicatedStubFiles { summary, root: files }
}
