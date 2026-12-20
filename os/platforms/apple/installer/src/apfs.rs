use crate::{
    plist::{parse_plist, Plist},
    InstallerError, Result,
};
use makepad_os_core::ota::Sha256;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApfsVolume {
    pub device: String,
    pub name: String,
    pub uuid: String,
    pub group: String, // APFSVolumeGroupID if member of a group (else empty)
    pub roles: Vec<String>,
    pub used: u64,
    pub mount_point: String, // Empty if unmounted
    pub read_only: bool,     // True for sealed System snapshots
    pub sealed: bool,        // True when APFS cryptographic root seal is active
    pub encrypted: bool,     // FileVault/APFS encryption flag (must be false for 1TR stub)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApfsContainer {
    pub reference: String, // e.g. "disk3"
    pub store: String,     // e.g. "disk0s2"
    pub ceiling: u64,
    pub free: u64,
    pub volumes: Vec<ApfsVolume>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeInfo {
    pub device: String,
    pub name: String,
    pub container: String,
    pub group: String,
    pub uuid: String,
    pub mount_point: String,
    pub internal: bool,
    pub read_only: bool,
    pub sealed: bool,
    pub encrypted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalPolicyReadiness {
    /// `/System/Volumes/Preboot/<vg_uuid>` exists with `SystemVersion.plist` + `boot/`.
    Ready { preboot_uuid: String },
    /// Preboot dir exists but lacks boot firmware subdir (partial stub).
    Incomplete { preboot_uuid: String, missing: String },
    /// No Preboot directory yet; requires Fast Local Stub (1TR init) or Apple Recovery install.
    Absent,
}

/// Resolved staging target cleanly separating `kmutil -v` (System volume) from
/// writable staging storage (`- Data` volume when System is sealed RO!).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub volume_name: String,   // e.g. "MakepadOS-Boot"
    pub system_device: String, // e.g. "disk3s7"
    pub system_uuid: String,
    pub system_mount: PathBuf, // e.g. "/Volumes/MakepadOS-Boot"
    pub system_sealed: bool,
    pub group_uuid: String,          // APFSVolumeGroupID (equals Data UUID when grouped)
    pub data_device: Option<String>, // e.g. Some("disk3s8")
    pub data_mount: Option<PathBuf>, // e.g. Some("/Volumes/MakepadOS-Boot - Data")
    pub staging_dir: PathBuf,        // Writable dir: `<data_mount or system_mount>/MakepadOS`
    pub preboot: LocalPolicyReadiness,
}

const NAMES: &[&str] =
    &["Macintosh HD", "Macintosh HD - Data", "Preboot", "Recovery", "VM", "Update", "xART", "iSCPreboot", "Hardware"];
const ROLES: &[&str] = &["Preboot", "Recovery", "VM", "Update", "xART", "Hardware", "Installer", "iSCPreboot"];
fn denied(target: &str, reason: &'static str) -> InstallerError {
    InstallerError::ProtectedTarget { target: target.into(), reason }
}

fn plist_error(detail: &str) -> InstallerError {
    InstallerError::ToolFailed { tool: "diskutil", detail: detail.into() }
}

fn field(p: &Plist, key: &str) -> String {
    p.str(key).unwrap_or("").into()
}

fn flag(p: &Plist, keys: &[&str]) -> bool {
    keys.iter().any(|k| match p.get(k) {
        None | Some(Plist::Bool(false)) => false,
        Some(Plist::Str(s)) => {
            !matches!(s.to_ascii_lowercase().as_str(), "no" | "false" | "unsealed" | "not encrypted")
        }
        _ => true,
    })
}

fn parse_volume(p: &Plist) -> Result<ApfsVolume> {
    let Some(Plist::Array(roles)) = p.get("Roles") else { return Err(plist_error("volume has no Roles array")) };
    Ok(ApfsVolume {
        device: p.str("DeviceIdentifier").ok_or_else(|| plist_error("missing DeviceIdentifier"))?.into(),
        name: field(p, "Name"),
        uuid: field(p, "APFSVolumeUUID"),
        group: field(p, "APFSVolumeGroupID"),
        roles: roles
            .iter()
            .map(|r| match r {
                Plist::Str(s) => Ok(s.clone()),
                _ => Err(plist_error("invalid volume role")),
            })
            .collect::<Result<_>>()?,
        used: p.u64("CapacityInUse").unwrap_or(0),
        mount_point: field(p, "MountPoint"),
        read_only: flag(p, &["ReadOnly", "VolumeReadOnly", "ReadOnlyVolume"])
            || p.get("Writable") == Some(&Plist::Bool(false)),
        sealed: flag(p, &["Sealed", "APFSVolumeSealed"]),
        // Apple Silicon internal NVMe always reports hardware at-rest `Encryption: true` with `FileVault: false`.
        encrypted: flag(p, &["FileVault", "Locked"]),
    })
}

pub fn parse_apfs_list(xml: &str) -> Result<Vec<ApfsContainer>> {
    let p = parse_plist(xml)?;
    let Some(Plist::Array(cs)) = p.get("Containers") else { return Err(plist_error("missing Containers")) };
    cs.iter()
        .map(|c| {
            let Some(Plist::Array(vs)) = c.get("Volumes") else { return Err(plist_error("missing Volumes")) };
            Ok(ApfsContainer {
                reference: c.str("ContainerReference").ok_or_else(|| plist_error("missing ContainerReference"))?.into(),
                store: field(c, "DesignatedPhysicalStore"),
                ceiling: c.u64("CapacityCeiling").unwrap_or(0),
                free: c.u64("CapacityFree").unwrap_or(0),
                volumes: vs.iter().map(parse_volume).collect::<Result<_>>()?,
            })
        })
        .collect()
}

pub fn parse_volume_info(xml: &str) -> Result<VolumeInfo> {
    let p = parse_plist(xml)?;
    Ok(VolumeInfo {
        device: p.str("DeviceIdentifier").ok_or_else(|| plist_error("missing DeviceIdentifier"))?.into(),
        name: field(&p, "VolumeName"),
        container: field(&p, "APFSContainerReference"),
        group: field(&p, "APFSVolumeGroupID"),
        uuid: field(&p, "VolumeUUID"),
        mount_point: field(&p, "MountPoint"),
        internal: p.get("Internal") == Some(&Plist::Bool(true)),
        read_only: flag(&p, &["ReadOnly", "VolumeReadOnly", "ReadOnlyVolume"])
            || p.get("Writable") == Some(&Plist::Bool(false)),
        sealed: flag(&p, &["Sealed", "APFSVolumeSealed"]),
        encrypted: flag(&p, &["FileVault", "Locked"]),
    })
}

fn protected_name(name: &str, boot: Option<&VolumeInfo>) -> bool {
    let n = name.trim();
    NAMES.iter().any(|x| n.eq_ignore_ascii_case(x))
        || boot
            .is_some_and(|b| n.eq_ignore_ascii_case(&b.name) || n.eq_ignore_ascii_case(&format!("{} - Data", b.name)))
}

pub fn protected_reason(vol: &ApfsVolume, boot: Option<&VolumeInfo>) -> Option<&'static str> {
    if protected_name(&vol.name, boot) {
        return Some("protected system name");
    }
    if vol.roles.iter().any(|s| ROLES.iter().any(|r| s.eq_ignore_ascii_case(r))) {
        return Some("system support role");
    }
    let boot = boot?;
    if vol.device == boot.device || boot.device.starts_with(&format!("{}s", vol.device)) {
        return Some("booted device or snapshot");
    }
    if vol.uuid.eq_ignore_ascii_case(&boot.uuid)
        || (!boot.group.is_empty() && [&vol.uuid, &vol.group].iter().any(|id| id.eq_ignore_ascii_case(&boot.group)))
    {
        return Some("booted volume group");
    }
    None
}

pub fn check_volume_name(name: &str) -> Result<()> {
    if protected_name(name, None) {
        return Err(denied(name, "protected system name"));
    }
    if name.is_empty()
        || name.len() > 64
        || name != name.trim()
        || name.starts_with(['.', '-'])
        || name.contains("..")
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
    {
        return Err(InstallerError::InvalidVolumeName(name.into()));
    }
    Ok(())
}

pub fn check_target_path(path: &str) -> Result<String> {
    let name = path
        .strip_prefix("/Volumes/")
        .filter(|s| !s.contains('/'))
        .ok_or_else(|| InstallerError::InvalidTargetPath(path.into()))?;
    check_volume_name(name)?;
    Ok(name.into())
}
pub(crate) fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .enumerate()
            .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}
pub(crate) fn check_container(c: &ApfsContainer, boot: &VolumeInfo, name: &str) -> Result<()> {
    check_volume_name(name)?;
    let disk = c.reference.strip_prefix("disk").is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    if !disk
        || boot.container != c.reference
        || c.store.is_empty()
        || !boot.internal
        || !valid_uuid(&boot.group)
        || !valid_uuid(&boot.uuid)
        || boot.name.is_empty()
        || boot.mount_point != "/"
        || !boot.device.starts_with(&format!("{}s", c.reference))
    {
        return Err(denied(name, "cannot pin internal boot container and group"));
    }
    if protected_name(name, Some(boot)) || protected_name(&format!("{name} - Data"), Some(boot)) {
        return Err(denied(name, "booted OS name"));
    }
    Ok(())
}

pub fn container_fingerprint(c: &ApfsContainer, boot: &VolumeInfo) -> [u8; 32] {
    // Capacity in use and free space change during ordinary host activity.
    let mut hash = Sha256::new();
    let mut add = |s: &str| {
        hash.update(&(s.len() as u64).to_le_bytes());
        hash.update(s.as_bytes());
    };
    add(&c.ceiling.to_string());
    for s in [&c.reference, &c.store, &boot.device, &boot.name, &boot.uuid, &boot.group] {
        add(s)
    }
    let mut vs: Vec<_> = c.volumes.iter().collect();
    vs.sort_by_key(|v| &v.device);
    for v in vs {
        for s in [&v.device, &v.name, &v.uuid, &v.group, &v.mount_point] {
            add(s)
        }
        add(&format!("{}:{}:{}", v.encrypted, v.sealed, v.read_only));
        let mut roles = v.roles.clone();
        roles.sort();
        add(&roles.join("|"));
    }
    hash.finalize()
}
pub(crate) fn check_member(v: &ApfsVolume, c: &ApfsContainer, b: &VolumeInfo) -> Result<()> {
    if let Some(reason) = protected_reason(v, Some(b)) {
        return Err(denied(&v.name, reason));
    }
    let prefix = format!("{}s", c.reference);
    if !v.device.strip_prefix(&prefix).is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || !valid_uuid(&v.uuid)
        || (!v.group.is_empty() && !valid_uuid(&v.group))
        || v.encrypted
    {
        return Err(denied(&v.name, "invalid identity or encrypted volume"));
    }
    Ok(())
}

pub fn resolve_target_volume(
    c: &ApfsContainer,
    b: &VolumeInfo,
    name: &str,
    preboot_root: &Path,
) -> Result<ResolvedTarget> {
    resolve_with(c, b, name, |id| probe_preboot(preboot_root, id))
}

fn probe_preboot(preboot_root: &Path, id: &str) -> LocalPolicyReadiness {
    let p = preboot_root.join(id);
    if !p.is_dir() {
        LocalPolicyReadiness::Absent
    } else if p.join("boot").is_dir() && p.join("System/Library/CoreServices/SystemVersion.plist").is_file() {
        LocalPolicyReadiness::Ready { preboot_uuid: id.into() }
    } else {
        LocalPolicyReadiness::Incomplete {
            preboot_uuid: id.into(),
            missing: "boot firmware or SystemVersion.plist".into(),
        }
    }
}
pub(crate) fn resolve_with(
    c: &ApfsContainer,
    b: &VolumeInfo,
    name: &str,
    readiness: impl FnOnce(&str) -> LocalPolicyReadiness,
) -> Result<ResolvedTarget> {
    check_container(c, b, name)?;
    let mut matches = c.volumes.iter().filter(|v| v.name.eq_ignore_ascii_case(name));
    let sys = matches.next().ok_or_else(|| denied(name, "volume missing"))?;
    if matches.next().is_some() || sys.name != name || !(sys.roles.is_empty() || sys.roles == ["System"]) {
        return Err(denied(name, "ambiguous volume name or role"));
    }
    check_member(sys, c, b)?;
    let system_mount = Path::new("/Volumes").join(name);
    if Path::new(&sys.mount_point) != system_mount {
        return Err(InstallerError::InvalidTargetPath(sys.mount_point.clone()));
    }
    let mut data = None;
    if !sys.group.is_empty() {
        for v in c.volumes.iter().filter(|v| v.group.eq_ignore_ascii_case(&sys.group) && !std::ptr::eq(*v, sys)) {
            check_member(v, c, b)?;
            if data.is_some()
                || v.roles != ["Data"]
                || v.read_only
                || v.sealed
                || v.name != format!("{name} - Data")
                || v.mount_point != format!("/Volumes/{}", v.name)
            {
                return Err(denied(&v.name, "unexpected group member or inaccessible Data volume"));
            }
            data = Some(v);
        }
    }
    if (sys.sealed || sys.read_only || !sys.group.is_empty()) && data.is_none() {
        return Err(InstallerError::SealedSystemWithoutData { volume: name.into() });
    }
    let id = if sys.group.is_empty() { &sys.uuid } else { &sys.group };
    let preboot = readiness(id);
    let data_mount = data.map(|v| PathBuf::from(&v.mount_point));
    Ok(ResolvedTarget {
        volume_name: name.into(),
        system_device: sys.device.clone(),
        system_uuid: sys.uuid.clone(),
        system_sealed: sys.sealed,
        staging_dir: data_mount.as_ref().unwrap_or(&system_mount).join("MakepadOS"),
        system_mount,
        group_uuid: sys.group.clone(),
        data_device: data.map(|v| v.device.clone()),
        data_mount,
        preboot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_resize_limits_and_enforces_30gib_headroom_and_16mib_alignment() {
        let mut c = crate::sim::host().unwrap().containers.remove(0);
        c.ceiling = (500 << 30) + 4096;
        let mut limits = parse_resize_limits(&crate::sim::resize_limits_plist(&c)).unwrap();
        let shrink = 4 << 30;
        c.free = shrink + MIN_MACOS_HEADROOM_BYTES + 4096;
        assert_eq!(limits.new_boot_size(&c, 4, 0).unwrap(), 496 << 30);
        c.free -= 1;
        assert!(limits.new_boot_size(&c, 4, 0).is_err(), "alignment costs real free space");
        c.free = c.ceiling;
        assert!(limits.new_boot_size(&c, 2, 0).is_err());
        assert!(limits.new_boot_size(&c, 9, 0).is_err());
        limits.minimum_size_preferred = (495 << 30) + 1;
        assert!(limits.new_boot_size(&c, 4, 0).is_err(), "snapshot floor plus 1 GiB");
    }
    #[test]
    fn store_reserves_its_full_allocation_and_rejects_oversize_or_overflow() {
        let mut c = crate::sim::host().unwrap().containers.remove(0);
        c.ceiling = 500 << 30;
        c.free = 98 << 30;
        let limits = parse_resize_limits(&crate::sim::resize_limits_plist(&c)).unwrap();
        assert_eq!(limits.new_boot_size(&c, 4, 64).unwrap(), 432 << 30);
        for gib in [1, 15, 65, u64::MAX] {
            assert!(limits.new_boot_size(&c, 4, gib).is_err());
        }
        c.free -= 1;
        assert!(limits.new_boot_size(&c, 4, 64).is_err());
    }
    #[test]
    fn quad_locked_delete_container_refuses_boot_isc_recovery_external_and_over_16gib() {
        let mut disk = crate::sim::DedicatedDisk::new().unwrap();
        for c in &disk.host.containers {
            let part = disk.partitions.iter().find(|p| p.device == c.store).unwrap();
            assert!(matches!(
                check_delete_stub_container(c, &disk.host.boot_volume, &part.content),
                Err(InstallerError::ProtectedTarget { .. })
            ));
        }
        let req = crate::dedicated_stub::tests::request(&disk, 64);
        let plan = crate::plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &req).unwrap();
        disk.install(&plan, &crate::CancelFlag::default(), |_| {}).unwrap();
        let c = disk.host.containers.last().unwrap();
        let boot = &disk.host.boot_volume;
        let stub = crate::dedicated_stub::stub_info(c, boot).unwrap();
        let store = StorePartitionInfo { partition: disk.partitions[3].clone(), stub_group: stub.stub_vg_uuid.clone() };
        let check = |parts: &[PhysicalPartition], s: &StorePartitionInfo| {
            check_delete_store_partition(parts, &disk.host, &stub, s)
        };
        check(&disk.partitions, &store).unwrap();
        let mut external = disk.host.clone();
        external.boot_volume.internal = false;
        assert!(check_delete_stub_container(c, &external.boot_volume, "Apple_APFS").is_err());
        assert!(check_delete_store_partition(&disk.partitions, &external, &stub, &store).is_err());
        let mut large = c.clone();
        large.ceiling = MAX_STUB_CONTAINER_BYTES + 1;
        assert!(check_delete_stub_container(&large, boot, "Apple_APFS").is_err());
        let mut renamed = disk.partitions.clone();
        renamed[3].content = "Apple_APFS".into();
        assert!(check(&renamed, &store).is_err());
        let mut wrong = store.clone();
        wrong.stub_group = boot.group.clone();
        assert!(check(&disk.partitions, &wrong).is_err());
        assert_eq!(classify_container(c, boot, "Apple_APFS"), ContainerKind::MakepadStub);
        check_delete_stub_container(c, boot, "Apple_APFS").unwrap();
        disk.plan_uninstall(&c.reference).unwrap();
        let rejects = |i: usize, mutate: &dyn Fn(&mut ApfsVolume)| {
            let mut changed = c.clone();
            mutate(&mut changed.volumes[i]);
            assert!(
                matches!(
                    check_delete_stub_container(&changed, boot, "Apple_APFS"),
                    Err(InstallerError::ProtectedTarget { .. })
                ),
                "{:?}",
                changed.volumes[i]
            );
        };
        for forbidden in ["VM", "Update", "xART", "Hardware", "Installer", "iSCPreboot"] {
            rejects(2, &|v| {
                v.roles = vec![forbidden.into()];
                v.name = forbidden.into();
            });
        }
        rejects(0, &|v| v.name = "Macintosh HD".into());
        rejects(0, &|v| v.roles.clear());
        for i in [2, 3] {
            rejects(i, &|v| v.group = c.volumes[0].group.clone());
            rejects(i, &|v| v.mount_point = "/System/Volumes/Preboot".into());
            rejects(i, &|v| v.uuid = boot.uuid.clone());
            rejects(i, &|v| v.group = boot.group.clone());
        }
        for i in 0..4 {
            rejects(i, &|v| v.sealed = true);
            rejects(i, &|v| v.encrypted = true);
        }
    }
    #[test]
    fn refuses_macintosh_hd_renamed_boot_group_and_system_roles() {
        let h = crate::sim::host().unwrap();
        let mut b = h.boot_volume.clone();
        b.name = "Work HD".into();
        let c = &h.containers[0];
        let sys = c.volumes.iter().find(|v| v.device == "disk3s7").unwrap();
        for n in [
            "Macintosh HD",
            " MACINTOSH HD - DATA ",
            "Work HD",
            "work hd - DATA",
            "Preboot",
            "Recovery",
            "VM",
            "Update",
            "xART",
            "iSCPreboot",
            "Hardware",
            "..",
            "a..b",
            "/",
            "/Volumes/../usr",
            "bad/name",
            ".hidden",
            " x",
            "x ",
            "x$y",
            "x;y",
            "x`id`",
            "x'y",
            "x\"y",
            "x\\y",
            "x\ny",
            "ß",
            "-role",
            &"a".repeat(65),
        ] {
            assert!(
                matches!(
                    resolve_target_volume(c, &b, n, Path::new("/")),
                    Err(InstallerError::ProtectedTarget { .. }
                        | InstallerError::InvalidVolumeName(_)
                        | InstallerError::InvalidTargetPath(_))
                ),
                "{n:?}"
            )
        }
        for r in ROLES {
            let mut v = sys.clone();
            v.roles = vec![r.to_string()];
            assert!(protected_reason(&v, Some(&b)).is_some(), "{r}")
        }
        for path in ["/", "/Volumes", "/Volumes/.", "/Volumes/test/sub", "/Volumes/test//", "/Volumes/../../tmp"] {
            assert!(check_target_path(path).is_err(), "{path}")
        }
        let mut v = sys.clone();
        v.device = "disk3s1".into();
        assert!(protected_reason(&v, Some(&b)).is_some());
        let mut v = sys.clone();
        v.group = b.group.to_lowercase();
        assert!(protected_reason(&v, Some(&b)).is_some());
        let mut v = sys.clone();
        v.uuid = b.group.clone();
        assert!(protected_reason(&v, Some(&b)).is_some());
        let mut other = c.clone();
        other.reference = "disk4".into();
        assert!(check_container(&other, &b, &sys.name).is_err());
        b.internal = false;
        assert!(check_container(c, &b, &sys.name).is_err());
        let mut volatile = c.clone();
        volatile.free -= 1;
        volatile.volumes[0].used += 99;
        volatile.volumes.reverse();
        assert_eq!(container_fingerprint(c, &b), container_fingerprint(&volatile, &b));
        volatile.volumes[0].group.clear();
        assert_ne!(container_fingerprint(c, &b), container_fingerprint(&volatile, &b));
    }
    #[test]
    fn resolves_sealed_macos26_system_plus_writable_data_volume_group() {
        let h = crate::sim::host().unwrap();
        let c = &parse_apfs_list(&crate::sim::inventory_plist()).unwrap()[0];
        let dir = crate::TestDir::new();
        let resolve = || resolve_target_volume(c, &h.boot_volume, crate::DEFAULT_VOLUME, &dir.0).unwrap();
        let t = resolve();
        assert_eq!(t.system_mount, Path::new("/Volumes/MakepadOS-Boot"));
        assert_eq!(t.staging_dir, Path::new("/Volumes/MakepadOS-Boot - Data/MakepadOS"));
        assert!(t.system_sealed);
        assert_eq!(t.preboot, LocalPolicyReadiness::Absent);
        let pb = dir.0.join(&t.group_uuid);
        std::fs::create_dir_all(pb.join("boot")).unwrap();
        assert!(matches!(resolve().preboot, LocalPolicyReadiness::Incomplete { .. }));
        let cs = pb.join("System/Library/CoreServices");
        std::fs::create_dir_all(&cs).unwrap();
        std::fs::write(cs.join("SystemVersion.plist"), "fixture").unwrap();
        assert!(matches!(resolve().preboot, LocalPolicyReadiness::Ready { .. }));
    }
    #[test]
    fn rejects_filevault_encrypted_or_sealed_system_without_data_volume() {
        let h = crate::sim::host().unwrap();
        let mut c = h.containers[0].clone();
        let resolve =
            |c: &ApfsContainer| resolve_target_volume(c, &h.boot_volume, crate::DEFAULT_VOLUME, Path::new("/"));
        let i = c.volumes.iter().position(|v| v.device == "disk3s8").unwrap();
        c.volumes[i].encrypted = true;
        assert!(matches!(resolve(&c), Err(InstallerError::ProtectedTarget { .. })));
        c.volumes[i].encrypted = false;
        c.volumes[i].read_only = true;
        assert!(resolve(&c).is_err());
        c.volumes.remove(i);
        assert!(matches!(resolve(&c), Err(InstallerError::SealedSystemWithoutData { .. })));
    }
}

pub const DEFAULT_STUB_NAME: &str = "MakepadOS";
pub const DEFAULT_STUB_CONTAINER_GIB: u64 = 4;
pub const MIN_STUB_CONTAINER_GIB: u64 = 3;
pub const MAX_STUB_CONTAINER_GIB: u64 = 8;
pub const MAX_STUB_CONTAINER_BYTES: u64 = 16 << 30;
pub const MIN_MACOS_HEADROOM_BYTES: u64 = 30 << 30;
pub const RESIZE_ALIGN_BYTES: u64 = 16 << 20;
pub const STORE_NAME: &str = "MakepadOS-Store";

/// diskutil wants the RFC 4122 spelling. The driver consumes the GPT on-disk byte order.
pub fn store_type_guid() -> String {
    let b = makepad_os_core::gpt::MAKEPADOS_STORE_TYPE_GUID;
    format!(
        "{:08X}-{:04X}-{:04X}-{}-{}",
        u32::from_le_bytes(b[0..4].try_into().unwrap()),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        crate::hex(&b[8..10]).to_uppercase(),
        crate::hex(&b[10..]).to_uppercase()
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResizeLimits {
    pub current_size: u64,
    pub minimum_size_preferred: u64,
    pub minimum_size_no_overhead: u64,
    pub maximum_size: u64,
}

pub fn parse_resize_limits(xml: &str) -> Result<ResizeLimits> {
    let p = parse_plist(xml)?;
    let get = |key| p.u64(key).ok_or_else(|| plist_error(&format!("missing resize limit {key}")));
    let limits = ResizeLimits {
        current_size: get("CurrentSize")?,
        maximum_size: get("MaximumSize")?,
        minimum_size_preferred: get("MinimumSizePreferred")?,
        minimum_size_no_overhead: p
            .u64("MinimumSizeNoGuard")
            .or_else(|| p.u64("MinimumSize"))
            .ok_or_else(|| plist_error("missing minimum resize limit"))?,
    };
    if limits.current_size == 0
        || limits.current_size > limits.maximum_size
        || limits.minimum_size_preferred < limits.minimum_size_no_overhead
    {
        return Err(plist_error("inconsistent resize limits"));
    }
    Ok(limits)
}

impl ResizeLimits {
    pub fn new_boot_size(&self, boot: &ApfsContainer, stub_gib: u64, store_gib: u64) -> Result<u64> {
        if !(MIN_STUB_CONTAINER_GIB..=MAX_STUB_CONTAINER_GIB).contains(&stub_gib) || (1..16).contains(&store_gib) {
            return Err(plist_error("stub requires 3–8 GiB and Store requires zero or at least 16 GiB"));
        }
        if self.current_size != boot.ceiling || boot.free > boot.ceiling {
            return Err(plist_error("boot container changed since resize limits were read"));
        }
        let space = |need_bytes| InstallerError::InsufficientSpace { free_bytes: boot.free, need_bytes };
        let reserve =
            store_gib.checked_add(stub_gib).and_then(|n| n.checked_mul(1 << 30)).ok_or_else(|| space(u64::MAX))?;
        let new = self
            .current_size
            .checked_sub(reserve)
            .ok_or_else(|| space(reserve.saturating_add(MIN_MACOS_HEADROOM_BYTES)))?
            & !(RESIZE_ALIGN_BYTES - 1);
        let need = (self.current_size - new).checked_add(MIN_MACOS_HEADROOM_BYTES).ok_or_else(|| space(u64::MAX))?;
        if boot.free < need {
            return Err(space(need));
        }
        if new.checked_sub(1 << 30).is_none_or(|n| n < self.minimum_size_preferred) {
            return Err(plist_error(
                "resize would cross the preferred minimum plus 1 GiB. Review or thin local snapshots and rescan",
            ));
        }
        Ok(new)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    BootedMacOs,
    AppleIsc,
    AppleSystemRecovery,
    MakepadStub,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalPartition {
    pub whole_disk: String,
    pub device: String,
    pub content: String,
    pub uuid: String,
    pub size: u64,
    pub name: String,
}

pub(crate) fn whole_of(device: &str) -> Option<&str> {
    let (disk, slice) = device.strip_prefix("disk")?.split_once('s')?;
    if [disk, slice].iter().all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        Some(&device[..4 + disk.len()])
    } else {
        None
    }
}

/// Preserve partition map order, independent of BSD slice numbers. Ignore synthesized APFS devices.
pub fn parse_diskutil_list(xml: &str) -> Result<Vec<PhysicalPartition>> {
    let top = parse_plist(xml)?;
    let Some(Plist::Array(disks)) = top.get("AllDisksAndPartitions") else {
        return Err(plist_error("missing partition map"));
    };
    let mut parts = Vec::new();
    for disk in disks.iter().filter(|d| d.str("Content") == Some("GUID_partition_scheme")) {
        let whole = disk.str("DeviceIdentifier").ok_or_else(|| plist_error("missing whole disk"))?;
        let Some(Plist::Array(entries)) = disk.get("Partitions") else {
            return Err(plist_error("missing GPT entries"));
        };
        for part in entries {
            let device = field(part, "DeviceIdentifier");
            let uuid = field(part, "DiskUUID");
            if whole_of(&device) != Some(whole)
                || !valid_uuid(&uuid)
                || parts.iter().any(|p: &PhysicalPartition| p.device == device || p.uuid.eq_ignore_ascii_case(&uuid))
            {
                return Err(plist_error("ambiguous GPT partition identity"));
            }
            parts.push(PhysicalPartition {
                whole_disk: whole.into(),
                device,
                uuid,
                content: field(part, "Content"),
                name: field(part, "VolumeName"),
                size: part.u64("Size").ok_or_else(|| plist_error("missing GPT size"))?,
            });
        }
    }
    Ok(parts)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StubContainerInfo {
    pub container_ref: String,
    pub physical_store: String,
    pub ceiling_bytes: u64,
    pub system_device: String,
    pub system_name: String,
    pub system_uuid: String,
    pub system_mount: PathBuf,
    pub data_device: String,
    pub stub_vg_uuid: String,
    pub data_mount: PathBuf,
    pub preboot_device: String,
    pub recovery_device: String,
    pub has_local_policy: bool,
    pub is_default_boot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorePartitionInfo {
    pub partition: PhysicalPartition,
    pub stub_group: String,
}

/// A label is mutable. Require the driver's type GUID, a reviewed GPT entry UUID, and
/// placement immediately after the stub on the booted internal physical disk.
pub fn check_delete_store_partition(
    parts: &[PhysicalPartition],
    host: &crate::HostInfo,
    stub: &StubContainerInfo,
    store: &StorePartitionInfo,
) -> Result<()> {
    let p = &store.partition;
    let boot = &host.boot_volume;
    let boot_container = crate::stub::container(host)?;
    let boot_store = boot_container.store.as_str();
    check_container(boot_container, boot, &stub.system_name)?;
    let target = crate::dedicated_stub::unique(
        host.containers.iter().filter(|c| c.reference == stub.container_ref),
        "ambiguous stub container",
    )?;
    if target.store != stub.physical_store
        || target.ceiling != stub.ceiling_bytes
        || target.ceiling == 0
        || target.ceiling > MAX_STUB_CONTAINER_BYTES
        || !target.volumes.iter().any(|v| v.roles == ["System"] && v.uuid == stub.system_uuid)
        || !target.volumes.iter().any(|v| v.roles == ["Data"] && v.uuid == stub.stub_vg_uuid)
    {
        return Err(denied(&p.device, "reviewed stub identity changed"));
    }
    let valid = boot.internal
        && valid_uuid(&boot.group)
        && valid_uuid(&store.stub_group)
        && stub.stub_vg_uuid.eq_ignore_ascii_case(&store.stub_group)
        && !boot.group.eq_ignore_ascii_case(&store.stub_group)
        && stub.container_ref != boot.container
        && stub.physical_store != boot_store
        && p.device != boot_store
        && !host.containers.iter().any(|c| c.store == p.device)
        && p.device != stub.physical_store
        && valid_uuid(&p.uuid)
        && whole_of(boot_store) == Some(&p.whole_disk)
        && whole_of(&p.device) == Some(&p.whole_disk)
        && p.content.eq_ignore_ascii_case(&store_type_guid())
        && parts.windows(3).any(|w| {
            w[0].device == boot_store
                && w[0].content == "Apple_APFS"
                && w[1].device == stub.physical_store
                && w[1].content == "Apple_APFS"
                && w[0].whole_disk == w[1].whole_disk
                && w[1].whole_disk == p.whole_disk
                && w[2] == *p
        });
    if valid {
        Ok(())
    } else {
        Err(denied(&p.device, "Store type, ownership or partition map changed"))
    }
}

pub fn classify_container(c: &ApfsContainer, boot: &VolumeInfo, part_content: &str) -> ContainerKind {
    if boot.container == c.reference {
        return ContainerKind::BootedMacOs;
    }
    match part_content {
        "Apple_APFS_ISC" => ContainerKind::AppleIsc,
        "Apple_APFS_Recovery" => ContainerKind::AppleSystemRecovery,
        "Apple_APFS" if crate::dedicated_stub::stub_info(c, boot).is_ok() => ContainerKind::MakepadStub,
        _ => ContainerKind::Other,
    }
}

pub(crate) fn valid_disk_ref(disk: &str) -> bool {
    disk.strip_prefix("disk").is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn valid_boot_anchor(boot: &VolumeInfo) -> bool {
    boot.internal
        && valid_disk_ref(&boot.container)
        && valid_uuid(&boot.uuid)
        && valid_uuid(&boot.group)
        && !boot.name.is_empty()
        && boot.mount_point == "/"
        && boot.device.starts_with(&format!("{}s", boot.container))
}

/// Per-volume guard for a dedicated non-boot APFS stub container (`c.reference != boot.container`).
/// Permits ONLY:
/// - the stub container's own `Preboot` (`roles == ["Preboot"]`, `name == "Preboot"`, `group.is_empty()`),
/// - the stub container's own `Recovery` (`roles == ["Recovery"]`, `name == "Recovery"`, `group.is_empty()`),
/// - unsealed, writable, unencrypted MakepadOS stub volumes (`roles == ["System"] | ["Data"]`,
///   or `roles.is_empty()` ONLY when `allow_unroled_initial == true` during Step 1b rollback)
///   that pass `protected_reason(vol, Some(boot)) == None` and `check_volume_name(&vol.name).is_ok()`.
pub fn stub_volume_protected_reason(
    vol: &ApfsVolume,
    c: &ApfsContainer,
    boot: &VolumeInfo,
    allow_unroled_initial: bool,
) -> Option<&'static str> {
    // 0. Never authorize any volume on the booted container or without a pinned internal boot anchor.
    if !valid_boot_anchor(boot) || !valid_disk_ref(&c.reference) || c.reference == boot.container {
        return Some("booted or non-internal container");
    }
    // 1. Device must be a direct volume of `c.reference` (`diskNsM`, never a snapshot `diskNsMsK` or other disk).
    if whole_of(&vol.device) != Some(c.reference.as_str()) {
        return Some("volume device outside target container");
    }
    // 2. Valid UUIDs; never FileVault/APFS-encrypted or cryptographically sealed (real macOS SSVs are sealed).
    if !valid_uuid(&vol.uuid) || (!vol.group.is_empty() && !valid_uuid(&vol.group)) {
        return Some("invalid volume identity");
    }
    if vol.encrypted {
        return Some("encrypted volume");
    }
    if vol.sealed {
        return Some("sealed APFS volume");
    }
    // 3. Absolute booted-OS identity and host mount-point isolation (enforced on ALL roles incl. Preboot/Recovery).
    if vol.device == boot.device || boot.device.starts_with(&format!("{}s", vol.device)) {
        return Some("booted device or snapshot");
    }
    if vol.uuid.eq_ignore_ascii_case(&boot.uuid)
        || vol.uuid.eq_ignore_ascii_case(&boot.group)
        || vol.group.eq_ignore_ascii_case(&boot.group)
        || vol.group.eq_ignore_ascii_case(&boot.uuid)
    {
        return Some("booted volume group");
    }
    let mp = Path::new(&vol.mount_point);
    if mp == Path::new("/") || mp.starts_with("/System/Volumes") {
        return Some("host system mount point");
    }
    // 4. Dedicated stub's OWN ungrouped Preboot / Recovery support volumes (exact role + exact name).
    let is_stub_support = vol.group.is_empty()
        && ((vol.roles.as_slice() == ["Preboot"] && vol.name == "Preboot")
            || (vol.roles.as_slice() == ["Recovery"] && vol.name == "Recovery"));
    if is_stub_support {
        return None;
    }
    // 5. Every other volume MUST pass `protected_reason()` unchanged: rejects Macintosh HD,
    //    renamed boot OS + Data, VM, Update, xART, Hardware, Installer, iSCPreboot, and any
    //    mismatched Preboot/Recovery name or role.
    if let Some(reason) = protected_reason(vol, Some(boot)) {
        return Some(reason);
    }
    // 6. Non-support stub volumes must be valid-named System/Data (or initial unroled in Step 1b).
    //    macOS auto-mounts unsealed APFS System-role stub volumes read-only after reboot; `vol.sealed`
    //    above already excludes any cryptographically sealed real macOS System volume.
    if vol.read_only && vol.roles.as_slice() != ["System"] {
        return Some("read-only volume");
    }
    if check_volume_name(&vol.name).is_err() {
        return Some("invalid stub volume name");
    }
    let allowed_role = matches!(vol.roles.as_slice(), [r] if r == "System" || r == "Data")
        || (allow_unroled_initial && vol.roles.is_empty());
    if !allowed_role {
        return Some("unexpected volume role");
    }
    None
}

/// First-stage rejection. No live destructive caller may infer ownership from a role or name.
/// The physical map and on-volume ownership record must also match the reviewed identities.
pub fn check_delete_stub_container(c: &ApfsContainer, boot: &VolumeInfo, part_content: &str) -> Result<()> {
    // Container-level locks (fail-closed):
    if !valid_boot_anchor(boot)
        || !valid_disk_ref(&c.reference)
        || c.reference == boot.container
        || whole_of(&c.store).is_none()
        || part_content != "Apple_APFS"
        || c.ceiling == 0
        || c.ceiling > MAX_STUB_CONTAINER_BYTES
        || classify_container(c, boot, part_content) != ContainerKind::MakepadStub
    {
        return Err(denied(&c.reference, "protected container, capacity or layout"));
    }
    // `classify_container == MakepadStub` already verified exact 4-volume cardinality
    // {1 System, 1 Data, 1 Preboot, 1 Recovery} via `stub_info(c, boot)`.
    // Enforce the dedicated-stub per-volume predicate with `allow_unroled_initial = false`.
    for volume in &c.volumes {
        if let Some(reason) = stub_volume_protected_reason(volume, c, boot, false) {
            return Err(denied(&volume.device, reason));
        }
    }
    Ok(())
}
