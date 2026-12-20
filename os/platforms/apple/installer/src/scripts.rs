#![forbid(unsafe_code)]

use crate::{
    apfs::{check_volume_name, valid_uuid, ResolvedTarget},
    hex,
    host::{HostInfo, STAGE1_BIN, STAGE1_MACHO},
    stub::{BootOutcome, InstallPlan, StubMode},
    InstallerError, Result,
};

pub const SHORT_1TR: &str = "sh /Volumes/*/MakepadOS/go.sh";
pub const INSTALL_SCRIPT: &str = "install-1tr.sh";
pub const GO_SCRIPT: &str = "go.sh";
pub(crate) const GO_LEGACY_TRAMPOLINE: &str = r#"#!/bin/sh
set -eu
case "$#:${1:-raw}" in 0:raw|1:raw|1:macho) ;; *) echo 'Use the exact installer path for the intended volume.' >&2; exit 2;; esac
exec /bin/sh "${0%/*}/install-1tr.sh" "${1:-raw}"
"#;
const UI_PREAMBLE: &str = r#"C_RST='' C_BOLD='' C_DIM='' C_CYN='' C_BCYN='' C_GRN=''
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-}" != dumb ]; then
    _ESC=$(printf '\033'); C_RST="${_ESC}[0m"; C_BOLD="${_ESC}[1m"; C_DIM="${_ESC}[2m"
    C_CYN="${_ESC}[36m"; C_BCYN="${_ESC}[1;36m"; C_GRN="${_ESC}[1;32m"
    printf '\n%s%s%s%s%s%s\n' "$C_BCYN" '   __  __    _    _  __ _____ ____    _    ____  ' "$C_RST" "$C_BOLD" '  ___   ____' "$C_RST"
    printf '%s%s%s%s%s%s\n' "$C_BCYN" '  |  \/  |  / \  | |/ /| ____|  _ \  / \  |  _ \ ' "$C_RST" "$C_BOLD" ' / _ \ / ___|' "$C_RST"
    printf '%s%s%s%s%s%s\n' "$C_BCYN" '  | |\/| | / _ \ |  <  |  _| | |_) |/ _ \ | | | |' "$C_RST" "$C_BOLD" '| | | |\___ \' "$C_RST"
    printf '%s%s%s%s%s%s\n' "$C_BCYN" '  | |  | |/ ___ \| . \ | |___|  __// ___ \| |_| |' "$C_RST" "$C_BOLD" '| |_| | ___) |' "$C_RST"
    printf '%s%s%s%s%s%s\n\n' "$C_BCYN" '  |_|  |_/_/   \_\_|\_\|_____|_|  /_/   \_\____/ ' "$C_RST" "$C_BOLD" ' \___/ |____/' "$C_RST"
fi
fail() { _r=''; _n=''; if [ -t 2 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-}" != dumb ]; then _r=$(printf '\033[1;31m'); _n=$(printf '\033[0m'); fi; printf '%s%s%s\n' "$_r" "$1" "$_n" >&2; exit 1; }
say() { printf '%s%s%s\n' "$1" "$2" "$C_RST"; }
has_in() { printf '%s\n' "$1" | grep -Eiq "$2"; }
say "$C_CYN" 'MakepadOS setup (macOS stays untouched)'
"#;

const PAIRED_1TR: &str = r#"'OS Pairing Status[[:space:]]*:[[:space:]]*Paired[[:space:]]*$' &&
    has_in "$POLICY" 'OS Type[[:space:]]*:[[:space:]]*(one true recovery(OS)?|1TR)[[:space:]]*$' ||
    fail 'Not in paired Recovery. Shut down (not Restart), hold Power for Options, and rerun go.sh.'
"#;

const REBOOT: &str = r#"say "$C_GRN" 'MakepadOS is ready. Rebooting in 3s... (Hold Power at startup to boot macOS.)'
sleep 3
reboot
"#;

const SHA256_HELPER: &str = r#"verify_sha256() {
    if command -v sha256 >/dev/null 2>&1; then
        GOT=$(sha256 -q "$1") || fail "$3"
        [ "$GOT" = "$2" ] || fail "$3"
    elif command -v sha256sum >/dev/null 2>&1; then
        GOT=$(sha256sum "$1") || fail "$3"
        [ "${GOT%% *}" = "$2" ] || fail "$3"
    elif command -v shasum >/dev/null 2>&1; then
        GOT=$(shasum -a 256 "$1") || fail "$3"
        [ "${GOT%% *}" = "$2" ] || fail "$3"
    elif command -v openssl >/dev/null 2>&1; then
        GOT=$(openssl dgst -sha256 "$1") || fail "$3"
        [ "${GOT##* }" = "$2" ] || fail "$3"
    else
        fail 'No SHA-256 tool (sha256, sha256sum, shasum, or openssl) is available to verify SHA-256.'
    fi
}
"#;

pub fn format_1tr_qr_payload(volume_name: &str, outcome: BootOutcome) -> String {
    let name = if check_volume_name(volume_name).is_ok() { volume_name } else { "MakepadOS" };
    let suffix = if outcome == BootOutcome::Macho { " macho" } else { "" };
    format!("1. Shut down (not Restart), hold Power for Options.\n2. Utilities > Terminal\n3. {SHORT_1TR}{suffix}\n4. Hold Power to boot {name}.")
}
#[derive(Clone, Debug)]
pub struct ScriptParams {
    pub target: ResolvedTarget,
    pub host_group_uuid: String,
    pub data_uuid: String,
    pub preboot_uuid: String,
    pub recovery_uuid: String,
    pub mode: StubMode,
    pub raw_sha256: [u8; 32],
    pub macho_sha256: Option<[u8; 32]>,
    pub recovery_artifacts: Vec<(String, [u8; 32])>,
}

impl ScriptParams {
    pub(crate) fn for_target(host: &HostInfo, t: &ResolvedTarget, plan: &InstallPlan) -> Result<Self> {
        let c = host
            .containers
            .iter()
            .find(|c| c.reference == plan.container_ref)
            .ok_or_else(|| InstallerError::ElevatedRejected("container missing".into()))?;
        let support = |role: &str| {
            c.volumes.iter().find(|v| v.roles.iter().any(|r| r == role)).map(|v| v.uuid.clone()).unwrap_or_default()
        };
        let data_uuid = match &t.data_device {
            Some(d) => c
                .volumes
                .iter()
                .find(|v| &v.device == d)
                .ok_or_else(|| InstallerError::ElevatedRejected("missing Data identity".into()))?
                .uuid
                .clone(),
            None => t.system_uuid.clone(),
        };
        let preboot_uuid = support("Preboot");
        let recovery_uuid = support("Recovery");
        if matches!(plan.mode, StubMode::LocalHostClone | StubMode::IpswRangeFetch)
            && (!valid_uuid(&t.group_uuid) || !valid_uuid(&preboot_uuid) || !valid_uuid(&recovery_uuid))
        {
            return Err(InstallerError::ElevatedRejected("cannot pin stub group and its support volumes".into()));
        }
        Ok(Self {
            target: t.clone(),
            host_group_uuid: host.boot_volume.group.clone(),
            data_uuid,
            preboot_uuid,
            recovery_uuid,
            mode: plan.mode,
            recovery_artifacts: Vec::new(),
            raw_sha256: plan.raw.sha256,
            macho_sha256: plan.macho.as_ref().map(|p| p.sha256),
        })
    }
}

pub fn generate_install_1tr_script(p: &ScriptParams) -> String {
    let t = &p.target;
    let group = if t.group_uuid.is_empty() { &t.system_uuid } else { &t.group_uuid };
    let cloning = matches!(p.mode, StubMode::LocalHostClone | StubMode::IpswRangeFetch);
    let valid = check_volume_name(&t.volume_name).is_ok()
        && [group, &p.host_group_uuid, &t.system_uuid, &p.data_uuid].iter().all(|id| valid_uuid(id))
        && [group, &t.system_uuid, &p.data_uuid].iter().all(|id| !id.eq_ignore_ascii_case(&p.host_group_uuid))
        && (!cloning || (valid_uuid(&p.preboot_uuid) && valid_uuid(&p.recovery_uuid)));
    if !valid {
        return "#!/bin/sh\necho 'Invalid or protected target identity' >&2\nexit 1\n".into();
    }
    let mut script = format!(
        "#!/bin/sh\nset -eu\nexport PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C\n{UI_PREAMBLE}"
    );
    script.push_str(&format!(
        r#"changed() {{ fail '{} is missing or changed. Rerun the installer in macOS.'; }}
NEW_VG_UUID='{}'
HOST_VG_UUID='{}'
NEW_SYS_UUID='{}'
DATA_UUID='{}'
[ "$NEW_VG_UUID" != "$HOST_VG_UUID" ] || changed
info() {{ /usr/sbin/diskutil info -plist "$1" | /usr/bin/plutil -extract "$2" raw -o - -; }}
mounted() {{
    m=$(info "$1" MountPoint) || exit 1
    case "$m" in /Volumes/*) ;; *) exit 1;; esac
    [ "$(cd -P "$m" && pwd -P)" = "$m" ] && [ "$(info "$m" VolumeUUID)" = "$1" ] || exit 1
    printf '%s\n' "$m"
}}
SYS_VOL=$(mounted "$NEW_SYS_UUID") || changed
DATA_VOL=$(mounted "$DATA_UUID") || changed
[ "$(info "$SYS_VOL" VolumeName)" = '{}' ] || changed
[ "$(info "$SYS_VOL" Internal)" = true ] || changed
[ "$(info "$SYS_VOL" APFSContainerReference)" = "$(info "$DATA_VOL" APFSContainerReference)" ] || changed
"#,
        t.volume_name,
        group.to_ascii_uppercase(),
        p.host_group_uuid.to_ascii_uppercase(),
        t.system_uuid.to_ascii_uppercase(),
        p.data_uuid.to_ascii_uppercase(),
        t.volume_name
    ));
    if !t.group_uuid.is_empty() {
        script.push_str(
            r#"[ "$(info "$SYS_VOL" APFSVolumeGroupID)" = "$NEW_VG_UUID" ] || changed
[ "$(info "$DATA_VOL" APFSVolumeGroupID)" = "$NEW_VG_UUID" ] || changed
"#,
        );
    }
    script.push_str(&format!(
        r#"DIR="$DATA_VOL/MakepadOS"
[ -d "$DIR" ] && [ ! -L "$DIR" ] || changed
case "${{1:-raw}}" in
raw) IMG="$DIR/{STAGE1_BIN}"; SHA='{}'; set -- --raw --entry-point 2048 --lowest-virtual-address 0;;
"#,
        hex(&p.raw_sha256)
    ));
    if let Some(sha) = &p.macho_sha256 {
        script.push_str(&format!("macho) IMG=\"$DIR/{STAGE1_MACHO}\"; SHA='{}'; set --;;\n", hex(sha)))
    }
    script.push_str(
        r#"*) echo 'Unknown or unavailable stage-1 format' >&2; exit 2;;
esac
[ -f "$IMG" ] && [ ! -L "$IMG" ] || changed
"#,
    );
    script += SHA256_HELPER;
    script += "verify_sha256 \"$IMG\" \"$SHA\" 'Stage-1 SHA-256 mismatch. Rerun the installer in macOS.'\n";
    script += "POLICY=$(bputil -d 2>&1 || true)\nhas_in \"$POLICY\" ";
    script += PAIRED_1TR;
    if cloning {
        script += &format!(
            "PREBOOT_UUID='{}'\nRECOVERY_UUID='{}'\n",
            p.preboot_uuid.to_ascii_uppercase(),
            p.recovery_uuid.to_ascii_uppercase()
        );
        script += "USE_IPSW=0\n";
        if !p.recovery_artifacts.is_empty() {
            for name in ["arm64eBaseSystem.dmg", "BaseSystem.chunklist"] {
                let Some((_, sha)) = p.recovery_artifacts.iter().find(|(n, _)| n == name) else {
                    return "#!/bin/sh\nexit 1\n".into();
                };
                script += &format!(
                    r#"[ ! -L "$DIR/stub-stage" ] && [ -f "$DIR/stub-stage/{name}" ] && [ ! -L "$DIR/stub-stage/{name}" ] || changed
verify_sha256 "$DIR/stub-stage/{name}" '{}' 'Recovery artifact SHA-256 mismatch: {name}. Rerun the installer in macOS.'
"#,
                    hex(sha)
                );
            }
            script += "USE_IPSW=1\n";
        }
        script += "echo 'Preparing boot files...'\n";
        script += crate::stub::CLONE_PROLOGUE;
    }
    script += "POLICY=$(bputil -d -v \"$NEW_VG_UUID\" 2>/dev/null || true)\n";
    script += &configure_and_verify(
        "$NEW_VG_UUID",
        "$SYS_VOL",
        &format!("Select {} in Startup Disk, shut down, hold Power for Options > Utilities > Startup Security Utility, choose Reduced Security, and rerun go.sh.", t.volume_name),
    );
    script += &format!(r#"STARTUP=$(bless --getBoot 2>/dev/null) || STARTUP=
STARTUP_ID=
if [ -n "$STARTUP" ]; then
    STARTUP_ID=$(info "$STARTUP" APFSVolumeGroupID 2>/dev/null) || STARTUP_ID=
    [ -n "$STARTUP_ID" ] || STARTUP_ID=$(info "$STARTUP" VolumeUUID 2>/dev/null) || STARTUP_ID=
fi
if [ -n "$STARTUP_ID" ] && [ "$STARTUP_ID" = "$NEW_VG_UUID" ]; then
{REBOOT}else
    say "$C_GRN" 'MakepadOS is ready. Shut down, then hold Power at startup and choose "{}".'
fi
"#, t.volume_name);
    script
}

/// From a captured `$POLICY` to a verified one: `kmutil configure-boot` first (its one prompt
/// also lowers Full Security), `bputil` only when that fails on Full Security, then the
/// Permissive policy and its custom boot image hash are read back.
fn configure_and_verify(vg_var: &str, sys_var: &str, lower_by_hand: &str) -> String {
    format!(r#"FULL=0
if has_in "$POLICY" 'Security Mode:[[:space:]]*Full([[:space:]]|$)'; then
    FULL=1
elif [ -n "$POLICY" ] && ! has_in "$POLICY" 'Security Mode:[[:space:]]*(Reduced|Permissive)([[:space:]]|$)'; then
    fail 'Unrecognized LocalPolicy security mode.'
fi
configure() {{ kmutil configure-boot -v "{sys_var}" -c "$IMG" "$@"; }}
echo 'Enter your Mac username and password when asked, then y to confirm.'
if ! configure "$@"; then
    [ "$FULL" = 1 ] || fail 'kmutil configure-boot failed. Check the username and password, then rerun go.sh.'
    echo 'Lowering security for MakepadOS only. Enter your password again.'
    bputil -n -v "{vg_var}" || bputil -g -v "{vg_var}" || fail '{lower_by_hand}'
    configure "$@" || fail 'kmutil configure-boot failed. Check the username and password, then rerun go.sh.'
fi
POLICY=$(bputil -d -v "{vg_var}") || POLICY=
has_in "$POLICY" 'Security Mode:[[:space:]]*Permissive([[:space:]]|$)' &&
    has_in "$POLICY" 'fuOS Image4 Hash[[:space:]]+\(coih\):[[:space:]]*[[:xdigit:]]{{96}}[[:space:]]*$' ||
    fail 'Could not verify the Permissive policy and boot image hash. Rerun go.sh.'
"#)
}

#[derive(Clone, Debug)]
pub struct Step2Params {
    pub system_uuid: String,
    pub stub_vg_uuid: String,
    pub host_vg_uuid: String,
    pub raw_sha256: [u8; 32],
    pub macho_sha256: Option<[u8; 32]>,
}

pub fn generate_go_trampoline() -> &'static str {
    "#!/bin/sh\nset -eu\nexec /bin/sh \"$(cd -P \"$(dirname \"$0\")\" && pwd -P)/MakepadOS/step2.sh\" \"$@\"\n"
}

pub fn generate_step2_script(p: &Step2Params) -> String {
    if ![&p.system_uuid, &p.stub_vg_uuid, &p.host_vg_uuid].iter().all(|v| valid_uuid(v))
        || p.system_uuid.eq_ignore_ascii_case(&p.host_vg_uuid)
        || p.stub_vg_uuid.eq_ignore_ascii_case(&p.host_vg_uuid)
    {
        return "#!/bin/sh\necho 'Invalid stub identity' >&2\nexit 1\n".into();
    }
    let mut script = format!("#!/bin/sh\nset -eu\nexport PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C\nSTUB_SYS_UUID='{}'\nSTUB_VG_UUID='{}'\nHOST_VG_UUID='{}'\nRAW_SHA='{}'\nMACHO_SHA='{}'\n{UI_PREAMBLE}",
        p.system_uuid.to_uppercase(), p.stub_vg_uuid.to_uppercase(), p.host_vg_uuid.to_uppercase(), hex(&p.raw_sha256),
        p.macho_sha256.as_ref().map(|d| hex(d)).unwrap_or_default());
    script.push_str(r#"[ "$STUB_VG_UUID" != "$HOST_VG_UUID" ] || fail 'Refusing to change the host volume group.'
changed() { fail 'MakepadOS is missing or changed. Rerun the installer in macOS.'; }
info() { diskutil info -plist "$1" | plutil -extract "$2" raw -o - -; }
SYS_MOUNT=$(info "$STUB_SYS_UUID" MountPoint) || changed
case "$SYS_MOUNT" in /Volumes/*) ;; *) changed ;; esac
[ "$(cd -P "$SYS_MOUNT" && pwd -P)" = "$SYS_MOUNT" ] &&
    [ "$(info "$SYS_MOUNT" VolumeUUID)" = "$STUB_SYS_UUID" ] &&
    [ "$(info "$SYS_MOUNT" Internal)" = true ] &&
    [ "$(info "$SYS_MOUNT" APFSVolumeGroupID)" = "$STUB_VG_UUID" ] || changed
SCRIPT_DIR=$(cd -P "$(dirname "$0")" && pwd -P)
[ "${SCRIPT_DIR##*/}" = MakepadOS ] && [ "$(info "${SCRIPT_DIR%/*}" APFSVolumeGroupID)" = "$STUB_VG_UUID" ] || changed
usage() { echo 'usage: go.sh [raw|macho]' >&2; exit 2; }
[ "$#" -le 1 ] || usage
case "${1:-raw}" in
raw) IMG="$SCRIPT_DIR/makepad-stage1.bin"; SHA=$RAW_SHA; set -- --raw --entry-point 2048 --lowest-virtual-address 0 ;;
macho) IMG="$SCRIPT_DIR/makepad-stage1.macho"; SHA=$MACHO_SHA; set -- ;;
*) usage ;;
esac
[ -n "$SHA" ] && [ -f "$IMG" ] && [ ! -L "$IMG" ] || changed
"#);
    script.push_str(SHA256_HELPER);
    script.push_str(r#"verify_sha256 "$IMG" "$SHA" 'Stage-1 SHA-256 mismatch. Rerun the installer in macOS.'
STARTUP=$(bless --getBoot 2>/dev/null) || STARTUP=
[ "$(info "$STARTUP" APFSVolumeGroupID 2>/dev/null)" = "$STUB_VG_UUID" ] ||
    fail 'MakepadOS is not the startup disk. Select it in Startup Disk, shut down, hold Power for Options, and rerun go.sh.'
POLICY=$(bputil -d -v "$STUB_VG_UUID" || true)
has_in "$POLICY" "#);
    script.push_str(PAIRED_1TR);
    script.push_str(&configure_and_verify(
        "$STUB_VG_UUID",
        "$SYS_MOUNT",
        "Open Utilities > Startup Security Utility, choose Reduced Security for MakepadOS, and rerun go.sh.",
    ));
    script.push_str(REBOOT);
    script
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim;

    fn step2() -> Step2Params {
        Step2Params {
            system_uuid: sim::TARGET_GROUP.into(),
            stub_vg_uuid: "abba0000-0000-4000-8000-000000000001".into(),
            host_vg_uuid: sim::HOST_GROUP.into(),
            raw_sha256: [0xab; 32],
            macho_sha256: Some([0xcd; 32]),
        }
    }

    #[test]
    fn step2_rejects_stub_vg_matching_host_vg_in_rust() {
        let p = step2();
        for host_vg_uuid in [p.stub_vg_uuid.clone(), p.stub_vg_uuid.to_ascii_uppercase()] {
            let refused = generate_step2_script(&Step2Params { host_vg_uuid, ..p.clone() });
            assert_eq!(refused, "#!/bin/sh\necho 'Invalid stub identity' >&2\nexit 1\n");
        }
    }

    #[cfg(unix)]
    fn legacy() -> ScriptParams {
        let target = sim::host().unwrap().candidates.remove(0);
        ScriptParams {
            data_uuid: target.group_uuid.clone(),
            target,
            host_group_uuid: sim::HOST_GROUP.into(),
            preboot_uuid: "30000000-0000-4000-8000-000000000002".into(),
            recovery_uuid: "30000000-0000-4000-8000-000000000003".into(),
            mode: StubMode::ExistingStub,
            raw_sha256: [0xab; 32],
            macho_sha256: Some([0xcd; 32]),
            recovery_artifacts: vec![],
        }
    }

    #[test]
    #[cfg(unix)]
    fn sha256_verifier_uses_shasum_falls_back_to_openssl_and_fails_closed() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        let dir = crate::TestDir::new();
        let file = dir.0.join("payload");
        fs::write(&file, b"fixture").unwrap();
        let digest = hex(&makepad_os_core::ota::Sha256::digest(b"fixture"));
        for tool in ["sha256", "sha256sum", "shasum", "openssl", "none"] {
            let bin = dir.0.join(tool);
            fs::create_dir(&bin).unwrap();
            if tool != "none" {
                let body = match tool {
                    "sha256" => r#"[ "$1" = '-q' ] && [ -f "$2" ] && printf '%s\n' "$HASH""#,
                    "sha256sum" => r#"[ -f "$1" ] && printf '%s  %s\n' "$HASH" "$1""#,
                    "shasum" => r#"[ "$1 $2" = '-a 256' ] && [ -f "$3" ] && printf '%s  %s\n' "$HASH" "$3""#,
                    _ => r#"[ "$1 $2" = 'dgst -sha256' ] && [ -f "$3" ] && printf 'SHA256(%s)= %s\n' "$3" "$HASH""#,
                };
                let fake = bin.join(tool);
                fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
                fs::set_permissions(fake, fs::Permissions::from_mode(0o755)).unwrap();
            }
            for script in [generate_step2_script(&step2()), generate_install_1tr_script(&legacy())] {
                let fail = script.lines().find(|line| line.starts_with("fail()")).unwrap();
                let start = script.find("verify_sha256()").unwrap();
                let (helper, _) = script[start..].split_once("\n}\n").unwrap();
                let sh = format!("set -eu\n{fail}\n{helper}\n}}\nverify_sha256 \"$FILE\" \"$EXPECTED\" mismatch");
                for expected in [digest.as_str(), "mismatch"] {
                    let result = Command::new("/bin/sh").args(["-c", &sh]).env("PATH", &bin)
                        .env("FILE", &file).env("HASH", &digest).env("EXPECTED", expected).output().unwrap();
                    if tool == "none" || expected != digest {
                        assert_eq!(result.status.code(), Some(1));
                        let message = if tool == "none" { "No SHA-256 tool" } else { "mismatch" };
                        assert!(String::from_utf8_lossy(&result.stderr).contains(message));
                    } else {
                        assert!(result.status.success());
                    }
                }
            }
        }
    }

    /// The generated script from `from` on, behind its own UI preamble and shell stand-ins for
    /// every system tool; stdout, stderr and whether it succeeded.
    #[cfg(unix)]
    fn run_from(script: &str, from: &str, env: &[(&str, &str)]) -> (String, String, bool) {
        let ui = &script[script.find("C_RST=").unwrap()..];
        let ui = &ui[..ui.find("'MakepadOS setup").unwrap()];
        let ui = &ui[..ui.rfind('\n').unwrap()];
        let body = &script[script.find(from).unwrap()..];
        let sh = format!(r#"set -eu
{ui}
say "$C_BOLD" 'MakepadOS setup (macOS stays untouched)'
STUB_VG_UUID=target NEW_VG_UUID=target SYS_MOUNT=/Volumes/M SYS_VOL=/Volumes/M IMG=/Volumes/M/stage1
bputil() {{
    case "$1" in
    -d) if [ -n "${{configured:-}}" ]; then printf 'Security Mode: Permissive \nfuOS Image4 Hash (coih): %s\n' "$HASH"
        else printf 'OS Type: %s\nOS Pairing Status: Paired\n%s \n' "$OS_TYPE" "$BEFORE"; fi ;;
    -n) echo 'bputil -n'; [ "$BPUTIL_N" = ok ] && lowered=1 ;;
    -g) echo 'bputil -g'; [ "$BPUTIL_G" = ok ] && lowered=1 ;;
    esac
}}
kmutil() {{ echo "kmutil $*"; [ "$KMUTIL" = ok ] || [ -n "${{lowered:-}}" ] || return 1; configured=1; }}
bless() {{ echo startup; }}
info() {{ echo "$BOOT_ID"; }}
sleep() {{ echo "sleep $1"; }}
reboot() {{ echo rebooted; }}
set -- --raw
{body}"#);
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", &sh]).env("HASH", "a".repeat(96)).env("OS_TYPE", "One True RecoveryOS")
            .env("BEFORE", "Security Mode: Full").env("KMUTIL", "ok").env("BPUTIL_N", "ok").env("BPUTIL_G", "ok")
            .env("BOOT_ID", "target").env_remove("NO_COLOR");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.success())
    }

    #[test]
    #[cfg(unix)]
    fn legacy_install_1tr_script_enforces_paired_1tr_kmutil_first_coih_and_conditional_reboot() {
        use std::process::Command;
        let mut p = legacy();
        for (mode, ipsw) in [
            (StubMode::ExistingStub, false), (StubMode::LocalHostClone, false),
            (StubMode::LocalHostClone, true), (StubMode::IpswRangeFetch, true),
        ] {
            p.mode = mode;
            if ipsw {
                p.recovery_artifacts = vec![("arm64eBaseSystem.dmg".into(), [1; 32]), ("BaseSystem.chunklist".into(), [2; 32])];
            }
            let script = generate_install_1tr_script(&p);
            let syntax = Command::new("/bin/sh").args(["-n", "-c", &script]).output().unwrap();
            assert!(syntax.status.success(), "{}", String::from_utf8_lossy(&syntax.stderr));
            let mut tail = script.as_str();
            for check in ["LC_ALL=C", "[ \"$NEW_VG_UUID\" != \"$HOST_VG_UUID\" ]", "Internal", "verify_sha256 \"$IMG\"",
                "POLICY=$(bputil -d ", "OS Pairing Status", "Shut down (not Restart)",
                "POLICY=$(bputil -d -v", "Unrecognized LocalPolicy security mode", "kmutil configure-boot", "if ! configure \"$@\"",
                "bputil -n -v", "bputil -g -v", "configure \"$@\" ||", "POLICY=$(bputil -d -v",
                "Permissive", "fuOS Image4 Hash", "[[:xdigit:]]{96}", "bless --getBoot", "APFSVolumeGroupID", "VolumeUUID",
                "[ \"$STARTUP_ID\" = \"$NEW_VG_UUID\" ]", "\nreboot\n", "Shut down, then hold Power"] {
                tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or misplaced {check}")).1;
            }
            if mode != StubMode::ExistingStub {
                let clone = script.find(crate::stub::CLONE_PROLOGUE).unwrap();
                assert!(script.find("POLICY=$(bputil -d ").unwrap() < clone && clone < script.find("POLICY=$(bputil -d -v").unwrap());
                if ipsw {
                    for (name, sha) in &p.recovery_artifacts {
                        assert!(script[..clone].contains(&format!(r#"verify_sha256 "$DIR/stub-stage/{name}" '{}'"#, hex(sha))));
                    }
                }
            }
        }

        p.mode = StubMode::ExistingStub;
        let script = generate_install_1tr_script(&p);
        for (os_type, ok) in [("macOS", false), ("Fallback RecoveryOS", false), ("One True RecoveryOS", true), ("1TR", true)] {
            let (out, err, success) = run_from(&script, "POLICY=$(bputil -d ", &[("OS_TYPE", os_type)]);
            assert_eq!(success, ok, "{os_type}: {err}");
            if !ok {
                assert_eq!(err, "Not in paired Recovery. Shut down (not Restart), hold Power for Options, and rerun go.sh.\n");
                assert!(!out.contains("kmutil"), "{out}");
            }
        }
        let (out, _, ok) = run_from(&script, "POLICY=$(bputil -d ", &[("BOOT_ID", "host")]);
        assert!(ok && !out.contains("rebooted") && out.ends_with("Shut down, then hold Power at startup and choose \"MakepadOS-Boot\".\n"), "{out}");
    }

    #[test]
    #[cfg(unix)]
    fn recovery_scripts_prompt_once_stay_minimal_and_fall_back_to_bputil_only_on_full_security() {
        use std::process::Command;
        const KMUTIL: &str = "kmutil configure-boot -v /Volumes/M -c /Volumes/M/stage1 --raw\n";
        const HEAD: &str = "MakepadOS setup (macOS stays untouched)\nEnter your Mac username and password when asked, then y to confirm.\n";
        const DONE: &str = "MakepadOS is ready. Rebooting in 3s... (Hold Power at startup to boot macOS.)\nsleep 3\nrebooted\n";
        const LOWER: &str = "Lowering security for MakepadOS only. Enter your password again.\n";
        for (label, script, from) in [
            ("step2", generate_step2_script(&step2()), "STARTUP=$(bless"),
            ("install-1tr", generate_install_1tr_script(&legacy()), "POLICY=$(bputil -d "),
        ] {
            let syntax = Command::new("/bin/sh").args(["-n", "-c", &script]).output().unwrap();
            assert!(syntax.status.success(), "{label}: {}", String::from_utf8_lossy(&syntax.stderr));
            assert!(script.contains("[ -t 1 ]") && script.contains("[ -t 2 ]") && script.contains("NO_COLOR"), "{label}");
            for noise in ["+==", "+--", "SECURITY NOTE", "ACTION REQUIRED", "/5]", "[OK]", "ui_"] {
                assert!(!script.contains(noise), "{label}: {noise}");
            }

            // One kmutil prompt, whatever the security mode it starts from: no bputil prompt before it.
            for before in ["Security Mode: Full", "Security Mode: Reduced", "Security Mode: Permissive"] {
                let (out, err, ok) = run_from(&script, from, &[("BEFORE", before)]);
                assert!(ok && err.is_empty(), "{label} {before}: {err}");
                assert_eq!(out, format!("{HEAD}{KMUTIL}{DONE}"), "{label} {before}");
                assert!(!out.contains('\x1b'), "{label}: plain when not a terminal");
            }

            // Full Security where kmutil alone fails: bputil lowers it, then kmutil runs again.
            let (out, err, ok) = run_from(&script, from, &[("KMUTIL", "needs-lowering")]);
            assert!(ok && err.is_empty(), "{label}: {err}");
            assert_eq!(out, format!("{HEAD}{KMUTIL}{LOWER}bputil -n\n{KMUTIL}{DONE}"), "{label}");
            let (out, _, ok) = run_from(&script, from, &[("KMUTIL", "needs-lowering"), ("BPUTIL_N", "no")]);
            assert!(ok, "{label}");
            assert_eq!(out, format!("{HEAD}{KMUTIL}{LOWER}bputil -n\nbputil -g\n{KMUTIL}{DONE}"), "{label}");

            // Every failure is one line, and nothing reboots.
            for (env, message) in [
                (vec![("KMUTIL", "needs-lowering"), ("BPUTIL_N", "no"), ("BPUTIL_G", "no")], "Startup Security Utility"),
                (vec![("KMUTIL", "no"), ("BEFORE", "Security Mode: Reduced")], "kmutil configure-boot failed."),
                (vec![("BEFORE", "Security Mode: Medium")], "Unrecognized LocalPolicy security mode."),
                (vec![("HASH", "abc")], "Could not verify the Permissive policy and boot image hash."),
                (vec![("OS_TYPE", "Fallback RecoveryOS")], "Not in paired Recovery."),
            ] {
                let (out, err, ok) = run_from(&script, from, &env);
                assert!(!ok && !out.contains("rebooted") && !out.contains("is ready"), "{label} {message}: {out}");
                assert!(err.contains(message) && err.lines().count() == 1, "{label} {message}: {err}");
                if matches!(message, "Unrecognized LocalPolicy security mode." | "Not in paired Recovery.") {
                    assert!(!out.contains("kmutil"), "{label} {message}: {out}");
                }
                if message == "kmutil configure-boot failed." {
                    assert!(!out.contains("bputil"), "{label}: bputil is the Full Security fallback only: {out}");
                }
            }
        }
        let (_, err, ok) = run_from(&generate_step2_script(&step2()), "STARTUP=$(bless", &[("BOOT_ID", "host")]);
        assert!(!ok && err.starts_with("MakepadOS is not the startup disk.") && err.lines().count() == 1, "{err}");
    }
}
