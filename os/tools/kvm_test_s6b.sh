#!/usr/bin/env bash
# Slice 6B: draw shaders on the 3D engine, inside a four-core MakepadOS guest against the
# Mock-Blackwell GPU of `makepad-kvm --mock-nv`. Needs what kvm_test_s6a.sh needs.
#
# Where each half of the path runs:
#   - On the host, the driver's own suite compiles two Splash draw shaders (instanced quads
#     with a varying, uniforms, a derivative, a discard and blending; two textures, one read
#     nearest and one linear) through the shader IR and the SASS compiler into `MKPGFX1`
#     containers, draws them on the mock, and works out every frame on the CPU from the
#     shader's text alone. With MAKEPAD_S6B_EMIT_DIR set it writes the containers and, beside
#     each, a scene file: the vertices, instance records, uniforms, textures and the CPU's
#     frame.
#   - In the guest, one virtual machine from start to end:
#     1. s6b_containers_decode_fail_closed_ok: both containers decode and encode back byte for
#        byte; a changed bit or a cut file is refused.
#     2. s6b_quad_shader_matches_cpu_reference_ok and
#        s6b_textured_shader_matches_cpu_reference_ok: programs, vertex streams, textures,
#        header and sampler pools and constant bank 0 are uploaded, the scene is drawn with
#        the driver's 3D encoder on channel 0, and the target read back is the CPU's frame,
#        byte for byte.
#     3. s6b_one_pixel_perturbation_caught_ok: the control. The quad scene drawn again with one
#        bit of one texel changed in VRAM is exactly one differing pixel.
#     4. s6b_teardown_zero_leak_ok and the verdict line.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
for tool in nm objdump; do command -v "$tool" >/dev/null || fail "missing $tool"; done
SRC="$(mktemp -d /tmp/makepados_slice6b.XXXXXXXX)"
EMIT="$SRC/emit"
DISK="$SRC/guest.img"
LOG="$SRC/serial.log"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
mkdir "$EMIT"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log "$SRC"/*.txt; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

# The compiler's and the driver's own suites first (the graphics instructions, the program
# headers, the container, the descriptors, the mock's rasterizer): they run on any host, so
# the compiler's live device tests (nv_sass_test.sh live) are not among them. The driver's
# draw tests leave the gate's scenes in $EMIT.
(cd "$OS/platforms/x86_64/nv_sass" && RUSTFLAGS="-D warnings" cargo test --release --target-dir "$OS/platforms/x86_64/nv_sass/target" --lib --test unit_pipeline --test unit_gfx)
(cd "$OS/platforms/x86_64/nv" && MAKEPAD_S6B_EMIT_DIR="$EMIT" RUSTFLAGS="-D warnings" cargo test --release --target-dir "$OS/platforms/x86_64/nv/target")
SCENES="quad tex"
for name in $SCENES; do
  for ext in gfx scene; do
    test -s "$EMIT/$name.$ext" || fail "the driver's suite wrote no $name.$ext"
  done
done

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

# Static audits: a self-contained image with no AVX in it, no SIMD in the kernel.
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
test -z "$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$OS" || true)" || fail "nightly feature"
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits passed"

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
printf 'verify\n' > "$SRC/verify"
"$VMM" disk put "$DISK" /s6b/verify "$SRC/verify"
for name in $SCENES; do
  for ext in gfx scene; do
    "$VMM" disk put "$DISK" "/s6b/$name.$ext" "$EMIT/$name.$ext"
  done
done

set +e
"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 300 --mock-nv > "$SRC/serial.raw" 2>&1
code=$?
set -e
# The guest's console ends its lines with CR LF.
tr -d '\r' < "$SRC/serial.raw" > "$LOG"
cat "$LOG"

require() { grep -Eq "$1" "$LOG" || fail "missing: $1"; }
! grep -q "KVM_SIGNAL_MSI" "$LOG" || fail "KVM_SIGNAL_MSI was refused (see the log above)"
! grep -q '^\[FAIL\]' "$LOG" || fail "a guest step failed: $(grep -m1 '^\[FAIL\]' "$LOG")"
for name in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok \
            s6b_containers_decode_fail_closed_ok s6b_quad_shader_matches_cpu_reference_ok \
            s6b_textured_shader_matches_cpu_reference_ok s6b_one_pixel_perturbation_caught_ok \
            s6b_teardown_zero_leak_ok; do
  require "^\[PASS\] $name "
done
require '^MAKEPADOS_SLICE6B_PASS: container=ok quad=bit_exact tex=bit_exact perturbation=caught$'
test "$code" -eq 0 || fail "the monitor exited with $code"
grep -E '^MAKEPADOS_SLICE6B_PASS: ' "$LOG" | tail -n 1
echo "MAKEPADOS_SLICE6B_KVM_GATE_PASS"
