#![forbid(unsafe_code)]

use crate::installer::{check_volume_name, hex, MANIFEST, STAGE1_BIN, STAGE1_MACHO};

pub const SCRIPT: &str = "go.sh";
pub const V17_SCRIPT: &str = "v17.sh";
/// Canonical GPT partition type UUID matching `makepad_os_core::gpt::MAKEPADOS_STORE_TYPE_GUID`.
pub const STORE_TYPE_UUID: &str = "4D4B5053-544F-5245-8D01-4D414B455041";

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
        "4. After policy verification, go.sh reboots after 3 seconds if {volume} is your Startup Disk. \
         Otherwise shut down, hold Power and choose {volume}.\n\
         Hold Power at startup to choose macOS. For Console / Hotload, connect the DFU USB-C cable.\n\
         See {MANIFEST} for removal steps.\n"
    );
    text
}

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
    out += &format!(r#"changed() {{ fail '{volume} is missing or changed. Run apple-img install again in macOS.'; }}
info() {{ diskutil info -plist "$1" | plutil -extract "$2" raw -o - -; }}
[ "$(cd -P "$VOL" && pwd -P)" = "$VOL" ] &&
    [ "$(info "$VOL" MountPoint)" = "$VOL" ] &&
    [ "$(info "$VOL" VolumeName)" = '{volume}' ] &&
    [ "$(info "$VOL" Internal)" = true ] || changed
SYSTEM_UUID=$(info "$VOL" VolumeUUID) || changed
TARGET_VG_UUID=$(info "$VOL" APFSVolumeGroupID 2>/dev/null) || TARGET_VG_UUID=
[ -n "$TARGET_VG_UUID" ] || TARGET_VG_UUID=$SYSTEM_UUID
"#);
    if let Some(id) = identity {
        out += &format!(r#"[ "$SYSTEM_UUID" = '{}' ] && [ "$TARGET_VG_UUID" = '{}' ] &&
    [ "$TARGET_VG_UUID" != '{}' ] || changed
"#, id.system_uuid.to_ascii_uppercase(), id.target_vg_uuid.to_ascii_uppercase(), id.host_vg_uuid.to_ascii_uppercase());
    } else {
        out += r#"valid_uuid() { printf '%s\n' "$1" | grep -Eq '^[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$'; }
valid_uuid "$SYSTEM_UUID" && valid_uuid "$TARGET_VG_UUID" || changed
"#;
    }
    out += &format!(r#"usage() {{ echo 'usage: go.sh [raw|macho]' >&2; exit 2; }}
[ "$#" -le 1 ] || usage
MODE=${{1:-raw}}
case "$MODE" in
raw) IMG="$VOL/{STAGE1_BIN}"; SHA='{}' ;;
"#, hex(raw_sha));
    if let Some(sha) = macho_sha {
        out += &format!("macho) IMG=\"$VOL/{STAGE1_MACHO}\"; SHA='{}' ;;\n", hex(sha));
    }
    out += "*) usage ;;\nesac\n[ -f \"$IMG\" ] && [ ! -L \"$IMG\" ] || changed\n";
    out += r#"verify_sha256() {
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
verify_sha256 "$IMG" "$SHA" 'Stage-1 SHA-256 mismatch. Run apple-img install again in macOS.'
POLICY=$(bputil -d 2>&1 || true)
has_in "$POLICY" 'OS Pairing Status[[:space:]]*:[[:space:]]*Paired[[:space:]]*$' &&
    has_in "$POLICY" 'OS Type[[:space:]]*:[[:space:]]*(one true recovery(OS)?|1TR)[[:space:]]*$' ||
    fail 'Not in paired Recovery. Shut down (not Restart), hold Power for Options, and rerun go.sh.'
POLICY=$(bputil -d -v "$TARGET_VG_UUID" 2>/dev/null || true)
FULL=0
if has_in "$POLICY" 'Security Mode:[[:space:]]*Full([[:space:]]|$)'; then
    FULL=1
elif [ -n "$POLICY" ] && ! has_in "$POLICY" 'Security Mode:[[:space:]]*(Reduced|Permissive)([[:space:]]|$)'; then
    fail 'Unrecognized LocalPolicy security mode.'
fi
"#;
    // `kmutil configure-boot` goes first: its one prompt also lowers Full Security. `bputil`
    // runs only when that fails on Full Security.
    let raw = kmutil_raw(volume);
    if macho_sha.is_some() {
        out += &format!("configure() {{\n    if [ \"$MODE\" = raw ]; then\n        {raw}\n    else\n        {}\n    fi\n}}\n", kmutil_macho(volume));
    } else {
        out += &format!("configure() {{\n    {raw}\n}}\n");
    }
    out += &format!(r#"echo 'Enter your Mac username and password when asked, then y to confirm.'
if ! configure; then
    [ "$FULL" = 1 ] || fail 'kmutil configure-boot failed. Check the username and password, then rerun go.sh.'
    echo 'Lowering security for MakepadOS only. Enter your password again.'
    bputil -n -v "$TARGET_VG_UUID" || bputil -g -v "$TARGET_VG_UUID" ||
        fail 'Select {volume} in Startup Disk, shut down, hold Power for Options > Utilities > Startup Security Utility, choose Reduced Security, and rerun go.sh.'
    configure || fail 'kmutil configure-boot failed. Check the username and password, then rerun go.sh.'
fi
POLICY=$(bputil -d -v "$TARGET_VG_UUID") || POLICY=
has_in "$POLICY" 'Security Mode:[[:space:]]*Permissive([[:space:]]|$)' &&
    has_in "$POLICY" 'fuOS Image4 Hash[[:space:]]+\(coih\):[[:space:]]*[[:xdigit:]]{{96}}[[:space:]]*$' ||
    fail 'Could not verify the Permissive policy and boot image hash. Rerun go.sh.'
STARTUP=$(bless --getBoot 2>/dev/null) || STARTUP=
STARTUP_ID=
if [ -n "$STARTUP" ]; then
    STARTUP_ID=$(info "$STARTUP" APFSVolumeGroupID 2>/dev/null) || STARTUP_ID=
    [ -n "$STARTUP_ID" ] || STARTUP_ID=$(info "$STARTUP" VolumeUUID 2>/dev/null) || STARTUP_ID=
fi
if [ -n "$STARTUP_ID" ] && [ "$STARTUP_ID" = "$TARGET_VG_UUID" ]; then
    say "$C_GRN" 'MakepadOS is ready. Rebooting in 3s... (Hold Power at startup to boot macOS.)'
    sleep 3
    reboot
else
    say "$C_GRN" 'MakepadOS is ready. Shut down, then hold Power at startup and choose "{volume}".'
fi
"#);
    out
}

/// One-shot macOS staging script (`v17.sh`) for standalone MakepadOS Apple Silicon Stage-1 v17:
/// stages Stage-1 v17 (`makepad-stage1.bin` + `.macho` + `go.sh`) onto `/Volumes/<volume>`,
/// injects this Mac's own fleet identity (`~/.makepad/fleet/*`), Broadcom Bluetooth firmware
/// (`stage-brcm-fw`), paired Bluetooth HID keys (`stage-bt-keys --from-macos`), and A/B slot A
/// kernel into a local copy of `store.img[.lz4]`, optionally flashes a verified
/// `MAKEPADOS_STORE_TYPE_GUID` partition after explicit confirmation, and prints the 1TR command.
pub(crate) fn v17_script(
    volume: &str,
    hostname: &str,
    desklink_port: u16,
    stage1_bin_sha: &[u8; 32],
    stage1_macho_sha: &[u8; 32],
    kernel_sha: &[u8; 32],
    store_filename: &str,
) -> String {
    let valid_host = !hostname.is_empty()
        && hostname.len() <= 63
        && hostname.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let valid_store = !store_filename.is_empty()
        && store_filename.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if check_volume_name(volume).is_err() || !valid_host || !valid_store {
        return "#!/bin/sh\necho 'Invalid volume, hostname, or store filename' >&2\nexit 1\n".into();
    }
    let bin_hex = hex(stage1_bin_sha);
    let macho_hex = hex(stage1_macho_sha);
    let kern_hex = hex(kernel_sha);
    format!(
        r#"#!/bin/sh
set -eu
export PATH="/usr/bin:/bin:/usr/sbin:/sbin:${{PATH:-}}" LC_ALL=C

DIR=$(cd -P "$(dirname "$0")" && pwd -P)
VOL_NAME="${{MAKEPAD_VOLUME:-{volume}}}"
VOL="/Volumes/$VOL_NAME"
HOSTNAME_VAL="${{MAKEPAD_HOSTNAME:-{hostname}}}"
DESKLINK_PORT="${{MAKEPAD_DESKLINK_PORT:-{desklink_port}}}"
FLEET_DIR="${{MAKEPAD_FLEET_DIR:-$HOME/.makepad/fleet}}"
APPLE_IMG="${{APPLE_IMG:-$DIR/apple-img}}"
SKIP_BT_KEYS=0
WRITE_NVME=0

for arg in "$@"; do
    case "$arg" in
        --skip-bt-keys) SKIP_BT_KEYS=1 ;;
        --write-nvme) WRITE_NVME=1 ;;
        -h|--help)
            echo "usage: sh v17.sh [--skip-bt-keys] [--write-nvme]"
            echo "env: MAKEPAD_VOLUME MAKEPAD_HOSTNAME MAKEPAD_DESKLINK_PORT MAKEPAD_FLEET_DIR APPLE_IMG"
            exit 0
            ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

fail() {{ printf 'v17.sh: %s\n' "$1" >&2; exit 1; }}
[ -x "$APPLE_IMG" ] || APPLE_IMG=$(command -v apple-img 2>/dev/null || true)
[ -n "$APPLE_IMG" ] && [ -x "$APPLE_IMG" ] || fail "apple-img binary not found (set APPLE_IMG=/path/to/apple-img)"

verify_sha256() {{
    GOT=$(shasum -a 256 "$1" | awk '{{print $1}}') || fail "failed hashing $1"
    [ "$GOT" = "$2" ] || fail "SHA-256 mismatch for $1 (expected $2, got $GOT)"
}}

case "$(printf '%s' "$VOL_NAME" | tr '[:upper:]' '[:lower:]')" in
    "macintosh hd"|"macintosh hd - data"|preboot|recovery|vm|update|xart|iscpreboot|hardware)
        fail "refusing protected macOS volume '$VOL_NAME'"
        ;;
esac

BIN="$DIR/{STAGE1_BIN}"
MACHO="$DIR/{STAGE1_MACHO}"
KERN="$DIR/makepad-stage2.Image"
STORE_SRC="$DIR/{store_filename}"
[ -f "$BIN" ] && [ -f "$MACHO" ] && [ -f "$KERN" ] && [ -f "$STORE_SRC" ] || fail "missing staged v17 artifact in $DIR"

verify_sha256 "$BIN" "{bin_hex}"
verify_sha256 "$MACHO" "{macho_hex}"
verify_sha256 "$KERN" "{kern_hex}"

echo "==> Staging Stage-1 v17 onto $VOL (Macintosh HD stays untouched)..."
[ -d "$VOL" ] || fail "$VOL is not mounted (create or mount the dedicated APFS stub volume first)"
"$APPLE_IMG" install --stage1 "$BIN" --macho "$MACHO" --target-volume "$VOL"

echo "==> Configuring MakepadOS store copy (fleet keys, hostname, DeskLink, A/B slot A)..."
STORE_OUT="$DIR/store-configured-{store_filename}"
cp -f "$STORE_SRC" "$STORE_OUT"
BOOT_TIME=$(date -u +%s)
DESK_CONF=$(printf 'enabled = on\nhost = 0.0.0.0\nport = %s\ncodec = h265\nchroma = 420\nfps = 120\nsplit = off\n' "$DESKLINK_PORT")
"$APPLE_IMG" patch-store --store "$STORE_OUT" \
    --put-str "/etc/hostname=$HOSTNAME_VAL" \
    --put-str "/etc/desk-link.conf=$DESK_CONF" \
    --put-str "/etc/boot-app=wm" \
    --put-str "/etc/boot-time=$BOOT_TIME" \
    --put-str "/boot/active_slot=A" \
    --put "/boot/slot_a/Image=$KERN"

if [ -f "$FLEET_DIR/root.pub" ] && [ -f "$FLEET_DIR/id.key" ] && [ -f "$FLEET_DIR/id.cred" ]; then
    "$APPLE_IMG" stage-fleet-keys --fleet-dir "$FLEET_DIR" --hostname "$HOSTNAME_VAL" --into-store "$STORE_OUT"
else
    echo "    NOTE: $FLEET_DIR/{{root.pub,id.key,id.cred}} not all present; skipping host fleet key import"
fi

echo "==> Staging this Mac's Broadcom Bluetooth firmware into store..."
if ! "$APPLE_IMG" stage-brcm-fw --auto --into-store "$STORE_OUT"; then
    echo "    NOTE: Broadcom Bluetooth firmware not found on this host; skipping"
fi

if [ "$SKIP_BT_KEYS" -eq 0 ]; then
    echo "==> Exporting macOS paired Bluetooth HID keys into store (pass --skip-bt-keys to skip)..."
    if ! sudo "$APPLE_IMG" stage-bt-keys --from-macos --into-store "$STORE_OUT"; then
        echo "    NOTE: Bluetooth key export skipped or unavailable"
    fi
else
    echo "==> Skipping Bluetooth key export (--skip-bt-keys)"
fi

echo "==> Checking internal NVMe for a verified MakepadOS-Store partition ({STORE_TYPE_UUID})..."
STORE_DEV=""
for slice in $(diskutil list internal physical 2>/dev/null | awk '/disk[0-9]+s[0-9]+/ {{print $NF}}'); do
    TYPE_UUID=$(diskutil info -plist "/dev/$slice" 2>/dev/null | plutil -extract PartitionType raw -o - - 2>/dev/null || true)
    if [ "$(printf '%s' "$TYPE_UUID" | tr '[:lower:]' '[:upper:]')" = "{STORE_TYPE_UUID}" ]; then
        STORE_DEV="$slice"
        break
    fi
done

if [ -n "$STORE_DEV" ]; then
    echo "    found verified MakepadOS-Store partition: /dev/$STORE_DEV"
    if [ "$WRITE_NVME" -eq 1 ]; then
        RAW_STORE="$DIR/store-configured.raw.img"
        "$APPLE_IMG" unpack-store "$STORE_OUT" "$RAW_STORE"
        printf 'Type %s to write %s onto /dev/r%s (Macintosh HD untouched): ' "$STORE_DEV" "$RAW_STORE" "$STORE_DEV"
        read -r CONFIRM
        [ "$CONFIRM" = "$STORE_DEV" ] || fail "aborted NVMe write (confirmation mismatch)"
        diskutil unmount "/dev/$STORE_DEV" >/dev/null 2>&1 || true
        sudo dd if="$RAW_STORE" of="/dev/r$STORE_DEV" bs=4m
        sync
        rm -f "$RAW_STORE"
        echo "    wrote persistent MakepadOS-Store onto /dev/$STORE_DEV"
    else
        echo "    re-run with --write-nvme to flash $STORE_OUT onto /dev/$STORE_DEV"
    fi
else
    echo "    no GPT partition with type UUID {STORE_TYPE_UUID} found yet."
    echo "    Store image is ready at: $STORE_OUT"
    echo "    (Test via USB-C: apple-img ram-store /dev/cu.usbmodemMAKEPAD11 \"$STORE_OUT\")"
fi

echo ""
echo "Done! Next step in 1TR (hold Power -> Options -> Utilities -> Terminal):"
echo "  sh \"$VOL/{SCRIPT}\""
echo "  (or Mach-O fallback: sh \"$VOL/{SCRIPT}\" macho)"
"#
    )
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
            for check in ["LC_ALL=C", "Internal", "VolumeUUID", "APFSVolumeGroupID", "sha256 -q", "sha256sum", "shasum -a 256", "openssl dgst -sha256",
                "No SHA-256 tool", "verify_sha256 \"$IMG\"", "POLICY=$(bputil -d ", "OS Pairing Status",
                "Shut down (not Restart)", "POLICY=$(bputil -d -v", "Unrecognized LocalPolicy security mode",
                &kmutil_raw(VOLUME), &kmutil_macho(VOLUME), "if ! configure; then", "[ \"$FULL\" = 1 ] || fail",
                "bputil -n -v", "bputil -g -v", "configure || fail", "POLICY=$(bputil -d -v", "Permissive", "[[:xdigit:]]{96}",
                "bless --getBoot", "APFSVolumeGroupID", "VolumeUUID", "[ \"$STARTUP_ID\" = \"$TARGET_VG_UUID\" ]",
                "Rebooting in 3s", "sleep 3\n", "    reboot\n", "Shut down, then hold Power"] {
                tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or misplaced {check}")).1;
            }
            assert!(code.contains("NO_COLOR") && code.contains("[ -t 1 ]") && code.contains("[ -t 2 ]"));
            for noise in ["+==", "+--", "SECURITY NOTE", "ACTION REQUIRED", "/5]", "[OK]", "ui_"] {
                assert!(!code.contains(noise), "{noise}");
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
    fn apple_img_script_sha256_verifier_fails_closed() {
        let code = script(VOLUME, &[1; 32], None, None);
        let fail = code.lines().find(|line| line.starts_with("fail()")).unwrap();
        let hash = &code[code.find("verify_sha256()").unwrap()..code.find("verify_sha256 \"$IMG\"").unwrap()];
        for (tool, expected, ok) in [
            ("sha256", "match", true), ("sha256sum", "match", true), ("shasum", "match", true), ("openssl", "match", true),
            ("sha256", "bad", false), ("sha256sum", "bad", false), ("shasum", "bad", false), ("openssl", "bad", false),
            ("none", "match", false),
        ] {
            let fake = match tool {
                "sha256" => r#"sha256() { [ "$1" = '-q' ] && echo "match"; }"#,
                "sha256sum" => r#"sha256sum() { echo "match  $1"; }"#,
                "shasum" => r#"shasum() { echo "match  $3"; }"#,
                "openssl" => r#"openssl() { echo "SHA256($3)= match"; }"#,
                _ => "",
            };
            let sh = format!("set -eu\n{fail}\n{fake}\n{hash}verify_sha256 payload {expected} mismatch");
            let result = Command::new("/bin/sh").args(["-c", &sh]).env("PATH", "/dev/null").output().unwrap();
            assert_eq!(result.status.code(), Some(if ok { 0 } else { 1 }));
            if !ok {
                let reason = if tool == "none" { "No SHA-256 tool" } else { "mismatch" };
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(stderr.contains(reason) && stderr.lines().count() == 1, "{stderr}");
            }
        }
    }

    /// The script from its paired-Recovery check on, behind its own UI preamble and shell
    /// stand-ins for every system tool; stdout, stderr and whether it succeeded.
    fn run_policy_flow(code: &str, mode: &str, env: &[(&str, &str)]) -> (String, String, bool) {
        let ui = &code[code.find("C_RST=").unwrap()..code.find("changed() {").unwrap()];
        let flow = &code[code.find("POLICY=$(bputil -d ").unwrap()..];
        let sh = format!(r#"set -eu
{ui}VOL='/Volumes/{VOLUME}'
TARGET_VG_UUID=target
MODE={mode}
bputil() {{
    case "$1" in
    -d) if [ -n "${{configured:-}}" ]; then printf 'Security Mode: Permissive\nfuOS Image4 Hash (coih): %s\n' "$HASH"
        elif [ "$#" = 1 ]; then printf 'OS Type: %s\nOS Pairing Status: Paired\n' "$OS_TYPE"
        else printf '%s\n' "$BEFORE"; fi ;;
    -n) echo 'bputil -n'; [ "$BPUTIL_N" = ok ] && lowered=1 ;;
    -g) echo 'bputil -g'; [ "$BPUTIL_G" = ok ] && lowered=1 ;;
    esac
}}
kmutil() {{ echo "kmutil $*"; [ "$KMUTIL" = ok ] || [ -n "${{lowered:-}}" ] || return 1; configured=1; }}
bless() {{ echo startup; }}
info() {{ [ "$2" = VolumeUUID ] || return 1; echo "$STARTUP_UUID"; }}
sleep() {{ echo "sleep $1"; }}
reboot() {{ echo rebooted; }}
{flow}"#);
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &sh]).env("HASH", "a".repeat(96)).env("OS_TYPE", "One True RecoveryOS")
            .env("BEFORE", "Security Mode: Full").env("KMUTIL", "ok").env("BPUTIL_N", "ok").env("BPUTIL_G", "ok")
            .env("STARTUP_UUID", "target");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.success())
    }

    #[test]
    fn apple_img_script_prompts_once_stays_minimal_and_falls_back_to_bputil_only_on_full_security() {
        const HEAD: &str = "MakepadOS setup (macOS stays untouched)\nEnter your Mac username and password when asked, then y to confirm.\n";
        const DONE: &str = "MakepadOS is ready. Rebooting in 3s... (Hold Power at startup to boot macOS.)\nsleep 3\nrebooted\n";
        const LOWER: &str = "Lowering security for MakepadOS only. Enter your password again.\n";
        let code = script(VOLUME, &[1; 32], Some(&[2; 32]), Some(ID));
        let kmutil = |mode: &str| {
            let cmd = if mode == "raw" { kmutil_raw(VOLUME) } else { kmutil_macho(VOLUME) };
            format!("{}\n", cmd.replace('"', ""))
        };

        // One kmutil prompt, whatever the security mode it starts from (or none yet): no bputil prompt before it.
        for mode in ["raw", "macho"] {
            for before in ["Security Mode: Full", "Security Mode: Reduced", "Security Mode: Permissive", ""] {
                let (out, err, ok) = run_policy_flow(&code, mode, &[("BEFORE", before)]);
                assert!(ok && err.is_empty(), "{mode} {before}: {err}");
                assert_eq!(out, format!("{HEAD}{}{DONE}", kmutil(mode)), "{mode} {before}");
                assert!(!out.contains('\x1b'), "plain when not a terminal");
            }
        }
        let k = kmutil("raw");

        // Full Security where kmutil alone fails: bputil lowers it, then kmutil runs again.
        let (out, err, ok) = run_policy_flow(&code, "raw", &[("KMUTIL", "needs-lowering")]);
        assert!(ok && err.is_empty(), "{err}");
        assert_eq!(out, format!("{HEAD}{k}{LOWER}bputil -n\n{k}{DONE}"));
        let (out, _, ok) = run_policy_flow(&code, "raw", &[("KMUTIL", "needs-lowering"), ("BPUTIL_N", "no")]);
        assert!(ok);
        assert_eq!(out, format!("{HEAD}{k}{LOWER}bputil -n\nbputil -g\n{k}{DONE}"));

        // Another startup disk: ready, with no reboot.
        let (out, _, ok) = run_policy_flow(&code, "raw", &[("STARTUP_UUID", "host")]);
        assert!(ok);
        assert_eq!(out, format!("{HEAD}{k}MakepadOS is ready. Shut down, then hold Power at startup and choose \"{VOLUME}\".\n"));

        // Every failure is one line, and nothing reboots.
        for (env, message) in [
            (vec![("KMUTIL", "needs-lowering"), ("BPUTIL_N", "no"), ("BPUTIL_G", "no")], "Startup Security Utility"),
            (vec![("KMUTIL", "no"), ("BEFORE", "Security Mode: Reduced")], "kmutil configure-boot failed."),
            (vec![("BEFORE", "Security Mode: Medium")], "Unrecognized LocalPolicy security mode."),
            (vec![("HASH", "bad")], "Could not verify the Permissive policy and boot image hash."),
            (vec![("OS_TYPE", "Fallback RecoveryOS")], "Not in paired Recovery."),
        ] {
            let (out, err, ok) = run_policy_flow(&code, "raw", &env);
            assert!(!ok && !out.contains("rebooted") && !out.contains("is ready"), "{message}: {out}");
            assert!(err.contains(message) && err.lines().count() == 1, "{message}: {err}");
            if matches!(message, "Unrecognized LocalPolicy security mode." | "Not in paired Recovery.") {
                assert!(!out.contains("kmutil"), "{message}: {out}");
            }
            if message == "kmutil configure-boot failed." {
                assert!(!out.contains("bputil"), "bputil is the Full Security fallback only: {out}");
            }
        }
    }

    #[test]
    fn apple_img_v17_script_passes_sh_syntax_and_refuses_protected_volumes() {
        let code = v17_script("MakepadOS-Data", "mini", 8790, &[1; 32], &[2; 32], &[3; 32], "store.img.lz4");
        let syntax = Command::new("/bin/sh").args(["-n", "-c", &code]).output().unwrap();
        assert!(syntax.status.success(), "{}", String::from_utf8_lossy(&syntax.stderr));
        for req in [
            "enabled = on",
            "codec = h265",
            "split = off",
            "stage-brcm-fw",
            "stage-bt-keys --from-macos",
            "stage-fleet-keys --fleet-dir",
            "/boot/active_slot=A",
            "/boot/slot_a/Image=",
            STORE_TYPE_UUID,
            "refusing protected macOS volume",
        ] {
            assert!(code.contains(req), "missing {req}");
        }
        for bad in ["Macintosh HD", "Preboot", "Recovery", "VM"] {
            let refused = v17_script(bad, "mini", 8790, &[1; 32], &[2; 32], &[3; 32], "store.img.lz4");
            assert!(refused.ends_with("exit 1\n") && !refused.contains("apple-img"), "failed to refuse {bad}");
        }
    }
}
