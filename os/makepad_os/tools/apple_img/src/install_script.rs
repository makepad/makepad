#![forbid(unsafe_code)]

use crate::installer::{check_volume_name, hex, MANIFEST, STAGE1_BIN, STAGE1_MACHO};

pub const SCRIPT: &str = "go.sh";

#[derive(Clone, Copy, Debug)]
pub struct ScriptIdentity<'a> {
    pub system_uuid: &'a str,
    pub target_vg_uuid: &'a str,
    pub host_vg_uuid: &'a str,
}

impl ScriptIdentity<'_> {
    pub(crate) fn valid(&self) -> bool {
        let uuid = |s: &str| s.len() == 36 && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }
        });
        [self.system_uuid, self.target_vg_uuid, self.host_vg_uuid].into_iter().all(uuid)
            && !self.system_uuid.eq_ignore_ascii_case(self.host_vg_uuid)
            && !self.target_vg_uuid.eq_ignore_ascii_case(self.host_vg_uuid)
    }
}

pub fn go_cmd(volume: &str, macho: bool) -> String {
    let suffix = if macho { " macho" } else { "" };
    format!("sh \"/Volumes/{volume}/{SCRIPT}\"{suffix}")
}

/// The 1TR command for the flat image (`--raw`): entry at 0x800 (a branch to `_start`), linked at 0.
pub fn kmutil_raw(volume: &str) -> String {
    format!(
        "kmutil configure-boot -v \"/Volumes/{volume}\" -c \"/Volumes/{volume}/{STAGE1_BIN}\" --raw --entry-point 2048 --lowest-virtual-address 0"
    )
}

/// The 1TR command for the W^X Mach-O (Outcome B fallback): kmutil reads its segments.
pub fn kmutil_macho(volume: &str) -> String {
    format!("kmutil configure-boot -v \"/Volumes/{volume}\" -c \"/Volumes/{volume}/{STAGE1_MACHO}\"")
}

pub fn manifest(volume: &str, raw: &[u8; 32], raw_len: usize, macho: Option<([u8; 32], usize)>, host: &str) -> String {
    let mut m = format!(
        "MakepadOS Apple Silicon stage-1 install manifest\n\nvolume: {volume}\n{STAGE1_BIN}: {raw_len} bytes, sha256 {}\n",
        hex(raw)
    );
    if let Some((sha, len)) = macho {
        m += &format!("{STAGE1_MACHO}: {len} bytes, sha256 {}\n", hex(&sha));
    }
    m += &format!(
        "entry offset: 2048 (0x800, b _start)\nlowest virtual address: 0\ntarget: {host}\n\n\
         1TR command (raw):\n  {}\nkmutil reference:\n  {}\n",
        go_cmd(volume, false), kmutil_raw(volume)
    );
    if macho.is_some() {
        m += &format!("1TR command (Mach-O fallback, Outcome B):\n  {}\nkmutil reference:\n  {}\n", go_cmd(volume, true), kmutil_macho(volume));
    }
    m += &format!(
        "\nRollback (Macintosh HD is never modified):\n\
         1. Make macOS the startup disk again: hold the power button at boot and choose Macintosh HD,\n   \
            or System Settings > General > Startup Disk.\n\
         2. From macOS, remove only this volume:\n   diskutil apfs deleteVolume \"{volume}\"\n   \
            If a macOS stub made it a volume group (with \"{volume} - Data\"), remove the group instead:\n   \
            diskutil apfs deleteVolumeGroup <APFSVolumeGroupID of \"{volume}\">\n"
    );
    m
}

pub(crate) fn readme(volume: &str, macho: bool) -> String {
    let mut text = format!(
        "MakepadOS Stage-1 on {volume}\n\n\
         1. Shut down (not Restart). Hold Power until Loading startup options appears.\n\
         2. Choose Options, then Utilities > Terminal.\n\
         3. Run {} and enter your Mac admin user name and password when asked.\n",
        go_cmd(volume, false)
    );
    if macho {
        text += &format!("   For the Mach-O fallback, run {}.\n", go_cmd(volume, true));
    }
    text += &format!(
        "4. After policy verification, go.sh counts down 3…2…1 and reboots if {volume} is your Startup Disk. \
         Otherwise shut down, hold Power and choose {volume}.\n\
         Hold Power at startup to choose macOS. For Console / Hotload, connect the DFU USB-C cable.\n\
         See {MANIFEST} for removal steps.\n"
    );
    text
}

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

pub(crate) fn script(
    volume: &str,
    raw_sha: &[u8; 32],
    macho_sha: Option<&[u8; 32]>,
    identity: Option<ScriptIdentity<'_>>,
) -> String {
    if check_volume_name(volume).is_err() || identity.is_some_and(|id| !id.valid()) {
        return "#!/bin/sh\necho 'Invalid or protected target identity' >&2\nexit 1\n".into();
    }
    let mut out = format!(
        "#!/bin/sh\nset -eu\nexport PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C\nVOL='/Volumes/{volume}'\n{UI_PREAMBLE}"
    );
    out += &format!(r#"ui_banner '{volume}' 'Dedicated MakepadOS volume only (macOS untouched)'
ui_step 1 'Verifying target volume identity...'
info() {{ diskutil info -plist "$1" | plutil -extract "$2" raw -o - -; }}
[ "$(cd -P "$VOL" && pwd -P)" = "$VOL" ] &&
    [ "$(info "$VOL" MountPoint)" = "$VOL" ] &&
    [ "$(info "$VOL" VolumeName)" = '{volume}' ] &&
    [ "$(info "$VOL" Internal)" = true ] || fail 'Mount the intended internal target volume.'
SYSTEM_UUID=$(info "$VOL" VolumeUUID)
TARGET_VG_UUID=$(info "$VOL" APFSVolumeGroupID 2>/dev/null) || TARGET_VG_UUID=
[ -n "$TARGET_VG_UUID" ] || TARGET_VG_UUID=$SYSTEM_UUID
"#);
    if let Some(id) = identity {
        out += &format!(r#"[ "$SYSTEM_UUID" = '{}' ] && [ "$TARGET_VG_UUID" = '{}' ] &&
    [ "$TARGET_VG_UUID" != '{}' ] || fail 'Reviewed target identity changed.'
"#, id.system_uuid.to_ascii_uppercase(), id.target_vg_uuid.to_ascii_uppercase(), id.host_vg_uuid.to_ascii_uppercase());
    } else {
        out += r#"valid_uuid() { printf '%s\n' "$1" | grep -Eq '^[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$'; }
valid_uuid "$SYSTEM_UUID" && valid_uuid "$TARGET_VG_UUID" || fail 'Cannot identify the target volume.'
"#;
    }
    out += &format!(r#"ui_ok 'Target volume verified ({volume}).'
ui_step 2 'Verifying Stage-1 boot payload (SHA-256)...'
usage() {{ echo 'usage: go.sh [raw|macho]' >&2; exit 2; }}
[ "$#" -le 1 ] || usage
MODE=${{1:-raw}}
case "$MODE" in
raw) IMG="$VOL/{STAGE1_BIN}"; SHA='{}' ;;
"#, hex(raw_sha));
    if let Some(sha) = macho_sha {
        out += &format!("macho) IMG=\"$VOL/{STAGE1_MACHO}\"; SHA='{}' ;;\n", hex(sha));
    }
    out += "*) usage ;;\nesac\n[ -f \"$IMG\" ] && [ ! -L \"$IMG\" ] || fail 'Selected payload unavailable.'\n";
    out += r#"verify_sha256() {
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
verify_sha256 "$IMG" "$SHA" 'Stage-1 SHA-256 mismatch.'
ui_ok "Stage-1 payload verified ($MODE, SHA-256 OK)."
ui_step 3 'Checking paired One True Recovery (1TR) environment...'
ENV_POLICY=$(bputil -d 2>&1 || true)
has_in() { printf '%s\n' "$1" | grep -Eiq "$2"; }
if ! has_in "$ENV_POLICY" 'OS Pairing Status[[:space:]]*:[[:space:]]*Paired[[:space:]]*$' ||
   ! has_in "$ENV_POLICY" 'OS Type[[:space:]]*:[[:space:]]*(one true recovery(OS)?|1TR)[[:space:]]*$'; then
    PAIR=$(printf '%s\n' "$ENV_POLICY" | grep -Ei 'OS Pairing Status[[:space:]]*:' || true)
    TYPE=$(printf '%s\n' "$ENV_POLICY" | grep -Ei 'OS Type[[:space:]]*:' || true)
    fail 'Error: not booted in paired One True Recovery (1TR).' 'bputil -d reported:' \
        "  ${PAIR:-OS Pairing Status: (not reported)}" "  ${TYPE:-OS Type: (not reported)}" \
        '' \
        'Why: kmutil configure-boot requires paired One True Recovery (1TR);' \
        '     a warm Restart or post-panic boot enters Fallback RecoveryOS' \
        '     (or normal macOS) instead of 1TR.' \
        '' \
        'Steps:' \
        '  1. Do a full Shut Down (NOT Restart) and wait ~2 seconds.' \
        '  2. Hold Power until "Loading startup options..." appears.' \
        '  3. Choose Options -> Utilities -> Terminal, then rerun this script.'
fi
ui_ok 'Paired One True Recovery (1TR) confirmed.'
ui_step 4 'Configuring LocalPolicy & custom Stage-1 boot image...'
ui_box "${C_YEL:-}" 'SECURITY NOTE -- PARTITION-ONLY CHANGE' \
    'Apple Silicon stores boot security per OS volume/partition.' \
    'Reduced / Permissive Security applies ONLY to the target' \
    "MakepadOS volume (${VOL:-/Volumes/MakepadOS}). Your main macOS" \
    'volume (Macintosh HD) is never modified and keeps its existing' \
    'Full Security policy.'
"#;
    out += &format!(r#"POLICY=$(bputil -d -v "$TARGET_VG_UUID" 2>/dev/null || true)
if [ -n "$POLICY" ]; then
    if has_in "$POLICY" 'Security Mode:[[:space:]]*Full([[:space:]]|$)'; then
        bputil -n -v "$TARGET_VG_UUID" || bputil -g -v "$TARGET_VG_UUID" ||
            fail 'Select {volume} in Startup Disk, do a full Shut Down (NOT Restart), hold Power for Options > Utilities > Startup Security Utility, choose Reduced Security and rerun go.sh.'
    elif ! has_in "$POLICY" 'Security Mode:[[:space:]]*(Reduced|Permissive)([[:space:]]|$)'; then
        fail 'Unrecognized LocalPolicy security mode.'
    fi
fi
ui_ok 'LocalPolicy ready for custom boot configuration.'
ui_box "${{C_YEL:-}}" 'ACTION REQUIRED -- ADMIN AUTHENTICATION' \
    'kmutil now prompts for credentials to sign the boot policy:' \
    'Mac administrator: type its user name, then its password.' \
    '(Password characters are hidden as you type; press Return.)'
"#);
    let raw = kmutil_raw(volume);
    if macho_sha.is_some() {
        out += &format!("if [ \"$MODE\" = raw ]; then\n    {raw}\nelse\n    {}\nfi\n", kmutil_macho(volume));
    } else {
        out += &raw;
        out.push('\n');
    }
    out += &format!(r#"ui_ok 'Custom boot image installed.'
ui_step 5 'Verifying Permissive policy & kernel image hash (coih)...'
POLICY=$(bputil -d -v "$TARGET_VG_UUID")
has_in "$POLICY" 'Security Mode:[[:space:]]*Permissive([[:space:]]|$)' &&
    has_in "$POLICY" 'fuOS Image4 Hash[[:space:]]+\(coih\):[[:space:]]*[[:xdigit:]]{{96}}[[:space:]]*$' ||
    fail 'The permissive policy and custom boot image hash could not be verified.'
ui_ok 'Permissive Security + custom kernel hash (coih) verified.'
ui_done "${{VOL:-/Volumes/{volume}}}"
STARTUP=$(bless --getBoot 2>/dev/null) || STARTUP=
STARTUP_ID=
if [ -n "$STARTUP" ]; then
    STARTUP_ID=$(info "$STARTUP" APFSVolumeGroupID 2>/dev/null) || STARTUP_ID=
    [ -n "$STARTUP_ID" ] || STARTUP_ID=$(info "$STARTUP" VolumeUUID 2>/dev/null) || STARTUP_ID=
fi
if [ -n "$STARTUP_ID" ] && [ "$STARTUP_ID" = "$TARGET_VG_UUID" ]; then
printf '%s  ' "${{C_DIM:-}}"
echo 'Hold Power at startup to choose macOS.'
printf '%s%s  ' "${{C_RST:-}}" "${{C_GRN:-}}"
echo 'MakepadOS is ready! Rebooting into MakepadOS in 3...'; sleep 1
printf '  '
echo '2...'; sleep 1
printf '  '
echo '1...'; sleep 1
reboot
else
    printf '  %sMakepadOS is ready! Shut down, then hold Power at startup and choose "{volume}".%s\n\n' "${{C_GRN:-}}${{C_BOLD:-}}" "${{C_RST:-}}"
fi
"#);
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    const VOLUME: &str = "MakepadOS Boot";
    const ID: ScriptIdentity<'static> = ScriptIdentity {
        system_uuid: "ab000000-0000-4000-8000-000000000001",
        target_vg_uuid: "ab000000-0000-4000-8000-000000000002",
        host_vg_uuid: "ab000000-0000-4000-8000-000000000003",
    };

    #[test]
    fn apple_img_script_uses_go_sh_entry_2048_and_v11_guards() {
        assert_eq!(SCRIPT, "go.sh");
        let text = manifest(VOLUME, &[1; 32], 16, Some(([2; 32], 16)), "fixture");
        assert!(text.contains("entry offset: 2048 (0x800, b _start)") && !text.contains("entry offset: 0 (b _start)"));
        let guide = readme(VOLUME, true);
        assert!(guide.contains(&go_cmd(VOLUME, false)) && guide.contains(&go_cmd(VOLUME, true)));
        assert!(!guide.contains("install-1tr.sh"));
        for identity in [Some(ID), None] {
            let code = script(VOLUME, &[1; 32], Some(&[2; 32]), identity);
            let result = Command::new("/bin/sh").args(["-n", "-c", &code]).output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            let mut tail = code.as_str();
            for check in ["LC_ALL=C", "Internal", "VolumeUUID", "APFSVolumeGroupID", "shasum -a 256", "openssl dgst -sha256",
                "Neither shasum nor openssl", "verify_sha256 \"$IMG\"", "ENV_POLICY=$(bputil -d ", "OS Pairing Status",
                "full Shut Down (NOT Restart)", "POLICY=$(bputil -d -v", "bputil -n -v", "bputil -g -v",
                &kmutil_raw(VOLUME), &kmutil_macho(VOLUME), "POLICY=$(bputil -d -v", "Permissive", "[[:xdigit:]]{96}",
                "bless --getBoot", "APFSVolumeGroupID", "VolumeUUID", "[ \"$STARTUP_ID\" = \"$TARGET_VG_UUID\" ]",
                "3...'; sleep 1", "2...'; sleep 1", "1...'; sleep 1", "\nreboot\n", "Shut down, then hold Power"] {
                tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or misplaced {check}")).1;
            }
            if identity.is_some() {
                for uuid in [ID.system_uuid, ID.target_vg_uuid, ID.host_vg_uuid] {
                    assert!(code.contains(&uuid.to_ascii_uppercase()));
                }
            } else {
                assert!(code.contains("valid_uuid \"$TARGET_VG_UUID\""));
            }
        }
        let host_upper = ID.host_vg_uuid.to_ascii_uppercase();
        for (name, id) in [
            ("Macintosh HD", None),
            (VOLUME, Some(ScriptIdentity { system_uuid: &host_upper, ..ID })),
            (VOLUME, Some(ScriptIdentity { target_vg_uuid: &host_upper, ..ID })),
            (VOLUME, Some(ScriptIdentity { system_uuid: "'broken", ..ID })),
            (VOLUME, Some(ScriptIdentity { host_vg_uuid: "", ..ID })),
            (VOLUME, Some(ScriptIdentity { target_vg_uuid: "ab0000000000-4000-8000-0000000000002", ..ID })),
        ] {
            let refusal = script(name, &[0; 32], None, id);
            assert_eq!(refusal.lines().count(), 3);
            assert!(refusal.ends_with("exit 1\n") && !refusal.contains("kmutil"));
        }
    }

    #[test]
    fn apple_img_script_sha256_and_1tr_guard_execute_cleanly() {
        let code = script(VOLUME, &[1; 32], None, None);
        let fail = code.lines().find(|line| line.starts_with("fail()")).unwrap();
        let hash = &code[code.find("verify_sha256()").unwrap()..code.find("verify_sha256 \"$IMG\"").unwrap()];
        for (tool, expected, ok) in [
            ("shasum", "match", true), ("openssl", "match", true), ("shasum", "bad", false),
            ("openssl", "bad", false), ("neither", "match", false),
        ] {
            let fake = match tool {
                "shasum" => r#"shasum() { echo "match  $3"; }"#,
                "openssl" => r#"openssl() { echo "SHA256($3)= match"; }"#,
                _ => "",
            };
            let sh = format!("set -eu\n{fail}\n{fake}\n{hash}verify_sha256 payload {expected} mismatch");
            let result = Command::new("/bin/sh").args(["-c", &sh]).env("PATH", "/dev/null").output().unwrap();
            assert_eq!(result.status.code(), Some(if ok { 0 } else { 1 }));
            if !ok {
                let reason = if tool == "neither" { "Neither shasum nor openssl" } else { "mismatch" };
                assert!(String::from_utf8_lossy(&result.stderr).contains(reason));
            }
        }

        // Exercise the generated policy and startup-disk flow with shell stand-ins for every system operation.
        let ui = &code[code.find("C_RST=").unwrap()..code.find("ui_banner '").unwrap()];
        let guard = &code[code.find("ENV_POLICY=").unwrap()..];
        let sh = format!(r#"set -eu
{ui}
VOL='/Volumes/{VOLUME}'
TARGET_VG_UUID=target
bputil() {{
    if [ "$#" = 1 ]; then printf 'OS Type: %s\nOS Pairing Status: Paired\n' "$ENV_TYPE"
    elif [ -z "${{configured:-}}" ]; then printf '%s\n' "$BEFORE"
    else printf 'Security Mode: Permissive\nfuOS Image4 Hash (coih): %s\n' "$HASH"; fi
}}
kmutil() {{ configured=1; echo configured; }}
bless() {{ echo startup; }}
info() {{ [ "$2" = VolumeUUID ] || return 1; echo "$STARTUP_UUID"; }}
sleep() {{ :; }}
reboot() {{ echo rebooted; }}
{guard}"#);
        let digest = "a".repeat(96);
        for (env_type, before, hash, startup, kmutil, reboot, ok) in [
            ("Fallback RecoveryOS", "", digest.as_str(), "target", false, false, false),
            ("1TR", "unknown", &digest, "target", false, false, false),
            ("One True RecoveryOS", "", &digest, "target", true, true, true),
            ("1TR", "Security Mode: Reduced", &digest, "host", true, false, true),
            ("1TR", "Security Mode: Reduced", "bad", "target", true, false, false),
        ] {
            let result = Command::new("/bin/sh").args(["-c", &sh]).env("ENV_TYPE", env_type)
                .env("BEFORE", before).env("HASH", hash).env("STARTUP_UUID", startup).output().unwrap();
            let stdout = String::from_utf8(result.stdout).unwrap();
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert_eq!(result.status.code(), Some(if ok { 0 } else { 1 }), "{stderr}");
            assert!(!stdout.contains('\x1b') && !stderr.contains('\x1b'), "non-TTY output must not contain ANSI escapes");
            assert_eq!(stdout.lines().any(|line| line == "configured"), kmutil);
            assert_eq!(stdout.lines().any(|line| line == "rebooted"), reboot);
            assert_eq!(stdout.contains("Shut down, then hold Power"), ok && !reboot);
            if ok {
                assert!(stdout.contains("SECURITY NOTE -- PARTITION-ONLY CHANGE"));
                assert!(stdout.contains("Reduced / Permissive Security applies ONLY to the target"));
                assert!(stdout.contains("never modified") && stdout.contains("Full Security policy"));
                assert!(stdout.contains("MakepadOS Boot Activation Complete!"));
            }
        }
    }

    #[test]
    fn apple_img_script_banner_is_68_cols_plain_in_non_tty_and_explains_partition_scope() {
        let code = script(VOLUME, &[1; 32], Some(&[2; 32]), Some(ID));
        let ui = &code[code.find("C_RST=").unwrap()..code.find("ui_banner '").unwrap()];
        let render = format!(
            "set -eu\n{ui}\nui_banner '{VOLUME}' 'Dedicated MakepadOS volume only (macOS untouched)'\n"
        );
        let out = Command::new("/bin/sh").args(["-c", &render]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains('\x1b'), "non-TTY banner must be plain text");
        assert!(text.contains("MakepadOS  -  Apple Silicon Boot Activation"));
        assert!(text.contains("Dedicated MakepadOS volume only"));
        for line in text.lines() {
            assert!(line.len() <= 68, "banner line exceeds 68 cols ({}): {line}", line.len());
        }
        assert!(code.contains("NO_COLOR") && code.contains("[ -t 1 ]") && code.contains("[ -t 2 ]"));
        assert!(code.contains("SECURITY NOTE -- PARTITION-ONLY CHANGE"));
        assert!(code.contains("Reduced / Permissive Security applies ONLY to the target"));
        assert!(code.contains("never modified and keeps its existing"));
    }
}
