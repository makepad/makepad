//! Privileged wire protocol. Requests contain identities and an operation, never argv or a shell command.
use crate::{
    apfs::*,
    host::HostInfo,
    stub::{container, resolved},
    InstallerError, Result,
};
use std::path::Path;
fn reject(detail: &str) -> InstallerError {
    InstallerError::ElevatedRejected(detail.into())
}
#[derive(Clone, Debug)]
pub struct PrivilegedOpRequest {
    pub op: String,
    pub container_ref: String,
    pub container_fingerprint: [u8; 32],
    pub boot_group_uuid: String,
    pub volume_name: String,
    pub target_uuid_or_group: String,
    pub nonce: String,
    pub staging_digest: Option<String>,
    pub review_digest: Option<String>,
}

impl PrivilegedOpRequest {
    pub fn new(host: &HostInfo, op: &str, name: &str, id: &str) -> Result<Self> {
        use std::{fs::File, io::Read};
        let mut random = [0; 16];
        if !host.simulated {
            File::open("/dev/urandom")?.read_exact(&mut random)?;
        }
        Ok(Self {
            op: op.into(),
            container_ref: host.boot_volume.container.clone(),
            container_fingerprint: host.container_fingerprint,
            boot_group_uuid: host.boot_volume.group.clone(),
            volume_name: name.into(),
            target_uuid_or_group: id.into(),
            nonce: crate::hex(&random),
            staging_digest: None,
            review_digest: None,
        })
    }
    pub fn to_json(&self) -> String {
        use makepad_strict_json::{obj, s};
        let mut fields = vec![
            ("op", s(&self.op)),
            ("container_ref", s(&self.container_ref)),
            ("container_fingerprint", s(crate::hex(&self.container_fingerprint))),
            ("boot_group_uuid", s(&self.boot_group_uuid)),
            ("volume_name", s(&self.volume_name)),
            ("target_uuid_or_group", s(&self.target_uuid_or_group)),
            ("nonce", s(&self.nonce)),
        ];
        if let Some(hash) = &self.staging_digest {
            fields.push(("staging_digest", s(hash)))
        }
        if let Some(hash) = &self.review_digest {
            fields.push(("review_digest", s(hash)));
        }
        obj(fields).to_json()
    }
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        use makepad_strict_json::{parse, Value};
        let value = parse(bytes).map_err(reject)?;
        let get = |k| value.get(k).and_then(Value::as_str).ok_or_else(|| reject("missing or non-string request field"));
        if !matches!(&value,Value::Obj(fields) if fields.len()==7+usize::from(value.get("staging_digest").is_some())+usize::from(value.get("review_digest").is_some()))
        {
            return Err(reject("unexpected request schema"));
        }
        let fp = get("container_fingerprint")?;
        if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(reject("invalid fingerprint"));
        }
        let mut hash = [0; 32];
        for (i, b) in hash.iter_mut().enumerate() {
            *b = u8::from_str_radix(&fp[2 * i..2 * i + 2], 16).map_err(|_| reject("invalid fingerprint"))?
        }
        Ok(Self {
            op: get("op")?.into(),
            container_ref: get("container_ref")?.into(),
            container_fingerprint: hash,
            boot_group_uuid: get("boot_group_uuid")?.into(),
            volume_name: get("volume_name")?.into(),
            target_uuid_or_group: get("target_uuid_or_group")?.into(),
            nonce: get("nonce")?.into(),
            review_digest: value.get("review_digest").map(|_| get("review_digest").map(str::to_owned)).transpose()?,
            staging_digest: value
                .get("staging_digest")
                .map(|_| get("staging_digest").map(str::to_owned))
                .transpose()?,
        })
    }
}

pub fn validate(req: &PrivilegedOpRequest, h: &HostInfo) -> Result<()> {
    let c = container(h)?;
    check_container(c, &h.boot_volume, &req.volume_name)?;
    if !h.supported_apple_silicon
        || req.container_ref != c.reference
        || req.container_fingerprint != container_fingerprint(c, &h.boot_volume)
        || req.boot_group_uuid != h.boot_volume.group
        || req.nonce.len() != 32
        || !req.nonce.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(reject("reviewed inventory, boot group or nonce mismatch"));
    }
    use crate::dedicated_update::{OP as UPDATE, REFRESH_OP as REFRESH, SYNC_ASSETS_OP as SYNC_ASSETS};
    if matches!(req.op.as_str(), "StageRootOwned" | "CreateDedicatedStubContainer" | UPDATE | REFRESH) != req.staging_digest.is_some()
        || matches!(req.op.as_str(), "CreateDedicatedStubContainer" | "DeleteDedicatedStubContainerAndReclaim" | UPDATE | REFRESH | SYNC_ASSETS)
            != req.review_digest.is_some()
        || req.review_digest.as_ref().is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        || req.staging_digest.as_ref().is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(reject("invalid staged transfer digest"));
    }
    match req.op.as_str() {
        "CreateVolume" | "CreateVolumeGroup" => {
            let data = format!("{} - Data", req.volume_name);
            if !req.target_uuid_or_group.is_empty()
                || c.volumes
                    .iter()
                    .any(|v| v.name.eq_ignore_ascii_case(&req.volume_name) || v.name.eq_ignore_ascii_case(&data))
            {
                return Err(reject("volume name or group already in use"));
            }
            let need = if req.op == "CreateVolume" { 20 << 30 } else { 3 << 30 };
            if c.free < need {
                return Err(InstallerError::InsufficientSpace { free_bytes: c.free, need_bytes: need });
            }
        }
        "DeleteMakepadVolume" | "DeleteLegacyVolumeGroup" | "StageRootOwned" => {
            let t = resolved(h, &req.volume_name)?;
            if req.op == "DeleteLegacyVolumeGroup"
                && (t.group_uuid.is_empty() || req.volume_name != crate::DEFAULT_VOLUME)
            {
                return Err(reject("expected the legacy MakepadOS volume group"));
            }
            let id =
                if req.op != "StageRootOwned" && !t.group_uuid.is_empty() { &t.group_uuid } else { &t.system_uuid };
            if !valid_uuid(id)
                || !id.eq_ignore_ascii_case(&req.target_uuid_or_group)
                || id.eq_ignore_ascii_case(&h.boot_volume.group)
            {
                return Err(reject("reviewed target identity mismatch"));
            }
            if req.op != "StageRootOwned" && !h.candidates.contains(&t) {
                return Err(reject("rollback requires a MakepadOS candidate"));
            }
        }
        "RestoreMacOsStartupDisk" => {
            if req.target_uuid_or_group != h.boot_volume.group {
                return Err(reject("restore requires the reviewed running macOS volume group"));
            }
        }
        UPDATE | REFRESH => crate::dedicated_update::validate_op(req, h)?,
        SYNC_ASSETS => crate::dedicated_update::validate_sync_op(req, h)?,
        "CreateDedicatedStubContainer" if req.target_uuid_or_group.is_empty() && !req.volume_name.contains(' ') => {}
        "DeleteDedicatedStubContainerAndReclaim"
            if valid_uuid(&req.target_uuid_or_group)
                && !req.target_uuid_or_group.eq_ignore_ascii_case(&h.boot_volume.group) => {}
        op if crate::boot_select::StartupAction::from_op(op).is_some() => crate::boot_select::validate_op(req, h)?,
        _ => return Err(reject("unknown privileged operation")),
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn invoke(_req: &PrivilegedOpRequest) -> Result<String> {
    Err(reject("live elevation requires macOS"))
}

#[cfg(not(target_os = "macos"))]
pub fn run_privileged_op(_path: &Path) -> Result<()> {
    Err(reject("live elevation requires macOS"))
}

#[cfg(target_os = "macos")]
pub use darwin::{invoke, invoke_with_password, run_privileged_op};
#[cfg(target_os = "macos")]
pub(crate) use darwin::{
    console_admin, invoke_owner, invoke_owner_progress, phase1_transfer_digest, stage_transfer, transfer_digest,
};
#[cfg(target_os = "macos")]
mod darwin {
    use super::*;
    use crate::{hex, host::inspect_host};
    use makepad_os_core::ota::Sha256;
    use std::{
        ffi::CString,
        fs::{self, File, OpenOptions},
        io::{Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::{MetadataExt, OpenOptionsExt},
        },
        process::Command,
    };

    extern "C" {
        fn geteuid() -> u32;
        fn mkdirat(fd: i32, path: *const i8, mode: u16) -> i32;
        fn openat(fd: i32, path: *const i8, flags: i32, ...) -> i32;

    }
    // Darwin <sys/fcntl.h>. Every directory component below a confirmed mount is opened separately.
    const NOFOLLOW: i32 = 0x100;
    const DIRECTORY: i32 = 0x100000;
    const CLOEXEC: i32 = 0x1000000;
    fn mount(path: &Path, device: &str) -> Result<File> {
        let dir = OpenOptions::new().read(true).custom_flags(DIRECTORY | NOFOLLOW | CLOEXEC).open(path)?;
        if dir.metadata()?.dev() != fs::metadata(Path::new("/dev").join(device))?.rdev() {
            return Err(reject("staging mount identity changed"));
        }
        Ok(dir)
    }
    fn subdir(parent: &File, name: &str) -> Result<File> {
        let key = CString::new(name).unwrap();
        let fd = parent.as_raw_fd();
        if unsafe { mkdirat(fd, key.as_ptr(), 0o755) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
        }
        let sub = unsafe { openat(fd, key.as_ptr(), DIRECTORY | NOFOLLOW | CLOEXEC) };
        if sub < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let dir = unsafe { File::from_raw_fd(sub) };
        if dir.metadata()?.dev() != parent.metadata()?.dev() {
            return Err(reject("unexpected filesystem boundary"));
        }
        Ok(dir)
    }
    fn skeleton(t: &ResolvedTarget) -> Result<()> {
        let mut dir = mount(&t.system_mount, &t.system_device)?;
        for part in ["System", "Library", "CoreServices"] {
            dir = subdir(&dir, part)?
        }
        for name in ["SystemVersion.plist", "PlatformSupport.plist"] {
            let src = Path::new("/System/Library/CoreServices").join(name);
            let bytes = fs::read(src)?;
            let key = CString::new(name).unwrap();
            let fd = unsafe { openat(dir.as_raw_fd(), key.as_ptr(), 1 | 0x200 | 0x800 | NOFOLLOW | CLOEXEC, 0o644i32) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let mut f = unsafe { File::from_raw_fd(fd) };
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        Ok(())
    }
    use crate::staging::{PinnedDir, TempFile};
    use std::{os::unix::fs::DirBuilderExt, path::PathBuf};
    fn transfer_name(req: &PrivilegedOpRequest) -> String {
        format!("makepad-staging-{}", req.nonce)
    }
    fn checked_transfer(path: &Path, owner: u32) -> Result<PinnedDir> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o777 != 0o700 {
            return Err(reject("invalid transfer directory"));
        }
        let dir = PinnedDir::open(path, meta.dev()).map_err(crate::staging::PinError::installer)?;
        let pinned = fs::metadata(&dir.path)?;
        if pinned.ino() != meta.ino() {
            return Err(reject("transfer directory changed"));
        }
        Ok(dir)
    }
    pub(crate) struct TransferDir(PathBuf);
    impl Drop for TransferDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    pub(crate) fn stage_transfer(req: &PrivilegedOpRequest) -> Result<(TransferDir, PinnedDir)> {
        let path = std::env::temp_dir().canonicalize()?.join(transfer_name(req));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let scratch = TransferDir(path);
        let dir = checked_transfer(&scratch.0, unsafe { geteuid() })?;
        Ok((scratch, dir))
    }
    pub(crate) fn transfer_digest(src: &PinnedDir) -> Result<String> {
        copy_transfer(src, unsafe { geteuid() }, None)
    }
    /// Hash file presence, size and digest in fixed order. The helper opens only
    /// caller-owned single-link regular files and publishes after checking the whole set.
    fn copy_transfer(src: &PinnedDir, owner: u32, dest: Option<(&PinnedDir, &str)>) -> Result<String> {
        use crate::host::{KERNEL_IMAGE, STAGE1_BIN, STAGE1_MACHO};
        let files = [
            (STAGE1_BIN, true),
            (STAGE1_MACHO, false),
            (KERNEL_IMAGE, false),
            ("stub-stage/BuildManifest.plist", false),
            ("stub-stage/Restore.plist", false),
            ("stub-stage/arm64eBaseSystem.dmg", false),
            ("stub-stage/BaseSystem.chunklist", false),
            ("README-1TR.txt", true),
            ("makepad-install-manifest.txt", true),
            ("install-1tr.sh", true),
            ("go.sh", true),
        ];
        let mut sum = Sha256::new();
        let mut pending = Vec::new();
        let mut support_dest = None;
        let support_src = match fs::symlink_metadata(src.path.join("stub-stage")) {
            Ok(m) => {
                if !m.is_dir() || m.uid() != owner {
                    return Err(reject("invalid Recovery transfer directory"));
                }
                Some(
                    PinnedDir::open(&src.path.join("stub-stage"), fs::metadata(&src.path)?.dev())
                        .map_err(crate::staging::PinError::installer)?,
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut buf = [0; 65536];
        for (name, required) in files {
            let support = name.strip_prefix("stub-stage/");
            let path = match support {
                Some(leaf) => match &support_src {
                    Some(dir) => dir.path.join(leaf),
                    None => {
                        sum.update(&[0]);
                        continue;
                    }
                },
                None => src.path.join(name),
            };
            let mut input = match OpenOptions::new().read(true).custom_flags(NOFOLLOW | 4 | CLOEXEC).open(&path) {
                Ok(f) => f,
                Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => {
                    sum.update(&[0]);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let meta = input.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 || meta.uid() != owner {
                return Err(reject("invalid transfer file"));
            }
            let mut output = if let Some((dir, _)) = dest {
                let target = if let Some(leaf) = support {
                    if support_dest.is_none() {
                        support_dest = Some(dir.child("stub-stage").map_err(crate::staging::PinError::installer)?)
                    }
                    support_dest.as_ref().unwrap().path.join(leaf)
                } else {
                    dir.path.join(name)
                };
                Some((TempFile::sibling(&target)?, target, name.ends_with(".sh")))
            } else {
                None
            };
            let mut hash = Sha256::new();
            let mut left = meta.len();
            while left != 0 {
                let want = left.min(buf.len() as u64) as usize;
                input.read_exact(&mut buf[..want])?;
                hash.update(&buf[..want]);
                if let Some((temp, ..)) = &mut output {
                    temp.file.write_all(&buf[..want])?
                }
                left -= want as u64;
            }
            sum.update(&[1]);
            sum.update(&meta.len().to_le_bytes());
            sum.update(&hash.finalize());
            pending.extend(output);
        }
        let hash = hex(&sum.finalize());
        if let Some((_, expected)) = dest {
            if hash != expected {
                return Err(reject("staged files changed after authorization"));
            }
            for (file, path, exec) in pending {
                file.publish(&path, exec)?
            }
        }
        Ok(hash)
    }
    #[test]
    fn privileged_stage_verifies_transfer_before_publishing() {
        let src = crate::TestDir::new();
        let dst = crate::TestDir::new();
        let uid = unsafe { geteuid() };
        let pin = |p: &Path| {
            PinnedDir::open(p, fs::metadata(p).unwrap().dev()).map_err(crate::staging::PinError::installer).unwrap()
        };
        let source = pin(&src.0);
        let target = pin(&dst.0);
        let files = ["makepad-stage1.bin", "README-1TR.txt", "makepad-install-manifest.txt", "install-1tr.sh", "go.sh"];
        for n in files {
            fs::write(src.0.join(n), n).unwrap()
        }
        let digest = transfer_digest(&source).unwrap();
        fs::write(src.0.join(files[0]), "changed").unwrap();
        assert!(copy_transfer(&source, uid, Some((&target, &digest))).is_err());
        assert_eq!(fs::read_dir(&dst.0).unwrap().count(), 0);
        fs::write(src.0.join(files[0]), files[0]).unwrap();
        copy_transfer(&source, uid, Some((&target, &digest))).unwrap();
        assert_eq!(fs::metadata(dst.0.join("go.sh")).unwrap().mode() & 0o777, 0o755);
        std::os::unix::fs::symlink(src.0.join(files[0]), src.0.join("makepad-stage1.macho")).unwrap();
        assert!(transfer_digest(&source).is_err());
    }
    fn file_kind(path: &str, directory: bool) -> bool {
        use crate::{KERNEL_IMAGE, STAGE1_BIN, STAGE1_MACHO};
        if path.split('/').any(crate::staging::excluded_firmware) {
            return false;
        }
        if directory {
            return matches!(path, "recovery" | "restore" | "restore/Firmware")
                || path.starts_with("restore/Firmware/");
        }
        matches!(
            path,
            "phase1.json"
                | STAGE1_BIN
                | STAGE1_MACHO
                | KERNEL_IMAGE
                | crate::STORE_IMAGE_RAW
                | crate::STORE_IMAGE_LZ4
                | "restore/BuildManifest.plist"
                | "recovery/BaseSystem.chunklist"
                | "recovery/arm64eBaseSystem.dmg"
        ) || path.starts_with("restore/Firmware/")
            || path.strip_prefix("restore/kernelcache.release.").is_some_and(|s| !s.contains('/'))
    }

    // Hash the actual stream copied to a fresh root-owned snapshot. No caller path is
    // used by the privileged child after this pass. Directories, lengths and names are framed.
    pub(crate) fn phase1_transfer_digest(source: &Path, dest: Option<&Path>, owner: u32) -> Result<String> {
        use crate::{dedicated_stub::refused, staging::FirmwareDir};
        fn visit(dir: &FirmwareDir, prefix: &str, dest: Option<&Path>, owner: u32, hash: &mut Sha256) -> Result<()> {
            if dir.handle.metadata()?.uid() != owner {
                return Err(refused("transfer directory owner changed"));
            }
            let mut entries = fs::read_dir(&dir.path)?.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let name = e.file_name().into_string().map_err(|_| refused("invalid transfer name"))?;
                let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
                let ty = e.file_type()?;
                if !(ty.is_file() || ty.is_dir()) || !file_kind(&rel, ty.is_dir()) {
                    return Err(refused("unexpected Phase 1 transfer entry"));
                }
                hash.update(&[u8::from(ty.is_dir())]);
                hash.update(&(rel.len() as u64).to_le_bytes());
                hash.update(rel.as_bytes());
                let target = dest.map(|d| d.join(&name));
                if ty.is_dir() {
                    if let Some(p) = &target {
                        fs::DirBuilder::new().mode(0o700).create(p)?;
                    }
                    visit(&dir.sub(&name)?, &rel, target.as_deref(), owner, hash)?;
                } else {
                    let mut file = dir.file(&name)?;
                    let m = file.metadata()?;
                    if m.uid() != owner {
                        return Err(refused("transfer file owner changed"));
                    }
                    hash.update(&m.len().to_le_bytes());
                    let mut output = target.map(File::create_new).transpose()?;
                    let mut buffer = [0; 65536];
                    let mut left = m.len();
                    while left != 0 {
                        let n = left.min(buffer.len() as u64) as usize;
                        file.read_exact(&mut buffer[..n])?;
                        hash.update(&buffer[..n]);
                        if let Some(out) = &mut output {
                            out.write_all(&buffer[..n])?;
                        }
                        left -= n as u64;
                    }
                }
            }
            Ok(())
        }
        let mut hash = Sha256::new();
        visit(&FirmwareDir::open(source)?, "", dest, owner, &mut hash)?;
        Ok(crate::hex(&hash.finalize()))
    }

    fn request_name(r: &PrivilegedOpRequest, bytes: &[u8]) -> String {
        format!("makepad-installer-{}-{}.json", r.nonce, hex(&Sha256::digest(bytes)))
    }
    pub fn invoke_with_password(req: &PrivilegedOpRequest, bytes: &mut [u8]) -> Result<String> {
        let password = OwnerPassword::new(Some(bytes));
        invoke_owner_progress(req, password, &mut |_| {})
    }
    pub(crate) fn invoke_owner(req: &PrivilegedOpRequest, password: OwnerPassword<'_>) -> Result<String> {
        invoke_owner_progress(req, password, &mut |_| {})
    }
    pub(crate) fn invoke_owner_progress(
        req: &PrivilegedOpRequest,
        mut password: OwnerPassword<'_>,
        progress: &mut dyn FnMut(crate::ProgressEvent),
    ) -> Result<String> {
        if password.0.is_some()
            && !matches!(
                req.op.as_str(),
                "RestoreMacOsStartupDisk" | "CreateDedicatedStubContainer" | "DeleteDedicatedStubContainerAndReclaim"
                    | crate::dedicated_update::OP | crate::dedicated_update::REFRESH_OP
            )
            && crate::boot_select::StartupAction::from_op(&req.op).is_none()
        {
            return Err(reject("this verb does not receive an owner password"));
        }
        let pw = password.0.is_some().then_some(&mut password);
        invoke_inner(req, pw, progress)
    }
    pub fn invoke(req: &PrivilegedOpRequest) -> Result<String> {
        invoke_inner(req, None, &mut |_| {})
    }
    fn invoke_inner(
        req: &PrivilegedOpRequest,
        password: Option<&mut OwnerPassword<'_>>,
        progress: &mut dyn FnMut(crate::ProgressEvent),
    ) -> Result<String> {
        validate(req, &inspect_host(false)?)?;
        let bytes = req.to_json();
        let parent = std::env::temp_dir().canonicalize()?.join(format!("makepad-op-{}", req.nonce));
        fs::DirBuilder::new().mode(0o700).create(&parent)?;
        let _cleanup = TransferDir(parent.clone());
        let path = parent.join(request_name(req, bytes.as_bytes()));
        let mut file =
            OpenOptions::new().write(true).create_new(true).custom_flags(NOFOLLOW).mode(0o600).open(&path)?;
        file.write_all(bytes.as_bytes())?;
        file.sync_all()?;
        drop(file);
        // AppleScript quotes both positional arguments for the administrator shell.
        let script = r#"on run argv
return do shell script (quoted form of (item 1 of argv) & " --privileged-op " & quoted form of (item 2 of argv)) with administrator privileges with prompt "Authorize the reviewed MakepadOS installer operation."
end run"#;
        let stdout = if password.is_some()
            || matches!(req.op.as_str(), crate::dedicated_update::OP | crate::dedicated_update::SYNC_ASSETS_OP)
        {
            authorized_pipe(&path, password, owner_frames(&req.op), progress)?
        } else {
            let output = Command::new("/usr/bin/osascript")
                .args(["-e", script, "--"])
                .arg(std::env::current_exe()?.canonicalize()?)
                .arg(&path)
                .output()?;
            if !output.status.success() {
                return Err(InstallerError::ElevatedRejected(String::from_utf8_lossy(&output.stderr).trim().into()));
            }
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let last = stdout.trim().rsplit(['\r', '\n']).next().unwrap_or("");
        let result = makepad_strict_json::parse(last.as_bytes()).map_err(reject)?;
        if let Some(message) = result.get("error").and_then(|v| v.as_str()) {
            return Err(reject(message));
        }
        result
            .get("result")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| reject("privileged operation returned no result"))
    }
    /// Password frames the caller sends: one for each `bless` the root child may run. A
    /// dedicated install keeps one for its rollback; a firmware refresh first keeps macOS as
    /// the startup disk, then selects the stub, and keeps one for its rollback.
    fn owner_frames(op: &str) -> usize {
        match op {
            "CreateDedicatedStubContainer" => 2,
            crate::dedicated_update::REFRESH_OP => 3,
            _ => 1,
        }
    }
    /// Authorization Services provides a private duplex pipe directly to the root child.
    /// No shell, request file or process argument receives the password.
    fn authorized_pipe(
        path: &Path,
        mut password: Option<&mut OwnerPassword<'_>>,
        frames: usize,
        progress: &mut dyn FnMut(crate::ProgressEvent),
    ) -> Result<String> {
        use std::{ffi::c_void, os::unix::ffi::OsStrExt, ptr};
        #[link(name = "Security", kind = "framework")]
        extern "C" {
            fn AuthorizationCreate(
                rights: *const c_void,
                env: *const c_void,
                flags: u32,
                auth: *mut *mut c_void,
            ) -> i32;
            fn AuthorizationFree(auth: *mut c_void, flags: u32) -> i32;
            fn AuthorizationExecuteWithPrivileges(
                auth: *mut c_void,
                tool: *const i8,
                flags: u32,
                args: *const *const i8,
                pipe: *mut *mut c_void,
            ) -> i32;
            fn fileno(f: *mut c_void) -> i32;
            fn fclose(f: *mut c_void) -> i32;
            fn dup(fd: i32) -> i32;
            fn shutdown(fd: i32, how: i32) -> i32;
        }
        if password.as_ref().is_some_and(|p| p.0.as_deref().is_none_or(|bytes|
            bytes.is_empty() || bytes.iter().any(|b| matches!(b, 0 | b'\n' | b'\r')))) {
            return Err(reject("invalid owner password encoding"));
        }
        let arg = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|_| reject("invalid executable path"));
        let tool = arg(&std::env::current_exe()?.canonicalize()?)?;
        let path = arg(path)?;
        let args = [c"--privileged-op".as_ptr(), path.as_ptr(), ptr::null()];
        let mut auth = ptr::null_mut();
        if unsafe { AuthorizationCreate(ptr::null(), ptr::null(), 0, &mut auth) } != 0 {
            return Err(reject("authorization failed"));
        }
        let mut f = ptr::null_mut();
        let status = unsafe { AuthorizationExecuteWithPrivileges(auth, tool.as_ptr(), 0, args.as_ptr(), &mut f) };
        unsafe {
            AuthorizationFree(auth, 0);
        }
        if status != 0 || f.is_null() {
            return Err(reject("administrator authorization declined"));
        }
        let fd = unsafe { dup(fileno(f)) };
        unsafe {
            fclose(f);
        }
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut pipe = unsafe { File::from_raw_fd(fd) };
        // Each bless consumes exactly one frame. Keep the spares inside the private
        // kernel channel so the child never retains the owner's password.
        if let Some(password) = password.as_mut() {
            let bytes = password.0.as_deref().unwrap();
            let sent = (0..frames).try_for_each(|_| -> std::io::Result<()> {
                pipe.write_all(&[2])?;
                pipe.write_all(&(bytes.len() as u64).to_le_bytes())?;
                pipe.write_all(bytes)
            });
            password.clear();
            sent?;
        }
        if unsafe { shutdown(fd, 1) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        use std::io::{BufRead, BufReader};
        let mut last = String::new();
        for line in BufReader::new(pipe).lines() {
            let line = line?;
            if let Some(ev) = crate::progress_stream::parse_line(&line) {
                progress(ev);
            } else if !line.trim().is_empty() {
                last = line;
            }
        }
        Ok(last)
    }
    fn diskutil(args: &[&str]) -> Result<()> {
        if !matches!(args, ["apfs", "addVolume", ..] | ["apfs", "deleteVolume", _] | ["apfs", "deleteVolumeGroup", _]) {
            return Err(reject("unexpected diskutil verb"));
        }
        let o = Command::new("/usr/sbin/diskutil").args(args).output()?;
        if !o.status.success() {
            return Err(InstallerError::ToolFailed {
                tool: "diskutil",
                detail: String::from_utf8_lossy(&o.stderr).trim().into(),
            });
        }
        Ok(())
    }
    fn create(req: &PrivilegedOpRequest, h: &HostInfo) -> Result<String> {
        let group = req.op == "CreateVolumeGroup";
        let mut args = vec!["apfs", "addVolume", &req.container_ref, "APFS", &req.volume_name];
        if group {
            args.extend(["-role", "S"])
        }
        diskutil(&args)?;
        let fresh = inspect_host(false)?;
        let c = container(&fresh)?;
        let mut before = c.clone();
        let found: Vec<_> = c.volumes.iter().filter(|v| v.name == req.volume_name).collect();
        let [v] = found.as_slice() else { return Err(reject("cannot identify newly created volume")) };
        check_member(v, c, &fresh.boot_volume)?;
        before.volumes.retain(|other| other.device != v.device);
        if fresh.boot_volume != h.boot_volume
            || container_fingerprint(&before, &fresh.boot_volume) != req.container_fingerprint
            || !v.group.is_empty() && !v.group.eq_ignore_ascii_case(&v.uuid)
        {
            return Err(reject("inventory changed during APFS creation"));
        }
        if group {
            if v.roles != ["System"] {
                return Err(reject("new System role missing"));
            }
            diskutil(&[
                "apfs",
                "addVolume",
                &c.reference,
                "APFS",
                &format!("{} - Data", req.volume_name),
                "-role",
                "D",
                "-groupWith",
                &v.uuid,
            ])?;
            let paired = inspect_host(false)?;
            let t = resolved(&paired, &req.volume_name)?;
            if t.system_uuid != v.uuid || t.data_device.is_none() || paired.boot_volume != fresh.boot_volume {
                return Err(reject("new group identity changed"));
            }
            skeleton(&t)?;
        }
        Ok(v.uuid.clone())
    }
    pub fn run_privileged_op(path: &Path) -> Result<()> {
        let result = execute_request(path);
        if let Err(e) = &result {
            println!("{}", makepad_strict_json::obj(vec![("error", makepad_strict_json::s(e.to_string()))]).to_json());
        }
        result
    }
    fn execute_request(path: &Path) -> Result<()> {
        if unsafe { geteuid() } != 0 {
            return Err(reject("administrator privileges required"));
        }
        if !path.is_absolute() || path.parent().and_then(|p| p.canonicalize().ok()).as_deref() != path.parent() {
            return Err(reject("invalid request directory"));
        }
        let mut f = OpenOptions::new().read(true).custom_flags(NOFOLLOW | 4 | CLOEXEC).open(path)?;
        let meta = f.metadata()?;
        let owner = fs::metadata("/dev/console")?.uid();
        if owner == 0
            || !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o777 != 0o600
            || meta.uid() != owner
            || meta.len() > 4096
        {
            return Err(reject("invalid request owner, mode, size or file type"));
        }
        let mut bytes = Vec::new();
        (&mut f).take(4097).read_to_end(&mut bytes)?;
        let req = PrivilegedOpRequest::from_json(&bytes)?;
        if path.file_name().and_then(|s| s.to_str()) != Some(&request_name(&req, &bytes)) {
            return Err(reject("request content differs from authorized file"));
        }
        let parent = path.parent().ok_or_else(|| reject("missing request directory"))?;
        if parent.file_name().and_then(|n| n.to_str()) != Some(&format!("makepad-op-{}", req.nonce)) {
            return Err(reject("unexpected request directory"));
        }
        let request_dir = checked_transfer(parent, owner)?;
        let claimed = request_dir.path.join(request_name(&req, &bytes));
        let m = fs::symlink_metadata(&claimed)?;
        if (m.dev(), m.ino()) != (meta.dev(), meta.ino()) {
            return Err(reject("request was replaced"));
        }
        fs::remove_file(claimed)?;
        let h = inspect_host(false)?;
        validate(&req, &h)?;
        crate::progress_stream::emit(22, "Authorized", "Verifying disk layout and transfer");
        let result = match req.op.as_str() {
            "CreateVolume" | "CreateVolumeGroup" => create(&req, &h)?,
            "DeleteMakepadVolume" | "DeleteLegacyVolumeGroup" => {
                let t = resolved(&h, &req.volume_name)?;
                let verb = if t.group_uuid.is_empty() { "deleteVolume" } else { "deleteVolumeGroup" };
                diskutil(&["apfs", verb, &req.target_uuid_or_group])?;
                req.target_uuid_or_group
            }
            "CreateDedicatedStubContainer" | crate::dedicated_update::OP | crate::dedicated_update::REFRESH_OP => {
                let source =
                    parent.parent().ok_or_else(|| reject("missing transfer parent"))?.join(transfer_name(&req));
                let dir = checked_transfer(&source, owner)?;
                match req.op.as_str() {
                    crate::dedicated_update::OP => crate::dedicated_update::execute_live(&req, &dir, owner)?,
                    crate::dedicated_update::REFRESH_OP => crate::dedicated_stub::live::refresh(&req, &dir, owner)?,
                    _ => crate::dedicated_stub::live::install(&req, &dir, owner)?,
                }
            }
            crate::dedicated_update::SYNC_ASSETS_OP => crate::dedicated_update::execute_sync_assets(&req, owner)?,
            "DeleteDedicatedStubContainerAndReclaim" => crate::dedicated_stub::live::uninstall(&req, owner)?,
            "RestoreMacOsStartupDisk" => {
                bless_stub_as_startup_disk(Path::new("/"), &console_admin(owner)?, false)?;
                let current = inspect_host(false)?;
                let sys = crate::dedicated_stub::unique(
                    container(&current)?
                        .volumes
                        .iter()
                        .filter(|v| v.roles == ["System"] && v.group == req.boot_group_uuid),
                    "missing booted System volume",
                )?;
                if current.boot_volume != h.boot_volume
                    || current.default_boot_device.as_deref().and_then(|s| s.strip_prefix("/dev/")) != Some(&sys.device)
                {
                    return Err(reject("macOS startup device verification failed"));
                }
                req.boot_group_uuid
            }
            "StageRootOwned" => {
                let t = resolved(&h, &req.volume_name)?;
                let dest = crate::staging::pinned_staging_dir(&t).map_err(crate::staging::PinError::installer)?;
                let source =
                    parent.parent().ok_or_else(|| reject("missing temporary directory"))?.join(transfer_name(&req));
                let dir = checked_transfer(&source, owner)?;
                copy_transfer(&dir, owner, Some((&dest, req.staging_digest.as_deref().unwrap())))?;
                t.system_uuid
            }
            op if crate::boot_select::StartupAction::from_op(op).is_some() => {
                crate::boot_select::execute_live(&req, &console_admin(owner)?)?
            }
            _ => return Err(reject("unsupported operation")),
        };
        if owner_frames(&req.op) > 1 {
            // Drain the unused rollback frame before returning success through
            // the duplex pipe. Even a frame larger than a socket buffer can finish.
            use std::{io::IsTerminal, os::fd::AsFd};
            let input = std::io::stdin().as_fd().try_clone_to_owned().map(File::from);
            if let Some(mut input) = input.ok().filter(|f| !f.is_terminal()) {
                let mut bytes = [0u8; 1024];
                loop {
                    let mut chunk = OwnerPassword::new(Some(&mut bytes));
                    let n = input.read(chunk.0.as_deref_mut().unwrap());
                    chunk.clear();
                    if !matches!(n, Ok(n) if n > 0) {
                        break;
                    }
                }
            }
        }
        println!("{}", makepad_strict_json::obj(vec![("result", makepad_strict_json::s(result))]).to_json());
        if crate::boot_select::StartupAction::from_op(&req.op).is_some_and(|a| a.restarts()) {
            crate::boot_select::restart()?;
        }
        Ok(())
    }
    /// The console user's short name: the Machine Owner `bless` authorizes.
    pub(crate) fn console_admin(owner: u32) -> Result<String> {
        let output = Command::new("/usr/bin/id").args(["-nu", &owner.to_string()]).output()?;
        if !output.status.success() {
            return Err(reject("cannot identify console owner"));
        }
        Ok(std::str::from_utf8(&output.stdout).map_err(|_| reject("invalid console owner"))?.trim().to_owned())
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn stage_transfer(_req: &PrivilegedOpRequest) -> Result<((), crate::staging::PinnedDir)> {
    Err(reject("live elevation requires macOS"))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn transfer_digest(_dir: &crate::staging::PinnedDir) -> Result<String> {
    Err(reject("live elevation requires macOS"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_toctou_fingerprint_mismatch_and_non_allowlisted_verbs() {
        let h = crate::sim::host().unwrap();
        let req = PrivilegedOpRequest::new(&h, "DeleteMakepadVolume", crate::DEFAULT_VOLUME, crate::sim::TARGET_GROUP)
            .unwrap();
        validate(&PrivilegedOpRequest::from_json(req.to_json().as_bytes()).unwrap(), &h).unwrap();
        for verb in
            ["eraseDisk", "eraseVolume", "resizeContainer", "partitionDisk", "deleteContainer", "apfs deleteVolume"]
        {
            let mut r = req.clone();
            r.op = verb.into();
            assert!(validate(&r, &h).is_err())
        }
        let mut dedicated =
            PrivilegedOpRequest::new(&h, "CreateDedicatedStubContainer", crate::DEFAULT_STUB_NAME, "").unwrap();
        dedicated.review_digest = Some("a".repeat(64));
        dedicated.staging_digest = Some("b".repeat(64));
        validate(&PrivilegedOpRequest::from_json(dedicated.to_json().as_bytes()).unwrap(), &h).unwrap();
        dedicated.op = "DeleteDedicatedStubContainerAndReclaim".into();
        dedicated.target_uuid_or_group = crate::sim::TARGET_GROUP.into();
        dedicated.staging_digest = None;
        validate(&PrivilegedOpRequest::from_json(dedicated.to_json().as_bytes()).unwrap(), &h).unwrap();
        let json = dedicated.to_json();
        for field in ["skip_marker", "rollback_witness", "blessed_attempted"] {
            let injected = format!(r#"{}, "{}":true}}"#, &json[..json.len() - 1], field);
            assert!(PrivilegedOpRequest::from_json(injected.as_bytes()).is_err());
        }
        dedicated.op = "RollbackDedicatedStub".into();
        assert!(validate(&dedicated, &h).is_err());
        let mut r = req.clone();
        r.container_fingerprint[2] ^= 1;
        assert!(validate(&r, &h).is_err());
        let mut r = req;
        r.target_uuid_or_group = h.boot_volume.group.clone();
        assert!(validate(&r, &h).is_err());
    }
}

/// Own the caller's borrow across every return path, including preflight rejection or cancellation.
pub(crate) struct OwnerPassword<'a>(Option<&'a mut [u8]>);
impl<'a> OwnerPassword<'a> {
    pub(crate) fn new(bytes: Option<&'a mut [u8]>) -> Self {
        Self(bytes)
    }
    #[cfg(target_os = "macos")]
    pub(crate) fn is_given(&self) -> bool {
        self.0.is_some()
    }
    pub(crate) fn clear(&mut self) {
        if let Some(bytes) = self.0.take() {
            for b in bytes {
                unsafe { std::ptr::write_volatile(b, 0) };
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
    }
}
impl Drop for OwnerPassword<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn bless_stub_as_startup_disk(mount: &Path, admin: &str, next_only: bool) -> Result<()> {
    use std::{
        fs::File,
        io::{IsTerminal, Read, Write},
        os::fd::AsFd,
        process::{Command, Stdio},
    };
    let mut cmd = Command::new("/usr/sbin/bless");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args(crate::boot_select::bless_args(mount, next_only, admin))
        .stdout(Stdio::null());
    let mut input = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut tag = [0];
    let status = if !input.is_terminal() && input.read(&mut tag)? == 1 {
        if tag == [1] {
            // The original one-shot RestoreMacOsStartupDisk protocol streams one line directly to bless.
            return if cmd.arg("--stdinpass").stdin(input).status()?.success() {
                Ok(())
            } else {
                Err(reject("Machine Owner blessing failed"))
            };
        }
        if tag != [2] {
            return Err(reject("invalid owner password pipe"));
        }
        let mut len = [0; 8];
        input.read_exact(&mut len)?;
        let mut remaining = u64::from_le_bytes(len);
        if remaining == 0 {
            return Err(reject("empty owner password"));
        }
        let mut child = cmd.arg("--stdinpass").stdin(Stdio::piped()).spawn()?;
        let sent = (|| -> Result<()> {
            let mut pipe = child.stdin.take().ok_or_else(|| reject("missing bless pipe"))?;
            let mut buffer = [0u8; 1024];
            while remaining != 0 {
                let size = remaining.min(buffer.len() as u64) as usize;
                let mut chunk = OwnerPassword::new(Some(&mut buffer[..size]));
                let bytes = chunk.0.as_deref_mut().unwrap();
                input.read_exact(bytes)?;
                pipe.write_all(bytes)?;
                chunk.clear();
                remaining -= size as u64;
            }
            pipe.write_all(b"\n")?;
            Ok(())
        })();
        let status = child.wait()?;
        sent?;
        status
    } else {
        let tty = File::options().read(true).write(true).open("/dev/tty")?;
        cmd.arg("--passpromt").stdin(tty.try_clone()?).stderr(tty).status()?
    };
    if !status.success() {
        return Err(reject("Machine Owner blessing failed"));
    }
    Ok(())
}
