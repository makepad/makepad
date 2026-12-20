//! Update an owned, already configured dedicated boot stub in place: its payloads, and after
//! a macOS update its firmware. The stub container and the Store partition are never resized,
//! deleted or created here.
use crate::{dedicated_stub::{refused, unique, uninstall_inventory}, *};

pub(crate) const OP: &str = "UpdateDedicatedStubStage1";
pub(crate) const REFRESH_OP: &str = "RefreshDedicatedStubFirmware";
pub(crate) const SYNC_ASSETS_OP: &str = "SyncHostCompanionAssets";
const MARKER: &str = "MakepadOS/.makepados-stub-container";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingBlessedStub {
    pub stub_name: String,
    pub container_ref: String,
    pub stub_vg_uuid: String,
    pub system_device: String,
    pub data_device: String,
    pub stub_bytes: u64,
    pub store_bytes: u64,
    /// The macOS version its system files came from, when its System volume is mounted.
    pub macos_version: Option<String>,
    /// The macOS build its firmware was copied from, as its ownership marker records it.
    pub macos_build: String,
    /// It is the default startup disk, so holding Power enters its own paired Recovery.
    pub is_startup_disk: bool,
}

impl ExistingBlessedStub {
    /// macOS changed since the stub's firmware was copied from it.
    pub fn firmware_stale(&self, host: &HostInfo) -> bool {
        self.macos_build != host.macos_build || self.macos_version.as_deref().is_some_and(|v| v != host.macos_version)
    }
}

#[derive(Clone, Debug)]
pub struct DedicatedStage1UpdateRequest {
    pub stub_name: String,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub store: Option<VerifiedPayload>,
    /// Also rebuild the stub's Preboot, Recovery and system files from the running macOS.
    pub refresh_firmware: bool,
}

/// The running macOS a stub's firmware is rebuilt from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareRefresh {
    pub source: StubFirmwareSource,
    pub macos_version: String,
    pub macos_build: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DedicatedStage1UpdatePlan {
    pub host_boot_group: String,
    pub container_fingerprint: [u8; 32],
    pub stub: StubContainerInfo,
    pub marker_record: String,
    pub stub_bytes: u64,
    pub store_bytes: u64,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub store: Option<VerifiedPayload>,
    pub refresh: Option<FirmwareRefresh>,
    /// `bless` makes the stub the startup disk, so the Recovery step runs in its paired Recovery.
    pub set_startup: bool,
    pub simulated: bool,
}

pub(crate) struct OwnedStub {
    inventory: UninstallStubPlan,
    record: String,
    stub_bytes: u64,
}

pub(crate) fn inspect_owned(
    h: &HostInfo, parts: &[PhysicalPartition],
    inspect: impl FnOnce(&mut ApfsContainer) -> Result<String>,
) -> Result<OwnedStub> {
    let boot = crate::stub::container(h)?;
    let at = parts.iter().position(|p| p.device == boot.store && p.content == "Apple_APFS")
        .ok_or_else(|| refused("missing boot store"))?;
    let part = parts.get(at + 1).filter(|p| p.content == "Apple_APFS" && p.size <= MAX_STUB_CONTAINER_BYTES)
        .ok_or_else(|| refused("no adjacent dedicated stub partition"))?;
    let c = unique(h.containers.iter().filter(|c| c.store == part.device), "ambiguous or missing stub container")?;
    let mut current = c.clone();
    let record = inspect(&mut current)?;
    let inventory = uninstall_inventory(h, &current, parts, &record)?;
    Ok(OwnedStub { inventory, record, stub_bytes: part.size })
}

impl OwnedStub {
    pub(crate) fn info(&self) -> ExistingBlessedStub {
        let s = &self.inventory.stub;
        ExistingBlessedStub {
            stub_name: s.system_name.clone(), container_ref: s.container_ref.clone(), stub_vg_uuid: s.stub_vg_uuid.clone(),
            system_device: s.system_device.clone(), data_device: s.data_device.clone(), stub_bytes: self.stub_bytes,
            store_bytes: self.inventory.store.as_ref().map_or(0, |p| p.partition.size),
            macos_version: None,
            macos_build: makepad_strict_json::parse(self.record.as_bytes()).ok()
                .and_then(|m| m.get("created_macos_build").and_then(|v| v.as_str()).map(str::to_owned)).unwrap_or_default(),
            is_startup_disk: s.is_default_boot,
        }
    }
    pub(crate) fn plan(self, h: &HostInfo, req: &DedicatedStage1UpdateRequest) -> Result<DedicatedStage1UpdatePlan> {
        let s = &self.inventory.stub;
        if !h.supported_apple_silicon || s.system_name != req.stub_name || s.stub_vg_uuid.eq_ignore_ascii_case(&h.boot_volume.group)
            || req.raw.kind != PayloadKind::Stage1Raw || req.macho.as_ref().is_some_and(|p| p.kind != PayloadKind::Stage1Macho)
            || req.kernel.as_ref().is_some_and(|p| p.kind != PayloadKind::KernelImage16k)
            || req.store.as_ref().is_some_and(|p| p.kind != PayloadKind::StoreImage || self.inventory.store.is_none()) {
            return Err(refused("reviewed target or payload kind differs"));
        }
        let refresh = match req.refresh_firmware {
            true => Some(FirmwareRefresh { source: local_firmware_source(h)?, macos_version: h.macos_version.clone(), macos_build: h.macos_build.clone() }),
            false => None,
        };
        Ok(DedicatedStage1UpdatePlan {
            set_startup: refresh.is_some() || !s.is_default_boot, refresh,
            host_boot_group: h.boot_volume.group.clone(), container_fingerprint: self.inventory.container_fingerprint,
            stub: self.inventory.stub, marker_record: self.record, stub_bytes: self.stub_bytes,
            store_bytes: self.inventory.store.map_or(0, |p| p.partition.size), raw: req.raw.clone(),
            macho: req.macho.clone(), kernel: req.kernel.clone(), store: req.store.clone(), simulated: h.simulated,
        })
    }
}

impl DedicatedStage1UpdatePlan {
    pub(crate) fn request(&self) -> DedicatedStage1UpdateRequest {
        DedicatedStage1UpdateRequest { stub_name: self.stub.system_name.clone(), raw: self.raw.clone(),
            macho: self.macho.clone(), kernel: self.kernel.clone(), store: self.store.clone(), refresh_firmware: self.refresh.is_some() }
    }

    /// `bless` runs, and it takes the Machine Owner's password.
    pub fn needs_owner_password(&self) -> bool {
        self.set_startup
    }

    /// Whether `other` names the same stub, marker and sizes, whatever starts by default.
    #[cfg(target_os = "macos")]
    pub(crate) fn same_target(&self, other: &Self) -> bool {
        let stub = |p: &Self| StubContainerInfo { is_default_boot: false, ..p.stub.clone() };
        (&self.host_boot_group, self.container_fingerprint, stub(self), &self.marker_record, self.stub_bytes, self.store_bytes)
            == (&other.host_boot_group, other.container_fingerprint, stub(other), &other.marker_record, other.stub_bytes, other.store_bytes)
    }

    /// The plan the file-generation and volume-population routines read. It carries no
    /// allocation: nothing built from it resizes or creates a partition.
    pub(crate) fn stub_plan(&self, admin_user: &str) -> DedicatedStubPlan {
        let firmware_source = self.refresh.as_ref().map_or_else(
            || StubFirmwareSource::LocalHost { host_vg_uuid: self.host_boot_group.clone(),
                host_recovery_dev: String::new(), active_nsih: String::new() },
            |r| r.source.clone());
        DedicatedStubPlan {
            stub_name: self.stub.system_name.clone(), stub_size_bytes: self.stub_bytes, store_bytes: self.store_bytes,
            boot_store: String::new(), new_boot_store_bytes: 0, container_fingerprint: self.container_fingerprint,
            firmware_source, admin_user: admin_user.into(), raw: self.raw.clone(), macho: self.macho.clone(),
            kernel: self.kernel.clone(), store: self.store.clone(), simulated: self.simulated,
        }
    }
    pub(crate) fn files(&self, h: &HostInfo, cancel: &CancelFlag) -> Result<staging::DedicatedStubFiles> {
        let mut files = staging::prepare_dedicated_files(&self.stub_plan(""), h, &self.stub, &self.marker_record, cancel)?;
        files.root.remove(MARKER);
        Ok(files)
    }
}

pub(crate) fn validate_op(req: &PrivilegedOpRequest, h: &HostInfo) -> Result<()> {
    if req.review_digest.is_none() || req.staging_digest.is_none() || !apfs::valid_uuid(&req.target_uuid_or_group)
        || req.target_uuid_or_group.eq_ignore_ascii_case(&h.boot_volume.group) {
        return Err(refused("update needs a reviewed, non-boot volume group and both digests"));
    }
    Ok(())
}

pub(crate) fn validate_sync_op(req: &PrivilegedOpRequest, h: &HostInfo) -> Result<()> {
    if req.review_digest.is_none()
        || req.staging_digest.is_some()
        || !apfs::valid_uuid(&req.target_uuid_or_group)
        || req.target_uuid_or_group.eq_ignore_ascii_case(&h.boot_volume.group)
    {
        return Err(refused("companion sync needs a reviewed, non-boot volume group and review digest"));
    }
    Ok(())
}

pub fn inspect_blessed_dedicated_stub(host: &HostInfo) -> Option<ExistingBlessedStub> {
    if host.simulated { return None; }
    #[cfg(target_os = "macos")]
    return darwin::owned(host).ok().map(|s| {
        let mut stub = s.info();
        stub.macos_version = stub_macos_version(host, &stub);
        stub
    });
    #[cfg(not(target_os = "macos"))]
    None
}

/// The macOS version the stub's system files came from, read from its System volume when
/// that is mounted. A stub older than the running macOS was set up before the last update.
pub fn stub_macos_version(host: &HostInfo, stub: &ExistingBlessedStub) -> Option<String> {
    let volume = host.containers.iter().flat_map(|c| &c.volumes).find(|v| v.device == stub.system_device)?;
    if volume.mount_point.is_empty() {
        return None;
    }
    let plist = std::path::Path::new(&volume.mount_point).join("System/Library/CoreServices/SystemVersion.plist");
    parse_plist(&std::fs::read_to_string(plist).ok()?).ok()?.str("ProductVersion").map(str::to_owned)
}

pub fn plan_dedicated_stage1_update(host: &HostInfo, req: &DedicatedStage1UpdateRequest) -> Result<DedicatedStage1UpdatePlan> {
    if host.simulated { return Err(refused("review the update on the simulated disk that owns the stub")); }
    #[cfg(target_os = "macos")]
    return darwin::owned(host)?.plan(host, req);
    #[cfg(not(target_os = "macos"))]
    { let _ = req; Err(refused("live Stage-1 update requires macOS")) }
}

/// Applies the reviewed update after one authorization. `admin_password_pipe` is the Machine
/// Owner's password, needed (and wiped) when the plan runs `bless`.
pub fn execute_dedicated_stage1_update(
    plan: &DedicatedStage1UpdatePlan, admin_password_pipe: Option<&mut [u8]>, cancel: &CancelFlag,
    on_progress: impl FnMut(ProgressEvent),
) -> Result<ActivationSummary> {
    let password = crate::elevated::OwnerPassword::new(admin_password_pipe);
    cancel.check()?;
    if plan.simulated { return Err(refused("apply the update to the simulated disk that owns the stub")); }
    #[cfg(target_os = "macos")]
    return darwin::invoke(plan, password, cancel, on_progress);
    #[cfg(not(target_os = "macos"))]
    { let _ = on_progress; drop(password); Err(refused("live Stage-1 update requires macOS")) }
}

/// Copies this Mac's Broadcom Bluetooth firmware, macOS Bluetooth pairings (`/etc/bt/paired.bin`
/// + `bd_addr`), and DeskLink fleet identity (`/etc/fleet/*` + `/etc/hostname`) onto an existing
/// owned MakepadOS stub's Data volume. On dedicated installs, also merge and verify the
/// pairings in the runtime Store without replacing its other files or Stage-1 payloads.
pub fn sync_stub_host_assets(host: &HostInfo, stub: &ExistingBlessedStub) -> Result<String> {
    if host.simulated {
        return Ok("Simulation: Staged Broadcom BT firmware, macOS Bluetooth pairings, and DeskLink fleet identity".into());
    }
    #[cfg(target_os = "macos")]
    return darwin::invoke_sync_assets(host, stub);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stub;
        Err(refused("live Bluetooth & fleet sync requires macOS"))
    }
}

#[cfg(target_os = "macos")]
pub(crate) use darwin::{authorized, execute_live, execute_sync_assets, recheck};

#[cfg(any(test, target_os = "macos"))]
// Frame each field so identities, optional payloads and the exact marker are bound to review.
pub(crate) fn review(p: &DedicatedStage1UpdatePlan) -> String {
    let mut hash = makepad_os_core::ota::Sha256::new();
    let s = &p.stub;
    for value in [&p.host_boot_group, &s.container_ref, &s.physical_store, &s.system_device, &s.system_uuid,
        &s.system_name, &s.data_device, &s.stub_vg_uuid, &s.preboot_device, &s.recovery_device, &p.marker_record] {
        hash.update(&(value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    hash.update(&p.container_fingerprint);
    for size in [p.stub_bytes, p.store_bytes, s.ceiling_bytes] { hash.update(&size.to_le_bytes()); }
    for file in [Some(&p.raw), p.macho.as_ref(), p.kernel.as_ref(), p.store.as_ref()] {
        hash.update(&[u8::from(file.is_some())]);
        if let Some(f) = file { hash.update(&f.sha256); hash.update(&(f.len as u64).to_le_bytes()); }
    }
    hash.update(&[u8::from(p.set_startup), u8::from(p.refresh.is_some())]);
    if let Some(r) = &p.refresh {
        let source = match &r.source {
            StubFirmwareSource::LocalHost { host_vg_uuid, host_recovery_dev, active_nsih } => [host_vg_uuid, host_recovery_dev, active_nsih],
            StubFirmwareSource::IpswRange { url, board_config } => [url, board_config, board_config],
        };
        for value in source.into_iter().chain([&r.macos_version, &r.macos_build]) {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
    }
    hex(&hash.finalize())
}

#[cfg(target_os = "macos")]
mod darwin {
    use super::*;
    use crate::{dedicated_stub::live::{mutate, pin, refresh_volumes, transaction_lock, TempMount}, host::disk_info, staging::PinnedDir};
    use makepad_os_core::ota::Sha256;
    use std::{fs, os::unix::fs::{DirBuilderExt, MetadataExt}, path::{Path, PathBuf}};

    pub(super) fn owned(h: &HostInfo) -> Result<OwnedStub> {
        inspect_owned(h, &inspect_dedicated_layout(h)?, |c| {
            refresh_volumes(c)?;
            let s = dedicated_stub::stub_info(c, &h.boot_volume)?;
            let record = staging::read_stub_marker(&s)?;
            if !dedicated_stub::custom_boot_policy(&s.stub_vg_uuid)? { return Err(refused("no custom boot image hash for this stub")); }
            Ok(record)
        })
    }

    /// The reviewed stub is still the owned one, whatever the startup disk is by now.
    pub(crate) fn recheck(reviewed: &DedicatedStage1UpdatePlan) -> Result<()> {
        let h = inspect_host(false)?;
        if !owned(&h)?.plan(&h, &reviewed.request())?.same_target(reviewed) { return Err(refused("reviewed stub changed")); }
        Ok(())
    }

    pub(super) fn invoke(
        plan: &DedicatedStage1UpdatePlan, password: elevated::OwnerPassword<'_>, cancel: &CancelFlag,
        mut progress: impl FnMut(ProgressEvent),
    ) -> Result<ActivationSummary> {
        let h = inspect_host(false)?;
        if &owned(&h)?.plan(&h, &plan.request())? != plan { return Err(refused("reviewed update changed")); }
        if plan.needs_owner_password() && !password.is_given() {
            return Err(refused("enter the Mac password: bless needs it for the startup disk"));
        }
        let op = if plan.refresh.is_some() { REFRESH_OP } else { OP };
        let mut req = PrivilegedOpRequest::new(&h, op, &plan.stub.system_name, &plan.stub.stub_vg_uuid)?;
        let (_cleanup, transfer) = elevated::stage_transfer(&req)?;
        for (name, p, kind) in [(STAGE1_BIN, Some(&plan.raw), PayloadKind::Stage1Raw),
            (STAGE1_MACHO, plan.macho.as_ref(), PayloadKind::Stage1Macho), (KERNEL_IMAGE, plan.kernel.as_ref(), PayloadKind::KernelImage16k)] {
            cancel.check()?;
            if let Some(p) = p { staging::atomic_write(&transfer.path.join(name), &staging::checked_bytes(p, kind, false)?, false)?; }
        }
        crate::store_image::stage(&transfer.path, plan.store.as_ref())?;
        req.review_digest = Some(review(plan));
        req.staging_digest = Some(elevated::phase1_transfer_digest(&transfer.path, None, fs::metadata(&transfer.path)?.uid())?);
        let event = |percent, detail: &str| ProgressEvent { percent, phase: "Updating MakepadOS".into(), detail: detail.into(), simulated: false };
        progress(event(20, "Payloads verified for authorization"));
        let _hold = cancel.hold_transfer(&transfer.path)?;
        let result = elevated::invoke_owner_progress(&req, password, &mut progress).map_err(|e| if cancel.is_cancelled() { refused(&format!("Update cancellation: {e}")) } else { e })?;
        // A firmware refresh answers with the rebuilt volume group; a payload update keeps its own.
        let (system, group) = match &plan.refresh {
            Some(_) => result.split_once('/').filter(|(s, g)| apfs::valid_uuid(s) && apfs::valid_uuid(g))
                .ok_or_else(|| refused("invalid firmware update result"))?,
            None if result == plan.stub.stub_vg_uuid => (plan.stub.system_uuid.as_str(), result.as_str()),
            None => return Err(refused("unexpected update result")),
        };
        progress(event(100, if plan.refresh.is_some() { "Firmware, payloads and startup disk verified" } else { "System and Data refreshed" }));
        Ok(staging::dedicated_metadata(&plan.stub_plan(""), &plan.host_boot_group, system, group, "").summary)
    }

    /// Root side: snapshot the transfer, then accept only the request the caller reviewed.
    pub(crate) fn authorized(
        req: &PrivilegedOpRequest, transfer: &PinnedDir, snapshot: &Path, owner: u32,
    ) -> Result<(HostInfo, DedicatedStage1UpdatePlan)> {
        let digest = elevated::phase1_transfer_digest(&transfer.path, Some(snapshot), owner)?;
        if req.staging_digest.as_deref() != Some(&digest) { return Err(refused("update transfer changed")); }
        let optional = |name, kind| match verify_payload_file(&snapshot.join(name), kind) {
            Ok(p) => Ok(Some(p)),
            Err(_) if !snapshot.join(name).try_exists()? => Ok(None),
            Err(e) => Err(e),
        };
        let request = DedicatedStage1UpdateRequest { stub_name: req.volume_name.clone(),
            raw: verify_payload_file(&snapshot.join(STAGE1_BIN), PayloadKind::Stage1Raw)?,
            macho: optional(STAGE1_MACHO, PayloadKind::Stage1Macho)?, kernel: optional(KERNEL_IMAGE, PayloadKind::KernelImage16k)?,
            store: crate::store_image::snapshot(snapshot)?,
            refresh_firmware: req.op == REFRESH_OP };
        let h = inspect_host(false)?;
        elevated::validate(req, &h)?;
        let plan = owned(&h)?.plan(&h, &request)?;
        if req.target_uuid_or_group != plan.stub.stub_vg_uuid || req.review_digest.as_deref() != Some(&review(&plan)) {
            return Err(refused("reviewed target, marker or payload changed"));
        }
        Ok((h, plan))
    }

    struct Snapshot(PathBuf);
    impl Drop for Snapshot {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    struct Replacement {
        dest: PathBuf,
        staged: staging::TempFile,
        original: Option<PathBuf>,
        executable: bool,
    }

    struct VolumeWork {
        dir: PinnedDir,
        name: PathBuf,
        keep_originals: bool,
    }

    impl VolumeWork {
        fn new(root: &PinnedDir, nonce: &str, owner: u32) -> Result<Self> {
            let name = root.path.join(format!(".makepad-update-{nonce}"));
            fs::DirBuilder::new().mode(0o700).create(&name)?;
            let dir = PinnedDir::open(&name, fs::metadata(&root.path)?.dev()).map_err(staging::PinError::installer)?;
            let m = fs::metadata(&dir.path)?;
            if m.uid() != owner || m.mode() & 0o777 != 0o700 {
                return Err(refused("cannot pin private staging on the target volume"));
            }
            Ok(Self { dir, name, keep_originals: false })
        }
    }

    impl Drop for VolumeWork {
        fn drop(&mut self) {
            if self.keep_originals { return; }
            // Unlink only files inside the private, pinned directory, even if its public name moved.
            if let Ok(entries) = fs::read_dir(&self.dir.path) {
                for entry in entries.flatten() { let _ = fs::remove_file(entry.path()); }
            }
            if let (Ok(pinned), Ok(named)) = (fs::metadata(&self.dir.path), fs::symlink_metadata(&self.name)) {
                if (pinned.dev(), pinned.ino()) == (named.dev(), named.ino()) { let _ = fs::remove_dir(&self.name); }
            }
        }
    }

    struct VolumeUpdate {
        // Keep directory inodes pinned through publication and rollback.
        _payload: PinnedDir,
        replacements: Vec<Replacement>,
        work: VolumeWork,
    }

    fn prepare_volume(
        root: &PinnedDir, files: &std::collections::BTreeMap<String, Vec<u8>>, marker: &str, nonce: &str, owner: u32,
    ) -> Result<VolumeUpdate> {
        use std::io::{Read, Write};
        let payload = PinnedDir::open(&root.path.join("MakepadOS"), fs::metadata(&root.path)?.dev())
            .map_err(staging::PinError::installer)?;
        let existing = crate::staging::FirmwareDir::open(&payload.path)?;
        let mut marker_file = existing.file(".makepados-stub-container")?;
        let m = marker_file.metadata()?;
        let mut previous = String::new();
        marker_file.read_to_string(&mut previous)?;
        if previous != marker || m.uid() != owner || m.mode() & 0o022 != 0 { return Err(refused("untrusted stub marker")); }
        let work = VolumeWork::new(root, nonce, owner)?;
        let mut replacements = Vec::new();
        for (name, data) in files {
            let (dir, leaf) = match name.as_str() {
                "go.sh" => (root, "go.sh"),
                path => {
                    let allowed = [STAGE1_BIN, STAGE1_MACHO, KERNEL_IMAGE, "step2.sh", "README-1TR.txt", "makepad-install-manifest.txt"];
                    let leaf = path.strip_prefix("MakepadOS/").filter(|leaf| allowed.contains(leaf))
                        .ok_or_else(|| refused("unexpected update filename"))?;
                    (&payload, leaf)
                }
            };
            let dest = dir.path.join(leaf);
            let original = match fs::symlink_metadata(&dest) {
                Ok(m) if m.is_file() => {
                    let save = work.dir.path.join(leaf);
                    fs::hard_link(&dest, &save)?;
                    let linked = fs::symlink_metadata(&save)?;
                    if (linked.dev(), linked.ino()) != (m.dev(), m.ino()) {
                        return Err(refused("update destination changed while saving original"));
                    }
                    Some(save)
                }
                Ok(_) => return Err(refused("update destination is not a regular file")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            let mut staged = staging::TempFile::sibling(&work.dir.path.join(leaf))?;
            staged.file.write_all(data)?;
            replacements.push(Replacement { dest, staged, original, executable: leaf.ends_with(".sh") });
        }
        Ok(VolumeUpdate { _payload: payload, replacements, work })
    }

    fn publish_pair(mut data: VolumeUpdate, mut system: VolumeUpdate) -> Result<()> {
        let mut published = Vec::new();
        for item in data.replacements.drain(..).chain(system.replacements.drain(..)) {
            if let Err(e) = item.staged.publish(&item.dest, item.executable) {
                let mut restore_error = None;
                for (dest, original) in published.into_iter().rev() {
                    let restored = match original { Some(saved) => fs::rename(saved, dest), None => fs::remove_file(dest) };
                    if let Err(err) = restored { restore_error = Some(err); }
                }
                if let Some(err) = restore_error {
                    // Preserve same-volume originals for recovery when the filesystem refused rollback.
                    let saved = format!("{} and {}", data.work.dir.path.display(), system.work.dir.path.display());
                    data.work.keep_originals = true;
                    system.work.keep_originals = true;
                    return Err(refused(&format!("update failed ({e}), rollback failed ({err}), originals in {saved}")));
                }
                return Err(e);
            }
            published.push((item.dest, item.original));
        }
        Ok(())
    }

    pub(crate) fn execute_live(req: &PrivilegedOpRequest, transfer: &PinnedDir, owner: u32) -> Result<String> {
        let _lock = transaction_lock()?;
        let cancel = CancelFlag::watch_transfer(&transfer.path)?;
        let path = Path::new("/private/tmp").join(format!("makepados-update-{}", req.nonce));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let snapshot = Snapshot(path);
        let (h, plan) = authorized(req, transfer, &snapshot.0, owner)?;
        let stub = &plan.stub;
        if plan.refresh.is_some() { return Err(refused("a firmware refresh is not a payload update")); }
        let files = plan.files(&h, &cancel)?;
        for dev in [&stub.system_device, &stub.data_device] {
            let info = parse_plist(&dedicated_stub::diskutil_read(&["info", "-plist", dev])?)?;
            if info.get("GlobalPermissionsEnabled") != Some(&Plist::Bool(true)) { return Err(refused("stub mount ignores ownership")); }
        }
        cancel.check()?;
        let data = pin(&stub.data_mount, &stub.data_device)?;
        let update = |system: &PinnedDir| -> Result<()> {
            let data = prepare_volume(&data, &files.root, &plan.marker_record, &req.nonce, 0)?;
            let system = prepare_volume(system, &files.root, &plan.marker_record, &req.nonce, 0)?;
            cancel.check()?;
            publish_pair(data, system)
        };
        let sys = disk_info(&stub.system_device)?;
        if sys.uuid != stub.system_uuid || Path::new(&sys.mount_point) != stub.system_mount {
            return Err(refused("System mount changed"));
        }
        if plan.set_startup {
            // First: a refused password leaves every file as it was.
            cancel.check()?;
            crate::progress_stream::emit(40, "Setting MakepadOS as startup disk", "Running bless --setBoot for Machine Owner policy");
            elevated::bless_stub_as_startup_disk(&stub.system_mount, &elevated::console_admin(owner)?, false)?;
            dedicated_stub::live::verify_bless(stub)?;
            crate::progress_stream::emit(70, "Updating MakepadOS", "Publishing System and Data payloads");
        }
        if let Some(image) = &plan.store {
            let current = owned(&inspect_host(false)?)?;
            if current.record != plan.marker_record || current.inventory.stub.stub_vg_uuid != stub.stub_vg_uuid {
                return Err(refused("reviewed Store ownership changed"));
            }
            crate::dedicated_stub::live::stage_system_store(&current.inventory, &h, image,
                plan.kernel.as_ref(), &req.nonce, owner, &cancel)?;
        }
        if sys.read_only {
            mutate(&["unmount", &stub.system_device])?;
            let result = (|| {
                let mut temp = TempMount::new(&stub.system_device, &stub.system_uuid,
                    Path::new("/private/tmp").join(format!("makepados-upd-{}", req.nonce)))?;
                let result = update(&temp.mount(false)?);
                temp.release()?;
                result
            })();
            let remount = mutate(&["mount", &stub.system_device]);
            match (result, remount) {
                (Err(update), Err(mount)) => return Err(refused(&format!("update failed ({update}), System remount failed ({mount})"))),
                (Err(e), _) | (_, Err(e)) => return Err(e),
                (Ok(()), Ok(())) => {}
            }
        } else {
            update(&pin(&stub.system_mount, &stub.system_device)?)?;
        }
        if staging::read_stub_marker(stub)? != plan.marker_record { return Err(refused("ownership marker changed")); }
        if plan.store.is_none() {
            crate::dedicated_stub::live::stage_stub_companion_assets(stub, &h, owner);
        }
        Ok(stub.stub_vg_uuid.clone())
    }

    fn sync_review_digest(h: &HostInfo, owned: &OwnedStub) -> String {
        let mut hash = Sha256::new();
        let s = &owned.inventory.stub;
        for value in [
            &h.boot_volume.group,
            &s.container_ref,
            &s.physical_store,
            &s.system_device,
            &s.system_uuid,
            &s.system_name,
            &s.data_device,
            &s.stub_vg_uuid,
            &owned.record,
        ] {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        if let Some(store) = &owned.inventory.store {
            let p = &store.partition;
            for value in [&p.device, &p.uuid] {
                hash.update(&(value.len() as u64).to_le_bytes());
                hash.update(value.as_bytes());
            }
            hash.update(&p.size.to_le_bytes());
        }
        hash.update(&owned.inventory.container_fingerprint);
        hex(&hash.finalize())
    }

    pub(super) fn invoke_sync_assets(host: &HostInfo, stub: &ExistingBlessedStub) -> Result<String> {
        let h = inspect_host(false)?;
        let current = owned(&h)?;
        let s = &current.inventory.stub;
        if s.stub_vg_uuid != stub.stub_vg_uuid
            || s.system_device != stub.system_device
            || s.data_device != stub.data_device
            || s.container_ref != stub.container_ref
            || h.container_fingerprint != host.container_fingerprint
        {
            return Err(refused("reviewed dedicated stub changed"));
        }
        let mut req = PrivilegedOpRequest::new(&h, SYNC_ASSETS_OP, &s.system_name, &s.stub_vg_uuid)?;
        req.review_digest = Some(sync_review_digest(&h, &current));
        elevated::invoke(&req)
    }

    pub(crate) fn execute_sync_assets(req: &PrivilegedOpRequest, owner: u32) -> Result<String> {
        let _lock = transaction_lock()?;
        let h = inspect_host(false)?;
        elevated::validate(req, &h)?;
        let current = owned(&h)?;
        let stub = &current.inventory.stub;
        if req.target_uuid_or_group != stub.stub_vg_uuid
            || req.volume_name != stub.system_name
            || req.review_digest.as_deref() != Some(&sync_review_digest(&h, &current))
        {
            return Err(refused("reviewed dedicated stub changed"));
        }
        let info = parse_plist(&dedicated_stub::diskutil_read(&["info", "-plist", &stub.data_device])?)?;
        if info.get("GlobalPermissionsEnabled") != Some(&Plist::Bool(true)) {
            return Err(refused("stub mount ignores ownership"));
        }
        if staging::read_stub_marker(stub)? != current.record {
            return Err(refused("ownership marker changed"));
        }
        crate::dedicated_stub::live::sync_stub_companion_assets(&current.inventory, &h, owner)
    }

    #[test]
    fn system_publish_failure_restores_data_and_removes_new_payloads() {
        use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};
        let tmp = crate::TestDir::new();
        let make_volume = |name| {
            let path = tmp.0.join(name);
            fs::create_dir_all(path.join("MakepadOS")).unwrap();
            fs::write(path.join(MARKER), "owned").unwrap();
            fs::set_permissions(path.join(MARKER), fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(path.join("go.sh"), b"original").unwrap();
            let m = fs::metadata(&path).unwrap();
            (PinnedDir::open(&path, m.dev()).map_err(staging::PinError::installer).unwrap(), m.uid())
        };
        let (data, owner) = make_volume("Data");
        let (system, _) = make_volume("System");
        let files = BTreeMap::from([
            (format!("MakepadOS/{STAGE1_BIN}"), b"new image".to_vec()),
            ("go.sh".into(), b"new script".to_vec()),
        ]);
        let staged_data = prepare_volume(&data, &files, "owned", "test", owner).unwrap();
        let staged_system = prepare_volume(&system, &files, "owned", "test", owner).unwrap();
        let image = format!("MakepadOS/{STAGE1_BIN}");
        fs::create_dir(system.path.join(&image)).unwrap();
        assert!(publish_pair(staged_data, staged_system).is_err());
        assert!(!data.path.join(image).exists());
        for volume in [data, system] {
            assert_eq!(fs::read(volume.path.join("go.sh")).unwrap(), b"original");
            assert_eq!(fs::read(volume.path.join(MARKER)).unwrap(), b"owned");
            assert!(!volume.path.join(".makepad-update-test").exists());
        }
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn stub_macos_version_reads_the_mounted_system_volume_only() {
        let mut host = sim::host().unwrap();
        let system = host.containers[0].volumes.iter().position(|v| v.name == DEFAULT_VOLUME).unwrap();
        let stub = ExistingBlessedStub {
            stub_name: DEFAULT_VOLUME.into(), container_ref: "disk3".into(), stub_vg_uuid: String::new(),
            system_device: host.containers[0].volumes[system].device.clone(), data_device: String::new(), stub_bytes: 0, store_bytes: 0,
            macos_version: None, macos_build: host.macos_build.clone(), is_startup_disk: false,
        };
        assert_eq!(stub_macos_version(&host, &stub), None, "the simulated mount point has no files");
        let root = std::env::temp_dir().join(format!("makepados-stub-version-{}", std::process::id()));
        let core = root.join("System/Library/CoreServices");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::write(core.join("SystemVersion.plist"), "<plist version=\"1.0\"><dict><key>ProductVersion</key><string>26.1</string></dict></plist>").unwrap();
        host.containers[0].volumes[system].mount_point = root.to_string_lossy().into_owned();
        assert_eq!(stub_macos_version(&host, &stub).as_deref(), Some("26.1"));
        host.containers[0].volumes[system].mount_point.clear();
        assert_eq!(stub_macos_version(&host, &stub), None, "an unmounted stub reports nothing");
        assert!(!stub.firmware_stale(&host), "the marker's build is the running macOS");
        let from_plist = ExistingBlessedStub { macos_version: Some("26.0".into()), ..stub.clone() };
        assert!(from_plist.firmware_stale(&host), "an older SystemVersion.plist is stale");
        host.macos_build = "25C56".into();
        assert!(stub.firmware_stale(&host), "an unmounted stub is still stale by its marker's build");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
