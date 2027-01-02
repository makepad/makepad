#!/usr/bin/env bash
# Builds a bootable MakepadOS disk image for a UEFI x86_64 machine: one new file, nothing else.
#
#   build_baremetal_esp.sh <out.img> [--size-mb N] [--net <file>] [--selftest]
#       [--desklink --fleet-dir <dir> | --driver-probe] [--key-file FILE] [--subdir] [--watchdog-secs N]
#
# The image is a GPT disk with one EFI system partition (FAT32) holding
#   \EFI\BOOT\BOOTX64.EFI     the UEFI loader (or \EFI\makepados\BOOTX64.EFI with --subdir)
#   \makepados.elf.lz4        the LZ4-compressed kernel (or \makepados.elf with MAKEPADOS_UNCOMPRESSED=1)
#   \makepad-jit.lz4          the LZ4-compressed resident JIT image
#   \store.img.lz4            a store with Relax's std and /apps/hello_live (or full Desk Link
#                             compositor + network + TLS server with --desklink)
#   \makepados.net            the machine's network identity, with --net <file>
#                             (one line: `ip=192.0.2.10/24 gw=192.0.2.1 [watchdog_secs=120]`)
# --size-mb is the size of the whole image (48 MiB floor by default, auto-grown to fit larger
# compressed payloads; 256 MiB by default when MAKEPADOS_UNCOMPRESSED=1).
#
# What this script never does: it opens no device, attaches or mounts no file system, asks for
# no privilege and overwrites nothing. The output path is refused when it exists, when it is a
# device node and when it lies under /dev; `makepad-kvm disk esp create` then opens it so that
# an existing path fails. Putting the image on a USB stick is the operator's own act, with
# their own tool, after reading the path and the SHA-256 this script ends with.
#
# Builds need the Rust targets x86_64-unknown-none, x86_64-unknown-uefi and
# x86_64-unknown-linux-gnu; nothing is installed here.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
fail() { echo "build_baremetal_esp: $*" >&2; exit 1; }
usage() {
  echo "usage: build_baremetal_esp.sh <out.img> [--size-mb N] [--net <file>] [--selftest] [--desklink --fleet-dir <dir> | --driver-probe] [--key-file FILE] [--subdir] [--watchdog-secs N]" >&2
  exit 2
}

OUT=""
SIZE_MB=""
NET=""
SELFTEST=0
DRIVER_PROBE=0
OTA_KEY=""
DESKLINK=0
FLEET_DIR=""
SUBDIR=0
WATCHDOG_SECS=""
UNCOMPRESSED="${MAKEPADOS_UNCOMPRESSED:-0}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --size-mb) [ "$#" -ge 2 ] || usage; SIZE_MB="$2"; shift 2 ;;
    --net) [ "$#" -ge 2 ] || usage; NET="$2"; shift 2 ;;
    --selftest) SELFTEST=1; shift ;;
    --driver-probe) DRIVER_PROBE=1; DESKLINK=0; shift ;;
    --key-file) [ "$#" -ge 2 ] || usage; OTA_KEY="$2"; shift 2 ;;
    --desklink) DESKLINK=1; shift ;;
    --fleet-dir) [ "$#" -ge 2 ] || usage; FLEET_DIR="$2"; shift 2 ;;
    --subdir) SUBDIR=1; shift ;;
    --watchdog-secs) [ "$#" -ge 2 ] || usage; WATCHDOG_SECS="$2"; shift 2 ;;
    -*) usage ;;
    *) [ -z "$OUT" ] || usage; OUT="$1"; shift ;;
  esac
done
[ "$DRIVER_PROBE" = 0 ] || { [ "$DESKLINK" = 0 ] && [ -n "$OTA_KEY" ]; } || fail "--driver-probe requires --key-file and its own boot mode"
source "$OS/tools/x86_store.sh"
[ -n "$OUT" ] || usage
if [ -n "$SIZE_MB" ]; then
  case "$SIZE_MB" in ''|*[!0-9]*) fail "--size-mb $SIZE_MB: not a number of megabytes" ;; esac
fi
if [ -n "$WATCHDOG_SECS" ]; then
  case "$WATCHDOG_SECS" in ''|*[!0-9]*) fail "--watchdog-secs $WATCHDOG_SECS: not a number of seconds" ;; esac
fi

# --- the output path: refused before anything is built -------------------------------------------
if [ -e "$OUT" ] || [ -L "$OUT" ]; then
  if [ -b "$OUT" ] || [ -c "$OUT" ]; then
    fail "$OUT is a device; this script writes image files only and never a device"
  fi
  fail "$OUT exists already; nothing is overwritten (name a new file)"
fi
OUT_DIR="$(dirname "$OUT")"
[ -d "$OUT_DIR" ] || fail "$OUT_DIR is not a folder"
OUT_DIR="$(cd "$OUT_DIR" && pwd -P)"
case "$OUT_DIR/" in
  /dev/*) fail "$OUT lies under /dev; this script writes image files only and never a device" ;;
esac
OUT="$OUT_DIR/$(basename "$OUT")"
if [ -n "$NET" ]; then
  [ -f "$NET" ] || fail "--net $NET: no such file"
fi
if [ "$DESKLINK" = 1 ]; then
  [ -n "$FLEET_DIR" ] || fail "--desklink requires --fleet-dir <dir> with root.pub, id.key and id.cred"
  for f in root.pub id.key id.cred; do
    [ -f "$FLEET_DIR/$f" ] || fail "--fleet-dir $FLEET_DIR missing $f"
  done
fi
SHA=()
if command -v sha256sum > /dev/null; then
  SHA=(sha256sum)
elif command -v shasum > /dev/null; then
  SHA=(shasum -a 256)
else
  fail "neither sha256sum nor shasum is on PATH"
fi

# --- build -----------------------------------------------------------------------------------------
# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has, and with
# the flags of its own .cargo/config.toml (`--cfg makepad_os`, its CPU), which either variable replaces.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
if [ "$SELFTEST" = 1 ]; then
  KERNEL_TARGET="$OS/kernel/target"
  (cd "$OS/kernel" && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
else
  KERNEL_TARGET="$OS/kernel/target/production"
  (cd "$OS/kernel" && cargo build --release --target x86_64-unknown-none --target-dir "$KERNEL_TARGET")
fi
(cd "$OS/platforms/x86_64/boot"     && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$OS/kvm_run/target")
if [ "$SELFTEST" = 1 ] || [ "$DESKLINK" = 1 ] || [ "$DRIVER_PROBE" = 1 ]; then
  (cd "$OS/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$OS/relax_host/target")
else
  (cd "$OS/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --target-dir "$OS/relax_host/target")
fi
KERNEL="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
EFI="$OS/platforms/x86_64/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
JIT="$OS/relax_host/target/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$OS/kvm_run/target/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  # A CARGO_BUILD_TARGET in the environment puts the host build under target/<triple>/release.
  VMM="$(find "$OS/kvm_run/target" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
for f in "$KERNEL" "$EFI" "$JIT" "$VMM"; do test -f "$f" || fail "missing build output $f"; done

# --- the store and the image ---------------------------------------------------------------------
TMP="$(mktemp -d /tmp/makepados_esp.XXXXXXXX)"
[ -n "$TMP" ] && [ -d "$TMP" ] || fail "mktemp gave no folder"
finish() {
  case "$TMP" in /tmp/makepados_esp.*) rm -rf "$TMP" ;; esac
}
trap finish EXIT

STORE="$TMP/store.img"
if [ "$DRIVER_PROBE" = 1 ]; then
  "$VMM" disk create "$STORE" 64
  "$VMM" disk format "$STORE" > /dev/null
  "$VMM" disk pack-std "$STORE" "$ROOT/libs/relax/compiler/std"
elif [ "$DESKLINK" = 1 ]; then
  "$VMM" disk create "$STORE" 64
  "$VMM" disk format "$STORE" > /dev/null
  "$VMM" disk pack-std "$STORE" "$ROOT/libs/relax/compiler/std"
  "$VMM" disk put "$STORE" /apps/host_api/src/lib.rs "$OS/wm/domain/host_api.rs"
  "$VMM" disk put "$STORE" "/apps/host_api/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
  for f in surface input font8x16; do
    "$VMM" disk put "$STORE" "/apps/host_api/src/$f.rs" "$OS/wm/src/$f.rs"
  done
  "$VMM" disk put "$STORE" /apps/makepad_wm/src/main.rs "$OS/wm/domain/main.rs"
  "$VMM" disk put "$STORE" "/apps/makepad_wm/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
  for f in font8x16 surface input compositor; do
    "$VMM" disk put "$STORE" "/apps/makepad_wm/src/$f.rs" "$OS/wm/src/$f.rs"
  done
  for app in demo_live demo_input; do
    "$VMM" disk put "$STORE" "/apps/$app/src/main.rs" "$OS/wm/domain/$app.rs"
  done
  for module in tcp crypto tls13; do
    "$VMM" disk put "$STORE" "/apps/makepad_net/src/$module.rs" "$OS/net/src/$module.rs"
  done
  "$VMM" disk put "$STORE" /apps/makepad_net/src/main.rs "$OS/net/domain/main.rs"
  for module in encoder wire fleet_auth server; do
    "$VMM" disk put "$STORE" "/apps/desklink_srv/src/$module.rs" "$OS/desklink/src/$module.rs"
  done
  "$VMM" disk put "$STORE" /apps/desklink_srv/src/main.rs "$OS/desklink/domain/main.rs"
  for f in root.pub id.key id.cred; do
    "$VMM" disk put "$STORE" "/etc/fleet/$f" "$FLEET_DIR/$f"
  done
  if [ -f "$FLEET_DIR/revoked" ]; then
    "$VMM" disk put "$STORE" /etc/fleet/revoked "$FLEET_DIR/revoked"
  fi
  "$VMM" disk show "$STORE" > "$TMP/store.txt"
  grep -Eq "^extent: id=0x4d4b505354443031 .* kind=5$" "$TMP/store.txt" || fail "the store image has no standard-library bundle extent"
  grep -Eq "^key: name=/apps/desklink_srv/src/main.rs " "$TMP/store.txt" || fail "the store image has no /apps/desklink_srv"
else
  cat > "$TMP/hello_live.rs" <<'EOF'
// hello_live: the first program compiled on the device. Its answer comes out of a heap
// allocation and an iterator chain, so the standard library is really there.
fn main() {
    let values: Vec<u32> = (1..=6).collect();
    let sum: u32 = values.iter().map(|value| value * 2).sum();
    println!("hello_live v1: {}", sum);
}
EOF
  "$VMM" disk create "$STORE" 32
  "$VMM" disk format "$STORE" > /dev/null
  "$VMM" disk pack-std "$STORE" "$ROOT/libs/relax/compiler/std"
  "$VMM" disk put "$STORE" /apps/hello_live/src/main.rs "$TMP/hello_live.rs"
  "$VMM" disk show "$STORE" > "$TMP/store.txt"
  grep -Eq "^extent: id=0x4d4b505354443031 .* kind=5$" "$TMP/store.txt" || fail "the store image has no standard-library bundle extent"
  grep -Eq "^key: name=/apps/hello_live/src/main.rs " "$TMP/store.txt" || fail "the store image has no /apps/hello_live"
fi

seed_x86_store "$VMM" "$STORE" "$OS" "$OTA_KEY" "$DRIVER_PROBE"
NET_EFFECTIVE="$NET"
if [ -n "$WATCHDOG_SECS" ]; then
  [ -n "$NET" ] || fail "--watchdog-secs requires --net <file>"
  NET_EFFECTIVE="$TMP/makepados.net"
  if grep -q "watchdog_secs=" "$NET"; then
    cp "$NET" "$NET_EFFECTIVE"
  else
    printf '%s watchdog_secs=%s\n' "$(tr '\n' ' ' < "$NET" | sed 's/[[:space:]]*$//')" "$WATCHDOG_SECS" > "$NET_EFFECTIVE"
  fi
fi

KERNEL_STAGE="$KERNEL"
JIT_STAGE="$JIT"
STORE_STAGE="$STORE"
if [ "$UNCOMPRESSED" = 1 ]; then
  if [ -z "$SIZE_MB" ]; then SIZE_MB=256; fi
  ESP_ARGS=(--size-mb "$SIZE_MB" --efi "$EFI" --kernel "$KERNEL_STAGE" --jit "$JIT_STAGE" --store "$STORE_STAGE" --no-compress-lz4)
else
  KERNEL_STAGE="$TMP/makepados.elf.lz4"
  JIT_STAGE="$TMP/makepad-jit.lz4"
  STORE_STAGE="$TMP/store.img.lz4"
  "$VMM" disk lz4-pack "$KERNEL" "$KERNEL_STAGE"
  "$VMM" disk lz4-pack "$JIT" "$JIT_STAGE"
  "$VMM" disk lz4-pack "$STORE" "$STORE_STAGE"
  if [ -z "$SIZE_MB" ]; then
    # Default 48 MiB image floor; auto-grow in 16 MiB steps if a debug/full makepad-jit payload needs more room.
    TOTAL_BYTES=$(( $(wc -c < "$EFI") * 2 + $(wc -c < "$KERNEL_STAGE") + $(wc -c < "$JIT_STAGE") + $(wc -c < "$STORE_STAGE") ))
    NEED_MB=$(( (TOTAL_BYTES / 1048576) + 12 ))
    if [ "$NEED_MB" -le 48 ]; then
      SIZE_MB=48
    else
      SIZE_MB=$(( ((NEED_MB + 15) / 16) * 16 ))
    fi
  fi
  ESP_ARGS=(--size-mb "$SIZE_MB" --efi "$EFI" --kernel "$KERNEL_STAGE" --jit "$JIT_STAGE" --store "$STORE_STAGE" --compress-lz4)
fi
if [ -n "$NET_EFFECTIVE" ]; then ESP_ARGS+=(--net "$NET_EFFECTIVE"); fi
if [ "$SUBDIR" = 1 ]; then ESP_ARGS+=(--subdir); fi
# The command creates the file only if the path is still free: an image never replaces one.
"$VMM" disk esp create "$OUT" "${ESP_ARGS[@]}"

# Read back what was written: both partition tables, the volume and every file's size.
"$VMM" disk esp show "$OUT" > "$TMP/esp.txt"
listed() { grep -Eq -- "^$1  $(wc -c < "$2" | tr -d ' ') bytes  crc32 [0-9a-f]{8}$" "$TMP/esp.txt" || fail "the image does not hold $1 with the size of $2"; }
if [ "$SUBDIR" = 1 ]; then
  listed '\\EFI\\makepados\\BOOTX64\.EFI' "$EFI"
  if [ "$UNCOMPRESSED" = 1 ]; then
    listed '\\EFI\\makepados\\makepados\.elf' "$KERNEL_STAGE"
    listed '\\EFI\\makepados\\makepad-jit' "$JIT_STAGE"
    listed '\\EFI\\makepados\\store\.img' "$STORE_STAGE"
  else
    listed '\\EFI\\makepados\\makepados\.elf\.lz4' "$KERNEL_STAGE"
    listed '\\EFI\\makepados\\makepad-jit\.lz4' "$JIT_STAGE"
    listed '\\EFI\\makepados\\store\.img\.lz4' "$STORE_STAGE"
  fi
  if [ -n "$NET_EFFECTIVE" ]; then listed '\\EFI\\makepados\\makepados\.net' "$NET_EFFECTIVE"; fi
else
  listed '\\EFI\\BOOT\\BOOTX64\.EFI' "$EFI"
  if [ "$UNCOMPRESSED" = 1 ]; then
    listed '\\makepados\.elf' "$KERNEL_STAGE"
    listed '\\makepad-jit' "$JIT_STAGE"
    listed '\\store\.img' "$STORE_STAGE"
  else
    listed '\\makepados\.elf\.lz4' "$KERNEL_STAGE"
    listed '\\makepad-jit\.lz4' "$JIT_STAGE"
    listed '\\store\.img\.lz4' "$STORE_STAGE"
  fi
  if [ -n "$NET_EFFECTIVE" ]; then listed '\\makepados\.net' "$NET_EFFECTIVE"; fi
fi

echo "kernel: $([ "$SELFTEST" = 1 ] && echo self-test || echo production)"
echo "payload: $([ "$DESKLINK" = 1 ] && echo desklink || echo hello_live)"
echo "compression: $([ "$UNCOMPRESSED" = 1 ] && echo uncompressed || echo 'lz4 (MKPLZ401)')"
echo "layout: $([ "$SUBDIR" = 1 ] && echo '\EFI\makepados\' || echo 'ESP root')"
echo "image: $OUT"
echo "sha256: $("${SHA[@]}" "$OUT" | cut -d ' ' -f 1)"
echo "This script wrote that one file and no device. Copying it to a USB stick is your own step:"
echo "compare the SHA-256 first, and name the stick yourself."
