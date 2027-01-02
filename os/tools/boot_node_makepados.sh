#!/usr/bin/env bash
# Stages a self-contained `\EFI\makepados\` UEFI one-shot boot bundle for bare-metal x86_64
# testing on a Linux host WITHOUT touching `/boot/efi`, GRUB, EFI variables, or rebooting.
#
#   boot_node_makepados.sh [--dry-run] [--out-dir <dir>] [--ip 192.0.2.10/24] [--gw 192.0.2.1]
#                          [--watchdog-secs 120] [--desklink | --no-desklink | --driver-probe] [--key-file FILE]
#                          [--fleet-dir <dir>] [--devhub-conf FILE] [--selftest] [--esp-dev /dev/nvme0n1] [--esp-part 1]
#                          [--vm-dir <local x86_64 vm-img output>] [--store-mb <N>] [--max-bundle-mb <N>]
#                          [--compiler relax|rustc] [--resident-compiler rustc|relax]
#
# Boot layout and recovery:
#   1. All files live under `\EFI\makepados\`: ZERO Linux/Arch/GRUB/Windows ESP files are touched.
#   2. `BOOTX64.EFI` loads `makepados.elf`, `makepad-relax`, `store.img`, and `makepados.net` from
#      its own `\EFI\makepados\` directory first (falling back to `\`).
#   3. The UEFI entry is created with `efibootmgr --create-only` so `BootOrder` stays Linux-first,
#      and invoked strictly once via `efibootmgr --bootnext <XXXX>` (UEFI clears BootNext before
#      executing `BOOTX64.EFI`).
#   4. `makepados.net` carries `watchdog_secs=<N>` which arms both the kernel TSC timer and the
#      AMD FCH SP5100 TCO hardware watchdog where available (+15 s grace). A reset
#      follows the firmware boot order. Hangs before watchdog setup may require a power cycle.
#
# This script is ALWAYS non-destructive (`--dry-run` is the default and only mode): it builds
# and verifies the bundle into `--out-dir`, prints exact SHA-256 digests and sizes, and prints
# the exact operator-executed commands for staging, one-shot `BootNext` boot, and UDP OTA loop.
set -euo pipefail
umask 077
export CARGO_NET_OFFLINE=true

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
WM="$OS/wm"
DESK="$OS/desklink"
fail() { echo "boot_node_makepados: $*" >&2; exit 1; }
usage() {
  cat >&2 <<'EOF'
usage: boot_node_makepados.sh [--dry-run] [--out-dir <dir>] [--ip <a.b.c.d/prefix>]
                              [--gw <a.b.c.d>] [--watchdog-secs <N>]
                              [--desklink | --no-desklink | --driver-probe] [--key-file FILE] [--fleet-dir <dir>]
                              [--devhub-conf FILE]
                              [--viewer-ip <a.b.c.d>] [--node-name <name>]
                              [--selftest] [--esp-dev /dev/nvme0n1] [--esp-part 1]
                              [--node-host <host>] [--max-bundle-mb <N>]
                              [--vm-dir <local x86_64 vm-img output>] [--store-mb <N>]
                              [--compiler relax|rustc] [--resident-compiler rustc|relax]
`makepad os build` builds the kernel with --compiler (default relax) and the resident JIT image with
--resident-compiler (default rustc: Relax's image is several times larger and needs --max-bundle-mb).
MAKEPAD_CLI names another CLI binary than target/host/makepad, which is built when missing.
--devhub-conf stages the production WM and msh from this checkout and apps/apps.
Supply --fleet-dir with its provisioned identity. The runtime reads the config
to select a client, a worker, or both. Add --vm-dir for a Linux build guest.
Set --max-bundle-mb to the available ESP headroom (default 145 MiB). Unless
--store-mb is given, the production WM Store uses the remaining bundle space.
EOF
  exit 2
}

DRY_RUN=1
OUT_DIR=""
IP_CIDR="192.0.2.10/24"
GW_IP="192.0.2.1"
WATCHDOG_SECS="120"
DESKLINK=""
FLEET_DIR=""
DEVHUB_CONF=""
VIEWER_IP="192.0.2.1"
NODE_NAME="makepados"
SELFTEST=0
DRIVER_PROBE=0
OTA_KEY=""
ESP_DEV="/dev/nvme0n1"
ESP_PART="1"
NODE_HOST="192.0.2.10"
MAX_BUNDLE_MB=145
STORE_MB=""
VM_DIR=""
COMPILER=relax
RESIDENT_COMPILER=rustc

while [ "$#" -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --out-dir) [ "$#" -ge 2 ] || usage; OUT_DIR="$2"; shift 2 ;;
    --ip) [ "$#" -ge 2 ] || usage; IP_CIDR="$2"; shift 2 ;;
    --gw) [ "$#" -ge 2 ] || usage; GW_IP="$2"; shift 2 ;;
    --watchdog-secs) [ "$#" -ge 2 ] || usage; WATCHDOG_SECS="$2"; shift 2 ;;
    --desklink) DESKLINK=1; shift ;;
    --no-desklink) DESKLINK=0; shift ;;
    --fleet-dir) [ "$#" -ge 2 ] || usage; FLEET_DIR="$2"; shift 2 ;;
    --devhub-conf) [ "$#" -ge 2 ] && [ -n "$2" ] || usage; DEVHUB_CONF="$2"; shift 2 ;;
    --viewer-ip) [ "$#" -ge 2 ] || usage; VIEWER_IP="$2"; shift 2 ;;
    --node-name) [ "$#" -ge 2 ] || usage; NODE_NAME="$2"; shift 2 ;;
    --selftest) SELFTEST=1; shift ;;
    --driver-probe) DRIVER_PROBE=1; DESKLINK=0; shift ;;
    --key-file) [ "$#" -ge 2 ] || usage; OTA_KEY="$2"; shift 2 ;;
    --esp-dev) [ "$#" -ge 2 ] || usage; ESP_DEV="$2"; shift 2 ;;
    --esp-part) [ "$#" -ge 2 ] || usage; ESP_PART="$2"; shift 2 ;;
    --node-host) [ "$#" -ge 2 ] || usage; NODE_HOST="$2"; shift 2 ;;
    --max-bundle-mb) [ "$#" -ge 2 ] || usage; MAX_BUNDLE_MB="$2"; shift 2 ;;
    --store-mb) [ "$#" -ge 2 ] && [ -n "$2" ] || usage; STORE_MB="$2"; shift 2 ;;
    --vm-dir) [ "$#" -ge 2 ] && [ -n "$2" ] || usage; VM_DIR="$2"; shift 2 ;;
    --compiler) case "${2:-}" in relax|rustc) COMPILER="$2" ;; *) usage ;; esac; shift 2 ;;
    --resident-compiler) case "${2:-}" in relax|rustc) RESIDENT_COMPILER="$2" ;; *) usage ;; esac; shift 2 ;;
    -h|--help) usage ;;
    *) usage ;;
  esac
done
if [ -n "$DEVHUB_CONF" ]; then
  [ "$SELFTEST" = 0 ] && [ "$DRIVER_PROBE" = 0 ] && [ "$DESKLINK" != 1 ] ||
    fail "--devhub-conf selects the production WM and cannot be combined with --selftest, --driver-probe or --desklink"
  DESKLINK=0
  [ -f "$DEVHUB_CONF" ] && [ -s "$DEVHUB_CONF" ] || fail "--devhub-conf requires a nonempty file"
  [ -n "$FLEET_DIR" ] || fail "--devhub-conf requires --fleet-dir"
  for req in root.pub id.key id.cred; do
    [ -f "$FLEET_DIR/$req" ] && [ -s "$FLEET_DIR/$req" ] || fail "--fleet-dir needs a nonempty $req"
  done
  [ -f "$ROOT/apps/apps/msh/Cargo.toml" ] || fail "--devhub-conf needs the apps checkout at apps/apps"
fi
DESKLINK="${DESKLINK:-1}"
[ "$DRIVER_PROBE" = 0 ] || { [ "$DESKLINK" = 0 ] && [ -n "$OTA_KEY" ]; } || fail "--driver-probe requires --key-file and its own boot mode"
source "$OS/tools/x86_store.sh"

case "$WATCHDOG_SECS" in ''|*[!0-9]*) fail "--watchdog-secs $WATCHDOG_SECS: must be 0..=3600" ;; esac
if [ "$WATCHDOG_SECS" -gt 3600 ]; then fail "--watchdog-secs $WATCHDOG_SECS: exceeds 3600"; fi
case "$MAX_BUNDLE_MB" in ''|*[!0-9]*) fail "--max-bundle-mb $MAX_BUNDLE_MB: not a number" ;; esac
case "$STORE_MB" in *[!0-9]*) fail "--store-mb must be a positive number of MiB" ;; esac
VM_BYTES=0
if [ -n "$VM_DIR" ]; then
  VM_DIR="$(cd -- "$VM_DIR" && pwd -P)" || fail "--vm-dir must be a local image directory"
  [ -s "$VM_DIR/SHA256SUMS" ] || fail "--vm-dir is missing SHA256SUMS"
  # Count only block-rounded guest payloads. The installer verifies the
  # complete manifest, architecture, filesystems and hashes before publishing.
  for name in MKPVMRT1 MKPVMTG1 vmlinux initrd; do
    path="$VM_DIR/$name"
    if [ "$name" = initrd ] && [ ! -e "$path" ]; then continue; fi
    [ -f "$path" ] && [ ! -L "$path" ] && [ -s "$path" ] || fail "--vm-dir needs a regular nonempty $name"
    size="$(wc -c < "$path")"
    [ "$size" -lt 4294967296 ] || fail "$name cannot fit in a FAT32 ESP store"
    VM_BYTES=$((VM_BYTES + (size + 4095) / 4096 * 4096))
  done
fi
if [ -z "$STORE_MB" ] && [ -z "$DEVHUB_CONF" ]; then
  STORE_MB=$((16 + 8 * DESKLINK + (VM_BYTES + 1048575) / 1048576))
fi
check_store_size() {
  [ "$STORE_MB" -gt 0 ] && [ "$STORE_MB" -lt 4096 ] || fail "--store-mb must fit a single FAT32 file (1..4095 MiB)"
  [ "$((10#$STORE_MB * 1048576))" -gt "$VM_BYTES" ] || fail "--store-mb leaves no room for the guest and host files"
  [ "$STORE_MB" -lt "$MAX_BUNDLE_MB" ] || fail "store alone needs $STORE_MB MiB; check ESP headroom and --max-bundle-mb"
}
if [ -n "$STORE_MB" ]; then check_store_size; fi

SHA=()
if command -v sha256sum >/dev/null; then
  SHA=(sha256sum)
elif command -v shasum >/dev/null; then
  SHA=(shasum -a 256)
else
  fail "neither sha256sum nor shasum is on PATH"
fi

check_stage_dir() {
  case "$1/" in
    /boot/*|/dev/*) fail "refusing to stage directly into $1; stage into a regular temp/work folder first" ;;
  esac
}
if [ -z "$OUT_DIR" ]; then
  OUT_DIR="$(mktemp -d /tmp/makepados_node_bundle.XXXXXXXX)"
else
  # Resolve the existing parent before creating anything on it.
  parent="$OUT_DIR"
  while [ ! -d "$parent" ]; do parent="$(dirname -- "$parent")"; done
  parent="$(cd -- "$parent" && pwd -P)"
  check_stage_dir "$parent"
  mkdir -p -- "$OUT_DIR"
fi
OUT_DIR="$(cd -- "$OUT_DIR" && pwd -P)"
check_stage_dir "$OUT_DIR"

BUNDLE_DIR="$OUT_DIR/EFI/makepados"
if [ -n "$DEVHUB_CONF" ]; then
  [ ! -L "$OUT_DIR/EFI" ] && [ ! -L "$BUNDLE_DIR" ] || fail "refusing to stage through a symlink"
  # A previous slot selector, compressed image or test payload can take
  # precedence over these files in the EFI loader.
  [ ! -e "$BUNDLE_DIR" ] || [ -z "$(ls -A "$BUNDLE_DIR")" ] || fail "--devhub-conf needs an empty bundle directory"
fi
mkdir -p "$BUNDLE_DIR"
if [ -n "$VM_DIR" ]; then
  case "$VM_DIR/" in
    "$BUNDLE_DIR/"*|"$OUT_DIR/dev_fleet/"*) fail "--vm-dir overlaps generated bundle files" ;;
  esac
  [ ! -e "$BUNDLE_DIR/store.img.lz4" ] || fail "an existing store.img.lz4 would override the guest store"
fi

# --- Build kernel, UEFI loader, JIT image, and makepad-kvm host tool -----------------------------
CLI="${MAKEPAD_CLI:-$ROOT/target/host/makepad}"
if [ -z "${MAKEPAD_CLI:-}" ] && [ ! -x "$CLI" ]; then bash "$ROOT/tools/run/host/build.sh"; fi
[ -x "$CLI" ] || fail "$CLI is not an executable"
KERNEL="$OS/kernel/target/$COMPILER/makepados"
kernel_args=()
if [ "$SELFTEST" = 1 ]; then
  KERNEL="$KERNEL-selftest"
  kernel_args=(--selftest)
fi
(cd "$ROOT" && "$CLI" os build kernel --board x86_64 --compiler "$COMPILER" --out "$KERNEL" ${kernel_args[@]+"${kernel_args[@]}"})
(cd "$OS/platforms/x86_64/boot"     && cargo --config 'target.x86_64-unknown-uefi.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
VMM_TARGET="$(rustc -vV | sed -n 's/^host: //p')"
[ -n "$VMM_TARGET" ] || fail "cannot identify the Cargo host"
(cd "$OS/kvm_run" && RUSTFLAGS="-D warnings" cargo build --offline --release --target "$VMM_TARGET" --target-dir "$OS/kvm_run/target")
JIT="$OS/relax_host/target/$RESIDENT_COMPILER/makepad-relax.elf"
jit_args=()
if [ "$SELFTEST" = 1 ] || [ "$DESKLINK" = 1 ] || [ "$DRIVER_PROBE" = 1 ]; then
  JIT="$OS/relax_host/target/$RESIDENT_COMPILER/makepad-relax-selftest.elf"
  jit_args=(--selftest)
fi
(cd "$ROOT" && "$CLI" os build resident --board x86_64 --compiler "$RESIDENT_COMPILER" --out "$JIT" ${jit_args[@]+"${jit_args[@]}"})

EFI="$OS/platforms/x86_64/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
VMM="$OS/kvm_run/target/$VMM_TARGET/release/makepad-kvm"
for f in "$KERNEL" "$EFI" "$JIT" "$VMM"; do test -f "$f" || fail "missing build output $f"; done
JIT_MB=$(( ($(wc -c < "$JIT") + 1048575) / 1048576 ))
[ "$JIT_MB" -lt "$MAX_BUNDLE_MB" ] || fail "the $RESIDENT_COMPILER resident alone is $JIT_MB MiB: give --max-bundle-mb the ESP's headroom, or build a smaller one with --resident-compiler rustc"

# --- Build store.img -----------------------------------------------------------------------------
NET_CFG="ip=$IP_CIDR gw=$GW_IP watchdog_secs=$WATCHDOG_SECS"
if [ -z "$STORE_MB" ]; then
  # Both source packs and the writable cache share the available space.
  boot_bytes=0
  for f in "$KERNEL" "$EFI" "$JIT"; do boot_bytes=$((boot_bytes + $(wc -c < "$f"))); done
  net_bytes="$(printf '%s\n' "$NET_CFG" | wc -c)"
  STORE_MB=$((10#$MAX_BUNDLE_MB - (boot_bytes + net_bytes + 1048575) / 1048576))
  [ "$STORE_MB" -gt 0 ] || fail "no room for the WM Store; check ESP headroom and --max-bundle-mb"
  if [ "$STORE_MB" -gt 4095 ]; then STORE_MB=4095; fi
  check_store_size
fi
STORE="$(mktemp "$BUNDLE_DIR/.store.img.XXXXXXXX")"
trap 'rm -f -- "$STORE"' EXIT
"$VMM" disk create "$STORE" "$STORE_MB"
"$VMM" disk format "$STORE" >/dev/null
if [ -n "$DEVHUB_CONF" ]; then
  # The production WM obtains /std from the base Git pack.
  "$VMM" disk pack-git --repo "$ROOT" --profile jit-wm-apps --out "$STORE"
  "$VMM" disk pack-git --repo "$ROOT/apps/apps" --manifest "$OS/sparse-manifest.toml" --profile apps-msh --mount apps --out "$STORE"
  "$VMM" disk put "$STORE" /etc/devhub.conf "$DEVHUB_CONF"
else
  "$VMM" disk pack-std "$STORE" "$ROOT/libs/relax/compiler/std"
fi

if [ "$DESKLINK" = 1 ]; then
  "$VMM" disk put "$STORE" /apps/host_api/src/lib.rs "$WM/domain/host_api.rs"
  "$VMM" disk put "$STORE" "/apps/host_api/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
  for f in surface input font8x16; do
    "$VMM" disk put "$STORE" "/apps/host_api/src/$f.rs" "$WM/src/$f.rs"
  done
  "$VMM" disk put "$STORE" /apps/makepad_wm/src/main.rs "$WM/domain/main.rs"
  "$VMM" disk put "$STORE" "/apps/makepad_wm/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
  for f in font8x16 surface input compositor; do
    "$VMM" disk put "$STORE" "/apps/makepad_wm/src/$f.rs" "$WM/src/$f.rs"
  done
  for app in demo_live demo_input; do
    "$VMM" disk put "$STORE" "/apps/$app/src/main.rs" "$WM/domain/$app.rs"
  done
  for module in tcp crypto tls13; do
    "$VMM" disk put "$STORE" "/apps/makepad_net/src/$module.rs" "$OS/net/src/$module.rs"
  done
  "$VMM" disk put "$STORE" /apps/makepad_net/src/main.rs "$OS/net/domain/main.rs"
  for module in encoder wire fleet_auth server; do
    "$VMM" disk put "$STORE" "/apps/desklink_srv/src/$module.rs" "$DESK/src/$module.rs"
  done
  "$VMM" disk put "$STORE" /apps/desklink_srv/src/main.rs "$DESK/domain/main.rs"
fi

if [ "$DESKLINK" = 1 ] || [ -n "$DEVHUB_CONF" ]; then
  GUEST_FLEET=""
  if [ -n "$FLEET_DIR" ]; then
    for req in root.pub id.key id.cred; do
      [ -f "$FLEET_DIR/$req" ] || fail "--fleet-dir $FLEET_DIR missing $req"
    done
    GUEST_FLEET="$FLEET_DIR"
  else
    command -v python3 >/dev/null && command -v openssl >/dev/null || fail "python3 and openssl are required to mint ephemeral dev fleet credentials (or pass --fleet-dir)"
    GUEST_FLEET="$OUT_DIR/dev_fleet/guest"
    VIEWER_FLEET="$OUT_DIR/dev_fleet/viewer"
    rm -rf "$OUT_DIR/dev_fleet"
    mkdir -p "$OUT_DIR/dev_fleet"
    python3 -I - "$OUT_DIR/dev_fleet" "$NODE_NAME" "$VIEWER_IP" <<'PY'
import ipaddress, os, pathlib, subprocess, sys, time
directory = pathlib.Path(sys.argv[1])
node_name = sys.argv[2]
viewer_ip = sys.argv[3]
viewer_hex = ipaddress.IPv4Address(viewer_ip).packed.hex()

def openssl(*args, data=None):
    return subprocess.run(["openssl", *args], input=data, stdout=subprocess.PIPE, check=True).stdout

def tlv(data, tag):
    if data[0] != tag:
        raise ValueError(f"expected ASN.1 tag {tag}")
    size, offset = data[1], 2
    if size & 128:
        count = size & 127
        size = int.from_bytes(data[offset:offset+count], "big")
        offset += count
    return data[offset:offset+size], data[offset+size:]

def key(name):
    pem = directory / (name + ".pem")
    openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", pem)
    der = openssl("ec", "-in", pem, "-outform", "DER")
    body, _ = tlv(der, 48)
    _, body = tlv(body, 2)
    scalar, _ = tlv(body, 4)
    spki, _ = tlv(openssl("ec", "-in", pem, "-pubout", "-outform", "DER"), 48)
    _, spki = tlv(spki, 48)
    bits, _ = tlv(spki, 3)
    return bits[1:], scalar

root, _ = key("root")
expiry = int(time.time()) + 7 * 86400
for folder, name, role, bound in [("guest", node_name, "node", "-"), ("viewer", "dev-viewer", "device", viewer_hex)]:
    public, scalar = key(folder)
    path = directory / folder
    path.mkdir()
    fields = [name, role, str(expiry), bound, public.hex()]
    signature = openssl("dgst", "-sha256", "-sign", directory/"root.pem", data=("mkid1 cred|"+"|".join(fields)).encode())
    body, _ = tlv(signature, 48)
    r, rest = tlv(body, 2)
    s, rest = tlv(rest, 2)
    assert not rest
    raw = b"".join(int.from_bytes(n, "big").to_bytes(32, "big") for n in (r, s))
    (path/"root.pub").write_text(root.hex()+"\n")
    (path/"id.key").write_text((public+scalar).hex()+"\n")
    os.chmod(path/"id.key", 0o600)
    (path/"id.cred").write_text(".".join(["mkid1", *fields, raw.hex()])+"\n")
PY
  fi
  for name in root.pub id.key id.cred; do
    "$VMM" disk put "$STORE" "/etc/fleet/$name" "$GUEST_FLEET/$name"
  done
  if [ -f "$GUEST_FLEET/revoked" ]; then
    "$VMM" disk put "$STORE" /etc/fleet/revoked "$GUEST_FLEET/revoked"
  fi
elif [ "$DRIVER_PROBE" = 0 ]; then
  cat > "$OUT_DIR/hello_live.rs" <<'EOF'
fn main() {
    let values: Vec<u32> = (1..=6).collect();
    let sum: u32 = values.iter().map(|value| value * 2).sum();
    println!("hello_live v1: {}", sum);
}
EOF
  "$VMM" disk put "$STORE" /apps/hello_live/src/main.rs "$OUT_DIR/hello_live.rs"
fi

seed_x86_store "$VMM" "$STORE" "$OS" "$OTA_KEY" "$DRIVER_PROBE"
if [ -n "$VM_DIR" ]; then
  "$VMM" disk put-vm "$STORE" "$VM_DIR" || fail "could not stage the verified guest; check the images and --store-mb"
fi
mv -f "$STORE" "$BUNDLE_DIR/store.img"
trap - EXIT
# --- Stage remaining files into EFI/makepados/ ---------------------------------------------------
cp -f "$EFI" "$BUNDLE_DIR/BOOTX64.EFI"
cp -f "$KERNEL" "$BUNDLE_DIR/makepados.elf"
cp -f "$JIT" "$BUNDLE_DIR/makepad-jit"
printf '%s\n' "$NET_CFG" > "$BUNDLE_DIR/makepados.net"

# Validate bundle total size against ESP headroom.
TOTAL_BYTES=0
echo "=== MakepadOS UEFI Bundle (dry_run=$DRY_RUN) ==="
echo "bundle_dir: $BUNDLE_DIR"
echo "net_cfg:    $(cat "$BUNDLE_DIR/makepados.net")"
if [ -n "$DEVHUB_CONF" ]; then
  echo "mode:       production WM + msh + DevHub"
  echo "Keep the bundle private. An existing NVMe Store takes precedence over this RAM Store."
else
  echo "mode:       $([ "$DESKLINK" = 1 ] && echo "desklink+wm+net" || { [ "$DRIVER_PROBE" = 1 ] && echo "driver probe" || echo "hello_live"; }) ($([ "$SELFTEST" = 1 ] && echo "selftest" || echo "production") kernel)"
fi
echo ""
echo "=== Staged Files & SHA-256 ==="
for f in BOOTX64.EFI makepados.elf makepad-jit store.img makepados.net; do
  p="$BUNDLE_DIR/$f"
  sz="$(wc -c < "$p" | tr -d ' ')"
  TOTAL_BYTES=$((TOTAL_BYTES + sz))
  digest="$("${SHA[@]}" "$p" | cut -d ' ' -f 1)"
  printf '  %-16s %10s bytes  sha256=%s\n' "$f" "$sz" "$digest"
done
TOTAL_MIB=$(( (TOTAL_BYTES + 1048575) / 1048576 ))
echo "host_monitor=$VMM"
echo "total_size: ${TOTAL_BYTES} bytes (~${TOTAL_MIB} MiB; limit=${MAX_BUNDLE_MB} MiB)"
if [ "$TOTAL_MIB" -gt "$MAX_BUNDLE_MB" ]; then
  fail "bundle (~${TOTAL_MIB} MiB) exceeds --max-bundle-mb ${MAX_BUNDLE_MB} MiB"
fi

NODE_IP="${IP_CIDR%%/*}"
cat <<EOF

=== Non-Destructive Operator Plan (NOT executed; --dry-run) ===

1. Copy the staged directory onto ${NODE_HOST}'s existing ESP (touches ZERO Arch/GRUB/Windows files):
   rsync -av --delete "$BUNDLE_DIR/" root@${NODE_HOST}:/boot/efi/EFI/makepados/

2. Verify SHA-256 on ${NODE_HOST} and confirm Arch Linux BootOrder is unchanged:
   ssh ${NODE_HOST} 'sudo sha256sum /boot/efi/EFI/makepados/* && efibootmgr -v'

3. Create ONE non-BootOrder UEFI entry (if not already present — --create-only leaves BootOrder untouched!):
   ssh ${NODE_HOST} 'sudo efibootmgr --create-only --disk ${ESP_DEV} --part ${ESP_PART} --label "MakepadOS" --loader "\\EFI\\makepados\\BOOTX64.EFI"'

4. Trigger a SINGLE one-shot boot into MakepadOS (UEFI clears BootNext before BOOTX64.EFI runs):
   # Replace XXXX with the 4-digit hex BootNum printed for "MakepadOS" in step 3:
   ssh ${NODE_HOST} 'sudo efibootmgr --bootnext XXXX && sudo systemctl reboot'

EOF
if [ -z "$OTA_KEY" ]; then
  echo "No --key-file. Hardware network maintenance is disabled unless the selected NVMe store is separately paired."
  exit 0
fi
cat <<EOF
5. Network maintenance from a trusted host. Pair the selected NVMe store with the same key if present.
   Keep the staged files private.
   # a) Wait for kernel UDP safe-mode responder (also feeds watchdog_secs=${WATCHDOG_SECS}):
   "$VMM" ota --key-file "$OTA_KEY" --to ${NODE_IP}:9000 --timeout-ms 1000 --retries 30 ping

   # b) Read live console / prior pstore crash log over UDP:
   "$VMM" ota --key-file "$OTA_KEY" --to ${NODE_IP}:9000 console
   "$VMM" ota --key-file "$OTA_KEY" --to ${NODE_IP}:9000 read-pstore

EOF
if [ "$DESKLINK" = 1 ]; then
  cat <<EOF
   # c) Watch & drive MakepadOS live via Desklink TLS 1.3 (port 8790):
   #    (Set MAKEPAD_FLEET_DIR to your Mac's fleet dir, or "$OUT_DIR/dev_fleet/viewer" for dev creds)
   MAKEPAD_FLEET_DIR="${FLEET_DIR:-$OUT_DIR/dev_fleet/viewer}" cargo run --release -p makepad-app-desklink -- ${NODE_IP}:8790

EOF
elif [ "$DRIVER_PROBE" = 1 ]; then
  cat <<EOF
   "$VMM" ota --key-file "$OTA_KEY" --to ${NODE_IP}:9000 patch /drivers/usb_probe/src/lib.rs "$OS/drivers/usb/usb_probe/src/lib.rs"

EOF
fi
cat <<EOF
   # d) Hot-swap kernel without rebooting (zero-reboot kexec loop):
   "$VMM" ota --key-file "$OTA_KEY" --to ${NODE_IP}:9000 kexec "$BUNDLE_DIR/makepados.elf"

   # e) Cleanly return ${NODE_HOST} to Arch Linux (or let watchdog_secs=${WATCHDOG_SECS} auto-reboot):
   "$VMM" ota --key-file "$OTA_KEY" --to ${NODE_IP}:9000 reboot
EOF
