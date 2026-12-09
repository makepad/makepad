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
const UI_PREAMBLE: &str = r#"C_RST='' C_BOLD='' C_DIM='' C_RED='' C_GRN='' C_YEL='' C_BLU='' C_CYN='' C_BCYN=''
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-}" != dumb ]; then
    _ESC=$(printf '\033')
    C_RST="${_ESC}[0m"
    C_BOLD="${_ESC}[1m"
    C_DIM="${_ESC}[2m"
    C_RED="${_ESC}[1;31m"
    C_GRN="${_ESC}[1;32m"
    C_YEL="${_ESC}[1;33m"
    C_BLU="${_ESC}[1;34m"
    C_CYN="${_ESC}[36m"
    C_BCYN="${_ESC}[1;36m"
fi
fail() { _r=''; _b=''; _n=''; if [ -t 2 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-}" != dumb ]; then _e=$(printf '\033'); _r="${_e}[1;31m"; _b="${_e}[1m"; _n="${_e}[0m"; fi; printf '\n%s+==================================================================+%s\n%s|%s %s[ERROR]%s %s%s%s\n' "$_r" "$_n" "$_r" "$_n" "$_r" "$_n" "$_b" "${1:-Error}" "$_n" >&2; [ "$#" -eq 0 ] || shift; if [ "$#" -gt 0 ]; then printf '%s+------------------------------------------------------------------+%s\n' "$_r" "$_n" >&2; while [ "$#" -gt 0 ]; do printf '%s|%s %s\n' "$_r" "$_n" "$1" >&2; shift; done; fi; printf '%s+==================================================================+%s\n\n' "$_r" "$_n" >&2; exit 1; }
ui_banner() {
    _c=$C_CYN; _r=$C_RST
    printf '\n%s+==================================================================+%s\n' "$_c" "$_r"
    printf '%s|%s%66s%s|%s\n' "$_c" "$_r" '' "$_c" "$_r"
    printf '%s|%s%s%s%s%s%s%s%s|%s\n' "$_c" "$_r" "$C_BCYN" '   __  __    _    _  __ _____ ____    _    ____   ' "$_r" "$C_BOLD" '  ___   ____    ' "$_r" "$_c" "$_r"
    printf '%s|%s%s%s%s%s%s%s%s|%s\n' "$_c" "$_r" "$C_BCYN" '  |  \/  |  / \  | |/ /| ____|  _ \  / \  |  _ \  ' "$_r" "$C_BOLD" ' / _ \ / ___|   ' "$_r" "$_c" "$_r"
    printf '%s|%s%s%s%s%s%s%s%s|%s\n' "$_c" "$_r" "$C_BCYN" '  | |\/| | / _ \ |  <  |  _| | |_) |/ _ \ | | | | ' "$_r" "$C_BOLD" '| | | |\___ \   ' "$_r" "$_c" "$_r"
    printf '%s|%s%s%s%s%s%s%s%s|%s\n' "$_c" "$_r" "$C_BCYN" '  | |  | |/ ___ \| . \ | |___|  __// ___ \| |_| | ' "$_r" "$C_BOLD" '| |_| | ___) |  ' "$_r" "$_c" "$_r"
    printf '%s|%s%s%s%s%s%s%s%s|%s\n' "$_c" "$_r" "$C_BCYN" '  |_|  |_/_/   \_\_|\_\|_____|_|  /_/   \_\____/  ' "$_r" "$C_BOLD" ' \___/ |____/   ' "$_r" "$_c" "$_r"
    printf '%s|%s%66s%s|%s\n' "$_c" "$_r" '' "$_c" "$_r"
    printf '%s|%s           %s%s%s            %s|%s\n' "$_c" "$_r" "$C_BOLD" 'MakepadOS  -  Apple Silicon Boot Activation' "$_r" "$_c" "$_r"
    printf '%s+==================================================================+%s\n' "$_c" "$_r"
    printf '  %sTarget :%s %s%s%s\n' "$C_DIM" "$_r" "$C_BOLD" "$1" "$_r"
    printf '  %sScope  :%s %s\n' "$C_DIM" "$_r" "$2"
    printf '%s--------------------------------------------------------------------%s\n' "$C_DIM" "$_r"
}
ui_step() { printf '\n%s[%s/5]%s %s%s%s\n' "${C_BLU:-}" "$1" "${C_RST:-}" "${C_BOLD:-}" "$2" "${C_RST:-}"; }
ui_ok() { printf '  %s[OK]%s %s\n' "${C_GRN:-}" "${C_RST:-}" "$1"; }
ui_box() {
    _c=$1; _h=$2; shift 2
    printf '\n%s+------------------------------------------------------------------+%s\n' "$_c" "${C_RST:-}"
    printf '%s|%s %s%s%s\n' "$_c" "${C_RST:-}" "${C_BOLD:-}" "$_h" "${C_RST:-}"
    while [ "$#" -gt 0 ]; do
        printf '%s|%s   %s\n' "$_c" "${C_RST:-}" "$1"
        shift
    done
    printf '%s+------------------------------------------------------------------+%s\n' "$_c" "${C_RST:-}"
}
ui_done() {
    printf '\n%s+==================================================================+%s\n' "${C_GRN:-}" "${C_RST:-}"
    printf '%s|%s %s[OK]%s %sMakepadOS Boot Activation Complete!%s\n' "${C_GRN:-}" "${C_RST:-}" "${C_GRN:-}" "${C_RST:-}" "${C_BOLD:-}" "${C_RST:-}"
    printf '%s+------------------------------------------------------------------+%s\n' "${C_GRN:-}" "${C_RST:-}"
    printf '%s|%s %sVerified :%s Permissive Security + custom kernel hash (coih)\n' "${C_GRN:-}" "${C_RST:-}" "${C_DIM:-}" "${C_RST:-}"
    printf '%s|%s %sTarget   :%s %s (main macOS volume untouched)\n' "${C_GRN:-}" "${C_RST:-}" "${C_DIM:-}" "${C_RST:-}" "$1"
    printf '%s+==================================================================+%s\n\n' "${C_GRN:-}" "${C_RST:-}"
}
"#;

const PAIRED_1TR_WHY_AND_STEPS: &str = r#"        '' \
        'Why: kmutil configure-boot requires paired One True Recovery (1TR);' \
        '     a warm Restart or post-panic boot enters Fallback RecoveryOS' \
        '     (or normal macOS) instead of 1TR.' \
        '' \
        'Steps:' \
        '  1. Do a full Shut Down (NOT Restart) and wait ~2 seconds.' \
        '  2. Hold Power until "Loading startup options..." appears.' \
        '  3. Choose Options -> Utilities -> Terminal, then rerun this script.'
"#;

const REBOOT_COUNTDOWN: &str = r#"printf '%s  ' "${C_DIM:-}"
echo 'Hold Power at startup to choose macOS.'
printf '%s%s  ' "${C_RST:-}" "${C_GRN:-}"
echo 'MakepadOS is ready! Rebooting into MakepadOS in 3...'; sleep 1
printf '  '
echo '2...'; sleep 1
printf '  '
echo '1...'; sleep 1
reboot
"#;

const SHA256_HELPER: &str = r#"verify_sha256() {
    if command -v shasum >/dev/null 2>&1; then
        GOT=$(shasum -a 256 "$1") || fail "$3"
        [ "${GOT%% *}" = "$2" ] || fail "$3"
    elif command -v openssl >/dev/null 2>&1; then
        GOT=$(openssl dgst -sha256 "$1") || fail "$3"
        [ "${GOT##* }" = "$2" ] || fail "$3"
    else
        fail 'Neither shasum nor openssl is available to verify SHA-256.'
    fi
}
"#;

const ENVIRONMENT_GUARD: &str = r#"ENV_POLICY=$(bputil -d 2>&1 || true)
has_in() { printf '%s\n' "$1" | grep -Eiq "$2"; }
if ! has_in "$ENV_POLICY" 'OS Pairing Status[[:space:]]*:[[:space:]]*Paired[[:space:]]*$' ||
   ! has_in "$ENV_POLICY" 'OS Type[[:space:]]*:[[:space:]]*(one true recovery(OS)?|1TR)[[:space:]]*$'; then
    PAIR=$(printf '%s\n' "$ENV_POLICY" | grep -Ei 'OS Pairing Status[[:space:]]*:' || true)
    TYPE=$(printf '%s\n' "$ENV_POLICY" | grep -Ei 'OS Type[[:space:]]*:' || true)
    fail 'Error: not booted in paired One True Recovery (1TR).' 'bputil -d reported:' \
        "  ${PAIR:-OS Pairing Status: (not reported)}" "  ${TYPE:-OS Type: (not reported)}" \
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
        r#"ui_banner '{}' 'Dedicated MakepadOS volume only (macOS untouched)'
ui_step 1 'Verifying target volume & Stage-1 payload (SHA-256)...'
NEW_VG_UUID='{}'
HOST_VG_UUID='{}'
NEW_SYS_UUID='{}'
DATA_UUID='{}'
[ "$NEW_VG_UUID" != "$HOST_VG_UUID" ] || exit 1
info() {{ /usr/sbin/diskutil info -plist "$1" | /usr/bin/plutil -extract "$2" raw -o - -; }}
mounted() {{
    m=$(info "$1" MountPoint) || exit 1
    case "$m" in /Volumes/*) ;; *) exit 1;; esac
    [ "$(cd -P "$m" && pwd -P)" = "$m" ] && [ "$(info "$m" VolumeUUID)" = "$1" ] || exit 1
    printf '%s\n' "$m"
}}
SYS_VOL=$(mounted "$NEW_SYS_UUID")
DATA_VOL=$(mounted "$DATA_UUID")
[ "$(info "$SYS_VOL" VolumeName)" = '{}' ] || exit 1
[ "$(info "$SYS_VOL" Internal)" = true ] || exit 1
[ "$(info "$SYS_VOL" APFSContainerReference)" = "$(info "$DATA_VOL" APFSContainerReference)" ] || exit 1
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
            r#"[ "$(info "$SYS_VOL" APFSVolumeGroupID)" = "$NEW_VG_UUID" ] || exit 1
[ "$(info "$DATA_VOL" APFSVolumeGroupID)" = "$NEW_VG_UUID" ] || exit 1
"#,
        );
    }
    script.push_str(&format!(
        r#"DIR="$DATA_VOL/MakepadOS"
[ -d "$DIR" ] && [ ! -L "$DIR" ] || exit 1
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
[ -f "$IMG" ] && [ ! -L "$IMG" ] || exit 1
"#,
    );
    script += SHA256_HELPER;
    script += "verify_sha256 \"$IMG\" \"$SHA\" 'Stage-1 SHA-256 mismatch.'\n";
    script += "ui_ok \"Target volume & Stage-1 payload verified ($SYS_VOL).\"\n";
    script += "ui_step 2 'Checking paired One True Recovery (1TR) environment...'\n";
    script += ENVIRONMENT_GUARD;
    script += PAIRED_1TR_WHY_AND_STEPS;
    script += "fi\n";
    script += "ui_ok 'Paired One True Recovery (1TR) confirmed.'\n";
    if cloning {
        script += "ui_step 3 'Preparing Preboot/Recovery firmware & LocalPolicy...'\n";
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
                    r#"[ ! -L "$DIR/stub-stage" ] && [ -f "$DIR/stub-stage/{name}" ] && [ ! -L "$DIR/stub-stage/{name}" ] || exit 1
verify_sha256 "$DIR/stub-stage/{name}" '{}' 'Recovery artifact SHA-256 mismatch: {name}.'
"#,
                    hex(sha)
                );
            }
            script += "USE_IPSW=1\n";
        }
        script += crate::stub::CLONE_PROLOGUE;
        script += "ui_ok 'Preboot & Recovery firmware prepared.'\n";
    } else {
        script += "ui_step 3 'Checking LocalPolicy security mode...'\n";
    }
    append_non_dedicated_bputil_and_kmutil(&mut script, "$NEW_VG_UUID", "$SYS_VOL", &t.volume_name);
    script
}

fn append_non_dedicated_bputil_and_kmutil(out: &mut String, vg_var: &str, sys_var: &str, vol_name: &str) {
    out.push_str(&format!(r#"ui_box "${{C_YEL:-}}" 'SECURITY NOTE -- PARTITION-ONLY CHANGE' \
    'Apple Silicon stores boot security per OS volume/partition.' \
    'Reduced / Permissive Security applies ONLY to the target' \
    "MakepadOS volume ({sys_var}). Your main macOS volume" \
    '(Macintosh HD) is never modified and keeps its existing' \
    'Full Security policy.'
POLICY=$(bputil -d -v "{vg_var}" 2>/dev/null || true)
if [ -n "$POLICY" ]; then
    if has_in "$POLICY" 'Security Mode:[[:space:]]*Full([[:space:]]|$)'; then
        bputil -n -v "{vg_var}" || bputil -g -v "{vg_var}" ||
            fail 'Select {vol_name} in Startup Disk, do a full Shut Down (NOT Restart), hold Power for Options > Utilities > Startup Security Utility, choose Reduced Security and rerun go.sh.'
    elif ! has_in "$POLICY" 'Security Mode:[[:space:]]*(Reduced|Permissive)([[:space:]]|$)'; then
        fail 'Unrecognized LocalPolicy security mode.'
    fi
fi
ui_ok 'LocalPolicy ready for custom boot configuration.'
ui_step 4 'Configuring custom Stage-1 boot image (kmutil)...'
ui_box "${{C_YEL:-}}" 'ACTION REQUIRED -- ADMIN AUTHENTICATION' \
    'kmutil now prompts for credentials to sign the boot policy:' \
    'Mac administrator: type its user name, then its password.' \
    '(Password characters are hidden as you type; press Return.)'
kmutil configure-boot -v "{sys_var}" -c "$IMG" "$@"
ui_ok 'Custom boot image installed.'
ui_step 5 'Verifying Permissive policy & kernel image hash (coih)...'
POLICY=$(bputil -d -v "{vg_var}")
has_in "$POLICY" 'Security Mode:[[:space:]]*Permissive([[:space:]]|$)' &&
    has_in "$POLICY" 'fuOS Image4 Hash[[:space:]]+\(coih\):[[:space:]]*[[:xdigit:]]{{96}}[[:space:]]*$' ||
    fail 'The permissive policy and custom boot image hash could not be verified.'
ui_ok 'Permissive Security + custom kernel hash (coih) verified.'
ui_done "{sys_var}"
STARTUP=$(bless --getBoot 2>/dev/null) || STARTUP=
STARTUP_ID=
if [ -n "$STARTUP" ]; then
    STARTUP_ID=$(info "$STARTUP" APFSVolumeGroupID 2>/dev/null) || STARTUP_ID=
    [ -n "$STARTUP_ID" ] || STARTUP_ID=$(info "$STARTUP" VolumeUUID 2>/dev/null) || STARTUP_ID=
fi
if [ -n "$STARTUP_ID" ] && [ "$STARTUP_ID" = "{vg_var}" ]; then
{REBOOT_COUNTDOWN}else
    printf '  %sMakepadOS is ready! Shut down, then hold Power at startup and choose "{vol_name}".%s\n\n' "${{C_GRN:-}}${{C_BOLD:-}}" "${{C_RST:-}}"
fi
"#));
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
    script.push_str(r#"ui_banner 'MakepadOS (dedicated stub)' 'Dedicated MakepadOS partition only (macOS untouched)'
ui_step 1 'Verifying dedicated MakepadOS stub & payload (SHA-256)...'
[ "$STUB_VG_UUID" != "$HOST_VG_UUID" ] || fail 'Refusing to change the host volume group.'
info() { diskutil info -plist "$1" | plutil -extract "$2" raw -o - -; }
SYS_MOUNT=$(info "$STUB_SYS_UUID" MountPoint)
case "$SYS_MOUNT" in /Volumes/*) ;; *) fail 'Mount the MakepadOS System volume.' ;; esac
[ "$(cd -P "$SYS_MOUNT" && pwd -P)" = "$SYS_MOUNT" ] &&
    [ "$(info "$SYS_MOUNT" VolumeUUID)" = "$STUB_SYS_UUID" ] &&
    [ "$(info "$SYS_MOUNT" Internal)" = true ] &&
    [ "$(info "$SYS_MOUNT" APFSVolumeGroupID)" = "$STUB_VG_UUID" ] || fail 'Stub mount identity changed.'
SCRIPT_DIR=$(cd -P "$(dirname "$0")" && pwd -P)
[ "${SCRIPT_DIR##*/}" = MakepadOS ] && [ "$(info "${SCRIPT_DIR%/*}" APFSVolumeGroupID)" = "$STUB_VG_UUID" ] || fail 'Script is outside the reviewed group.'
usage() { echo 'usage: go.sh [raw|macho]' >&2; exit 2; }
[ "$#" -le 1 ] || usage
case "${1:-raw}" in
raw) IMG="$SCRIPT_DIR/makepad-stage1.bin"; SHA=$RAW_SHA; set -- --raw --entry-point 2048 --lowest-virtual-address 0 ;;
macho) IMG="$SCRIPT_DIR/makepad-stage1.macho"; SHA=$MACHO_SHA; set -- ;;
*) usage ;;
esac
[ -n "$SHA" ] && [ -f "$IMG" ] && [ ! -L "$IMG" ] || fail 'Selected payload unavailable.'
"#);
    script.push_str(SHA256_HELPER);
    script.push_str(r#"verify_sha256 "$IMG" "$SHA" 'Stage-1 SHA-256 mismatch.'
ui_ok "Dedicated stub & Stage-1 payload verified ($SYS_MOUNT)."
ui_step 2 'Checking Startup Disk & paired 1TR environment...'
STARTUP=$(bless --getBoot)
[ "$(info "$STARTUP" APFSVolumeGroupID)" = "$STUB_VG_UUID" ] || fail 'Select MakepadOS in Startup Disk, shut down, then hold Power for Options.'
POLICY=$(bputil -d -v "$STUB_VG_UUID")
has() { printf '%s\n' "$POLICY" | grep -Eiq "$1"; }
if ! has 'OS Pairing Status[[:space:]]*:[[:space:]]*Paired[[:space:]]*$' || ! has 'OS Type[[:space:]]*:[[:space:]]*(one true recovery(OS)?|1TR)[[:space:]]*$'; then
    PAIR=$(printf '%s\n' "$POLICY" | grep -Ei 'OS Pairing Status[[:space:]]*:' || true)
    TYPE=$(printf '%s\n' "$POLICY" | grep -Ei 'OS Type[[:space:]]*:' || true)
    fail 'Error: not booted in paired One True Recovery (1TR) for MakepadOS.' 'bputil -d -v reported:' \
        "  ${PAIR:-OS Pairing Status: (not reported)}" "  ${TYPE:-OS Type: (not reported)}" \
"#);
    script.push_str(PAIRED_1TR_WHY_AND_STEPS);
    script.push_str(r#"fi
printf '  %s[OK]%s Paired One True Recovery (1TR) confirmed.\n' "${C_GRN:-}" "${C_RST:-}"
printf '\n%s[3/5]%s %sChecking LocalPolicy security mode...%s\n' "${C_BLU:-}" "${C_RST:-}" "${C_BOLD:-}" "${C_RST:-}"
printf '\n%s+------------------------------------------------------------------+%s\n' "${C_YEL:-}" "${C_RST:-}"
printf '%s|%s %sSECURITY NOTE -- PARTITION-ONLY CHANGE%s\n' "${C_YEL:-}" "${C_RST:-}" "${C_BOLD:-}" "${C_RST:-}"
for _s in \
    'Apple Silicon stores boot security per OS volume/partition.' \
    'Reduced / Permissive Security applies ONLY to this dedicated' \
    "MakepadOS partition (${SYS_MOUNT:-MakepadOS}). Your main macOS" \
    'partition (Macintosh HD) is never modified and keeps its existing' \
    'Full Security policy.'; do
    printf '%s|%s   %s\n' "${C_YEL:-}" "${C_RST:-}" "$_s"
done
printf '%s+------------------------------------------------------------------+%s\n' "${C_YEL:-}" "${C_RST:-}"
if has 'Security Mode:[[:space:]]*Full[[:space:]]'; then
    bputil -n -v "$STUB_VG_UUID" || bputil -g -v "$STUB_VG_UUID" ||
        fail 'Open Utilities > Startup Security Utility, select MakepadOS, choose Reduced Security and rerun go.sh.'
elif ! has 'Security Mode:[[:space:]]*(Reduced|Permissive)[[:space:]]'; then
    fail 'Unrecognized LocalPolicy security mode.'
fi
ui_ok 'LocalPolicy ready for custom boot configuration.'
ui_step 4 'Configuring custom Stage-1 boot image (kmutil)...'
ui_box "${C_YEL:-}" 'ACTION REQUIRED -- ADMIN AUTHENTICATION' \
    'kmutil now prompts for credentials to sign the boot policy:' \
    'Mac administrator: type its user name, then its password.' \
    '(Password characters are hidden as you type; press Return.)'
kmutil configure-boot -v "$SYS_MOUNT" -c "$IMG" "$@"
ui_ok 'Custom boot image installed.'
ui_step 5 'Verifying Permissive policy & kernel image hash (coih)...'
POLICY=$(bputil -d -v "$STUB_VG_UUID")
has 'Security Mode:[[:space:]]*Permissive[[:space:]]' &&
    has 'fuOS Image4 Hash[[:space:]]+\(coih\):[[:space:]]*[[:xdigit:]]{96}[[:space:]]*$' ||
    fail 'The permissive policy and custom boot image hash could not be verified.'
ui_ok 'Permissive Security + custom kernel hash (coih) verified.'
ui_done "$SYS_MOUNT"
"#);
    script.push_str(REBOOT_COUNTDOWN);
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
        for tool in ["shasum", "openssl", "neither"] {
            let bin = dir.0.join(tool);
            fs::create_dir(&bin).unwrap();
            if tool != "neither" {
                let body = if tool == "shasum" {
                    r#"[ "$1 $2" = '-a 256' ] && [ -f "$3" ] && printf '%s  %s\n' "$HASH" "$3""#
                } else {
                    r#"[ "$1 $2" = 'dgst -sha256' ] && [ -f "$3" ] && printf 'SHA256(%s)= %s\n' "$3" "$HASH""#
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
                    if tool == "neither" || expected != digest {
                        assert_eq!(result.status.code(), Some(1));
                        let message = if tool == "neither" { "Neither shasum nor openssl" } else { "mismatch" };
                        assert!(String::from_utf8_lossy(&result.stderr).contains(message));
                    } else {
                        assert!(result.status.success());
                    }
                }
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn legacy_install_1tr_script_enforces_paired_1tr_bputil_coih_and_conditional_reboot() {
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
            for check in ["LC_ALL=C", "verify_sha256 \"$IMG\"", "ENV_POLICY=$(bputil -d ", "full Shut Down (NOT Restart)",
                "POLICY=$(bputil -d -v", "bputil -n -v", "bputil -g -v", "\nkmutil configure-boot", "POLICY=$(bputil -d -v",
                "Permissive", "fuOS Image4 Hash", "[[:xdigit:]]{96}", "bless --getBoot", "APFSVolumeGroupID", "VolumeUUID",
                "[ \"$STARTUP_ID\" = \"$NEW_VG_UUID\" ]", "\nreboot\n", "Shut down, then hold Power"] {
                tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or misplaced {check}")).1;
            }
            if mode != StubMode::ExistingStub {
                let clone = script.find(crate::stub::CLONE_PROLOGUE).unwrap();
                assert!(script.find("ENV_POLICY=").unwrap() < clone && clone < script.find("POLICY=$(bputil -d -v").unwrap());
                if ipsw {
                    for (name, sha) in &p.recovery_artifacts {
                        assert!(script[..clone].contains(&format!(r#"verify_sha256 "$DIR/stub-stage/{name}" '{}'"#, hex(sha))));
                    }
                }
            }
        }

        let script = generate_install_1tr_script(&p);
        let fail = script.lines().find(|line| line.starts_with("fail()")).unwrap();
        let guard = &script[script.find("ENV_POLICY=").unwrap()..];
        let (guard, _) = guard.split_once("\nfi\n").unwrap();
        let sh = format!("set -eu\nbputil() {{ printf '%s\\n' \"$MOCK_POLICY\"; }}\n{fail}\n{guard}\nfi");
        for (policy, ok) in [("", false), ("OS Type: macOS\nOS Pairing Status: Paired", false),
            ("OS Type: Fallback RecoveryOS\nOS Pairing Status: Paired", false),
            ("OS Type: One True RecoveryOS\nOS Pairing Status: Unpaired", false),
            ("OS Type: One True RecoveryOS\nOS Pairing Status: Paired", true)] {
            let result = Command::new("/bin/sh").args(["-c", &sh]).env("MOCK_POLICY", policy).output().unwrap();
            assert_eq!(result.status.code(), Some(if ok { 0 } else { 1 }), "{policy}");
            if !ok { assert!(String::from_utf8_lossy(&result.stderr).contains("full Shut Down (NOT Restart)")); }
        }
    }

    #[test]
    #[cfg(unix)]
    fn generated_scripts_render_68_col_banner_tty_guards_and_partition_security_note() {
        use std::process::Command;
        let step = generate_step2_script(&step2());
        let legacy_script = generate_install_1tr_script(&legacy());
        for (label, script, scope_phrase) in [
            ("step2", &step, "Reduced / Permissive Security applies ONLY to this dedicated"),
            ("install-1tr", &legacy_script, "Reduced / Permissive Security applies ONLY to the target"),
        ] {
            let syntax = Command::new("/bin/sh").args(["-n", "-c", script]).output().unwrap();
            assert!(syntax.status.success(), "{label}: {}", String::from_utf8_lossy(&syntax.stderr));
            assert!(script.contains("[ -t 1 ]") && script.contains("[ -t 2 ]") && script.contains("NO_COLOR"), "{label}");
            assert!(script.contains("SECURITY NOTE -- PARTITION-ONLY CHANGE"), "{label}");
            assert!(script.contains(scope_phrase), "{label}");
            assert!(script.contains("never modified and keeps its existing"), "{label}");
            assert!(script.contains("Full Security policy"), "{label}");
            let ui = &script[script.find("C_RST=").unwrap()..script.find("ui_banner '").unwrap()];
            let render = format!(
                "set -eu\n{ui}\nui_banner 'MakepadOS' 'Dedicated MakepadOS partition only (macOS untouched)'\n"
            );
            let out = Command::new("/bin/sh").args(["-c", &render]).output().unwrap();
            assert!(out.status.success(), "{label}: {}", String::from_utf8_lossy(&out.stderr));
            let text = String::from_utf8(out.stdout).unwrap();
            assert!(!text.contains('\x1b'), "{label}: non-TTY banner must not emit ANSI escapes");
            assert!(text.contains("MakepadOS  -  Apple Silicon Boot Activation"), "{label}");
            for line in text.lines() {
                assert!(line.len() <= 68, "{label}: line exceeds 68 cols ({}): {line}", line.len());
            }
        }
    }
}
