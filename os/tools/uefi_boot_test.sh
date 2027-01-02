#!/usr/bin/env bash
# Slice 3D, Gate 3: the UEFI boot path end to end, on QEMU q35 + OVMF + KVM.
#
#   uefi_boot_test.sh
#
# The UEFI loader (BOOTX64.EFI) loads \makepados.elf, \makepad-jit and \store.img from a FAT
# folder; the kernel mounts the store from the RAM disk the loader passed (no VirtIO disk), and
# the JIT image reads Relax's std from it, compiles hello_live and runs the Slice 3D checks
# (/s3d/uefi_verify). Two passes on the same folder: the self-test kernel, then the production
# kernel. Both end through QEMU's isa-debug-exit (33 = pass).
#
# No GPU and no VFIO device is touched. QEMU and OVMF must already be installed: this script
# never installs anything; without them it exits 2 and names what is missing. OVMF_CODE (and
# OVMF_VARS for a split image) name a firmware outside the standard paths.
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
  echo "uefi_boot_test: this host cannot run the UEFI gate; missing:" >&2
  for m in "${missing[@]}"; do echo "  - $m" >&2; done
  echo "nothing was installed; install QEMU and OVMF on a test host yourself" >&2
  exit 2
fi
echo "preflight: $QEMU ($("$QEMU" --version | head -n 1)); firmware $ovmf_code${ovmf_vars:+ + $ovmf_vars}"

# --- build ---------------------------------------------------------------------------------------
ST_TARGET="$OS/kernel/target"
PROD_TARGET="$OS/kernel/target/production"
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$ST_TARGET")
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$OS/platforms/x86_64/boot"     && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$OS/kvm_run/target")
(cd "$OS/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$OS/relax_host/target")
ST_KERNEL="$ST_TARGET/x86_64-unknown-none/release/makepados"
PROD_KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$OS/relax_host/target/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$OS/kvm_run/target/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  # A CARGO_BUILD_TARGET in the environment puts the host build under target/<triple>/release.
  VMM="$(find "$OS/kvm_run/target" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
EFI="$OS/platforms/x86_64/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
for f in "$ST_KERNEL" "$PROD_KERNEL" "$JIT" "$VMM" "$EFI"; do test -f "$f" || fail "missing build output $f"; done

# --- stage the boot folder -----------------------------------------------------------------------
TMP="$(mktemp -d /tmp/makepados_uefi.XXXXXXXX)"
[ -n "$TMP" ] && [ -d "$TMP" ] || fail "mktemp gave no folder"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$TMP"/pass*.log "$TMP"/disk.txt; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  case "$TMP" in /tmp/makepados_uefi.*) rm -rf "$TMP" ;; esac
}
trap finish EXIT

mkdir -p "$TMP/esp/EFI/BOOT"
cp "$EFI" "$TMP/esp/EFI/BOOT/BOOTX64.EFI"
cp "$JIT" "$TMP/esp/makepad-jit"
cat > "$TMP/hello_live.rs" <<'EOF'
// hello_live: the first program compiled on the device. Its answer comes out of a heap
// allocation and an iterator chain, so the standard library is really there.
fn main() {
    let values: Vec<u32> = (1..=6).collect();
    let sum: u32 = values.iter().map(|value| value * 2).sum();
    println!("hello_live v1: {}", sum);
}
EOF
printf 'uefi\n' > "$TMP/uefi_verify"
DISK="$TMP/esp/store.img"
"$VMM" disk create "$DISK" 32
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /apps/hello_live/src/main.rs "$TMP/hello_live.rs"
"$VMM" disk put "$DISK" /s3d/uefi_verify "$TMP/uefi_verify"
"$VMM" disk show "$DISK" > "$TMP/disk.txt"
grep -Eq "^extent: id=0x4d4b505354443031 .* kind=5$" "$TMP/disk.txt" || fail "the store image has no standard-library bundle extent"
grep -Eq "^key: name=/s3d/uefi_verify " "$TMP/disk.txt" || fail "the store image has no /s3d/uefi_verify"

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

# One boot: the serial console (\r stripped) in $TMP/<name>.log, QEMU's status in $RC.
boot() {
  local name="$1"
  # A fresh copy of the pristine NVRAM template per launch: boot-order entries one boot (or a
  # VirtIO attempt before an IDE retry) writes never carry over into the next.
  if [ -n "$ovmf_vars" ]; then
    cp "$ovmf_vars" "$TMP/ovmf_vars.fd"
  fi
  set +e
  timeout 120 "$QEMU" \
    -machine q35,accel=kvm,kernel-irqchip=on -cpu host,kvm=on -smp 4 -m 1G \
    -no-reboot -net none -display none -vga none -serial stdio -monitor none \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    "${OVMF_ARGS[@]}" \
    -drive "$(esp_drive)" < /dev/null 2>&1 | tr -d '\r' > "$TMP/$name.log"
  RC="${PIPESTATUS[0]}"
  set -e
  echo "$name: QEMU exited with $RC ($(wc -l < "$TMP/$name.log") console lines, ESP on $ESP_BUS)"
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
JIT_STEPS="jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok s3d_uefi_not_makepad_kvm_ok s3d_uefi_pci_q35_ecam_ok s3d_uefi_ramdisk_store_rw_ok s3d_uefi_dma_wc_roundtrip_ok s3d_uefi_jit_compile_and_run_ok"
UEFI_VERDICT='^MAKEPADOS_SLICE3D_UEFI_PASS: boot=uefi cpus=4 pci_q35=ok store=ramdisk std_digest=ok hello_live=42 dma_wc=ok rt_no_ipi=ok$'

# --- pass 1: the self-test kernel ------------------------------------------------------------------
cp "$ST_KERNEL" "$TMP/esp/makepados.elf"
boot pass1_selftest
if ! grep -q '^MakepadOS: epoch' "$TMP/pass1_selftest.log"; then
  # The firmware never reached the loader: try the boot folder on IDE once.
  echo "pass 1: the kernel never started with the ESP on VirtIO; retrying on IDE"
  mv "$TMP/pass1_selftest.log" "$TMP/pass1_selftest_virtio.log"
  ESP_BUS=ide
  boot pass1_selftest
fi
LOG="$TMP/pass1_selftest.log"
need "$LOG" '^MakepadOS: epoch 0 slot 0 via UEFI$' "pass 1: the kernel did not report a UEFI boot in epoch 0 slot 0"
need "$LOG" '^\[pci\] 0000:00:00\.0 8086:' "pass 1: the q35 host bridge was not enumerated through ECAM"
need "$LOG" '^\[store\] ramdisk: generation ' "pass 1: the store was not mounted from the RAM disk"
need "$LOG" '^\[PASS\] pci_mmio_huge_and_msix_bounds_ok' "pass 1: missing [PASS] pci_mmio_huge_and_msix_bounds_ok"
need "$LOG" '^\[PASS\] dma_coherent_alloc_free_zero_leak_ok' "pass 1: missing [PASS] dma_coherent_alloc_free_zero_leak_ok"
need "$LOG" '^MAKEPADOS_SLICE0_PASS: cpus=4 ' "pass 1: missing the Slice 0 verdict with 4 cores"
for step in $JIT_STEPS; do need "$LOG" "^\[PASS\] $step " "pass 1: missing [PASS] $step"; done
need "$LOG" '^hello_live v1: 42$' "pass 1: the program compiled on the device did not print its line"
need "$LOG" "$UEFI_VERDICT" "pass 1: missing the Slice 3D UEFI verdict"
no_failures "$LOG"
[ "$RC" = 33 ] || { trap_report "$LOG"; fail "pass 1: QEMU exited with $RC, not 33 (isa-debug-exit pass)"; }
echo "pass 1 ok: $(grep -c '^\[PASS\] ' "$LOG") [PASS] lines, self-test kernel"

# --- pass 2: the production kernel on the same folder ----------------------------------------------
cp "$PROD_KERNEL" "$TMP/esp/makepados.elf"
boot pass2_production
LOG="$TMP/pass2_production.log"
need "$LOG" '^MakepadOS: epoch 0 slot 0 via UEFI$' "pass 2: the kernel did not report a UEFI boot in epoch 0 slot 0"
need "$LOG" '^\[store\] ramdisk: generation ' "pass 2: the store was not mounted from the RAM disk"
for step in $JIT_STEPS; do need "$LOG" "^\[PASS\] $step " "pass 2: missing [PASS] $step"; done
need "$LOG" "$UEFI_VERDICT" "pass 2: missing the Slice 3D UEFI verdict"
no_failures "$LOG"
[ "$RC" = 33 ] || { trap_report "$LOG"; fail "pass 2: QEMU exited with $RC, not 33 (isa-debug-exit pass)"; }
echo "pass 2 ok: production kernel"

grep -E '^MAKEPADOS_SLICE3D_UEFI_PASS: ' "$TMP/pass1_selftest.log" | tail -n 1
echo "MAKEPADOS_SLICE3D_UEFI_GATE_PASS: selftest=ok production=ok esp=$ESP_BUS firmware=$(basename "$ovmf_code")"
