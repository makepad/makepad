#!/usr/bin/env bash
# Slice 5A gate: the NVMe driver and its write window, on QEMU q35 + OVMF + KVM.
#
#   qemu_test_nvme.sh
#
# The disk is a 256 MiB GPT image made by `makepad-kvm disk gpt create`: an EFI system
# partition, a basic-data partition and a Linux partition, each filled with a pattern seeded by
# its LBAs, and one MakepadOS partition holding a formatted store. QEMU puts it on an NVMe
# controller three bus levels down (root port -> switch upstream port -> switch downstream
# port -> nvme), as on a desktop whose SSD sits behind bridges. The UEFI loader starts the
# kernel from a FAT folder on another drive.
#
# Pass 1, the self-test kernel: the driver finds the partition, the store is mounted from it,
#   the driver's self-test reads and writes inside it (every PRP layout, a flush) and writes a
#   key that it reads back after a controller reset. Afterwards the host checks that no LBA
#   outside the MakepadOS partition changed.
# Pass 2, the production kernel on the same image: it mounts the store pass 1 left (the same
#   generation and key count), and the host reads the key of pass 1 from the image.
# Pass 3, an image without a MakepadOS partition: the driver stays read-only, the store comes
#   from the loader's RAM disk, and the image is byte for byte what it was.
#
# The self-test kernel ends through QEMU's isa-debug-exit (33 = pass); the production kernel
# stays up, so its pass ends when its boot line is on the console.
#
# QEMU and OVMF must already be installed: this script never installs anything; without them
# it exits 2 and names what is missing. OVMF_CODE (and OVMF_VARS for a split image) name a
# firmware outside the standard paths.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
fail() { echo "FAIL: $*" >&2; exit 1; }

# --- preflight: what this host has (read only) -------------------------------------------------
missing=()
QEMU="$(command -v qemu-system-x86_64 || true)"
[ -n "$QEMU" ] || missing+=("qemu-system-x86_64 (not on PATH)")
[ -r /dev/kvm ] && [ -w /dev/kvm ] || missing+=("/dev/kvm (not readable and writable)")
command -v timeout > /dev/null || missing+=("timeout (coreutils)")

# The firmware: a split CODE image (with its VARS template, copied per run) or one monolithic
# OVMF.fd. Secure Boot builds are skipped: the loader is unsigned.
OVMF_ARGS=()
ovmf_code="${OVMF_CODE:-}"
if [ -z "$ovmf_code" ]; then
  for c in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/ovmf/OVMF_CODE.fd \
           /usr/share/edk2/x64/OVMF_CODE.4m.fd /usr/share/edk2/x64/OVMF_CODE.fd /usr/share/edk2-ovmf/x64/OVMF_CODE.fd \
           /usr/share/qemu/OVMF.fd /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF.fd; do
    case "$c" in *secboot*|*.ms.fd) continue ;; esac
    if [ -r "$c" ]; then ovmf_code="$c"; break; fi
  done
fi
ovmf_vars="${OVMF_VARS:-}"
if [ -n "$ovmf_code" ] && [ -z "$ovmf_vars" ]; then
  case "$(basename "$ovmf_code")" in
    *CODE*) cand="$(dirname "$ovmf_code")/$(basename "$ovmf_code" | sed 's/CODE/VARS/')"
            [ -r "$cand" ] && ovmf_vars="$cand" ;;
  esac
fi
if [ -z "$ovmf_code" ] || [ ! -r "$ovmf_code" ]; then
  missing+=("OVMF firmware (none of the standard paths; set OVMF_CODE)")
elif [ -z "$ovmf_vars" ] && [ "${ovmf_code#*CODE}" != "$ovmf_code" ]; then
  missing+=("the OVMF_VARS template beside $ovmf_code (set OVMF_VARS)")
fi
if [ "${#missing[@]}" -ne 0 ]; then
  echo "qemu_test_nvme: this host cannot run the NVMe gate; missing:" >&2
  for m in "${missing[@]}"; do echo "  - $m" >&2; done
  echo "nothing was installed; install QEMU and OVMF on a test host yourself" >&2
  exit 2
fi
echo "preflight: $QEMU ($("$QEMU" --version | head -n 1)); firmware $ovmf_code${ovmf_vars:+ + $ovmf_vars}"

# --- build ---------------------------------------------------------------------------------------
ST_TARGET="$OS/kernel/target"
PROD_TARGET="$OS/kernel/target/production"
(cd "$OS/kernel"  && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$ST_TARGET")
(cd "$OS/kernel"  && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$OS/platforms/x86_64/boot"    && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
(cd "$OS/kvm_run" && cargo build --release --target-dir "$OS/kvm_run/target")
ST_KERNEL="$ST_TARGET/x86_64-unknown-none/release/makepados"
PROD_KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
VMM="$OS/kvm_run/target/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  # A CARGO_BUILD_TARGET in the environment puts the host build under target/<triple>/release.
  VMM="$(find "$OS/kvm_run/target" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
EFI="$OS/platforms/x86_64/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
for f in "$ST_KERNEL" "$PROD_KERNEL" "$VMM" "$EFI"; do test -f "$f" || fail "missing build output $f"; done

# --- stage the boot folder and the disks ---------------------------------------------------------
TMP="$(mktemp -d /tmp/makepados_nvme.XXXXXXXX)"
[ -n "$TMP" ] && [ -d "$TMP" ] || fail "mktemp gave no folder"
QEMU_PID=""
finish() {
  if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2> /dev/null; then kill "$QEMU_PID" 2> /dev/null || true; fi
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$TMP"/pass*.log "$TMP"/disk*.txt; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  case "$TMP" in /tmp/makepados_nvme.*) rm -rf "$TMP" ;; esac
}
trap finish EXIT

mkdir -p "$TMP/esp/EFI/BOOT"
cp "$EFI" "$TMP/esp/EFI/BOOT/BOOTX64.EFI"
IMAGE="$TMP/nvme.img"
"$VMM" disk gpt create "$IMAGE" 256 > "$TMP/disk_created.txt"
grep -Eq '^partition: index=3 type=makepados-store ' "$TMP/disk_created.txt" || fail "the image has no MakepadOS partition"
grep -Eq '^store: generation=1 ' "$TMP/disk_created.txt" || fail "the MakepadOS partition holds no formatted store"
"$VMM" disk gpt verify "$IMAGE" | grep -Eq ' foreign_changed=0$' || fail "the fresh image does not verify"

if [ -n "$ovmf_vars" ]; then
  # boot() copies the pristine template here again before every launch.
  OVMF_ARGS=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$ovmf_code"
             -drive "if=pflash,format=raw,unit=1,file=$TMP/ovmf_vars.fd")
else
  OVMF_ARGS=(-bios "$ovmf_code")
fi

# The boot folder is a virtual FAT disk on VirtIO; a firmware without VirtioBlkDxe gets it on IDE.
ESP_BUS=virtio
esp_drive() {
  if [ "$ESP_BUS" = virtio ]; then
    echo "if=virtio,format=raw,readonly=on,file=fat:$TMP/esp"
  else
    echo "if=ide,format=raw,snapshot=on,file=fat:$TMP/esp"
  fi
}

# One boot with the image $2 on the NVMe controller: the serial console (\r stripped) in
# $TMP/<name>.log, QEMU's status in $RC. With a third argument the run does not wait for QEMU
# to exit: it ends when a console line matches that pattern (RC=line), or after 120 s (RC=124).
boot() {
  local name="$1" image="$2" until_line="${3:-}"
  # A fresh copy of the pristine NVRAM template per launch: boot-order entries one boot writes
  # never carry over into the next.
  if [ -n "$ovmf_vars" ]; then
    cp "$ovmf_vars" "$TMP/ovmf_vars.fd"
  fi
  local args=(
    -machine q35,accel=kvm,kernel-irqchip=on -cpu host,kvm=on -smp 4 -m 1G
    -no-reboot -net none -display none -vga none -monitor none
    -device isa-debug-exit,iobase=0xf4,iosize=0x04
    "${OVMF_ARGS[@]}"
    -drive "$(esp_drive)"
    -drive "if=none,id=nvm0,format=raw,file=$image"
    -device pcie-root-port,id=rp1,bus=pcie.0,chassis=1
    -device x3130-upstream,id=up1,bus=rp1
    -device xio3130-downstream,id=dn1,bus=up1,chassis=2,slot=0
    -device nvme,drive=nvm0,serial=makepados-nvme-test,bus=dn1
  )
  local raw="$TMP/$name.raw"
  : > "$raw"
  set +e
  if [ -z "$until_line" ]; then
    timeout 180 "$QEMU" "${args[@]}" -serial stdio < /dev/null > "$raw" 2>&1
    RC="$?"
  else
    "$QEMU" "${args[@]}" -serial stdio < /dev/null > "$raw" 2>&1 &
    QEMU_PID="$!"
    RC=124
    local waited=0
    while [ "$waited" -lt 600 ] && kill -0 "$QEMU_PID" 2> /dev/null; do
      if tr -d '\r' < "$raw" | grep -Eq -- "$until_line"; then RC=line; break; fi
      sleep 0.2
      waited=$((waited + 1))
    done
    kill "$QEMU_PID" 2> /dev/null
    wait "$QEMU_PID" 2> /dev/null
    QEMU_PID=""
  fi
  set -e
  tr -d '\r' < "$raw" > "$TMP/$name.log"
  rm -f "$raw"
  echo "$name: QEMU ended with $RC ($(wc -l < "$TMP/$name.log") console lines, ESP on $ESP_BUS)"
}

trap_report() {
  local log="$1"
  echo "--- the last console lines of $log ---" >&2
  tail -n 40 "$log" >&2
  grep -E 'rip|cr2|\[PANIC\]|exception' "$log" | tail -n 10 >&2 || true
}
need() {
  grep -Eq -- "$2" "$1" || { trap_report "$1"; fail "$3"; }
}
no_failures() {
  if grep -Eq '^\[(FAIL|PANIC)\]' "$1"; then
    grep -E '^\[(FAIL|PANIC)\]' "$1" >&2
    trap_report "$1"
    fail "a [FAIL] or [PANIC] line in $1"
  fi
}
PERSIST_KEY=/selftest/nvme_persist
PERSIST_VALUE='MakepadOS NVMe persist v1'

# --- pass 1: the self-test kernel writes inside the partition, and nowhere else ------------------
cp "$ST_KERNEL" "$TMP/esp/makepados.elf"
boot pass1_selftest "$IMAGE"
if ! grep -q '^MakepadOS: epoch' "$TMP/pass1_selftest.log"; then
  # The firmware never reached the loader: try the boot folder on IDE once.
  echo "pass 1: the kernel never started with the ESP on VirtIO; retrying on IDE"
  mv "$TMP/pass1_selftest.log" "$TMP/pass1_selftest_virtio.log"
  ESP_BUS=ide
  boot pass1_selftest "$IMAGE"
fi
LOG="$TMP/pass1_selftest.log"
need "$LOG" '^MakepadOS: epoch 0 slot 0 via UEFI$' "pass 1: the kernel did not report a UEFI boot in epoch 0 slot 0"
need "$LOG" '^\[pci\] 0000:03:00\.0 [0-9a-f]{4}:[0-9a-f]{4} class 01:08 ' "pass 1: no NVMe function on bus 3, behind the root port and the switch"
need "$LOG" '^\[nvme\] ns 1: MakepadOS partition of [0-9]+ blocks of 4 KiB$' "pass 1: the driver did not find the MakepadOS partition"
need "$LOG" '^\[nvme\] 1 namespaces, [0-9]+ MiB, writable$' "pass 1: the driver did not report the SSD writable"
need "$LOG" '^\[store\] nvme: generation ' "pass 1: the store was not mounted from the SSD"
need "$LOG" '^\[PASS\] nvme_identify_prp_rw_flush_ok$' "pass 1: missing [PASS] nvme_identify_prp_rw_flush_ok"
need "$LOG" '^\[PASS\] nvme_store_write_persist_ok$' "pass 1: missing [PASS] nvme_store_write_persist_ok"
need "$LOG" '^\[PASS\] dev_nvme_selftest_ok$' "pass 1: missing [PASS] dev_nvme_selftest_ok"
need "$LOG" '^MAKEPADOS_SLICE0_PASS: cpus=4 ' "pass 1: missing the Slice 0 verdict with 4 cores"
no_failures "$LOG"
[ "$RC" = 33 ] || { trap_report "$LOG"; fail "pass 1: QEMU exited with $RC, not 33 (isa-debug-exit pass)"; }
"$VMM" disk gpt verify "$IMAGE" > "$TMP/disk_verify1.txt" || { cat "$TMP/disk_verify1.txt" >&2; fail "pass 1: LBAs outside the MakepadOS partition changed"; }
grep -Eq ' foreign_changed=0$' "$TMP/disk_verify1.txt" || fail "pass 1: the image does not verify"
"$VMM" disk gpt show "$IMAGE" > "$TMP/disk_after1.txt"
grep -Eq "^key: name=$PERSIST_KEY " "$TMP/disk_after1.txt" || fail "pass 1: the image's store has no $PERSIST_KEY"
GENERATION="$(sed -n 's/^store: generation=\([0-9]*\) .*/\1/p' "$TMP/disk_after1.txt")"
KEYS="$(sed -n 's/^store: .* keys=\([0-9]*\) .*/\1/p' "$TMP/disk_after1.txt")"
[ -n "$GENERATION" ] && [ "$GENERATION" -gt 1 ] && [ -n "$KEYS" ] || fail "pass 1: the store on the image did not advance past its format (generation '$GENERATION', keys '$KEYS')"
echo "pass 1 ok: $(grep -c '^\[PASS\] ' "$LOG") [PASS] lines; store generation $GENERATION with $KEYS keys; $(cat "$TMP/disk_verify1.txt")"

# --- pass 2: the production kernel finds what pass 1 wrote ---------------------------------------
cp "$PROD_KERNEL" "$TMP/esp/makepados.elf"
boot pass2_production "$IMAGE" '^\[boot\] epoch 0 up [0-9]+ ms after entry$'
LOG="$TMP/pass2_production.log"
need "$LOG" '^MakepadOS: epoch 0 slot 0 via UEFI$' "pass 2: the kernel did not report a UEFI boot in epoch 0 slot 0"
need "$LOG" '^\[nvme\] 1 namespaces, [0-9]+ MiB, writable$' "pass 2: the driver did not report the SSD writable"
need "$LOG" "^\[store\] nvme: generation $GENERATION, $KEYS keys, " "pass 2: the production kernel did not mount generation $GENERATION with $KEYS keys from the SSD"
no_failures "$LOG"
[ "$RC" = line ] || { trap_report "$LOG"; fail "pass 2: the production kernel did not finish its boot in 120 s"; }
[ "$("$VMM" disk gpt get "$IMAGE" "$PERSIST_KEY")" = "$PERSIST_VALUE" ] || fail "pass 2: $PERSIST_KEY on the image is not what pass 1 wrote"
"$VMM" disk gpt verify "$IMAGE" > "$TMP/disk_verify2.txt" || { cat "$TMP/disk_verify2.txt" >&2; fail "pass 2: LBAs outside the MakepadOS partition changed"; }
grep -Eq ' foreign_changed=0$' "$TMP/disk_verify2.txt" || fail "pass 2: the image does not verify"
echo "pass 2 ok: production kernel; $(cat "$TMP/disk_verify2.txt")"

# --- pass 3: without a MakepadOS partition nothing is written ------------------------------------
PLAIN="$TMP/plain.img"
"$VMM" disk gpt create "$PLAIN" 256 --no-store > "$TMP/disk_plain.txt"
grep -Eq '^window: refused \(NoStorePartition\)$' "$TMP/disk_plain.txt" || fail "the plain image has a write window"
cp "$PLAIN" "$TMP/plain.copy"
"$VMM" disk create "$TMP/esp/store.img" 32 > /dev/null
"$VMM" disk format "$TMP/esp/store.img" > /dev/null
cp "$ST_KERNEL" "$TMP/esp/makepados.elf"
boot pass3_readonly "$PLAIN"
LOG="$TMP/pass3_readonly.log"
need "$LOG" '^MakepadOS: epoch 0 slot 0 via UEFI$' "pass 3: the kernel did not report a UEFI boot in epoch 0 slot 0"
need "$LOG" '^\[nvme\] ns 1: no MakepadOS partition, read-only$' "pass 3: the driver did not refuse the disk for having no MakepadOS partition"
need "$LOG" '^\[nvme\] 1 namespaces, [0-9]+ MiB, read-only$' "pass 3: the driver did not report the SSD read-only"
need "$LOG" '^\[store\] ramdisk: generation ' "pass 3: the store was not mounted from the RAM disk"
need "$LOG" '^\[PASS\] nvme_identify_and_read_only_ok$' "pass 3: missing [PASS] nvme_identify_and_read_only_ok"
no_failures "$LOG"
[ "$RC" = 33 ] || { trap_report "$LOG"; fail "pass 3: QEMU exited with $RC, not 33 (isa-debug-exit pass)"; }
cmp -s "$PLAIN" "$TMP/plain.copy" || fail "pass 3: the image without a MakepadOS partition was written to"
echo "pass 3 ok: read-only, the image is byte-identical"

echo "MAKEPADOS_NVME_GATE_PASS: rw=ok persist=ok foreign_changed=0 readonly_default=ok"
