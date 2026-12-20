//! Darwin execution of one reviewed Phase 1 transaction.
use super::*;
use crate::{
    elevated::{self, OwnerPassword, PrivilegedOpRequest},
    staging::{self, FirmwareDir, PinnedDir},
    stub::container,
};
use makepad_os_core::ota::Sha256;
use makepad_strict_json::{obj, s, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{path::PathBuf, process::Command};

const INSTALL: &str = "CreateDedicatedStubContainer";
const UNINSTALL: &str = "DeleteDedicatedStubContainerAndReclaim";

pub(crate) fn pin(path: &Path, device: &str) -> Result<PinnedDir> {
    let dev = fs::metadata(Path::new("/dev").join(device))?.rdev();
    PinnedDir::open(path, dev).map_err(staging::PinError::installer)
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        let mut bytes = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let path = Path::new("/private/tmp").join(format!("makepados-phase1-{}", crate::hex(&bytes)));
        private_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}
impl Drop for TempMount {
    fn drop(&mut self) { let _ = self.release(); }
}

// Serialize reviewed resize, role creation and deletion across helper processes.
pub(crate) fn transaction_lock() -> Result<File> {
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(0x100 | 4)
        .mode(0o600)
        .open("/private/var/run/makepados-installer.lock")?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o077 != 0 {
        return Err(refused("invalid installer lock"));
    }
    if unsafe { flock(file.as_raw_fd(), 2 | 4) } != 0 {
        return Err(refused("another installer transaction is active"));
    }
    Ok(file)
}

pub(crate) fn mutate(args: &[&str]) -> Result<()> {
    let output = Command::new("/usr/sbin/diskutil")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(InstallerError::ToolFailed {
            tool: "diskutil",
            detail: format!(
                "{} {}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(())
}

fn descriptor(plan: &DedicatedStubPlan) -> String {
    let (url, recovery, active, board) = match &plan.firmware_source {
        StubFirmwareSource::LocalHost { host_recovery_dev, active_nsih, .. } => ("", host_recovery_dev.as_str(), active_nsih.as_str(), ""),
        StubFirmwareSource::IpswRange { url, board_config } => (url.as_str(), "", "", board_config.as_str()),
    };
    obj(vec![
        ("store", s(&plan.boot_store)), ("new", s(plan.new_boot_store_bytes.to_string())),
        ("stub_gib", s((plan.stub_size_bytes >> 30).to_string())), ("store_gib", s((plan.store_bytes >> 30).to_string())),
        ("admin", s(&plan.admin_user)), ("ipsw", s(url)), ("board", s(board)), ("active", s(active)), ("recovery", s(recovery)),
        ("store_image", s(plan.store.as_ref().map(|p| crate::hex(&p.sha256)).unwrap_or_default())),
        ("store_len", s(plan.store.as_ref().map_or(0, |p| p.len).to_string())),
        ("raw", s(crate::hex(&plan.raw.sha256))),
        ("macho", s(plan.macho.as_ref().map(|p| crate::hex(&p.sha256)).unwrap_or_default())),
        ("kernel", s(plan.kernel.as_ref().map(|p| crate::hex(&p.sha256)).unwrap_or_default())),
    ])
    .to_json()
}

pub(super) fn prepare_and_invoke(
    plan: &DedicatedStubPlan,
    password: OwnerPassword<'_>,
    cancel: &CancelFlag,
    mut progress: impl FnMut(ProgressEvent),
) -> Result<ActivationSummary> {
    let h = inspect_host(false)?;
    plan.recheck(&h, &inspect_resize_limits(&h)?)?;
    let event =
        |percent, phase: &str| ProgressEvent { percent, phase: phase.into(), detail: phase.into(), simulated: false };
    progress(event(0, "Verify Phase 1 payloads"));
    let mut req = PrivilegedOpRequest::new(&h, INSTALL, &plan.stub_name, "")?;
    let (_cleanup, dir) = elevated::stage_transfer(&req)?;
    for (name, p, kind) in [
        (STAGE1_BIN, Some(&plan.raw), PayloadKind::Stage1Raw),
        (STAGE1_MACHO, plan.macho.as_ref(), PayloadKind::Stage1Macho),
        (KERNEL_IMAGE, plan.kernel.as_ref(), PayloadKind::KernelImage16k),
    ] {
        cancel.check()?;
        if let Some(p) = p {
            staging::atomic_write(&dir.path.join(name), &staging::checked_bytes(p, kind, false)?, false)?;
        }
    }
    crate::store_image::stage(&dir.path, plan.store.as_ref())?;
    if plan.macho.is_some() {
        verify_raw_macho_pair(&fs::read(dir.path.join(STAGE1_BIN))?, &fs::read(dir.path.join(STAGE1_MACHO))?)?;
    }
    let reviewed = descriptor(plan);
    req.review_digest = Some(crate::hex(&Sha256::digest(reviewed.as_bytes())));
    staging::atomic_write(&dir.path.join("phase1.json"), reviewed.as_bytes(), false)?;
    #[cfg(feature = "ipsw-fetch")]
    if let StubFirmwareSource::IpswRange { url, .. } = &plan.firmware_source {
        let mut source = crate::HttpRangeSource::with_cancel(
            url,
            makepad_network::blocking_http::CancelToken::new(),
            cancel.clone(),
            None,
        )?;
        populate_from_ipsw_range(
            &mut source,
            &h,
            &dir.path.join("restore"),
            &dir.path.join("recovery"),
            plan.stub_size_bytes,
            cancel,
        )?;
    }
    req.staging_digest = Some(elevated::phase1_transfer_digest(&dir.path, None, fs::metadata(&dir.path)?.uid())?);
    progress(event(20, "Prepared firmware and payloads for authorization"));
    cancel.check()?;
    let _hold = cancel.hold_transfer(&dir.path)?;
    let result = elevated::invoke_owner_progress(&req, password, &mut progress).map_err(|e| {
        if cancel.is_cancelled() {
            refused(&format!("Phase 1 cancellation: {e}"))
        } else {
            e
        }
    })?;
    let (sys, group) = result
        .split_once('/')
        .filter(|(s, g)| valid_uuid(s) && valid_uuid(g))
        .ok_or_else(|| refused("invalid Phase 1 result"))?;
    progress(event(100, "Startup device and LocalPolicy verified"));
    Ok(staging::dedicated_metadata(plan, &h.boot_volume.group, sys, group, "").summary)
}

fn snapshot_plan(dir: &Path, req: &PrivilegedOpRequest, h: &HostInfo) -> Result<DedicatedStubPlan> {
    let bytes = fs::read(dir.join("phase1.json"))?;
    if req.review_digest.as_deref() != Some(&crate::hex(&Sha256::digest(&bytes))) {
        return Err(refused("authorized allocation descriptor changed"));
    }
    let v = makepad_strict_json::parse(&bytes).map_err(refused)?;
    let get = |k| v.get(k).and_then(Value::as_str).ok_or_else(|| refused("invalid Phase 1 descriptor"));
    let number = |k| get(k)?.parse::<u64>().map_err(|_| refused("invalid partition size"));
    let payload = |file, key, kind| -> Result<Option<VerifiedPayload>> {
        let digest = get(key)?;
        let path = dir.join(file);
        if digest.is_empty() && !path.try_exists()? {
            return Ok(None);
        }
        let p = verify_payload_file(&path, kind)?;
        if crate::hex(&p.sha256) != digest {
            return Err(refused("reviewed transfer payload changed"));
        }
        Ok(Some(p))
    };
    let firmware_source = if get("ipsw")?.is_empty() {
        StubFirmwareSource::LocalHost {
            host_vg_uuid: req.boot_group_uuid.clone(),
            active_nsih: get("active")?.into(),
            host_recovery_dev: get("recovery")?.into(),
        }
    } else {
        for name in ["restore/BuildManifest.plist", "recovery/arm64eBaseSystem.dmg", "recovery/BaseSystem.chunklist"] {
            if !dir.join(name).is_file() {
                return Err(refused("incomplete IPSW transfer"));
            }
        }
        #[cfg(feature = "ipsw-fetch")]
        crate::stub::dedicated_ipsw_identities(
            &crate::parse_plist(&fs::read_to_string(dir.join("restore/BuildManifest.plist"))?)?,
            h,
        )?;
        StubFirmwareSource::IpswRange { url: get("ipsw")?.into(), board_config: get("board")?.into() }
    };
    let raw = payload(STAGE1_BIN, "raw", PayloadKind::Stage1Raw)?.ok_or_else(|| refused("missing stage-1 image"))?;
    let macho = payload(STAGE1_MACHO, "macho", PayloadKind::Stage1Macho)?;
    if let Some(p) = &macho {
        verify_raw_macho_pair(&fs::read(&raw.path)?, &fs::read(&p.path)?)?;
    }
    let plan = plan_dedicated_stub(
        h,
        &inspect_resize_limits(h)?,
        &DedicatedStubRequest {
            stub_name: req.volume_name.clone(),
            stub_gib: number("stub_gib")?,
            store_gib: number("store_gib")?,
            firmware_source,
            admin_user: get("admin")?.into(),
            raw,
            macho,
            kernel: payload(KERNEL_IMAGE, "kernel", PayloadKind::KernelImage16k)?,
            store: crate::store_image::snapshot(dir)?,
        },
    )?;
    if get("store_image")? != plan.store.as_ref().map(|p| crate::hex(&p.sha256)).unwrap_or_default()
        || number("store_len")? != plan.store.as_ref().map_or(0, |p| p.len as u64)
        || get("store")? != plan.boot_store || number("new")? != plan.new_boot_store_bytes {
        return Err(refused("reviewed boot store or allocation changed"));
    }
    Ok(plan)
}

fn part_info(p: &PhysicalPartition) -> Result<()> {
    let v = crate::parse_plist(&diskutil_read(&["info", "-plist", &p.device])?)?;
    if v.get("Internal") != Some(&crate::Plist::Bool(true))
        || v.str("DeviceIdentifier") != Some(&p.device)
        || v.str("ParentWholeDisk") != Some(&p.whole_disk)
        || v.str("DiskUUID") != Some(&p.uuid)
        || !v.str("Content").is_some_and(|s| s.eq_ignore_ascii_case(&p.content))
        || whole_of(&p.device) != Some(&p.whole_disk)
    {
        return Err(refused("live physical partition identity changed"));
    }
    Ok(())
}

pub(crate) fn refresh_volumes(c: &mut ApfsContainer) -> Result<()> {
    let list = crate::parse_plist(&diskutil_read(&["apfs", "list", "-plist"])?)?;
    let entry = unique(
        list.array("Containers").iter().filter(|v| v.str("ContainerReference") == Some(&c.reference)),
        "APFS container is missing or ambiguous",
    )?;
    if !matches!(entry.array("PhysicalStores"), [p] if p.str("DeviceIdentifier")==Some(&c.store))
        || entry.array("Volumes").len() != c.volumes.len()
    {
        return Err(refused("stub storage membership changed"));
    }
    for v in &mut c.volumes {
        let i = disk_info(&v.device)?;
        let current = unique(
            entry.array("Volumes").iter().filter(|p| p.str("DeviceIdentifier") == Some(&v.device)),
            "ambiguous current volume",
        )?;
        if current.str("APFSVolumeUUID") != Some(&v.uuid)
            || current.array("Roles").len() != v.roles.len()
            || !v
                .roles
                .iter()
                .all(|role| current.array("Roles").iter().any(|r| matches!(r,crate::Plist::Str(s) if s == role)))
            || !i.internal
            || i.container != c.reference
            || i.device != v.device
            || i.uuid != v.uuid
            || i.name != v.name
            || (!v.group.is_empty() && !v.group.eq_ignore_ascii_case(&i.group))
        {
            return Err(refused("APFS volume identity changed"));
        }
        v.mount_point = i.mount_point;
        v.group = i.group;
        v.read_only |= i.read_only;
        v.sealed |= i.sealed;
        v.encrypted |= i.encrypted;
    }
    Ok(())
}

fn inspect_target(reference: &str) -> Result<(HostInfo, Vec<PhysicalPartition>)> {
    let mut h = inspect_host(false)?;
    let parts = inspect_dedicated_layout(&h)?;
    let target = unique(h.containers.iter_mut().filter(|c| c.reference == reference), "missing stub")?;
    refresh_volumes(target)?;
    Ok((h, parts))
}

fn checked_target(w: &Phase1RollbackWitness) -> Result<(HostInfo, Vec<PhysicalPartition>)> {
    let (h, parts) = inspect_target(&w.stub_container_ref)?;
    check_rollback_stub_container(w, &h, &parts)?;
    for device in [Some(&w.stub_physical_store), w.store_partition.as_ref().map(|p| &p.device)].into_iter().flatten() {
        part_info(unique(parts.iter().filter(|p| &p.device == device), "missing allocated partition")?)?;
    }
    Ok((h, parts))
}

fn restore(admin: &str, sys: &str) -> Result<()> {
    let h = inspect_host(false)?;
    if booted_system(&h)?.device != sys {
        return Err(refused("running macOS System changed before restore"));
    }
    let wanted = format!("/dev/{sys}");
    if h.default_boot_device.as_deref() != Some(&wanted) {
        elevated::bless_stub_as_startup_disk(Path::new("/"), admin, false)?;
    }
    let h = inspect_host(false)?;
    if booted_system(&h)?.device != sys || h.default_boot_device.as_deref() != Some(&wanted) {
        return Err(refused("startup disk restore could not be verified; keeping all partitions"));
    }
    Ok(())
}

// Re-pin macOS before growing it and check that all affected physical stores vanished.
fn reclaim(
    boot: &PhysicalPartition,
    old_ceiling: u64,
    stub: &PhysicalPartition,
    store: Option<&PhysicalPartition>,
) -> Result<()> {
    let h = inspect_host(false)?;
    let parts = inspect_dedicated_layout(&h)?;
    if container(&h)?.store != boot.device
        || container(&h)?.ceiling != old_ceiling
        || !parts.iter().any(|p| p == boot)
        || parts.iter().any(|p| {
            p.device == stub.device
                || p.uuid == stub.uuid
                || store.is_some_and(|s| p.device == s.device || p.uuid == s.uuid)
        })
    {
        return Err(refused("physical layout changed before macOS space reclaim"));
    }
    part_info(boot)?;
    mutate(&["apfs", "resizeContainer", &boot.device, "0"])?;
    let h = inspect_host(false)?;
    let c = container(&h)?;
    let expected = old_ceiling
        .checked_add(stub.size)
        .and_then(|n| n.checked_add(store.map_or(0, |p| p.size)))
        .ok_or_else(|| refused("invalid capacity after reclaim"))?;
    if c.store != boot.device || c.ceiling < expected {
        return Err(refused("could not verify reclaimed boot container capacity"));
    }
    Ok(())
}

enum ReclaimAuthority<'a> {
    Marked(&'a StubContainerInfo, &'a str),
    New(&'a Phase1RollbackWitness),
}

fn delete(
    h: &HostInfo,
    parts: &[PhysicalPartition],
    target: &ApfsContainer,
    store: Option<&str>,
    authority: ReclaimAuthority<'_>,
) -> Result<()> {
    let boot = container(h)?;
    let entry = |d: &str| unique(parts.iter().filter(|p| p.device == d), "missing reviewed GPT partition");
    let bp = entry(&boot.store)?;
    let stub = entry(&target.store)?;
    let sp = store.map(entry).transpose()?;
    match &authority {
        ReclaimAuthority::New(w) => {
            check_rollback_stub_container(w, h, parts)?;
            if w.stub_container_ref != target.reference
                || w.store_partition.as_ref().map(|s| s.device.as_str()) != store
            {
                return Err(refused("rollback target differs from the transaction witness"));
            }
        }
        ReclaimAuthority::Marked(stub, record) => {
            if stub.container_ref != target.reference || staging::read_stub_marker(stub)? != *record {
                return Err(refused("uninstall marker changed before reclaim"));
            }
        }
    }
    part_info(bp)?;
    part_info(stub)?;
    if let Some(s) = sp {
        part_info(s)?;
        if !s.content.eq_ignore_ascii_case(&store_type_guid()) {
            return Err(refused("wrong Store partition type"));
        }
        mutate(&["eraseVolume", "free", "free", &s.device])?;
    }
    // A diskutil command can take seconds. Repeat the identity checks at the
    // destructive boundary, including the volume set, even after removing Store.
    let (current, map) = inspect_target(&target.reference)?;
    let target_now =
        unique(current.containers.iter().filter(|c| c.reference == target.reference), "lost delete target")?;
    if current.boot_volume != h.boot_volume
        || current.container_fingerprint != h.container_fingerprint
        || !map.windows(2).any(|p| p[0] == *bp && p[1] == *stub)
        || target_now.store != target.store
        || target_now.ceiling != target.ceiling
        || target_now.volumes.len() != target.volumes.len()
        || !target.volumes.iter().all(|v| {
            target_now.volumes.iter().any(|n| {
                let mut observed = n.clone();
                observed.used = v.used;
                observed == *v
            })
        })
        || current.default_boot_device != h.default_boot_device
    {
        return Err(refused("disk or startup identity changed before deleting stub"));
    }
    part_info(stub)?;
    if let ReclaimAuthority::Marked(stub, record) = authority {
        if staging::read_stub_marker(stub)? != record {
            return Err(refused("stub marker changed before deletion"));
        }
    }
    mutate(&["apfs", "deleteContainer", &target.reference])?;
    reclaim(bp, boot.ceiling, stub, sp)
}

fn rollback(w: &Phase1RollbackWitness, admin: &str, original_ceiling: u64) -> Result<()> {
    if w.blessed_attempted {
        restore(admin, &w.boot_sys_device)?;
    }
    let (h, parts) = checked_target(w)?;
    let c = unique(h.containers.iter().filter(|c| c.reference == w.stub_container_ref), "missing rollback target")?;
    if h.default_boot_device.as_deref() != Some(&format!("/dev/{}", w.boot_sys_device)) {
        return Err(refused("refusing rollback while startup selection is uncertain"));
    }
    delete(&h, &parts, c, w.store_partition.as_ref().map(|s| s.device.as_str()), ReclaimAuthority::New(w))?;
    if container(&inspect_host(false)?)?.ceiling < original_ceiling {
        return Err(refused("macOS did not recover its pre-install capacity"));
    }
    Ok(())
}

fn review_digest(plan: &UninstallStubPlan) -> String {
    let (c, store) = (&plan.stub, plan.store.as_ref().map(|s| &s.partition));
    let value = obj(vec![
        ("container", s(&c.container_ref)), ("device", s(&c.physical_store)), ("partition", s(&plan.partition_uuid)),
        ("ceiling", s(c.ceiling_bytes.to_string())), ("system", s(&c.system_uuid)), ("sys_dev", s(&c.system_device)),
        ("group", s(&c.stub_vg_uuid)), ("data", s(&c.data_device)), ("boot", s(&plan.boot_store)), ("name", s(&c.system_name)),
        ("store_uuid", s(store.map_or("", |s| &s.uuid))), ("store_dev", s(store.map_or("", |s| &s.device))),
        ("store_bytes", s(store.map_or(0, |p| p.size).to_string())),
    ]);
    crate::hex(&Sha256::digest(value.to_json().as_bytes()))
}

pub(super) fn invoke_uninstall(reviewed: &UninstallStubPlan, password: OwnerPassword<'_>) -> Result<()> {
    let h = inspect_host(false)?;
    if *reviewed != plan_uninstall_stub_container(&h, &reviewed.stub.container_ref)? {
        return Err(refused("reviewed uninstall has changed"));
    }
    let mut req = PrivilegedOpRequest::new(&h, UNINSTALL, &reviewed.stub.system_name, &reviewed.stub.system_uuid)?;
    req.container_fingerprint = reviewed.container_fingerprint;
    req.review_digest = Some(review_digest(reviewed));
    elevated::invoke_owner(&req, password)?;
    Ok(())
}

pub(crate) fn uninstall(req: &PrivilegedOpRequest, owner: u32) -> Result<String> {
    let _lock = transaction_lock()?;
    let initial = inspect_host(false)?;
    let reference = &unique(
        initial.containers.iter().filter(|c| c.volumes.iter().any(|v| v.uuid == req.target_uuid_or_group)),
        "missing reviewed System volume",
    )?
    .reference;
    let inspect = || -> Result<_> {
        let (h, parts) = inspect_target(reference)?;
        elevated::validate(req, &h)?;
        let c =
            unique(h.containers.iter().filter(|c| &c.reference == reference), "ambiguous uninstall target")?.clone();
        let stub = stub_info(&c, &h.boot_volume)?;
        let record = staging::read_stub_marker(&stub)?;
        let plan = uninstall_inventory(&h, &c, &parts, &record)?;
        if plan.stub.system_uuid != req.target_uuid_or_group
            || plan.stub.system_name != req.volume_name
            || req.review_digest.as_deref() != Some(&review_digest(&plan))
        {
            return Err(refused("marker, GPT or reviewed uninstall identity changed"));
        }
        Ok((h, parts, c, plan, record))
    };
    let (h, _, _, plan, _) = inspect()?;
    if plan.restore_macos_default_boot {
        restore(&elevated::console_admin(owner)?, &booted_system(&h)?.device)?;
    }
    let (h, parts, c, plan, record) = inspect()?;
    if plan.restore_macos_default_boot {
        return Err(refused("stub is still the startup disk"));
    }
    delete(
        &h,
        &parts,
        &c,
        plan.store.as_ref().map(|s| s.partition.device.as_str()),
        ReclaimAuthority::Marked(&plan.stub, &record),
    )?;
    Ok(plan.stub.system_uuid)
}

pub(crate) struct TempMount {
    path: PathBuf,
    device: String,
    uuid: String,
}
impl TempMount {
    pub(crate) fn new(device: &str, uuid: &str, path: PathBuf) -> Result<Self> {
        let i = disk_info(device)?;
        if !i.internal || i.uuid != uuid || !i.mount_point.is_empty() {
            return Err(refused("support volume already mounted or changed"));
        }
        private_dir(&path)?;
        let mount = path.join("volume");
        if let Err(e) = private_dir(&mount) {
            let _ = fs::remove_dir(&path);
            return Err(e);
        }
        Ok(Self { path: mount, device: device.into(), uuid: uuid.into() })
    }
    pub(crate) fn mount(&self, read_only: bool) -> Result<PinnedDir> {
        let mut args = vec!["mount"];
        if read_only {
            args.push("readOnly");
        }
        args.extend(["nobrowse", "-mountPoint", self.path.to_str().unwrap(), &self.device]);
        mutate(&args)?;
        let i = disk_info(&self.device)?;
        if i.uuid != self.uuid || Path::new(&i.mount_point) != self.path || i.read_only != read_only {
            return Err(refused("temporary support mount verification failed"));
        }
        pin(&self.path, &self.device)
    }
    pub(crate) fn release(&mut self) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let i = disk_info(&self.device)?;
        if i.uuid != self.uuid {
            return Err(refused("temporary mount device changed"));
        }
        if Path::new(&i.mount_point) == self.path {
            mutate(&["unmount", self.path.to_str().unwrap()])?;
        } else if !i.mount_point.is_empty() {
            return Err(refused("temporary mount moved"));
        }
        fs::remove_dir(&self.path)?;
        fs::remove_dir(self.path.parent().unwrap())?;
        self.path.clear();
        Ok(())
    }
}
pub(super) fn with_private_readonly_mount<T>(
    device: &str,
    uuid: &str,
    path: PathBuf,
    copy: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let mut mount = TempMount::new(device, uuid, path)?;
    let pin = mount.mount(true)?;
    let result = copy(&mount.path);
    drop(pin);
    mount.release()?;
    result
}

fn work_dir(root: &PinnedDir, name: &str) -> Result<PinnedDir> {
    let path = root.path.join(name);
    private_dir(&path)?;
    let dir = PinnedDir::open(&path, fs::metadata(&root.path)?.dev()).map_err(staging::PinError::installer)?;
    let m = fs::metadata(&dir.path)?;
    if m.uid() != 0 || m.mode() & 0o777 != 0o700 {
        return Err(refused("private staging requires an ownership-enabled stub mount"));
    }
    Ok(dir)
}

fn publish(work: &PinnedDir, root: &PinnedDir) -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    extern "C" {
        fn renamex_np(from: *const i8, to: *const i8, flags: u32) -> i32;
    }
    for entry in fs::read_dir(&work.path)? {
        let entry = entry?;
        let from = CString::new(entry.path().as_os_str().as_bytes()).map_err(|_| refused("invalid staging name"))?;
        let to = CString::new(root.path.join(entry.file_name()).as_os_str().as_bytes())
            .map_err(|_| refused("invalid staging name"))?;
        // RENAME_EXCL: never follow or replace a competing entry on the public mount.
        if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), 4) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

fn install_files(
    plan: &DedicatedStubPlan,
    h: &HostInfo,
    c: &ApfsContainer,
    stub: &StubContainerInfo,
    record: &str,
    snapshot: &Path,
    nonce: &str,
    mounts: &mut Vec<TempMount>,
    cancel: &CancelFlag,
) -> Result<String> {
    for dev in [&stub.system_device, &stub.data_device] {
        let info = crate::parse_plist(&diskutil_read(&["info", "-plist", dev])?)?;
        if info.get("GlobalPermissionsEnabled") != Some(&crate::Plist::Bool(true)) {
            return Err(refused("a writable stub mount does not enforce file ownership"));
        }
    }
    let system = pin(&stub.system_mount, &stub.system_device)?;
    let data = pin(&stub.data_mount, &stub.data_device)?;
    let private = format!(".makepad-{nonce}");
    let sys_work = work_dir(&system, &private)?;
    let data_work = work_dir(&data, &private)?;
    for folder in ["private/var/db", "Library/Preferences/SystemConfiguration", "Users"] {
        fs::create_dir_all(data_work.path.join(folder))?;
    }
    let files = staging::prepare_dedicated_files(plan, h, stub, record, cancel)?;
    for (work, root) in [(&sys_work, &system), (&data_work, &data)] {
        fs::create_dir(work.path.join("MakepadOS"))?;
        for (name, bytes) in &files.root {
            staging::atomic_write(&work.path.join(name), bytes, name.ends_with(".sh"))?;
        }
        publish(work, root)?;
    }
    drop(files);
    fs::remove_dir(data.path.join(&private))?;
    if staging::read_stub_marker(stub)? != record {
        return Err(refused("published ownership marker changed"));
    }
    let mut support = |device: &str, label: &str| {
        let v = unique(c.volumes.iter().filter(|v| v.device == device), "missing support volume")?;
        let path = Path::new("/private/tmp").join(format!("makepados-{label}-{nonce}"));
        mounts.push(TempMount::new(device, &v.uuid, path)?);
        mounts.last().unwrap().mount(false)
    };
    let preboot = support(&stub.preboot_device, "preboot")?;
    let recovery = support(&stub.recovery_device, "recovery")?;
    let pb_work = work_dir(&preboot, &private)?;
    let rc_work = work_dir(&recovery, &private)?;
    let dest = FirmwareRoots {
        system: sys_work.path.clone(),
        preboot: pb_work.path.join(&stub.stub_vg_uuid),
        recovery: rc_work.path.join(&stub.stub_vg_uuid),
    };
    fs::create_dir(&dest.preboot)?;
    let active_nsih = host_active_nsih(h)?;
    let mut roots = FirmwareRoots {
        system: "/".into(),
        preboot: Path::new("/System/Volumes/Preboot").join(&h.boot_volume.group),
        recovery: PathBuf::new(),
    };
    match &plan.firmware_source {
        StubFirmwareSource::LocalHost { .. } => {
            with_read_only_host_recovery(h, &plan.firmware_source, |path| {
                roots.recovery = path.into();
                staging::populate_from_local_host_for_target(&roots, &dest, &active_nsih, &h.target, cancel)
            })?;
        }
        StubFirmwareSource::IpswRange { .. } => {
            staging::populate_host_boot(&roots, &dest, &active_nsih, cancel)?;
            // These trees belong to the private root snapshot of the verified transfer.
            fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
                fs::create_dir(dst)?;
                for e in fs::read_dir(src)? {
                    let e = e?;
                    let target = dst.join(e.file_name());
                    if e.file_type()?.is_dir() {
                        copy_tree(&e.path(), &target)?;
                    } else {
                        fs::copy(e.path(), target)?;
                    }
                }
                Ok(())
            }
            copy_tree(&snapshot.join("restore"), &dest.preboot.join("restore"))?;
            copy_tree(&snapshot.join("recovery"), &dest.recovery)?;
        }
    }
    for (work, root) in [(&sys_work, &system), (&pb_work, &preboot), (&rc_work, &recovery)] {
        publish(work, root)?;
        fs::remove_dir(root.path.join(&private))?;
    }
    Ok(active_nsih)
}

pub(crate) fn verify_bless(stub: &StubContainerInfo) -> Result<()> {
    let h = inspect_host(false)?;
    if h.default_boot_device.as_deref() != Some(&format!("/dev/{}", stub.system_device))
        || disk_info(&stub.system_device)?.uuid != stub.system_uuid
    {
        return Err(refused("stub startup selection could not be verified"));
    }
    let path = Path::new("/System/Volumes/iSCPreboot").join(&stub.stub_vg_uuid).join("LocalPolicy");
    let mut boot_policy = false;
    let mut recovery_policy = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.metadata()?.len() > 0 {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".recovery.img4") {
                recovery_policy = true;
            } else if name.ends_with(".img4") {
                boot_policy = true;
            }
        }
    }
    if !boot_policy || !recovery_policy {
        return Err(refused("missing boot or Recovery LocalPolicy image"));
    }
    Ok(())
}

fn prune_old_boot(
    stub: &StubContainerInfo,
    preboot_uuid: &str,
    old: &str,
    nonce: &str,
    mounts: &mut Vec<TempMount>,
) -> Result<()> {
    let dev = &stub.preboot_device;
    let info = disk_info(dev)?;
    if info.uuid != preboot_uuid || info.container != stub.container_ref || !info.internal {
        return Err(refused("Preboot identity changed during blessing"));
    }
    let root = if info.mount_point.is_empty() {
        let path = Path::new("/private/tmp").join(format!("makepados-prune-{nonce}"));
        mounts.push(TempMount::new(dev, preboot_uuid, path)?);
        mounts.last().unwrap().mount(false)?
    } else {
        pin(Path::new(&info.mount_point), dev)?
    };
    let boot = FirmwareDir::open(&root.path)?.sub(&stub.stub_vg_uuid)?.sub("boot")?;
    let active = || -> Result<String> {
        let mut text = String::new();
        boot.file("active")?.take(98).read_to_string(&mut text)?;
        let hash = text.trim_end_matches('\n');
        if !valid_nsih(hash) {
            return Err(refused("invalid active boot manifest after blessing"));
        }
        Ok(hash.into())
    };
    let new = active()?;
    if new != old && boot.path.join(old).try_exists()? {
        for hash in [&new[..], old] {
            let dir = boot.sub(hash)?.sub("System")?.sub("Library")?.sub("Caches")?;
            if crate::ticket_sha384(dir.file("apticket.der")?)? != hash {
                return Err(refused("boot ticket changed after blessing"));
            }
        }
        if active()? != new {
            return Err(refused("active boot manifest changed during cleanup"));
        }
        fs::remove_dir_all(boot.path.join(old))?;
    }
    drop(boot);
    drop(root);
    for m in mounts.iter_mut().rev() {
        m.release()?;
    }
    Ok(())
}

fn delete_stub_volume(dev: &str) -> Result<()> {
    let mut err = None;
    for attempt in 0..5 {
        let _ = mutate(&["unmount", "force", dev]);
        if attempt > 0 { let _ = mutate(&["apfs", "changeVolumeRole", dev, "clear"]); }
        match mutate(&["apfs", "deleteVolume", dev]) {
            Ok(()) => return Ok(()),
            Err(e) => { err = Some(e); std::thread::sleep(std::time::Duration::from_millis(400)); }
        }
    }
    Err(err.unwrap())
}

fn clean_stub_data_dir(mount: &str, dev: &str) -> Result<()> {
    if mount.is_empty() { return Ok(()); }
    let root = pin(Path::new(mount), dev)?;
    for entry in fs::read_dir(&root.path)? {
        let entry = entry?;
        let s = entry.file_name().to_string_lossy().into_owned();
        if s.starts_with(".makepad-") || matches!(s.as_str(), "go.sh" | "MakepadOS" | "System" | "usr" | "Library" | "private" | "Users") {
            if entry.file_type()?.is_dir() { fs::remove_dir_all(entry.path())?; } else { fs::remove_file(entry.path())?; }
        }
    }
    Ok(())
}

/// Copies the host Mac's Broadcom BT firmware, macOS Bluetooth pairings (`/etc/bt/paired.bin` +
/// `bd_addr`), and DeskLink fleet identity (`/etc/fleet/*` + `/etc/hostname`) onto the verified
/// pinned `MakepadOS-Data` volume. Non-fatal if Keychain access or fleet keys are absent.
pub(crate) fn stage_stub_companion_assets(
    stub: &StubContainerInfo,
    h: &HostInfo,
    owner: u32,
) -> String {
    let data = match pin(&stub.data_mount, &stub.data_device) {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Bluetooth & fleet asset sync skipped: {e}");
            crate::progress_stream::emit(97, "Copying Bluetooth & fleet keys", &msg);
            return msg;
        }
    };
    let opts = crate::host_assets::HostCompanionOptions {
        hw_target: Some(h.target.clone()),
        owner_uid: Some(owner),
        connected_inputs_only: true,
        ..Default::default()
    };
    let msg = match crate::host_assets::stage_host_companion_assets(Some(&data.path), &opts) {
        Ok(summary) => {
            let mut line = summary.summary_line();
            if let Some(first_warn) = summary.warnings.first() {
                line.push_str(" — ");
                line.push_str(first_warn);
            }
            line
        }
        Err(e) => format!("Bluetooth & fleet asset sync skipped: {e}"),
    };
    crate::progress_stream::emit(97, "Copying Bluetooth & fleet keys", &msg);
    msg
}

/// Recheck the marker, physical slice, ownership and mount state around open.
/// Both the full installer and the incremental sync retain this same descriptor.
fn open_owned_store(inventory: &UninstallStubPlan, len: u64) -> Result<File> {
    let stub = &inventory.stub;
    let store = inventory.store.as_ref().ok_or_else(|| refused("missing owned MakepadOS-Store partition"))?;
    let p = &store.partition;
    let (fresh, parts) = inspect_target(&stub.container_ref)?;
    let c = unique(fresh.containers.iter().filter(|c| c.reference == stub.container_ref), "missing prepared stub")?;
    let current = uninstall_inventory(&fresh, c, &parts, &staging::read_stub_marker(stub)?)?;
    if current.store.as_ref() != Some(store) || current.boot_store != inventory.boot_store
        || current.partition_uuid != inventory.partition_uuid || current.stub.system_uuid != stub.system_uuid {
        return Err(refused("Store ownership changed during preparation"));
    }
    let dev = format!("/dev/{}", p.device);
    let raw_dev = format!("/dev/r{}", p.device);
    let inspect = || -> Result<crate::Plist> {
        let v = crate::parse_plist(&diskutil_read(&["info", "-plist", &dev])?)?;
        crate::store_image::check_slice(p, &fresh, &v, len)?;
        Ok(v)
    };
    inspect()?;
    let _unmount = mutate(&["unmount", &dev]);
    let check_unmounted = || -> Result<()> {
        let v = inspect()?;
        if v.str("MountPoint").is_some_and(|s| !s.is_empty()) || v.get("Mounted") == Some(&crate::Plist::Bool(true)) {
            return Err(refused("Store partition is still mounted"));
        }
        Ok(())
    };
    use std::os::unix::fs::FileTypeExt;
    check_unmounted()?;
    let device = OpenOptions::new().read(true).write(true).custom_flags(0x100).open(&raw_dev)?;
    if !device.metadata()?.file_type().is_char_device() { return Err(refused("expected a raw character device")); }
    check_unmounted()?;
    Ok(device)
}

pub(crate) fn sync_stub_companion_assets(inventory: &UninstallStubPlan, h: &HostInfo, owner: u32) -> Result<String> {
    let stub = &inventory.stub;
    let Some(store) = &inventory.store else { return Ok(stage_stub_companion_assets(stub, h, owner)) };
    let data = pin(&stub.data_mount, &stub.data_device)?;
    let opts = crate::host_assets::HostCompanionOptions {
        hw_target: Some(h.target.clone()), owner_uid: Some(owner), ..Default::default()
    };
    let mut count = 0;
    let mut matched = 0;
    let summary = crate::host_assets::stage_companion_assets(Some(&data.path), &opts, Some(&mut |report| {
        let bytes = store.partition.size;
        let device = open_owned_store(inventory, bytes)?;
        let peers = crate::host_assets::sync_installer_bluetooth(device, bytes, report)?;
        count = peers.len();
        matched = report.matched_inputs;
        Ok(peers)
    }))?;
    let result = if count == 0 {
        "No Bluetooth pairings copied. MakepadOS-Store unchanged.".to_owned()
    } else {
        format!("Verified {count} Bluetooth pairing(s) in MakepadOS-Store including {matched} connected input device(s) from Keychain.")
    };
    let mut msg = format!("{result} {}", summary.summary_line());
    if let Some(note) = summary.warnings.first() { msg.push_str(&format!(" — {note}")); }
    crate::progress_stream::emit(97, "Copying Bluetooth & fleet keys", &msg);
    Ok(msg)
}

pub(crate) fn stage_system_store(
    inventory: &UninstallStubPlan, h: &HostInfo, image: &VerifiedPayload,
    kernel: Option<&VerifiedPayload>, nonce: &str, owner: u32, cancel: &CancelFlag,
) -> Result<()> {
    let stub = &inventory.stub;
    let store = inventory.store.as_ref().ok_or_else(|| refused("missing owned MakepadOS-Store partition"))?;
    let p = &store.partition;
    let dir = Path::new("/private/tmp").join(format!("makepados-store-{nonce}"));
    private_dir(&dir)?;
    let scratch = Scratch(dir);
    let path = scratch.0.join(STORE_IMAGE_RAW);
    let mut raw = OpenOptions::new().create_new(true).read(true).write(true).mode(0o600).open(&path)?;
    cancel.check()?;
    crate::progress_stream::emit(80, "Preparing MakepadOS-Store", "Unpacking the reviewed system image");
    let len = crate::store_image::unpack(&mut open_regular(&image.path)?, image.len as u64, p.size, &mut raw)?;
    raw.rewind()?;
    crate::store_image::check_raw_header(&mut raw, len)?;
    drop(raw);
    let hostname = crate::host_assets::detect_host_hostname()
        .map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>())
        .filter(|s| !s.is_empty()).unwrap_or_else(|| "makepados".into());
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| refused("system clock precedes the Unix epoch"))?.as_secs().to_string();
    let kernel = kernel.map(|k| staging::checked_bytes(k, PayloadKind::KernelImage16k, false)).transpose()?;
    let entries = crate::store_image::boot_entries(&hostname, &time, kernel.as_deref());
    crate::host_assets::put_kv_into_store_file(&path, &entries)?;
    let data = pin(&stub.data_mount, &stub.data_device)?;
    let opts = crate::HostCompanionOptions {
        into_store: Some(path.clone()), hw_target: Some(h.target.clone()),
        owner_uid: Some(owner),
        reuse_cached_bt_keys: true, connected_inputs_only: true, ..Default::default()
    };
    let assets = crate::host_assets::stage_host_companion_assets(Some(&data.path), &opts)?;
    crate::progress_stream::emit(84, "Copying Bluetooth & fleet keys", &assets.summary_line());
    for warning in &assets.warnings {
        crate::progress_stream::emit(84, "Copying Bluetooth & fleet keys", warning);
    }
    let mut raw = open_regular(&path)?;
    if raw.metadata()?.len() != len { return Err(refused("patched Store extent changed")); }
    crate::store_image::check_raw_header(&mut raw, len)?;
    raw.rewind()?;
    let mut expected = [0; makepad_os_core::store::STORE_BLOCK_SIZE];
    raw.read_exact(&mut expected)?;
    raw.rewind()?;

    let mut device = open_owned_store(inventory, len)?;
    cancel.check()?;
    crate::progress_stream::emit(86, "Writing MakepadOS-Store", "Writing and verifying the system image");
    // Finish this write even if cancelled after the first block.
    let mut buf = vec![0; 4 << 20];
    let mut remaining = len;
    while remaining != 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        raw.read_exact(&mut buf[..n])?;
        device.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    if let Err(e) = device.sync_all() {
        // Raw Darwin `/dev/rdisk*` writes bypass the buffer cache and return EINVAL/ENOTTY/ENOTSUP on F_FULLFSYNC/fsync.
        if !matches!(e.raw_os_error(), Some(22 | 25 | 45)) {
            return Err(e.into());
        }
    }
    device.rewind()?;
    let mut actual = [0; makepad_os_core::store::STORE_BLOCK_SIZE];
    device.read_exact(&mut actual)?;
    if actual != expected { return Err(refused("Store superblock readback mismatch; retry the full update")); }
    Ok(())
}

/// Turns the witnessed container's first volume into Data, adds System, Preboot and Recovery,
/// copies firmware and payloads, and makes the stub the startup disk. Answers
/// `<System UUID>/<volume group UUID>`.
fn populate(
    plan: &DedicatedStubPlan,
    w: &mut Phase1RollbackWitness,
    snapshot: &Path,
    nonce: &str,
    owner: u32,
    mounts: &mut Vec<TempMount>,
    cancel: &CancelFlag,
) -> Result<String> {
    cancel.check()?;
    let (h, parts) = checked_target(w)?;
    check_added_partitions(&parts, w)?;
    let c = unique(h.containers.iter().filter(|c| c.reference == w.stub_container_ref), "missing initial container")?;
    let init = unique(c.volumes.iter().filter(|v| v.uuid.eq_ignore_ascii_case(&w.stub_initial_sys_uuid)), "missing initial stub volume")?;
    let (dev, init_name) = (init.device.clone(), init.name.clone());
    let data_name = format!("{}-Data", plan.stub_name);
    crate::progress_stream::emit(70, "Creating MakepadOS volumes", "Configuring Data, System, Preboot, and Recovery roles");
    let _ = mutate(&["unmountDisk", "force", &w.stub_container_ref]);
    let mut others: Vec<_> = c.volumes.iter().filter(|v| v.device != dev).collect();
    others.sort_by_key(|v| match v.roles.first().map(String::as_str) { Some("System") => 0, Some("Recovery") => 1, _ => 2 });
    for other in others { delete_stub_volume(&other.device)?; }
    let _ = mutate(&["unmount", "force", &dev]);
    // Deleting System clears the Data role too; always assign `D` before `-groupWith`.
    mutate(&["apfs", "changeVolumeRole", &dev, "D"])?;
    mutate(&["mount", &dev])?;
    if init_name != data_name { mutate(&["rename", &dev, &data_name])?; }
    clean_stub_data_dir(&disk_info(&dev)?.mount_point, &dev)?;
    for (role, name) in [("S", plan.stub_name.clone()), ("B", "Preboot".into()), ("R", "Recovery".into())] {
        cancel.check()?;
        checked_target(w)?;
        let mut args = vec!["apfs", "addVolume", &w.stub_container_ref, "APFS", &name, "-role", role];
        if role == "S" { args.extend(["-groupWith", &dev]); } else { args.push("-nomount"); }
        mutate(&args)?;
    }
    let (h, parts) = checked_target(w)?;
    let c = unique(h.containers.iter().filter(|c| c.reference == w.stub_container_ref), "missing populated container")?;
    let stub = stub_info(c, &h.boot_volume)?;
    let p = unique(parts.iter().filter(|p| p.device == c.store), "missing stub GPT entry")?;
    let sp = w.store_partition.as_ref().map(|s| unique(parts.iter().filter(|p| p.device == s.device), "missing Store")).transpose()?;
    let record = marker(&stub, p, sp, &h.macos_build);
    crate::progress_stream::emit(76, "Copying firmware & Recovery", "Staging Stage-1, Preboot, and macOS Recovery");
    let active_nsih = install_files(plan, &h, c, &stub, &record, snapshot, nonce, mounts, cancel)?;
    for m in mounts.iter_mut().rev() {
        m.release()?;
    }
    let (ready, parts) = checked_target(w)?;
    let c =
        unique(ready.containers.iter().filter(|c| c.reference == w.stub_container_ref), "missing prepared stub")?;
    let inventory = uninstall_inventory(&ready, c, &parts, &staging::read_stub_marker(&stub)?)?;
    if let Some(image) = &plan.store {
        stage_system_store(&inventory, &ready, image, plan.kernel.as_ref(), nonce, owner, cancel)?;
    }
    cancel.check()?;
    w.blessed_attempted = true;
    crate::progress_stream::emit(90, "Setting MakepadOS as startup disk", "Running bless --setBoot for Machine Owner policy");
    elevated::bless_stub_as_startup_disk(&stub.system_mount, &plan.admin_user, false)?;
    crate::progress_stream::emit(95, "Verifying startup disk", "Checking LocalPolicy and cleaning up");
    verify_bless(&stub)?;
    let preboot = unique(c.volumes.iter().filter(|v| v.device == stub.preboot_device), "missing prepared Preboot")?;
    prune_old_boot(&stub, &preboot.uuid, &active_nsih, nonce, mounts)?;
    if plan.store.is_none() { stage_stub_companion_assets(&stub, &ready, owner); }
    cancel.check()?;
    Ok(format!("{}/{}", stub.system_uuid, stub.stub_vg_uuid))
}

/// Leaves a stub container with one empty, unroled volume. A volume group built on it has no
/// LocalPolicy yet, as on a newly carved container: `bless` writes one for the running macOS.
fn restart_volume_group(c: &ApfsContainer, name: &str) -> Result<()> {
    let keep = unique(c.volumes.iter().filter(|v| v.roles == ["Data"]), "missing stub Data volume")?;
    let _ = mutate(&["unmountDisk", "force", &c.reference]);
    let mut others: Vec<_> = c.volumes.iter().filter(|v| v.device != keep.device).collect();
    others.sort_by_key(|v| match v.roles.first().map(String::as_str) { Some("System") => 0, Some("Recovery") => 1, _ => 2 });
    for other in others { delete_stub_volume(&other.device)?; }
    let _ = mutate(&["unmount", "force", &keep.device]);
    mutate(&["apfs", "eraseVolume", &keep.device, "-name", name])?;
    let now = disk_info(&keep.device)?;
    if now.container != c.reference || now.name != name || !valid_uuid(&now.uuid) || now.uuid.eq_ignore_ascii_case(&keep.uuid) {
        return Err(refused("the erased stub volume kept its old identity"));
    }
    Ok(())
}

/// Rebuilds an owned stub from the running macOS after a macOS update. Its container and the
/// Store partition stay as they are: no partition is resized, created or deleted.
pub(crate) fn refresh(req: &PrivilegedOpRequest, transfer: &PinnedDir, owner: u32) -> Result<String> {
    let _lock = transaction_lock()?;
    let cancel = CancelFlag::watch_transfer(&transfer.path)?;
    let snapshot = Scratch::new()?;
    let (h, reviewed) = crate::dedicated_update::authorized(req, transfer, &snapshot.0, owner)?;
    let Some(StubFirmwareSource::LocalHost { host_recovery_dev, .. }) = reviewed.refresh.as_ref().map(|r| &r.source) else {
        return Err(refused("no reviewed local firmware source"));
    };
    let recovery = disk_info(host_recovery_dev)?;
    if !recovery.internal
        || recovery.container != h.boot_volume.container
        || !valid_uuid(&recovery.uuid)
        || !recovery.mount_point.is_empty() && !recovery.read_only
    {
        return Err(refused("host Recovery is unavailable for read-only access"));
    }
    let admin = elevated::console_admin(owner)?;
    let plan = reviewed.stub_plan(&admin);
    let macos = booted_system(&h)?.device.clone();
    let phase = format!("Refreshing macOS {} firmware", h.macos_version);
    cancel.check()?;
    // Before any volume changes: this proves the owner password, and a stub that is being
    // rebuilt is never the startup disk.
    crate::progress_stream::emit(25, &phase, "Keeping macOS as the startup disk meanwhile");
    elevated::bless_stub_as_startup_disk(Path::new("/"), &admin, false)?;
    if inspect_host(false)?.default_boot_device.as_deref() != Some(&format!("/dev/{macos}")) {
        return Err(refused("macOS could not be kept as the startup disk; nothing was changed"));
    }
    crate::dedicated_update::recheck(&reviewed)?;
    cancel.check()?;
    let mut mounts = Vec::new();
    let result = (|| {
        crate::progress_stream::emit(30, &phase, "Starting a new MakepadOS volume group");
        let (host, _) = inspect_target(&reviewed.stub.container_ref)?;
        let c = unique(host.containers.iter().filter(|c| c.reference == reviewed.stub.container_ref), "missing stub")?;
        restart_volume_group(c, &plan.stub_name)?;
        let host = inspect_host(false)?;
        let mut w = mint_resume_witness(&host, &inspect_dedicated_layout(&host)?, &plan)?;
        populate(&plan, &mut w, &snapshot.0, &req.nonce, owner, &mut mounts, &cancel)
    })();
    result.map_err(|cause| {
        let cleanup = (|| {
            for m in mounts.iter_mut().rev() {
                m.release()?;
            }
            let current = disk_info(&recovery.device)?;
            if current.uuid != recovery.uuid || current.mount_point != recovery.mount_point {
                return Err(refused("host Recovery release could not be verified"));
            }
            restore(&admin, &macos)
        })();
        refused(&match cleanup {
            Ok(()) => format!("Firmware update stopped: {cause}. macOS is the startup disk. Choose Finish Setup to try again."),
            Err(e) => format!("Firmware update stopped: {cause}. The startup disk is unverified ({e}): choose Macintosh HD in System Settings › Startup Disk."),
        })
    })
}

pub(crate) fn install(req: &PrivilegedOpRequest, transfer: &PinnedDir, owner: u32) -> Result<String> {
    let _lock = transaction_lock()?;
    let cancel = CancelFlag::watch_transfer(&transfer.path)?;
    let snapshot = Scratch::new()?;
    let digest = elevated::phase1_transfer_digest(&transfer.path, Some(&snapshot.0), owner)?;
    if req.staging_digest.as_deref() != Some(&digest) {
        return Err(refused("Phase 1 transfer changed since review"));
    }
    let reviewed = inspect_host(false)?;
    elevated::validate(req, &reviewed)?;
    let plan = snapshot_plan(&snapshot.0, req, &reviewed)?;
    let before = inspect_host(false)?;
    elevated::validate(req, &before)?;
    plan.recheck(&before, &inspect_resize_limits(&before)?)?;
    let before_parts = inspect_dedicated_layout(&before)?;
    let local_recovery = match &plan.firmware_source {
        StubFirmwareSource::LocalHost { host_recovery_dev, .. } => {
            let info = disk_info(host_recovery_dev)?;
            if !info.internal
                || info.container != before.boot_volume.container
                || !valid_uuid(&info.uuid)
                || !info.mount_point.is_empty() && !info.read_only
            {
                return Err(refused("host Recovery is unavailable for read-only access"));
            }
            Some(info)
        }
        _ => None,
    };
    let resuming = plan.new_boot_store_bytes == container(&before)?.ceiling;
    let (resize, mut w) = if resuming {
        crate::progress_stream::emit(68, "Using existing MakepadOS partition", "Skipping disk resize — populating stub volumes");
        // What an interrupted firmware refresh left still names the old group's LocalPolicy.
        let stale = find_existing_empty_stub(&before, &before_parts, &plan.stub_name).map(|(c, ..)| c).filter(|c| {
            c.volumes.iter().any(|v| v.roles == ["Data"] && custom_boot_policy(&v.uuid).unwrap_or(false))
        });
        let restarted = match stale {
            Some(c) => {
                restart_volume_group(c, &plan.stub_name)?;
                Some(inspect_host(false)?)
            }
            None => None,
        };
        (Ok(()), mint_resume_witness(restarted.as_ref().unwrap_or(&before), &before_parts, &plan)?)
    } else {
        let new_size = format!("{}B", plan.new_boot_store_bytes);
        let stub_size = format!("{}B", plan.stub_size_bytes);
        let store_size = format!("{}B", plan.store_bytes);
        let store_format = format!("%{}%", store_type_guid());
        let mut args = vec!["apfs", "resizeContainer", &plan.boot_store, &new_size, "APFS", &plan.stub_name, &stub_size];
        if plan.store_bytes > 0 {
            args.extend([store_format.as_str(), STORE_NAME, store_size.as_str()]);
        }
        cancel.check()?;
        let resize = crate::progress_stream::run_diskutil_streaming(&args, 25, 68, "Shrinking Macintosh HD", &cancel);
        let discover = || -> Result<_> {
            let after = inspect_host(false)?;
            let parts = inspect_dedicated_layout(&after)?;
            mint_rollback_witness(&before, &before_parts, &after, &parts, &plan)
        };
        let w = match discover() {
            Ok(w) => w,
            Err(_) if matches!(resize, Err(InstallerError::Cancelled)) => {
                if inspect_dedicated_layout(&inspect_host(false)?)? == before_parts {
                    return Err(InstallerError::Cancelled);
                }
                return Err(refused("Resize cancelled while partition table changed; rescan the physical disk."));
            }
            Err(e) => return Err(refused(&format!("Resize result: {resize:?}. No rollback witness: {e}. Rescan disk."))),
        };
        (resize, w)
    };
    let mut mounts = Vec::new();
    let result = resize.and_then(|()| populate(&plan, &mut w, &snapshot.0, &req.nonce, owner, &mut mounts, &cancel));
    if let Err(cause) = result {
        let cleanup = (|| {
            for m in mounts.iter_mut().rev() {
                m.release()?;
            }
            if let Some(original) = local_recovery {
                let current = disk_info(&original.device)?;
                if current.uuid != original.uuid || current.mount_point != original.mount_point {
                    return Err(refused("host Recovery release could not be verified"));
                }
            }
            if resuming {
                if w.blessed_attempted {
                    restore(&plan.admin_user, &w.boot_sys_device)?;
                }
                return Ok(());
            }
            rollback(&w, &plan.admin_user, container(&before)?.ceiling)
        })();
        return match cleanup {
            Ok(()) if resuming => Err(refused(&format!("Phase 1 failed: {cause}. Existing partition layout preserved. Choose Finish Setup to retry."))),
            Ok(()) => Err(refused(&format!("Phase 1 failed: {cause}. Restored the startup disk and reclaimed the partitions."))),
            Err(e) => Err(refused(&format!("Phase 1 failed: {cause}. Rollback stopped: {e}. Rescan the physical disk."))),
        };
    }
    result
}
