use crate::{
    apfs::*,
    elevated::{self, PrivilegedOpRequest},
    host::*,
    staging::*,
    CancelFlag, InstallerError, ProgressEvent, Result,
};
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StubMode {
    ExistingStub,
    LocalHostClone,
    GuidedRecovery,
    IpswRangeFetch,
    #[default]
    DedicatedStubLocal,
    DedicatedStubIpsw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootOutcome {
    Raw,   // Outcome A: kmutil --raw --entry-point 2048 --lowest-virtual-address 0
    Macho, // Outcome B: kmutil W^X two-segment Mach-O
}

#[derive(Clone, Debug)]
pub struct InstallPlan {
    pub mode: StubMode,
    pub volume_name: String,
    pub min_free_gib: u64,
    pub container_ref: String,
    pub container_fingerprint: [u8; 32],
    pub existing_target: Option<ResolvedTarget>,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub ipsw_url: Option<String>,
    pub simulated: bool,
}
#[derive(Clone, Debug)]
pub struct InstallRequest {
    pub mode: StubMode,
    pub volume_name: String,
    pub min_free_gib: u64,
    pub raw: VerifiedPayload,
    pub macho: Option<VerifiedPayload>,
    pub kernel: Option<VerifiedPayload>,
    pub ipsw_url: Option<String>,
}
pub(crate) fn container(h: &HostInfo) -> Result<&ApfsContainer> {
    h.containers
        .iter()
        .find(|c| c.reference == h.boot_volume.container)
        .ok_or_else(|| InstallerError::ElevatedRejected("internal boot container disappeared".into()))
}
pub(crate) fn resolved(h: &HostInfo, name: &str) -> Result<ResolvedTarget> {
    let c = container(h)?;
    if h.simulated {
        resolve_with(c, &h.boot_volume, name, |id| {
            if id == crate::sim::TARGET_GROUP {
                LocalPolicyReadiness::Ready { preboot_uuid: id.into() }
            } else {
                LocalPolicyReadiness::Absent
            }
        })
    } else {
        resolve_target_volume(c, &h.boot_volume, name, Path::new("/System/Volumes/Preboot"))
    }
}

pub fn build_install_plan(host: &HostInfo, req: InstallRequest) -> Result<InstallPlan> {
    build_install_plan_with_ipsw_confirmation(host, req, None)
}
/// The alternate URL is the exact HTTPS URL the user approved in the advanced drawer.
pub fn build_install_plan_with_ipsw_confirmation(
    host: &HostInfo,
    req: InstallRequest,
    confirmed_url: Option<&str>,
) -> Result<InstallPlan> {
    if matches!(req.mode, StubMode::DedicatedStubLocal | StubMode::DedicatedStubIpsw) {
        return Err(InstallerError::ElevatedRejected(
            "Dedicated containers require plan_dedicated_stub with reviewed resize limits".into(),
        ));
    }
    let c = container(host)?;
    check_container(c, &host.boot_volume, &req.volume_name)?;
    if !host.supported_apple_silicon {
        return Err(InstallerError::ElevatedRejected("unsupported Apple Silicon host".into()));
    }
    let target = if c.volumes.iter().any(|v| v.name.eq_ignore_ascii_case(&req.volume_name)) {
        Some(resolved(host, &req.volume_name)?)
    } else {
        None
    };
    if req.mode == StubMode::ExistingStub
        && !target.as_ref().is_some_and(|t| matches!(t.preboot, LocalPolicyReadiness::Ready { .. }))
    {
        return Err(InstallerError::MissingPrebootLocalPolicy { volume: req.volume_name });
    }
    if target.as_ref().is_some_and(|t| match req.mode {
        StubMode::LocalHostClone | StubMode::IpswRangeFetch => {
            t.system_sealed || t.data_device.is_none() || matches!(t.preboot, LocalPolicyReadiness::Ready { .. })
        }
        StubMode::GuidedRecovery | StubMode::DedicatedStubLocal | StubMode::DedicatedStubIpsw => true,
        StubMode::ExistingStub => false,
    }) {
        return Err(InstallerError::ElevatedRejected(
            "stub creation requires an unused name or an unfinished writable stub pair".into(),
        ));
    }
    if target.is_none() && c.volumes.iter().any(|v| v.name.eq_ignore_ascii_case(&format!("{} - Data", req.volume_name)))
    {
        return Err(InstallerError::ElevatedRejected("Data volume name already exists".into()));
    }
    let min_free_gib = req.min_free_gib.max(match req.mode {
        StubMode::GuidedRecovery => 20,
        StubMode::LocalHostClone | StubMode::IpswRangeFetch => 3,
        _ => 0,
    });
    let need = min_free_gib
        .checked_mul(1 << 30)
        .ok_or(InstallerError::InsufficientSpace { free_bytes: c.free, need_bytes: u64::MAX })?;
    if c.free < need {
        return Err(InstallerError::InsufficientSpace { free_bytes: c.free, need_bytes: need });
    }
    if req.mode == StubMode::IpswRangeFetch {
        if !cfg!(feature = "ipsw-fetch") {
            return Err(InstallerError::Network("IPSW fetch is disabled in this build".into()));
        }
        crate::host::check_url(req.ipsw_url.as_deref().unwrap_or(""), confirmed_url)?;
    }
    if req.raw.kind != PayloadKind::Stage1Raw
        || req.macho.as_ref().is_some_and(|p| p.kind != PayloadKind::Stage1Macho)
        || req.kernel.as_ref().is_some_and(|p| p.kind != PayloadKind::KernelImage16k)
    {
        return Err(InstallerError::InvalidPayload("unexpected payload kind".into()));
    }
    Ok(InstallPlan {
        mode: req.mode,
        volume_name: req.volume_name,
        min_free_gib,
        container_ref: c.reference.clone(),
        container_fingerprint: container_fingerprint(c, &host.boot_volume),
        existing_target: target,
        raw: req.raw,
        macho: req.macho,
        kernel: req.kernel,
        ipsw_url: req.ipsw_url,
        simulated: host.simulated,
    })
}

fn reviewed(plan: &InstallPlan, h: &HostInfo, confirmed_url: Option<&str>) -> Result<()> {
    let current = build_install_plan_with_ipsw_confirmation(
        h,
        InstallRequest {
            mode: plan.mode,
            volume_name: plan.volume_name.clone(),
            min_free_gib: plan.min_free_gib,
            raw: plan.raw.clone(),
            macho: plan.macho.clone(),
            kernel: plan.kernel.clone(),
            ipsw_url: plan.ipsw_url.clone(),
        },
        confirmed_url,
    )?;
    if current.container_ref != plan.container_ref
        || current.container_fingerprint != plan.container_fingerprint
        || current.existing_target != plan.existing_target
    {
        return Err(InstallerError::ElevatedRejected("inventory changed since review".into()));
    }
    Ok(())
}

pub fn execute_install(
    plan: &InstallPlan,
    cancel: &CancelFlag,
    on_progress: impl FnMut(ProgressEvent),
) -> Result<ActivationSummary> {
    execute_install_with_ipsw_confirmation(plan, cancel, on_progress, None)
}
/// Repeat the reviewed URL at execution. Redirects always use the Apple host allowlist.
pub fn execute_install_with_ipsw_confirmation(
    plan: &InstallPlan,
    cancel: &CancelFlag,
    mut on_progress: impl FnMut(ProgressEvent),
    confirmed_url: Option<&str>,
) -> Result<ActivationSummary> {
    let mut progress = |percent, phase: &str, detail: &str| {
        on_progress(ProgressEvent { phase: phase.into(), percent, detail: detail.into(), simulated: plan.simulated })
    };
    progress(0, "Review", "Checking current host and target identities");
    cancel.check()?;
    let mut host = inspect_host(plan.simulated)?;
    reviewed(plan, &host, confirmed_url)?;
    let raw = checked_bytes(&plan.raw, PayloadKind::Stage1Raw, plan.simulated)?;
    if let Some(m) = &plan.macho {
        verify_raw_macho_pair(&raw, &checked_bytes(m, PayloadKind::Stage1Macho, plan.simulated)?)?
    }
    if let Some(k) = &plan.kernel {
        checked_bytes(k, PayloadKind::KernelImage16k, plan.simulated)?;
    }
    progress(15, "Verify", "Reviewed payload digests match");
    cancel.check()?;
    let target = if let Some(t) = &plan.existing_target {
        t.clone()
    } else {
        let op = if plan.mode == StubMode::GuidedRecovery { "CreateVolume" } else { "CreateVolumeGroup" };
        let req = PrivilegedOpRequest::new(&host, op, &plan.volume_name, "")?;
        progress(25, "Create", "Adding dedicated APFS target");
        let uuid = if plan.simulated {
            elevated::validate(&req, &host)?;
            crate::sim::create_target(&mut host, &plan.volume_name, op == "CreateVolumeGroup")?
        } else {
            let uuid = elevated::invoke(&req)?;
            host = inspect_host(false)?;
            uuid
        };
        let t = resolved(&host, &plan.volume_name)?;
        if !t.system_uuid.eq_ignore_ascii_case(&uuid) {
            return Err(InstallerError::ElevatedRejected("created volume identity changed".into()));
        }
        t
    };
    let params = ScriptParams::for_target(&host, &target, plan)?;
    let mut a = activation(&params, plan);
    if plan.mode == StubMode::GuidedRecovery {
        let guide=format!("1. Hold power and open Options.\n2. Reinstall macOS on {}.\n3. Return to this installer and select Existing Stub.",plan.volume_name);
        a.manifest_text = guide.clone();
        a.qr_payload_raw = guide.clone();
        a.qr_payload_macho = guide;
        a.short_1tr_cmd_raw.clear();
        a.short_1tr_cmd_macho.clear();
        a.exact_1tr_cmd_raw.clear();
        a.exact_1tr_cmd_macho.clear();
        a.kmutil_raw.clear();
        a.kmutil_macho.clear();
        progress(100, "Recovery", "Install macOS on the new volume, then rescan");
        return Ok(a);
    }
    progress(45, "Stage", "Preparing writable staging directory");
    cancel.check()?;
    if !plan.simulated {
        let mut transfer = None;
        let dir = match pinned_staging_dir(&target) {
            Ok(dir) => dir,
            Err(PinError::Permission) => {
                let req = PrivilegedOpRequest::new(&host, "StageRootOwned", &plan.volume_name, &target.system_uuid)?;
                let (scratch, dir) = elevated::stage_transfer(&req)?;
                transfer = Some((scratch, req));
                dir
            }
            Err(e) => return Err(e.installer()),
        };
        let current = inspect_host(false)?;
        if current.container_fingerprint != host.container_fingerprint
            || resolved(&current, &plan.volume_name)? != target
        {
            return Err(InstallerError::ElevatedRejected("staging mount changed".into()));
        }
        #[cfg(feature = "ipsw-fetch")]
        let params = if plan.mode == StubMode::IpswRangeFetch {
            progress(55, "IPSW", "Fetching matching Recovery artifacts");
            let mut params = params;
            params.recovery_artifacts =
                stage_recovery(plan.ipsw_url.as_deref().unwrap_or(""), &host, &dir, cancel, confirmed_url)?;
            params
        } else {
            params
        };
        progress(80, "Stage", "Writing verified stage-1 payloads");
        stage_files(&dir.path, plan, &params, &a, cancel)?;
        if let Some((_scratch, mut req)) = transfer {
            req.staging_digest = Some(elevated::transfer_digest(&dir)?);
            cancel.check()?;
            progress(90, "Authorize", "Publishing verified files on the root-owned target");
            elevated::invoke(&req)?;
        } else {
            let root = target.data_mount.as_deref().unwrap_or(&target.system_mount);
            let opts = crate::host_assets::HostCompanionOptions {
                hw_target: Some(host.target.clone()),
                connected_inputs_only: true,
                ..Default::default()
            };
            if let Ok(summary) = crate::host_assets::stage_host_companion_assets(Some(root), &opts) {
                progress(95, "Bluetooth & Fleet", &summary.summary_line());
            }
        }
    }
    progress(100, "Ready", "Recovery activation instructions ready");
    Ok(a)
}

pub struct UninstallRequest {
    pub volume_name: String,
    pub confirmed_name: String,
    pub target_uuid_or_group: String,
    pub container_fingerprint: [u8; 32],
    pub simulated: bool,
}

pub fn execute_uninstall(req: &UninstallRequest) -> Result<String> {
    if req.volume_name != req.confirmed_name {
        return Err(InstallerError::ElevatedRejected("volume name confirmation differs".into()));
    }
    let h = inspect_host(req.simulated)?;
    let mut op = PrivilegedOpRequest::new(&h, "DeleteMakepadVolume", &req.volume_name, &req.target_uuid_or_group)?;
    op.container_fingerprint = req.container_fingerprint;
    elevated::validate(&op, &h)?;
    if !h.simulated {
        elevated::invoke(&op)?;
    }
    Ok(format!("{}removed {}", if h.simulated { "Simulation: " } else { "" }, req.volume_name))
}

/// All source and destination roots are resolved from reviewed UUIDs in Recovery.
/// Construct a fresh sibling, then publish. Previously completed halves can be reused.
pub(crate) const CLONE_PROLOGUE: &str = r#"
[ "$NEW_VG_UUID" != "$HOST_VG_UUID" ] || exit 1
support_mount() {
    /usr/sbin/diskutil mount "$1" >&2
    m=$(mounted "$1") || exit 1
    [ "$(info "$m" APFSContainerReference)" = "$(info "$SYS_VOL" APFSContainerReference)" ] || exit 1
    printf '%s\n' "$m"
}
PB=$(support_mount "$PREBOOT_UUID")
RC=$(support_mount "$RECOVERY_UUID")
SRC="$PB/$HOST_VG_UUID"
DST="$PB/$NEW_VG_UUID"
RSRC="$RC/$HOST_VG_UUID"
RDST="$RC/$NEW_VG_UUID"
real_dir() { [ -d "$1" ] && [ "$(cd -P "$1" && pwd -P)" = "$1" ]; }
complete() { real_dir "$1" && [ ! -L "$1/.makepad-source" ] && [ "$(cat "$1/.makepad-source")" = "$HOST_VG_UUID" ]; }
copy_file() {
    real_dir "$SRC/${1%/*}" && [ -f "$SRC/$1" ] && [ ! -L "$SRC/$1" ] || exit 1
    mkdir -p "$WORK/${1%/*}"
    cp -p "$SRC/$1" "$WORK/$1"
}
# The active boot directory is either a unique NSIH or the target of Apple's boot link.
real_dir "$SRC" || exit 1
if [ ! -e "$DST" ] && [ ! -L "$DST" ]; then
    WORK=$(mktemp -d "$PB/.makepad-XXXXXXXX")
    BOOT=$(cd -P "$SRC/boot" && pwd -P)
    if [ "$BOOT" = "$SRC/boot" ]; then
        ACTIVE=
        for d in "$BOOT"/*; do
            n=${d##*/}
            [ "${#n}" -eq 96 ] || continue
            case "$n" in *[!0-9A-Fa-f]*) continue;; esac
            [ -z "$ACTIVE" ] || exit 1
            ACTIVE=$d
        done
    else
        ACTIVE=$BOOT
    fi
    real_dir "$ACTIVE" || exit 1
    NSIH=${ACTIVE##*/}
    [ "${#NSIH}" -eq 96 ] || exit 1
    case "$NSIH" in *[!0-9A-Fa-f]*) exit 1;; esac
    case "$ACTIVE" in "$SRC/$NSIH"|"$SRC/boot/$NSIH") ;; *) exit 1;; esac
    mkdir "$WORK/boot"
    /bin/cp -R -P "$ACTIVE" "$WORK/boot/$NSIH"
    copy_file System/Library/CoreServices/SystemVersion.plist
    copy_file System/Library/CoreServices/PlatformSupport.plist
    if [ -f "$SRC/usr/standalone/bootcaches.plist" ]; then copy_file usr/standalone/bootcaches.plist; fi
    echo "$HOST_VG_UUID" > "$WORK/.makepad-source"
    mv "$WORK" "$DST"
fi
complete "$DST" || exit 1
if [ ! -e "$RDST" ] && [ ! -L "$RDST" ]; then
    WORK=$(mktemp -d "$RC/.makepad-XXXXXXXX")
    if [ "$USE_IPSW" = 1 ]; then
        mkdir "$WORK/clone"
        cp "$DIR/stub-stage/arm64eBaseSystem.dmg" "$DIR/stub-stage/BaseSystem.chunklist" "$WORK/clone/"
        cp "$DST/System/Library/CoreServices/SystemVersion.plist" "$WORK/clone/SystemVersion.plist"
    elif ! real_dir "$RSRC"; then
        exit 1
    elif ! cp -cR "$RSRC" "$WORK/clone"; then
        WORK=$(mktemp -d "$RC/.makepad-XXXXXXXX")
        cp -a "$RSRC" "$WORK/clone"
    fi
    (set -C; echo "$HOST_VG_UUID" > "$WORK/clone/.makepad-source")
    mv "$WORK/clone" "$RDST"
    rmdir "$WORK"
fi
complete "$RDST" || exit 1
"#;
#[cfg(feature = "ipsw-fetch")]
use crate::ipsw_range::{extract_zip64_entry_verified, read_zip64_central_directory, HttpRangeSource};
#[cfg(feature = "ipsw-fetch")]
use makepad_network::blocking_http::CancelToken;
#[cfg(feature = "ipsw-fetch")]
fn manifest_sha(value: &crate::plist::Plist) -> Result<[u8; 32]> {
    let crate::plist::Plist::Other(text) = value else { return Err(manifest_error("expected manifest digest data")) };
    let mut bytes = Vec::new();
    let mut bits = 0;
    let mut acc = 0u32;
    let encoded: Vec<_> = text.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    if encoded.len() != 44 || encoded[43] != b'=' {
        return Err(manifest_error("expected a SHA-256 manifest digest"));
    }
    for &c in &encoded[..43] {
        let n = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(manifest_error("invalid base64 digest")),
        };
        acc = acc << 6 | n as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8)
        }
    }
    if acc & 3 != 0 {
        return Err(manifest_error("invalid manifest digest padding bits"));
    }
    bytes.try_into().map_err(|_| manifest_error("manifest digest algorithm is not SHA-256"))
}

#[cfg(feature = "ipsw-fetch")]
pub(crate) fn stage_recovery(
    url: &str,
    h: &crate::HostInfo,
    dir: &crate::staging::PinnedDir,
    cancel: &crate::CancelFlag,
    confirmed_url: Option<&str>,
) -> Result<Vec<(String, [u8; 32])>> {
    let mut src = HttpRangeSource::with_cancel(url, CancelToken::new(), cancel.clone(), confirmed_url)?;
    let staging = dir.child("stub-stage").map_err(crate::staging::PinError::installer)?;
    extract_recovery(&mut src, h, &staging.path)
}
#[cfg(feature = "ipsw-fetch")]
fn extract_recovery(src: &mut dyn crate::RangeSource, h: &HostInfo, stage: &Path) -> Result<Vec<(String, [u8; 32])>> {
    use crate::plist::{parse_plist, Plist};
    let entries = read_zip64_central_directory(src)?;
    let entry = |name: &str| {
        entries.iter().find(|e| e.file_name == name).ok_or_else(|| manifest_error(&format!("IPSW missing {name}")))
    };
    for name in ["BuildManifest.plist", "Restore.plist"] {
        extract_zip64_entry_verified(src, entry(name)?, &stage.join(name), None, 32 << 20)?;
    }
    let manifest = parse_plist(&std::fs::read_to_string(stage.join("BuildManifest.plist"))?)?;
    if manifest.str("ProductBuildVersion") != Some(&h.macos_build)
        || !manifest.array("SupportedProductTypes").iter().any(|v| matches!(v,Plist::Str(s) if s==&h.model))
    {
        return Err(manifest_error("IPSW build or supported Mac differs from host"));
    }
    let ids: Vec<_> = manifest
        .array("BuildIdentities")
        .iter()
        .filter(|v| v.get("Info").and_then(|i| i.str("DeviceClass")).is_some_and(|s| s.eq_ignore_ascii_case(&h.target)))
        .collect();
    if ids.is_empty() {
        return Err(manifest_error("no build identity for host board"));
    }
    let mut artifacts = Vec::new();
    let mut remaining = container(h)?.free;
    for (key, output, names) in [
        ("BaseSystem", "arm64eBaseSystem.dmg", &["arm64eBaseSystem.dmg", "BaseSystem.dmg"][..]),
        ("BaseSystemChunklist", "BaseSystem.chunklist", &["BaseSystem.chunklist"][..]),
    ] {
        let mut selected = None;
        for id in &ids {
            let Some(Plist::Dict(parts)) = id.get("Manifest") else {
                return Err(manifest_error("invalid identity manifest"));
            };
            for (component, v) in parts {
                let Some(path) = v.get("Info").and_then(|i| i.str("Path")) else { continue };
                if component != key && !names.contains(&path.rsplit('/').next().unwrap_or("")) {
                    continue;
                }
                let digest = v.get("Digest").map(manifest_sha).transpose()?;
                if selected.is_some_and(|(previous, hash)| previous != path || hash != digest) {
                    return Err(manifest_error("conflicting Recovery identities"));
                }
                selected = Some((path, digest));
            }
        }
        let (entry, sha) = if let Some((path, digest)) = selected {
            (entry(path)?, digest)
        } else {
            let mut matching = entries.iter().filter(|e| names.contains(&e.file_name.rsplit('/').next().unwrap_or("")));
            let e = matching.next().ok_or_else(|| manifest_error("missing BaseSystem image or chunklist"))?;
            if matching.next().is_some() {
                return Err(manifest_error("ambiguous Recovery artifact"));
            }
            (e, None)
        };
        let sha = extract_zip64_entry_verified(src, entry, &stage.join(output), sha.as_ref(), remaining)?;
        remaining -= entry.uncompressed_size;
        artifacts.push((output.into(), sha));
    }
    Ok(artifacts)
}

#[cfg(feature = "ipsw-fetch")]
fn manifest_error(s: &str) -> InstallerError {
    InstallerError::Zip64(s.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "ipsw-fetch")]
    #[test]
    fn ipsw_uses_host_build_and_board_and_checks_manifest_digest() {
        let url = "https://mirror.example/restore.ipsw";
        assert!(check_url(url, None).is_err());
        assert!(check_url(url, Some(url)).is_ok());
        assert!(check_url("http://mirror.example/restore.ipsw", Some("http://mirror.example/restore.ipsw")).is_err());
        assert!(check_url("https://mirror.example/other.ipsw", Some(url)).is_err());
        let mut host = crate::sim::host().unwrap();
        let xml = r#"<plist><dict><key>ProductBuildVersion</key><string>25B78</string><key>SupportedProductTypes</key><array><string>Mac16,10</string></array>
<key>BuildIdentities</key><array><dict><key>Info</key><dict><key>DeviceClass</key><string>j773gap</string></dict>
<key>Manifest</key><dict><key>BaseSystem</key><dict><key>Info</key><dict><key>Path</key><string>fixture.dmg</string></dict><key>Digest</key><data>w79H6h9KSmBUcDE8rLOkT0pGH2jG+uqwfnN2EMtayDU=</data></dict></dict></dict></array></dict></plist>"#;
        let archive = |xml: &str| {
            crate::sim::zip_fixture::members(
                &[
                    ("BuildManifest.plist", 8, xml.as_bytes()),
                    ("Restore.plist", 0, b"<plist><dict/></plist>"),
                    ("fixture.dmg", 8, b"firmware"),
                    ("Recovery/BaseSystem.chunklist", 0, b"chunklist"),
                ],
                0,
            )
        };
        let work = crate::TestDir::new();
        let hashes = extract_recovery(&mut archive(xml), &host, &work.0).unwrap();
        assert_eq!(hashes[0].1, makepad_os_core::ota::Sha256::digest(b"firmware"));
        assert_eq!(std::fs::read(work.0.join("BaseSystem.chunklist")).unwrap(), b"chunklist");
        assert!(extract_recovery(
            &mut archive(&xml.replace(
                "w79H6h9KSmBUcDE8rLOkT0pGH2jG+uqwfnN2EMtayDU=",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            )),
            &host,
            &work.0
        )
        .is_err());
        let strict = |doc: &str| {
            let temp = crate::TestDir::new();
            let files = [
                ("BuildManifest.plist", 8, doc.as_bytes()),
                ("fixture.dmg", 8, b"firmware"),
                ("BaseSystem.chunklist", 0, b"firmware"),
                ("Firmware/iBoot.img4", 8, b"firmware"),
            ];
            let mut source = crate::sim::zip_fixture::members(&files, 0);
            let restore = temp.0.join("restore");
            let recovery = temp.0.join("recovery");
            populate_from_ipsw_range(&mut source, &host, &restore, &recovery, 1 << 20, &CancelFlag::default())?;
            assert_eq!(std::fs::read(restore.join("Firmware/iBoot.img4"))?, b"firmware");
            assert_eq!(std::fs::read(recovery.join("arm64eBaseSystem.dmg"))?, b"firmware");
            Ok::<_, InstallerError>(())
        };
        let component = |key: &str, path: &str| {
            format!("<key>{key}</key><dict><key>Info</key><dict><key>Path</key><string>{path}</string></dict><key>Digest</key><data>w79H6h9KSmBUcDE8rLOkT0pGH2jG+uqwfnN2EMtayDU=</data></dict>")
        };
        let complete = xml.replace(
            "</dict></dict></array>",
            &format!(
                "{}{}</dict></dict></array>",
                component("BaseSystemChunklist", "BaseSystem.chunklist"),
                component("iBoot", "Firmware/iBoot.img4")
            ),
        );
        strict(&complete).unwrap();
        assert!(strict(xml).is_err(), "unsigned or missing recovery components");
        assert!(strict(&complete.replace("j773gap", "wrongboard")).is_err());
        host.macos_build = "other build".into();
        assert!(extract_recovery(&mut archive(xml), &host, &work.0).is_err());
    }
    #[test]
    fn local_host_clone_script_enforces_uuid_inequality_and_firmware_allowlist() {
        let h = crate::sim::host().unwrap();
        let f = crate::sim::payloads();
        let plan = build_install_plan(
            &h,
            InstallRequest {
                mode: StubMode::LocalHostClone,
                volume_name: "MakepadOS-Test".into(),
                min_free_gib: 0,
                raw: f.raw.unwrap(),
                macho: f.macho,
                kernel: None,
                ipsw_url: None,
            },
        )
        .unwrap();
        let a = execute_install(&plan, &CancelFlag::default(), |_| {}).unwrap();
        assert_eq!(a.staging_dir, Path::new("/Volumes/MakepadOS-Test - Data/MakepadOS"));
        let p = ScriptParams::for_target(&h, &h.candidates[0], &plan).unwrap();
        let script = generate_install_1tr_script(&p);
        assert!(
            script.find("[ \"$NEW_VG_UUID\" != \"$HOST_VG_UUID\" ] || exit 1").unwrap()
                < script.find("cp -cR").unwrap()
        );
        for allowed in [
            "boot/$NSIH",
            "System/Library/CoreServices/SystemVersion.plist",
            "System/Library/CoreServices/PlatformSupport.plist",
            "usr/standalone/bootcaches.plist",
            "cp -cR",
            "cp -a",
        ] {
            assert!(script.contains(allowed), "{allowed}")
        }
        for secret in ["CryptoUsers", "AdminUserRecoveryInfo", "dslocal", "cp -R \"$SRC\""] {
            assert!(!script.contains(secret))
        }
        let bad = ScriptParams { host_group_uuid: p.target.group_uuid.to_lowercase(), ..p };
        assert!(!generate_install_1tr_script(&bad).contains("kmutil"));
    }
}

/// Extract a same-build, board-matched IPSW into fresh private Preboot and Recovery
/// directories. Refuse ambiguous identities and components without a SHA-256 manifest digest.
#[cfg(feature = "ipsw-fetch")]
pub fn populate_from_ipsw_range(
    src: &mut dyn crate::RangeSource,
    host: &HostInfo,
    restore: &Path,
    recovery: &Path,
    capacity: u64,
    cancel: &CancelFlag,
) -> Result<()> {
    use crate::plist::{parse_plist, Plist};
    use std::{collections::BTreeMap, fs};
    cancel.check()?;
    let entries = read_zip64_central_directory(src)?;
    let entry = |path: &str| {
        crate::dedicated_stub::unique(entries.iter().filter(|e| e.file_name == path), "missing or ambiguous IPSW member")
    };
    fs::create_dir(restore)?;
    fs::create_dir(recovery)?;
    let mut remaining = capacity;
    let mut extract = |path: &str, dest: &Path, sha: Option<&[u8; 32]>| -> Result<()> {
        cancel.check()?;
        let e = entry(path)?;
        extract_zip64_entry_verified(src, e, dest, sha, remaining)?;
        remaining -= e.uncompressed_size;
        Ok(())
    };
    let manifest_file = restore.join("BuildManifest.plist");
    extract("BuildManifest.plist", &manifest_file, None)?;
    let m = parse_plist(&fs::read_to_string(manifest_file)?)?;
    let identities = dedicated_ipsw_identities(&m, host)?;
    let mut selected = BTreeMap::new();
    for id in identities {
        let Some(Plist::Dict(items)) = id.get("Manifest") else {
            return Err(manifest_error("invalid board manifest"));
        };
        for (key, v) in items {
            let Some(path) = v.get("Info").and_then(|i| i.str("Path")) else {
                continue;
            };
            let leaf = path.rsplit('/').next().unwrap_or("");
            let target = match (key.as_str(), leaf) {
                ("BaseSystem", _) | (_, "arm64eBaseSystem.dmg" | "BaseSystem.dmg") => {
                    recovery.join("arm64eBaseSystem.dmg")
                }
                ("BaseSystemChunklist", _) | (_, "BaseSystem.chunklist") => recovery.join("BaseSystem.chunklist"),
                _ if path.starts_with("Firmware/") || leaf.starts_with("kernelcache.release.") => restore.join(path),
                _ => continue,
            };
            let _ = entry(path)?; // Central-directory reader rejects absolute, dot and parent components.
            if path.split('/').any(crate::staging::excluded_firmware) {
                return Err(manifest_error("unexpected private firmware path"));
            }
            let sha = manifest_sha(v.get("Digest").ok_or_else(|| manifest_error("missing firmware digest"))?)?;
            if selected.insert(target, (path, sha)).is_some_and(|old| old != (path, sha)) {
                return Err(manifest_error("ambiguous board firmware selection"));
            }
        }
    }
    for required in ["arm64eBaseSystem.dmg", "BaseSystem.chunklist"] {
        if !selected.contains_key(&recovery.join(required)) {
            return Err(manifest_error("missing verified Recovery component"));
        }
    }
    if !selected.keys().any(|path| path.starts_with(restore)) {
        return Err(manifest_error("no verified boot firmware"));
    }
    for (dest, (path, sha)) in selected {
        fs::create_dir_all(dest.parent().ok_or_else(|| manifest_error("invalid firmware path"))?)?;
        extract(path, &dest, Some(&sha))?;
    }
    Ok(())
}

#[cfg(feature = "ipsw-fetch")]
pub(crate) fn dedicated_ipsw_identities<'a>(m: &'a crate::Plist, host: &HostInfo) -> Result<Vec<&'a crate::Plist>> {
    use crate::Plist;
    if m.str("ProductBuildVersion") != Some(&host.macos_build)
        || !m.array("SupportedProductTypes").iter().any(|v| matches!(v,Plist::Str(s) if s == &host.model))
    {
        return Err(manifest_error("IPSW build or product differs from the booted system"));
    }
    let identities: Vec<_> = m
        .array("BuildIdentities")
        .iter()
        .filter(|id| {
            id.get("Info").and_then(|i| i.str("DeviceClass")).is_some_and(|s| s.eq_ignore_ascii_case(&host.target))
        })
        .collect();
    if identities.is_empty() {
        return Err(manifest_error("IPSW has no matching board identity"));
    }
    Ok(identities)
}
