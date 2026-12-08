//! Refresh payloads on an owned, already configured dedicated boot stub.
use crate::{dedicated_stub::{refused, unique, uninstall_inventory}, *};

pub(crate) const OP: &str = "UpdateDedicatedStubStage1";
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
}

#[derive(Clone, Debug)]
pub struct DedicatedStage1UpdateRequest {
    pub stub_name: String,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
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
        }
    }
    pub(crate) fn plan(self, h: &HostInfo, req: &DedicatedStage1UpdateRequest) -> Result<DedicatedStage1UpdatePlan> {
        let s = &self.inventory.stub;
        if !h.supported_apple_silicon || s.system_name != req.stub_name || s.stub_vg_uuid.eq_ignore_ascii_case(&h.boot_volume.group)
            || req.raw.kind != PayloadKind::Stage1Raw || req.macho.as_ref().is_some_and(|p| p.kind != PayloadKind::Stage1Macho)
            || req.kernel.as_ref().is_some_and(|p| p.kind != PayloadKind::KernelImage16k) {
            return Err(refused("reviewed target or payload kind differs"));
        }
        Ok(DedicatedStage1UpdatePlan {
            host_boot_group: h.boot_volume.group.clone(), container_fingerprint: self.inventory.container_fingerprint,
            stub: self.inventory.stub, marker_record: self.record, stub_bytes: self.stub_bytes,
            store_bytes: self.inventory.store.map_or(0, |p| p.partition.size), raw: req.raw.clone(),
            macho: req.macho.clone(), kernel: req.kernel.clone(), simulated: h.simulated,
        })
    }
}

impl DedicatedStage1UpdatePlan {
    pub(crate) fn request(&self) -> DedicatedStage1UpdateRequest {
        DedicatedStage1UpdateRequest { stub_name: self.stub.system_name.clone(), raw: self.raw.clone(),
            macho: self.macho.clone(), kernel: self.kernel.clone() }
    }

    // Only the file-generation routines consume this projection. No Phase 1 operation runs.
    fn payload_plan(&self) -> DedicatedStubPlan {
        DedicatedStubPlan {
            stub_name: self.stub.system_name.clone(), stub_size_bytes: self.stub_bytes, store_bytes: self.store_bytes,
            boot_store: String::new(), new_boot_store_bytes: 0, container_fingerprint: self.container_fingerprint,
            firmware_source: StubFirmwareSource::LocalHost { host_vg_uuid: self.host_boot_group.clone(),
                host_recovery_dev: String::new(), active_nsih: String::new() },
            admin_user: String::new(), raw: self.raw.clone(), macho: self.macho.clone(),
            kernel: self.kernel.clone(), simulated: self.simulated,
        }
    }
    pub(crate) fn files(&self, h: &HostInfo, cancel: &CancelFlag) -> Result<staging::DedicatedStubFiles> {
        let mut files = staging::prepare_dedicated_files(&self.payload_plan(), h, &self.stub, &self.marker_record, cancel)?;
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

pub fn inspect_blessed_dedicated_stub(host: &HostInfo) -> Option<ExistingBlessedStub> {
    if host.simulated { return None; }
    #[cfg(target_os = "macos")]
    return darwin::owned(host).ok().map(|s| s.info());
    #[cfg(not(target_os = "macos"))]
    None
}

pub fn plan_dedicated_stage1_update(host: &HostInfo, req: &DedicatedStage1UpdateRequest) -> Result<DedicatedStage1UpdatePlan> {
    if host.simulated { return Err(refused("review the update on the simulated disk that owns the stub")); }
    #[cfg(target_os = "macos")]
    return darwin::owned(host)?.plan(host, req);
    #[cfg(not(target_os = "macos"))]
    { let _ = req; Err(refused("live Stage-1 update requires macOS")) }
}

pub fn execute_dedicated_stage1_update(
    plan: &DedicatedStage1UpdatePlan, cancel: &CancelFlag, on_progress: impl FnMut(ProgressEvent),
) -> Result<ActivationSummary> {
    cancel.check()?;
    if plan.simulated { return Err(refused("apply the update to the simulated disk that owns the stub")); }
    #[cfg(target_os = "macos")]
    return darwin::invoke(plan, cancel, on_progress);
    #[cfg(not(target_os = "macos"))]
    { let _ = on_progress; Err(refused("live Stage-1 update requires macOS")) }
}

#[cfg(target_os = "macos")]
pub(crate) use darwin::execute_live;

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
            let policy = Path::new("/System/Volumes/iSCPreboot").join(&s.stub_vg_uuid).join("LocalPolicy");
            let mut blessed = false;
            for entry in fs::read_dir(policy)? {
                let entry = entry?;
                if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|x| x == "img4")
                    && fs::read(entry.path())?.windows(4).any(|w| w == b"coih") { blessed = true; break; }
            }
            if !blessed { return Err(refused("no custom boot image hash for this stub")); }
            Ok(record)
        })
    }

    // Frame each field so identities, optional payloads and the exact marker are bound to review.
    fn review(p: &DedicatedStage1UpdatePlan) -> String {
        let mut hash = Sha256::new();
        let s = &p.stub;
        for value in [&p.host_boot_group, &s.container_ref, &s.physical_store, &s.system_device, &s.system_uuid,
            &s.system_name, &s.data_device, &s.stub_vg_uuid, &s.preboot_device, &s.recovery_device, &p.marker_record] {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        hash.update(&p.container_fingerprint);
        for size in [p.stub_bytes, p.store_bytes, s.ceiling_bytes] { hash.update(&size.to_le_bytes()); }
        for file in [Some(&p.raw), p.macho.as_ref(), p.kernel.as_ref()] {
            hash.update(&[u8::from(file.is_some())]);
            if let Some(f) = file { hash.update(&f.sha256); hash.update(&(f.len as u64).to_le_bytes()); }
        }
        hex(&hash.finalize())
    }

    pub(super) fn invoke(plan: &DedicatedStage1UpdatePlan, cancel: &CancelFlag, mut progress: impl FnMut(ProgressEvent)) -> Result<ActivationSummary> {
        let h = inspect_host(false)?;
        if &owned(&h)?.plan(&h, &plan.request())? != plan { return Err(refused("reviewed update changed")); }
        let mut req = PrivilegedOpRequest::new(&h, OP, &plan.stub.system_name, &plan.stub.stub_vg_uuid)?;
        let (_cleanup, transfer) = elevated::stage_transfer(&req)?;
        for (name, p, kind) in [(STAGE1_BIN, Some(&plan.raw), PayloadKind::Stage1Raw),
            (STAGE1_MACHO, plan.macho.as_ref(), PayloadKind::Stage1Macho), (KERNEL_IMAGE, plan.kernel.as_ref(), PayloadKind::KernelImage16k)] {
            cancel.check()?;
            if let Some(p) = p { staging::atomic_write(&transfer.path.join(name), &staging::checked_bytes(p, kind, false)?, false)?; }
        }
        req.review_digest = Some(review(plan));
        req.staging_digest = Some(elevated::phase1_transfer_digest(&transfer.path, None, fs::metadata(&transfer.path)?.uid())?);
        progress(ProgressEvent { percent: 30, phase: "Update Stage-1".into(), detail: "Payloads verified for authorization".into(), simulated: false });
        let _hold = cancel.hold_transfer(&transfer.path)?;
        let group = elevated::invoke(&req)?;
        if group != plan.stub.stub_vg_uuid { return Err(refused("unexpected update result")); }
        progress(ProgressEvent { percent: 100, phase: "Update Stage-1".into(), detail: "System and Data refreshed".into(), simulated: false });
        Ok(staging::dedicated_metadata(&plan.payload_plan(), &plan.host_boot_group, &plan.stub.system_uuid, &group, &plan.marker_record).summary)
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
        let digest = elevated::phase1_transfer_digest(&transfer.path, Some(&snapshot.0), owner)?;
        if req.staging_digest.as_deref() != Some(&digest) { return Err(refused("update transfer changed")); }
        let optional = |name, kind| match verify_payload_file(&snapshot.0.join(name), kind) {
            Ok(p) => Ok(Some(p)),
            Err(_) if !snapshot.0.join(name).try_exists()? => Ok(None),
            Err(e) => Err(e),
        };
        let request = DedicatedStage1UpdateRequest { stub_name: req.volume_name.clone(),
            raw: verify_payload_file(&snapshot.0.join(STAGE1_BIN), PayloadKind::Stage1Raw)?,
            macho: optional(STAGE1_MACHO, PayloadKind::Stage1Macho)?, kernel: optional(KERNEL_IMAGE, PayloadKind::KernelImage16k)? };
        let h = inspect_host(false)?;
        elevated::validate(req, &h)?;
        let plan = owned(&h)?.plan(&h, &request)?;
        let stub = &plan.stub;
        if req.target_uuid_or_group != stub.stub_vg_uuid || req.review_digest.as_deref() != Some(&review(&plan)) {
            return Err(refused("reviewed target, marker or payload changed"));
        }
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
        Ok(stub.stub_vg_uuid.clone())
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
