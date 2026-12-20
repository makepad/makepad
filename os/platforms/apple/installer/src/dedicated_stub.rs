//! Phase 1 inventory, reviewed sizes, and ownership of a dedicated boot container.
use crate::{apfs::*, host::*, staging::ActivationSummary, CancelFlag, InstallerError, ProgressEvent, Result};
use std::path::Path;

pub use crate::staging::{generate_go_trampoline, generate_step2_script, Step2Params};
#[cfg(unix)]
pub use crate::staging::{populate_from_local_host, FirmwareRoots};
#[cfg(feature = "ipsw-fetch")]
pub use crate::stub::populate_from_ipsw_range;

pub(crate) fn refused(msg: &str) -> InstallerError {
    InstallerError::ElevatedRejected(msg.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StubFirmwareSource {
    LocalHost { host_vg_uuid: String, host_recovery_dev: String, active_nsih: String },
    IpswRange { url: String, board_config: String },
}

#[derive(Clone, Debug)]
pub struct DedicatedStubRequest {
    pub stub_name: String,
    pub stub_gib: u64,
    pub store_gib: u64,
    pub firmware_source: StubFirmwareSource,
    pub admin_user: String,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub store: Option<VerifiedPayload>,
}

#[derive(Clone, Debug)]
pub struct DedicatedStubPlan {
    pub stub_name: String,
    pub stub_size_bytes: u64,
    pub store_bytes: u64,
    pub boot_store: String,
    pub new_boot_store_bytes: u64,
    pub container_fingerprint: [u8; 32],
    pub firmware_source: StubFirmwareSource,
    pub admin_user: String,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub store: Option<VerifiedPayload>,
    pub simulated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallStubPlan {
    pub partition_uuid: String,
    pub stub: StubContainerInfo,
    pub store: Option<StorePartitionInfo>,
    pub boot_store: String,
    pub restore_macos_default_boot: bool,
    pub reclaim_to_boot_container: bool,
    pub container_fingerprint: [u8; 32],
}

pub(crate) fn valid_nsih(hash: &str) -> bool {
    hash.len() == 96 && hash.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

pub(crate) fn host_active_nsih(h: &HostInfo) -> Result<String> {
    if !valid_uuid(&h.boot_volume.group) {
        return Err(refused("invalid host volume group"));
    }
    let active = if h.simulated {
        crate::sim::active_nsih().into()
    } else {
        std::fs::read_to_string(Path::new("/System/Volumes/Preboot").join(&h.boot_volume.group).join("boot/active"))?
    };
    let active_nsih = active.trim().to_owned();
    if !valid_nsih(&active_nsih) {
        return Err(refused("invalid active boot manifest hash"));
    }
    Ok(active_nsih)
}

pub fn local_firmware_source(h: &HostInfo) -> Result<StubFirmwareSource> {
    let c = crate::stub::container(h)?;
    let rec = unique(c.volumes.iter().filter(|v| v.roles == ["Recovery"]), "cannot identify host Recovery")?;
    let active_nsih = host_active_nsih(h)?;
    Ok(StubFirmwareSource::LocalHost {
        host_vg_uuid: h.boot_volume.group.clone(),
        host_recovery_dev: rec.device.clone(),
        active_nsih,
    })
}

pub(crate) fn unique<T>(mut iter: impl Iterator<Item = T>, msg: &str) -> Result<T> {
    let first = iter.next().ok_or_else(|| refused(msg))?;
    if iter.next().is_some() {
        return Err(refused(msg));
    }
    Ok(first)
}

/// Already-carved empty MakepadOS stub container (and optional adjacent Store)
/// ready to finish Phase 1 without shrinking `Macintosh HD` again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingEmptyStub {
    pub stub_name: String,
    pub container_ref: String,
    pub stub_bytes: u64,
    pub store_bytes: u64,
}

fn is_unblessed_partial_stub(host: &HostInfo, c: &ApfsContainer, stub_name: &str) -> bool {
    if host.simulated || !(1..=4).contains(&c.volumes.len()) { return false; }
    let data_name = format!("{stub_name}-Data");
    let primary = c.volumes.iter().find(|v| {
        (v.roles == ["Data"] || v.roles.is_empty()) && (v.name == data_name || v.name == stub_name)
    });
    let Some(primary) = primary else { return false };
    let all_ok = c.volumes.iter().all(|v| {
        stub_volume_protected_reason(v, c, &host.boot_volume, true).is_none()
            && (v.device == primary.device
                || (v.roles == ["System"] && v.name == stub_name)
                || (v.roles == ["Preboot"] && v.name == "Preboot")
                || (v.roles == ["Recovery"] && v.name == "Recovery"))
    });
    if !all_ok { return false; }
    // A complete stub whose LocalPolicy carries `coih` finished its Recovery step. With fewer
    // volumes it is what an interrupted firmware refresh left, and setup can finish it.
    #[cfg(target_os = "macos")]
    if c.volumes.len() == 4 && custom_boot_policy(&primary.uuid).unwrap_or(false) {
        return false;
    }
    true
}

/// Whether the volume group's LocalPolicy carries a custom boot image hash (`coih`), which
/// `kmutil configure-boot` writes in paired Recovery.
#[cfg(target_os = "macos")]
pub(crate) fn custom_boot_policy(group: &str) -> std::io::Result<bool> {
    let policy = Path::new("/System/Volumes/iSCPreboot").join(group).join("LocalPolicy");
    for entry in std::fs::read_dir(policy)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry.path().extension().is_some_and(|x| x == "img4")
            && std::fs::read(entry.path())?.windows(4).any(|w| w == b"coih")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Inspects `host` for an already-carved empty or incomplete stub beside `Macintosh HD`.
pub fn inspect_any_existing_empty_stub(host: &HostInfo) -> Option<ExistingEmptyStub> {
    let parts = inspect_dedicated_layout(host).ok()?;
    let boot = crate::stub::container(host).ok()?;
    let at = parts.iter().position(|p| p.device == boot.store && p.content == "Apple_APFS")?;
    let stub_dev = parts.get(at + 1)?.device.as_str();
    let stub_c = host.containers.iter().find(|c| c.store == stub_dev)?;
    let name: String = if let Some(s) = stub_c.volumes.iter().find(|v| v.roles == ["System"]) {
        s.name.clone()
    } else if let Some(d) = stub_c.volumes.iter().find(|v| v.name.ends_with("-Data")) {
        d.name.trim_end_matches("-Data").to_string()
    } else {
        stub_c.volumes.first()?.name.clone()
    };
    let (c, sp, store) = find_existing_empty_stub(host, &parts, &name)?;
    Some(ExistingEmptyStub { stub_name: name, container_ref: c.reference.clone(), stub_bytes: sp.size, store_bytes: store.map_or(0, |s| s.size) })
}

pub(crate) fn find_existing_empty_stub<'a>(
    host: &'a HostInfo,
    parts: &'a [PhysicalPartition],
    stub_name: &str,
) -> Option<(&'a ApfsContainer, &'a PhysicalPartition, Option<&'a PhysicalPartition>)> {
    let boot = crate::stub::container(host).ok()?;
    let at = parts.iter().position(|p| p.device == boot.store && p.content == "Apple_APFS")?;
    let boot_part = &parts[at];
    let stub_part = parts
        .get(at + 1)
        .filter(|p| p.whole_disk == boot_part.whole_disk && p.content == "Apple_APFS" && p.size <= MAX_STUB_CONTAINER_BYTES)?;
    let stub_c = host.containers.iter().find(|c| {
        c.store == stub_part.device
            && c.reference != boot.reference
            && c.ceiling <= MAX_STUB_CONTAINER_BYTES
            && ((c.volumes.len() == 1
                && c.volumes[0].name == stub_name
                && c.volumes[0].roles.is_empty()
                && c.volumes[0].used < (32 << 20)
                && check_member(&c.volumes[0], c, &host.boot_volume).is_ok())
                || is_unblessed_partial_stub(host, c, stub_name))
    })?;
    let store_part = parts
        .get(at + 2)
        .filter(|s| s.whole_disk == boot_part.whole_disk && s.content.eq_ignore_ascii_case(&store_type_guid()));
    Some((stub_c, stub_part, store_part))
}

pub fn plan_dedicated_stub(host: &HostInfo, limits: &ResizeLimits, req: &DedicatedStubRequest) -> Result<DedicatedStubPlan> {
    let c = crate::stub::container(host)?;
    check_container(c, &host.boot_volume, &req.stub_name)?;
    if !host.supported_apple_silicon
        || whole_of(&c.store).is_none()
        || req.stub_name.contains(' ')
        || req.stub_name.eq_ignore_ascii_case(STORE_NAME)
        || req.admin_user.is_empty()
        || req.admin_user.starts_with('-')
        || !req.admin_user.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(refused("invalid internal disk, stub name or Machine Owner"));
    }
    let live_limits = if host.simulated { limits.clone() } else { inspect_resize_limits(host)? };
    if !host.simulated
        && (live_limits.current_size != limits.current_size || live_limits.maximum_size != limits.maximum_size)
    {
        return Err(refused("container size changed since scan — click Back to refresh"));
    }
    let parts = inspect_dedicated_layout(host)?;
    let existing = find_existing_empty_stub(host, &parts, &req.stub_name);
    let data_name = format!("{}-Data", req.stub_name);
    check_volume_name(&data_name)?;
    if existing.is_none() {
        if req.store_gib != 0
            && parts
                .iter()
                .any(|p| p.content.eq_ignore_ascii_case(&store_type_guid()) || p.name.eq_ignore_ascii_case(STORE_NAME))
        {
            return Err(refused("the boot disk already has a MakepadOS Store partition"));
        }
        if host
            .containers
            .iter()
            .flat_map(|c| &c.volumes)
            .any(|v| v.name.eq_ignore_ascii_case(&req.stub_name) || v.name.eq_ignore_ascii_case(&data_name))
        {
            return Err(refused("a proposed volume name is already in use"));
        }
    }
    let system = unique(
        c.volumes.iter().filter(|v| v.roles == ["System"] && v.group == host.boot_volume.group),
        "cannot resolve booted macOS System volume",
    )?;
    let default_dev = host.default_boot_device.as_deref().and_then(|s| s.strip_prefix("/dev/"));
    let default_is_existing_stub = existing
        .is_some_and(|(sc, _, _)| default_dev.is_none() || default_dev.and_then(whole_of) == Some(sc.reference.as_str()));
    if default_dev != Some(system.device.as_str()) && !default_is_existing_stub {
        return Err(refused("select the booted macOS installation as the startup disk before installing"));
    }
    match &req.firmware_source {
        StubFirmwareSource::LocalHost { .. } if req.firmware_source != local_firmware_source(host)? => {
            return Err(refused("host firmware or Recovery identity changed"));
        }
        StubFirmwareSource::IpswRange { url, board_config } => {
            if !cfg!(feature = "ipsw-fetch")
                || host.target.is_empty()
                || !board_config.eq_ignore_ascii_case(&host.target)
            {
                return Err(refused("IPSW support or matching board configuration unavailable"));
            }
            crate::host::check_url(url, None)?;
            host_active_nsih(host)?;
        }
        _ => {}
    }
    if req.raw.kind != PayloadKind::Stage1Raw
        || req.macho.as_ref().is_some_and(|p| p.kind != PayloadKind::Stage1Macho)
        || req.kernel.as_ref().is_some_and(|p| p.kind != PayloadKind::KernelImage16k)
        || req.store.as_ref().is_some_and(|p| p.kind != PayloadKind::StoreImage)
    {
        return Err(InstallerError::InvalidPayload("unexpected payload kind".into()));
    }
    let (new_boot_store_bytes, stub_size_bytes, store_bytes) = if let Some((_, stub_p, store_p)) = existing {
        (c.ceiling, stub_p.size, store_p.map_or(0, |s| s.size))
    } else {
        (live_limits.new_boot_size(c, req.stub_gib, req.store_gib)?, req.stub_gib << 30, req.store_gib << 30)
    };
    if req.store.is_some() && store_bytes == 0 {
        return Err(refused("the reviewed layout has no MakepadOS-Store partition"));
    }
    Ok(DedicatedStubPlan {
        stub_name: req.stub_name.clone(),
        stub_size_bytes,
        store_bytes,
        new_boot_store_bytes,
        boot_store: c.store.clone(),
        container_fingerprint: container_fingerprint(c, &host.boot_volume),
        firmware_source: req.firmware_source.clone(),
        admin_user: req.admin_user.clone(),
        raw: req.raw.clone(),
        macho: req.macho.clone(),
        kernel: req.kernel.clone(),
        store: req.store.clone(),
        simulated: host.simulated,
    })
}

impl DedicatedStubPlan {
    pub(crate) fn recheck(&self, host: &HostInfo, limits: &ResizeLimits) -> Result<()> {
        let fresh = plan_dedicated_stub(
            host,
            limits,
            &DedicatedStubRequest {
                stub_name: self.stub_name.clone(),
                stub_gib: self.stub_size_bytes >> 30,
                store_gib: self.store_bytes >> 30,
                firmware_source: self.firmware_source.clone(),
                admin_user: self.admin_user.clone(),
                raw: self.raw.clone(),
                macho: self.macho.clone(),
                kernel: self.kernel.clone(),
                store: self.store.clone(),
            },
        )?;
        if fresh.container_fingerprint != self.container_fingerprint
            || fresh.boot_store != self.boot_store
            || fresh.new_boot_store_bytes != self.new_boot_store_bytes
            || fresh.stub_size_bytes != self.stub_size_bytes
            || fresh.store_bytes != self.store_bytes
            || fresh.simulated != self.simulated
        {
            return Err(refused("reviewed allocation or boot identity changed"));
        }
        Ok(())
    }
}

/// A BSD device number can be recycled. Require both a new APFS reference and a new GPT UUID,
/// and adjacency to the reviewed physical store in the partition map.
pub(crate) fn discover_new<'a>(
    before: &HostInfo,
    previous: &[PhysicalPartition],
    after: &'a HostInfo,
    parts: &'a [PhysicalPartition],
    plan: &DedicatedStubPlan,
) -> Result<(&'a ApfsContainer, Option<&'a PhysicalPartition>)> {
    let boot = crate::stub::container(after)?;
    let new_part = |p: &PhysicalPartition| !previous.iter().any(|old| old.uuid == p.uuid || old.device == p.device);
    let at = parts
        .iter()
        .position(|p| p.device == plan.boot_store && p.content == "Apple_APFS")
        .ok_or_else(|| refused("boot partition missing after resize"))?;
    let old =
        previous.iter().find(|p| p.device == plan.boot_store).ok_or_else(|| refused("missing original boot store"))?;
    if !before.boot_volume.internal
        || after.boot_volume != before.boot_volume
        || parts[at].uuid != old.uuid
        || boot.ceiling != plan.new_boot_store_bytes
        || boot.store != plan.boot_store
    {
        return Err(refused("boot store identity or size changed"));
    }
    let p = parts
        .get(at + 1)
        .filter(|p| new_part(p) && p.whole_disk == old.whole_disk && p.content == "Apple_APFS")
        .ok_or_else(|| refused("cannot identify newly allocated APFS partition"))?;
    let matches_size = |n: u64, wanted: u64| n.abs_diff(wanted) < RESIZE_ALIGN_BYTES;
    let c = unique(
        after.containers.iter().filter(|c| {
            c.store == p.device
                && c.reference != boot.reference
                && !before.containers.iter().any(|old| old.reference == c.reference || old.store == c.store)
                && matches_size(c.ceiling, plan.stub_size_bytes)
                && c.ceiling <= MAX_STUB_CONTAINER_BYTES
        }),
        "ambiguous new stub container",
    )?;
    if !matches_size(p.size, plan.stub_size_bytes)
        || c.volumes.len() != 1
        || c.volumes[0].name != plan.stub_name
        || !c.volumes[0].roles.is_empty()
    {
        return Err(refused("new partition layout differs from the reviewed allocation"));
    }
    check_member(&c.volumes[0], c, &after.boot_volume)?;
    let store = if plan.store_bytes == 0 {
        None
    } else {
        Some(
            parts
                .get(at + 2)
                .filter(|s| {
                    new_part(s)
                        && s.whole_disk == old.whole_disk
                        && s.content.eq_ignore_ascii_case(&store_type_guid())
                        // DiskManagement carves a 128 MiB Apple_Boot companion out of custom >128 MiB partitions.
                        && s.size <= plan.store_bytes + RESIZE_ALIGN_BYTES
                        && s.size.saturating_add(256 << 20) >= plan.store_bytes
                })
                .ok_or_else(|| refused("cannot identify adjacent MakepadOS Store partition"))?,
        )
    };
    Ok((c, store))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinnedNewStore {
    pub(crate) device: String,         // Dynamically discovered, e.g. "disk0s5"
    pub(crate) partition_uuid: String, // Fresh GPT DiskUUID
    pub(crate) actual_size: u64,       // Exact GPT Size observed in discover_new()
}

/// Non-serializable in-process capability minted ONLY immediately after `resizeContainer`
/// + `discover_new()` inside the elevated Phase 1 child. Never constructed from IPC/JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Phase1RollbackWitness {
    pub(crate) boot_container_ref: String,    // e.g. "disk3"
    pub(crate) boot_store: String,            // e.g. "disk0s2"
    pub(crate) boot_partition_uuid: String,   // Unchanged GPT DiskUUID of boot_store
    pub(crate) boot_whole_disk: String,       // e.g. "disk0"
    pub(crate) boot_sys_device: String,       // Booted macOS System device (e.g. "disk3s1")
    pub(crate) expected_boot_ceiling: u64,    // plan.new_boot_store_bytes
    pub(crate) stub_name: String,             // plan.stub_name (e.g. "MakepadOS")
    pub(crate) stub_container_ref: String,    // Fresh ContainerReference (e.g. "disk4")
    pub(crate) stub_physical_store: String,   // Fresh physical store (e.g. "disk0s4")
    pub(crate) stub_partition_uuid: String,   // Fresh GPT DiskUUID of stub_physical_store
    pub(crate) stub_actual_part_size: u64,    // Exact GPT Size observed in discover_new()
    pub(crate) stub_actual_ceiling: u64,      // Exact APFS ceiling observed in discover_new()
    pub(crate) stub_initial_sys_uuid: String, // VolumeUUID of initial disk4s1
    pub(crate) store_partition: Option<PinnedNewStore>,
    pub(crate) before_container_refs: std::collections::BTreeSet<String>,
    pub(crate) before_store_devices: std::collections::BTreeSet<String>,
    pub(crate) before_partition_uuids: std::collections::BTreeSet<String>,
    pub(crate) before_partition_devices: std::collections::BTreeSet<String>,
    pub(crate) blessed_attempted: bool, // Set true right before invoking `bless --setBoot`
}

pub(crate) fn mint_rollback_witness(
    before_host: &HostInfo,
    before_parts: &[PhysicalPartition],
    after_host: &HostInfo,
    after_parts: &[PhysicalPartition],
    plan: &DedicatedStubPlan,
) -> Result<Phase1RollbackWitness> {
    let (target, store) = discover_new(before_host, before_parts, after_host, after_parts, plan)?;
    let boot = crate::stub::container(before_host)?;
    let part = unique(before_parts.iter().filter(|p| p.device == boot.store), "ambiguous boot partition")?;
    let stub = unique(after_parts.iter().filter(|p| p.device == target.store), "ambiguous stub partition")?;
    let system = booted_system(before_host)?;
    let witness = Phase1RollbackWitness {
        boot_container_ref: boot.reference.clone(),
        boot_store: boot.store.clone(),
        boot_partition_uuid: part.uuid.clone(),
        boot_whole_disk: part.whole_disk.clone(),
        boot_sys_device: system.device.clone(),
        expected_boot_ceiling: plan.new_boot_store_bytes,
        stub_name: plan.stub_name.clone(),
        stub_container_ref: target.reference.clone(),
        stub_physical_store: target.store.clone(),
        stub_partition_uuid: stub.uuid.clone(),
        stub_actual_part_size: stub.size,
        stub_actual_ceiling: target.ceiling,
        stub_initial_sys_uuid: target.volumes.iter().find(|v| v.roles == ["Data"] || v.roles.is_empty()).unwrap_or(&target.volumes[0]).uuid.clone(),
        store_partition: store.map(|s| PinnedNewStore { device: s.device.clone(), partition_uuid: s.uuid.clone(), actual_size: s.size }),
        before_container_refs: before_host.containers.iter().map(|c| c.reference.clone()).collect(),
        before_store_devices: before_host.containers.iter().map(|c| c.store.clone()).collect(),
        before_partition_uuids: before_parts.iter().map(|p| p.uuid.to_ascii_uppercase()).collect(),
        before_partition_devices: before_parts.iter().map(|p| p.device.clone()).collect(),
        blessed_attempted: false,
    };
    check_rollback_stub_container(&witness, after_host, after_parts)?;
    Ok(witness)
}

/// Builds a verified Phase 1 witness for an already-allocated empty stub container
/// (skipping `resizeContainer`), pinning every identity with the exact same guards.
pub(crate) fn mint_resume_witness(
    host: &HostInfo,
    parts: &[PhysicalPartition],
    plan: &DedicatedStubPlan,
) -> Result<Phase1RollbackWitness> {
    let (target, stub, store) = find_existing_empty_stub(host, parts, &plan.stub_name)
        .ok_or_else(|| refused("cannot identify existing empty MakepadOS stub container"))?;
    let boot = crate::stub::container(host)?;
    let bp = unique(parts.iter().filter(|p| p.device == boot.store), "ambiguous boot partition")?;
    let system = booted_system(host)?;
    let exclude = |dev: &str| dev == stub.device || store.is_some_and(|s| s.device == dev);
    let witness = Phase1RollbackWitness {
        boot_container_ref: boot.reference.clone(),
        boot_store: boot.store.clone(),
        boot_partition_uuid: bp.uuid.clone(),
        boot_whole_disk: bp.whole_disk.clone(),
        boot_sys_device: system.device.clone(),
        expected_boot_ceiling: boot.ceiling,
        stub_name: plan.stub_name.clone(),
        stub_container_ref: target.reference.clone(),
        stub_physical_store: target.store.clone(),
        stub_partition_uuid: stub.uuid.clone(),
        stub_actual_part_size: stub.size,
        stub_actual_ceiling: target.ceiling,
        stub_initial_sys_uuid: target.volumes.iter().find(|v| v.roles == ["Data"] || v.roles.is_empty()).unwrap_or(&target.volumes[0]).uuid.clone(),
        store_partition: store.map(|s| PinnedNewStore { device: s.device.clone(), partition_uuid: s.uuid.clone(), actual_size: s.size }),
        before_container_refs: host.containers.iter().filter(|c| c.reference != target.reference).map(|c| c.reference.clone()).collect(),
        before_store_devices: host.containers.iter().filter(|c| c.store != target.store).map(|c| c.store.clone()).collect(),
        before_partition_uuids: parts.iter().filter(|p| !exclude(&p.device)).map(|p| p.uuid.to_ascii_uppercase()).collect(),
        before_partition_devices: parts.iter().filter(|p| !exclude(&p.device)).map(|p| p.device.clone()).collect(),
        blessed_attempted: false,
    };
    check_rollback_stub_container(&witness, host, parts)?;
    Ok(witness)
}

/// Verifies no unexpected partitions were added by DiskManagement (allowing at most
/// one 128–256 MiB `Apple_Boot` companion partition immediately after `MakepadOS-Store`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn check_added_partitions(parts: &[PhysicalPartition], w: &Phase1RollbackWitness) -> Result<()> {
    let added: Vec<_> = parts.iter().filter(|p| !w.before_partition_devices.contains(&p.device)).collect();
    let expected = 1 + usize::from(w.store_partition.is_some());
    if added.len() == expected {
        return Ok(());
    }
    if w.store_partition.is_some()
        && added.len() == expected + 1
        && added.iter().filter(|p| p.content == "Apple_Boot" && p.size <= (256 << 20)).count() == 1
    {
        return Ok(());
    }
    Err(refused("DiskManagement created an unexpected additional partition"))
}

pub(crate) fn booted_system(h: &HostInfo) -> Result<&ApfsVolume> {
    unique(
        crate::stub::container(h)?.volumes.iter().filter(|v| {
            v.roles == ["System"]
                && v.group.eq_ignore_ascii_case(&h.boot_volume.group)
                && (v.device == h.boot_volume.device || h.boot_volume.device.starts_with(&format!("{}s", v.device)))
        }),
        "cannot identify the running System volume",
    )
}

pub(crate) fn check_rollback_stub_container(
    witness: &Phase1RollbackWitness,
    now_host: &HostInfo,
    now_parts: &[PhysicalPartition],
) -> Result<()> {
    use std::collections::BTreeSet;
    let w = witness;
    let boot = unique(
        now_host.containers.iter().filter(|c| c.reference == now_host.boot_volume.container),
        "ambiguous boot container",
    )?;
    if !valid_boot_anchor(&now_host.boot_volume)
        || boot.reference != w.boot_container_ref
        || boot.store != w.boot_store
        || boot.ceiling != w.expected_boot_ceiling
        || whole_of(&boot.store) != Some(&w.boot_whole_disk)
        || booted_system(now_host)?.device != w.boot_sys_device
    {
        return Err(refused("running macOS identity changed during Phase 1"));
    }
    let fresh = |device: &str, uuid: &str| {
        whole_of(device) == Some(&w.boot_whole_disk)
            && valid_uuid(uuid)
            && !w.before_store_devices.contains(device)
            && !w.before_partition_devices.contains(device)
            && !w.before_partition_uuids.contains(&uuid.to_ascii_uppercase())
            && device != w.boot_store
            && !uuid.eq_ignore_ascii_case(&w.boot_partition_uuid)
            && now_parts.iter().filter(|p| p.device == device || p.uuid.eq_ignore_ascii_case(uuid)).count() == 1
    };
    let (at, bp) =
        unique(now_parts.iter().enumerate().filter(|(_, p)| p.device == w.boot_store), "ambiguous boot store")?;
    let part = now_parts.get(at + 1).ok_or_else(|| refused("missing adjacent stub partition"))?;
    if w.before_container_refs.contains(&w.stub_container_ref)
        || w.stub_container_ref == boot.reference
        || !valid_disk_ref(&w.stub_container_ref)
        || !fresh(&w.stub_physical_store, &w.stub_partition_uuid)
        || bp.uuid != w.boot_partition_uuid
        || bp.whole_disk != w.boot_whole_disk
        || bp.content != "Apple_APFS"
        || part.whole_disk != w.boot_whole_disk
        || part.device != w.stub_physical_store
        || part.uuid != w.stub_partition_uuid
        || part.content != "Apple_APFS"
        || part.size != w.stub_actual_part_size
        || !(1..=MAX_STUB_CONTAINER_BYTES).contains(&part.size)
    {
        return Err(refused("rollback partition identity or adjacency changed"));
    }
    if let Some(s) = &w.store_partition {
        let p = now_parts.get(at + 2).ok_or_else(|| refused("missing adjacent Store"))?;
        if !fresh(&s.device, &s.partition_uuid)
            || s.device == part.device
            || s.partition_uuid.eq_ignore_ascii_case(&part.uuid)
            || p.whole_disk != w.boot_whole_disk
            || p.device != s.device
            || p.uuid != s.partition_uuid
            || !p.content.eq_ignore_ascii_case(&store_type_guid())
            || p.size != s.actual_size
            || now_host.containers.iter().any(|c| c.store == s.device)
        {
            return Err(refused("rollback Store identity changed"));
        }
    }
    let c = unique(
        now_host.containers.iter().filter(|c| c.reference == w.stub_container_ref || c.store == w.stub_physical_store),
        "ambiguous rollback target",
    )?;
    if c.reference != w.stub_container_ref
        || c.store != w.stub_physical_store
        || c.ceiling != w.stub_actual_ceiling
        || !(1..=MAX_STUB_CONTAINER_BYTES).contains(&c.ceiling)
        || !(1..=4).contains(&c.volumes.len())
    {
        return Err(refused("rollback target differs from the newly created APFS container"));
    }
    let init = unique(
        c.volumes.iter().filter(|v| v.uuid.eq_ignore_ascii_case(&w.stub_initial_sys_uuid)),
        "initial stub volume changed",
    )?;
    let data_name = format!("{}-Data", w.stub_name);
    let init_is_data = init.roles == ["Data"] && (init.name == w.stub_name || init.name == data_name);
    let init_is_sys = init.roles == ["System"] && init.name == w.stub_name;
    let init_unroled = init.roles.is_empty() && (init.name == w.stub_name || init.name == data_name);
    if !(init_is_data || init_is_sys || init_unroled) {
        return Err(refused("initial volume name or role changed"));
    }
    let mut ids = BTreeSet::new();
    let mut devices = BTreeSet::new();
    let mut roles = BTreeSet::new();
    for v in &c.volumes {
        if let Some(reason) = stub_volume_protected_reason(v, c, &now_host.boot_volume, v.device == init.device) {
            return Err(refused(reason));
        }
        if !ids.insert(v.uuid.to_ascii_uppercase()) || !devices.insert(&v.device) || !roles.insert(&v.roles) {
            return Err(refused("duplicate stub volume identity or role"));
        }
        if v.device != init.device {
            let paired = if init_is_data {
                v.roles == ["System"] && v.name == w.stub_name
            } else {
                v.roles == ["Data"] && v.name == data_name
            };
            if !(paired && !v.group.is_empty() && v.group.eq_ignore_ascii_case(&init.group)
                || v.roles == ["Recovery"]
                || v.roles == ["Preboot"])
            {
                return Err(refused("unexpected rollback volume"));
            }
        }
    }
    Ok(())
}

pub(crate) fn stub_info(c: &ApfsContainer, boot: &VolumeInfo) -> Result<StubContainerInfo> {
    let bad =
        || InstallerError::ProtectedTarget { target: c.reference.clone(), reason: "unexpected dedicated stub layout" };
    if !valid_boot_anchor(boot)
        || !valid_disk_ref(&c.reference)
        || c.reference == boot.container
        || c.ceiling == 0
        || c.ceiling > MAX_STUB_CONTAINER_BYTES
        || c.volumes.len() != 4
        || whole_of(&c.store).is_none()
    {
        return Err(bad());
    }
    let one = |role: &str| unique(c.volumes.iter().filter(|v| v.roles == [role]), "missing or duplicate stub role");
    let (sys, data, pb, rec) = (one("System")?, one("Data")?, one("Preboot")?, one("Recovery")?);
    check_member(sys, c, boot)?;
    check_member(data, c, boot)?;
    if sys.group != data.uuid
        || data.group != sys.group
        || sys.group.is_empty()
        || sys.name.contains(' ')
        || pb.sealed
        || rec.sealed
        || sys.sealed
        || data.sealed
        || data.read_only
        || data.name != format!("{}-Data", sys.name)
        || pb.name != "Preboot"
        || rec.name != "Recovery"
        || !pb.group.is_empty()
        || !rec.group.is_empty()
        || sys.mount_point != format!("/Volumes/{}", sys.name)
        || data.mount_point != format!("/Volumes/{}", data.name)
    {
        return Err(bad());
    }
    check_volume_name(&sys.name)?;
    for v in &c.volumes {
        if stub_volume_protected_reason(v, c, boot, false).is_some()
            || c.volumes.iter().filter(|w| w.uuid.eq_ignore_ascii_case(&v.uuid) || w.device == v.device).count() != 1
        {
            return Err(bad());
        }
    }
    Ok(StubContainerInfo {
        container_ref: c.reference.clone(),
        physical_store: c.store.clone(),
        ceiling_bytes: c.ceiling,
        system_device: sys.device.clone(),
        system_name: sys.name.clone(),
        system_uuid: sys.uuid.clone(),
        system_mount: sys.mount_point.clone().into(),
        data_device: data.device.clone(),
        stub_vg_uuid: data.uuid.clone(),
        data_mount: data.mount_point.clone().into(),
        preboot_device: pb.device.clone(),
        recovery_device: rec.device.clone(),
        has_local_policy: false,
        is_default_boot: false,
    })
}

pub(crate) fn diskutil_read(args: &[&str]) -> Result<String> {
    if !cfg!(target_os = "macos") {
        return Err(refused("live APFS inspection requires macOS"));
    }
    let out = std::process::Command::new("/usr/sbin/diskutil").args(args).output()?;
    if !out.status.success() {
        return Err(InstallerError::ToolFailed {
            tool: "diskutil",
            detail: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    String::from_utf8(out.stdout).map_err(|_| refused("invalid diskutil plist encoding"))
}

pub fn inspect_dedicated_layout(h: &HostInfo) -> Result<Vec<PhysicalPartition>> {
    let c = crate::stub::container(h)?;
    check_container(c, &h.boot_volume, DEFAULT_STUB_NAME)?;
    let whole = whole_of(&c.store).ok_or_else(|| refused("invalid boot physical store"))?;
    if h.simulated {
        return Ok(crate::sim::DedicatedDisk::new()?.partitions);
    }
    let parts = parse_diskutil_list(&diskutil_read(&["list", "-plist", whole])?)?;
    let boot =
        unique(parts.iter().filter(|p| p.device == c.store && p.content == "Apple_APFS"), "missing boot partition")?;
    let info = crate::parse_plist(&diskutil_read(&["info", "-plist", &boot.device])?)?;
    if info.get("Internal") != Some(&crate::Plist::Bool(true))
        || info.str("Content") != Some("Apple_APFS")
        || info.str("DiskUUID") != Some(&boot.uuid)
        || info.str("ParentWholeDisk") != Some(whole)
        || info.str("DeviceIdentifier") != Some(&boot.device)
    {
        return Err(refused("unable to pin boot physical store to an internal GPT disk"));
    }
    Ok(parts)
}

pub fn inspect_resize_limits(h: &HostInfo) -> Result<ResizeLimits> {
    let c = crate::stub::container(h)?;
    if h.simulated {
        return parse_resize_limits(&crate::sim::resize_limits_plist(c));
    }
    inspect_dedicated_layout(h)?;
    let apfs = crate::parse_plist(&diskutil_read(&["apfs", "list", "-plist"])?)?;
    let entry = unique(
        apfs.array("Containers").iter().filter(|p| p.str("ContainerReference") == Some(&c.reference)),
        "ambiguous boot APFS container",
    )?;
    let [store] = entry.array("PhysicalStores") else {
        return Err(refused("a single physical store is required"));
    };
    if store.str("DeviceIdentifier") != Some(&c.store) {
        return Err(refused("APFS physical store changed"));
    }
    let volumes = entry.array("Volumes");
    if volumes.is_empty() || volumes.len() != c.volumes.len() {
        return Err(refused("boot volume set changed"));
    }
    for v in volumes {
        if v.get("Locked") != Some(&crate::Plist::Bool(false)) {
            return Err(refused("unlock all boot container volumes before resizing"));
        }
    }
    parse_resize_limits(&diskutil_read(&["apfs", "resizeContainer", &c.store, "limits", "-plist"])?)
}

pub(crate) fn marker(
    stub: &StubContainerInfo,
    p: &PhysicalPartition,
    store: Option<&PhysicalPartition>,
    build: &str,
) -> String {
    use makepad_strict_json::{obj, s};
    obj(vec![
        ("stub_vg_uuid", s(&stub.stub_vg_uuid)),
        ("system_uuid", s(&stub.system_uuid)),
        ("stub_container_store", s(&p.device)),
        ("partition_uuid", s(&p.uuid)),
        ("created_macos_build", s(build)),
        ("store_uuid", s(store.map_or("", |s| &s.uuid))),
        ("store_name", s(store.map_or("", |_| STORE_NAME))),
    ])
    .to_json()
}

pub(crate) fn uninstall_inventory(
    h: &HostInfo,
    c: &ApfsContainer,
    parts: &[PhysicalPartition],
    record: &str,
) -> Result<UninstallStubPlan> {
    use makepad_strict_json::Value;
    let boot = crate::stub::container(h)?;
    let mut stub = stub_info(c, &h.boot_volume)?;
    let p = unique(parts.iter().filter(|p| p.device == c.store), "missing stub GPT entry")?;
    let at = parts.iter().position(|v| v == p).unwrap();
    if at == 0
        || parts[at - 1].device != boot.store
        || parts[at - 1].content != "Apple_APFS"
        || p.content != "Apple_APFS"
        || !valid_uuid(&p.uuid)
        || whole_of(&c.store) != Some(&p.whole_disk)
        || p.whole_disk != parts[at - 1].whole_disk
        || whole_of(&c.store) != whole_of(&boot.store)
    {
        return Err(refused("target is outside the dedicated internal stub partition"));
    }
    let m = makepad_strict_json::parse(record.as_bytes()).map_err(|s| refused(&s))?;
    let get = |key| m.get(key).and_then(Value::as_str);
    if get("stub_vg_uuid") != Some(&stub.stub_vg_uuid)
        || get("system_uuid") != Some(&stub.system_uuid)
        || get("stub_container_store") != Some(&p.device)
        || get("partition_uuid") != Some(&p.uuid)
        || get("created_macos_build").is_none_or(str::is_empty)
    {
        return Err(refused("stub marker differs from reviewed GPT and volume group identities"));
    }
    let store = match (get("store_uuid"), get("store_name")) {
        (Some(""), Some(""))
            if !parts.get(at + 1).is_some_and(|p| p.content.eq_ignore_ascii_case(&store_type_guid())) =>
        {
            None
        }
        (Some(id), Some(STORE_NAME)) if valid_uuid(id) => {
            let part =
                unique(parts.iter().filter(|p| p.uuid.eq_ignore_ascii_case(id)), "missing recorded Store partition")?;
            let store = StorePartitionInfo { partition: part.clone(), stub_group: stub.stub_vg_uuid.clone() };
            check_delete_store_partition(parts, h, &stub, &store)?;
            Some(store)
        }
        _ => return Err(refused("invalid Store ownership marker")),
    };
    check_delete_stub_container(c, &h.boot_volume, &p.content)?;
    let startup = h.default_boot_device.as_deref().and_then(|d| d.strip_prefix("/dev/")).filter(|d| whole_of(d).is_some());
    stub.is_default_boot = startup.is_some_and(|s| whole_of(s) == Some(&c.reference));
    Ok(UninstallStubPlan {
        partition_uuid: p.uuid.clone(),
        restore_macos_default_boot: stub.is_default_boot || startup.is_none(),
        stub,
        store,
        boot_store: boot.store.clone(),
        reclaim_to_boot_container: true,
        container_fingerprint: container_fingerprint(boot, &h.boot_volume),
    })
}

pub fn plan_uninstall_stub_container(h: &HostInfo, stub_ref: &str) -> Result<UninstallStubPlan> {
    if h.simulated {
        return Err(refused("review uninstall on the simulation session that created this stub"));
    }
    #[cfg(target_os = "macos")]
    {
        let c = unique(h.containers.iter().filter(|c| c.reference == stub_ref), "missing or ambiguous stub")?;
        if c.reference == h.boot_volume.container || c.ceiling > MAX_STUB_CONTAINER_BYTES {
            return Err(refused("protected container"));
        }
        let parts = inspect_dedicated_layout(h)?;
        let mut c = c.clone();
        live::refresh_volumes(&mut c)?;
        let stub = stub_info(&c, &h.boot_volume)?;
        let record = crate::staging::read_stub_marker(&stub)?;
        uninstall_inventory(h, &c, &parts, &record)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stub_ref;
        Err(refused("live marker inspection requires macOS"))
    }
}

pub fn execute_dedicated_phase1(
    plan: &DedicatedStubPlan,
    admin_password_pipe: Option<&mut [u8]>,
    cancel: &CancelFlag,
    on_progress: impl FnMut(ProgressEvent),
) -> Result<ActivationSummary> {
    let password = crate::elevated::OwnerPassword::new(admin_password_pipe);
    cancel.check()?;
    if plan.simulated {
        return crate::sim::DedicatedDisk::new()?.install(plan, cancel, on_progress);
    }
    #[cfg(target_os = "macos")]
    return live::prepare_and_invoke(plan, password, cancel, on_progress);
    #[cfg(not(target_os = "macos"))]
    {
        drop(password);
        Err(refused("live Phase 1 requires macOS"))
    }
}

#[cfg(test)]
#[path = "dedicated_stub_tests.rs"]
pub(crate) mod tests;

/// Lend only the booted system's Recovery volume, at a verified read-only mount.
/// A caller-owned mount is never displaced. Temporary directories are removed with
/// rmdir, so a failed unmount cannot recursively erase a mounted filesystem.
#[cfg(target_os = "macos")]
pub fn with_read_only_host_recovery<T>(
    h: &HostInfo,
    source: &StubFirmwareSource,
    copy: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    use std::{fs, os::unix::fs::MetadataExt};
    if h.simulated {
        return Err(refused("simulation cannot mount host Recovery"));
    }
    let fresh = inspect_host(false)?;
    if h.container_fingerprint != fresh.container_fingerprint || &local_firmware_source(&fresh)? != source {
        return Err(refused("host Recovery source changed"));
    }
    let StubFirmwareSource::LocalHost { host_vg_uuid, host_recovery_dev, .. } = source else {
        return Err(refused("local Recovery source required"));
    };
    let original = crate::host::disk_info(host_recovery_dev)?;
    if !original.internal || original.container != fresh.boot_volume.container || !valid_uuid(&original.uuid) {
        return Err(refused("invalid host Recovery identity"));
    }
    let dev = fs::metadata(Path::new("/dev").join(host_recovery_dev))?.rdev();
    let lend = |mount: &Path| {
        let i = crate::host::disk_info(host_recovery_dev)?;
        if !i.read_only || i.uuid != original.uuid || Path::new(&i.mount_point) != mount {
            return Err(refused("host Recovery must be mounted read-only"));
        }
        let root = crate::staging::PinnedDir::open(mount, dev).map_err(crate::staging::PinError::installer)?;
        let group = crate::staging::PinnedDir::open(&root.path.join(host_vg_uuid), dev)
            .map_err(crate::staging::PinError::installer)?;
        copy(&group.path)
    };
    if !original.mount_point.is_empty() {
        return lend(Path::new(&original.mount_point));
    }
    let nonce = crate::PrivilegedOpRequest::new(&fresh, "", DEFAULT_STUB_NAME, "")?.nonce;
    let path = Path::new("/private/tmp").join(format!("makepados-recovery-{nonce}"));
    live::with_private_readonly_mount(host_recovery_dev, &original.uuid, path, lend)
}

#[cfg(target_os = "macos")]
#[path = "dedicated_stub_live.rs"]
pub(crate) mod live;

pub fn execute_uninstall_stub_container(
    reviewed: &UninstallStubPlan,
    admin_password_pipe: Option<&mut [u8]>,
) -> Result<()> {
    let password = crate::elevated::OwnerPassword::new(admin_password_pipe);
    #[cfg(target_os = "macos")]
    return live::invoke_uninstall(reviewed, password);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = reviewed;
        drop(password);
        Err(refused("live reclaim requires macOS"))
    }
}
