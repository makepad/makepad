#!/usr/bin/env bash
# Builds a bootable MakepadOS disk image for a UEFI x86_64 machine: one new file, nothing else.
#
#   build_baremetal_esp.sh <out.img> [--size-mb N] [--net <file>] [--selftest]
#
# The image is a GPT disk with one EFI system partition (FAT32) holding
#   \EFI\BOOT\BOOTX64.EFI   the UEFI loader
#   \makepados.elf          the production kernel (the self-test kernel with --selftest)
#   \makepad-jit            the resident JIT image
#   \store.img              a store with Relax's std and /apps/hello_live, mounted from RAM
#   \makepados.net          the machine's network identity, with --net <file>
#                           (one line: `ip=192.0.2.10/24 gw=192.0.2.1`)
# --size-mb is the size of the whole image (256 by default).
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
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
OS="$ROOT/os/makepad_os"
fail() { echo "build_baremetal_esp: $*" >&2; exit 1; }
usage() {
  echo "usage: build_baremetal_esp.sh <out.img> [--size-mb N] [--net <file>] [--selftest]" >&2
  exit 2
}

OUT=""
SIZE_MB=256
NET=""
SELFTEST=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --size-mb) [ "$#" -ge 2 ] || usage; SIZE_MB="$2"; shift 2 ;;
    --net) [ "$#" -ge 2 ] || usage; NET="$2"; shift 2 ;;
    --selftest) SELFTEST=1; shift ;;
    -*) usage ;;
    *) [ -z "$OUT" ] || usage; OUT="$1"; shift ;;
  esac
done
[ -n "$OUT" ] || usage
case "$SIZE_MB" in ''|*[!0-9]*) fail "--size-mb $SIZE_MB: not a number of megabytes" ;; esac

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
SHA=()
if command -v sha256sum > /dev/null; then
  SHA=(sha256sum)
elif command -v shasum > /dev/null; then
  SHA=(shasum -a 256)
else
  fail "neither sha256sum nor shasum is on PATH"
fi

# --- build -----------------------------------------------------------------------------------------
# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
if [ "$SELFTEST" = 1 ]; then
  KERNEL_TARGET="$OS/kernel/target"
  (cd "$OS/kernel" && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
else
  KERNEL_TARGET="$OS/kernel/target/production"
  (cd "$OS/kernel" && cargo build --release --target x86_64-unknown-none --target-dir "$KERNEL_TARGET")
fi
(cd "$OS/boot"     && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/boot/target")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$OS/kvm_run/target")
(cd "$OS/jit_host" && cargo build --release --target x86_64-unknown-linux-gnu --target-dir "$OS/jit_host/target")
KERNEL="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
EFI="$OS/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
JIT="$OS/jit_host/target/x86_64-unknown-linux-gnu/release/makepad-jit"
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

cat > "$TMP/hello_live.rs" <<'EOF'
// hello_live: the first program compiled on the device. Its answer comes out of a heap
// allocation and an iterator chain, so the standard library is really there.
fn main() {
    let values: Vec<u32> = (1..=6).collect();
    let sum: u32 = values.iter().map(|value| value * 2).sum();
    println!("hello_live v1: {}", sum);
}
EOF
STORE="$TMP/store.img"
"$VMM" disk create "$STORE" 32
"$VMM" disk format "$STORE" > /dev/null
"$VMM" disk pack-std "$STORE" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$STORE" /apps/hello_live/src/main.rs "$TMP/hello_live.rs"
"$VMM" disk show "$STORE" > "$TMP/store.txt"
grep -Eq "^extent: id=0x4d4b505354443031 .* kind=5$" "$TMP/store.txt" || fail "the store image has no standard-library bundle extent"
grep -Eq "^key: name=/apps/hello_live/src/main.rs " "$TMP/store.txt" || fail "the store image has no /apps/hello_live"

ESP_ARGS=(--size-mb "$SIZE_MB" --efi "$EFI" --kernel "$KERNEL" --jit "$JIT" --store "$STORE")
if [ -n "$NET" ]; then ESP_ARGS+=(--net "$NET"); fi
# The command creates the file only if the path is still free: an image never replaces one.
"$VMM" disk esp create "$OUT" "${ESP_ARGS[@]}"

# Read back what was written: both partition tables, the volume and every file's size.
"$VMM" disk esp show "$OUT" > "$TMP/esp.txt"
listed() { grep -Eq -- "^$1  $(wc -c < "$2" | tr -d ' ') bytes  crc32 [0-9a-f]{8}$" "$TMP/esp.txt" || fail "the image does not hold $1 with the size of $2"; }
listed '\\EFI\\BOOT\\BOOTX64\.EFI' "$EFI"
listed '\\makepados\.elf' "$KERNEL"
listed '\\makepad-jit' "$JIT"
listed '\\store\.img' "$STORE"
if [ -n "$NET" ]; then listed '\\makepados\.net' "$NET"; fi

echo "kernel: $([ "$SELFTEST" = 1 ] && echo self-test || echo production)"
echo "image: $OUT"
echo "sha256: $("${SHA[@]}" "$OUT" | cut -d ' ' -f 1)"
echo "This script wrote that one file and no device. Copying it to a USB stick is your own step:"
echo "compare the SHA-256 first, and name the stick yourself."
