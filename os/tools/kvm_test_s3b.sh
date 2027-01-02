#!/usr/bin/env bash
# Slice 3B, Layer A: the NVIDIA driver (os/platforms/x86_64/nv) inside a four-core MakepadOS guest,
# against the Mock-Blackwell GPU of `makepad-kvm --mock-nv`: ACPI MCFG, PCIe BARs, MSI-X through
# KVM_SIGNAL_MSI, GSP-FMC boot and RPC, 4-level GMMU, copy engine, and SM120 SASS compiled in
# the guest and run from a QMDV05 behind the doorbell.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
for tool in nm objdump; do command -v "$tool" >/dev/null || fail "missing $tool"; done
SRC="$(mktemp -d /tmp/makepados_slice3b.XXXXXXXX)"
DISK="$SRC/guest.img"
LOG="$SRC/serial.log"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

# The driver's own protocol suite first: it runs on any host.
(cd "$OS/platforms/x86_64/nv" && RUSTFLAGS="-D warnings" cargo test --release --target-dir "$OS/platforms/x86_64/nv/target")

PROD_TARGET="$OS/kernel/target/production"
VMM_TARGET="$OS/kvm_run/target"
JIT_TARGET="$OS/relax_host/target"
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$OS/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$KERNEL" || { echo "ERROR: the kernel was not built under $PROD_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-relax was not built under $JIT_TARGET" >&2; exit 2; }

# Static audits: a self-contained image, no AVX in it, no SIMD in the kernel, no crate from
# outside this repository, and the driver's pieces where the plan put them.
nm -u "$JIT" > "$UNDEFINED"
test ! -s "$UNDEFINED" || fail "makepad-relax has $(wc -l < "$UNDEFINED") undefined symbols (first: $(head -n 3 "$UNDEFINED" | tr -s ' \n' ' '))"
objdump -d --no-show-raw-insn "$JIT" | awk '
  /^[0-9a-f]+ <.*>:$/ { fn = $2; next }
  /^ *[0-9a-f]+:/ {
    line = $0
    sub(/^ *[0-9a-f]+:[ \t]*/, "", line)
    gsub(/<[^>]*>/, "", line)
    n = split(line, part, /[ \t]+/)
    m = part[1]
    if (n > 1 && m ~ /^(lock|rep|repz|repnz|repe|repne|data16|data32|addr32|notrack|bnd|cs|ds|es|fs|gs|ss|rex.*)$/) m = part[2]
    plain = (m ~ /^(verr|verw|vmcall|vmlaunch|vmresume|vmxoff|vmxon|vmread|vmwrite|vmptrld|vmptrst|vmclear|vmfunc|vmrun|vmload|vmsave|vmmcall)$/)
    if (line ~ /[yz]mm[0-9]/ || (m ~ /^v/ && !plain)) print "AVX " fn " " line
  }' > "$AVX"
test ! -s "$AVX" || fail "makepad-relax holds $(wc -l < "$AVX") AVX instructions (first: $(head -n 1 "$AVX"))"
OUTSIDE="$(awk '
  FNR == 1 { deps = 0 }
  /^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next }
  deps && /^[A-Za-z0-9_-]+ *=/ && $0 !~ /path *=/ { print FILENAME ": " $0 }
' "$OS"/*/Cargo.toml "$OS"/platforms/*/*/Cargo.toml "$OS"/drivers/*/*/Cargo.toml "$OS"/platforms/*/drivers/*/Cargo.toml)"
test -z "$OUTSIDE" || fail "a crate under os depends on a crate outside this repository: $OUTSIDE"
head -n 5 "$OS/platforms/x86_64/nv/Cargo.toml" | grep -Fxq '[workspace]' || fail "os/platforms/x86_64/nv is not its own workspace"
for name in platforms/x86_64/nv relax_host; do
  runtime="$(awk '/^\[/ { d = ($0 == "[dependencies]"); next } d && /makepad-script/ {print}' "$OS/$name/Cargo.toml")"
  test -z "$runtime" || fail "$name links the script runtime: $runtime"
done
test -z "$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$OS" || true)" || fail "nightly feature"
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits passed"

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
printf 'verify\n' > "$SRC/verify"
"$VMM" disk put "$DISK" /s3b/verify "$SRC/verify"

set +e
"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 240 --mock-nv > "$SRC/serial.raw" 2>&1
code=$?
set -e
# The guest's console ends its lines with CR LF.
tr -d '\r' < "$SRC/serial.raw" > "$LOG"
cat "$LOG"

require() { grep -Eq "$1" "$LOG" || fail "missing: $1"; }
! grep -q "KVM_SIGNAL_MSI" "$LOG" || fail "KVM_SIGNAL_MSI was refused (see the log above)"
! grep -q '^\[FAIL\]' "$LOG" || fail "a guest step failed: $(grep -m1 '^\[FAIL\]' "$LOG")"
for name in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok \
            s3b_pci_ecam_mcfg_and_bars_ok s3b_msix_kvm_irq_and_gsp_fmc_boot_ok \
            s3b_gmmu_4level_and_ce_dma_roundtrip_ok s3b_sass_compile_qmdv5_doorbell_vec_add_ok \
            s3b_dma_teardown_zero_leak_and_rt_zero_ipis_ok; do
  require "^\[PASS\] $name "
done
require '^MAKEPADOS_SLICE3B_PASS: pci=10de:2b85 msix=ok gsp_rpc=ok gmmu=4lvl ce_dma=ok qmdv5=ok sass_exec=ok dma_leak=0 rt_no_ipi=ok$'
test "$code" -eq 0 || fail "the monitor exited with $code"
echo "MAKEPADOS_SLICE3B_KVM_GATE_PASS"
