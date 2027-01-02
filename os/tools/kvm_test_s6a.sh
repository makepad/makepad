#!/usr/bin/env bash
# Slice 6A: the 3D engine's objects, clears and swap chains, inside a four-core MakepadOS guest
# against the Mock-Blackwell GPU of `makepad-kvm --mock-nv`. Needs what kvm_test_s3f.sh needs.
#
# The live run, one virtual machine from start to end:
#   1. s6a_threed_object_alloc_bind_ok: the best 3D class the device lists is allocated under
#      channel 0 and under one domain's channel and bound on subchannel 0, one doorbell each; a
#      domain that only computes allocates none and is refused 3D methods.
#   2. s6a_clear_scissored_color_and_depth_ok: a full and a scissored clear of a colour target
#      in the screen's format (pitch layout) and of a ZF32 depth target (block-linear), read
#      back texel by texel, the colour target shown at (16, 16).
#   3. s6a_swapchain_front_only_alternating_clears_ok: a renderer on the domain's own channel
#      clears a 320 x 240 swap chain to alternating colours (three in turn, so a buffer's next
#      frame never has the colour it holds), each frame in two submissions (top half, bottom
#      half), never waiting; meanwhile the compositor shows the chain's front buffer at
#      (160, 160). Every frame it shows is one solid colour. As the control, a half-drawn back
#      buffer put on the screen directly does show two colours.
#   4. s6a_teardown_zero_leak_ok and the verdict line; the screen dump has the scissored clear
#      and the swap chain's last frame.
#
# With DEVHUB_KEEP set, the logs and the screen dump are copied there, also when the run fails.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
for tool in nm objdump od; do command -v "$tool" >/dev/null || fail "missing $tool"; done
SRC="$(mktemp -d /tmp/makepados_slice6a.XXXXXXXX)"
DISK="$SRC/guest.img"
LOG="$SRC/serial.log"
PPM="$SRC/screen.ppm"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log "$SRC"/*.ppm "$SRC"/*.txt; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

# The driver's own suite first (the method table, the encoder, the swap chain, the mock's
# clears, the 3D ring): it runs on any host.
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
"$VMM" disk put "$DISK" /s6a/verify "$SRC/verify"

set +e
"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 300 --mock-nv --dump-fb "$PPM" > "$SRC/serial.raw" 2>&1
code=$?
set -e
# The guest's console ends its lines with CR LF.
tr -d '\r' < "$SRC/serial.raw" > "$LOG"
cat "$LOG"

require() { grep -Eq "$1" "$LOG" || fail "missing: $1"; }
! grep -q "KVM_SIGNAL_MSI" "$LOG" || fail "KVM_SIGNAL_MSI was refused (see the log above)"
! grep -q '^\[FAIL\]' "$LOG" || fail "a guest step failed: $(grep -m1 '^\[FAIL\]' "$LOG")"
for name in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok \
            s6a_threed_object_alloc_bind_ok s6a_clear_scissored_color_and_depth_ok \
            s6a_swapchain_front_only_alternating_clears_ok s6a_teardown_zero_leak_ok; do
  require "^\[PASS\] $name "
done
require '^MAKEPADOS_SLICE6A_PASS: threed_obj=ok clear=ok swap=ok half_frame=0$'
test "$code" -eq 0 || fail "the monitor exited with $code"

# The screen: a binary 640x480 PPM (a 15-byte header) of R G B bytes.
test -s "$PPM" || fail "the monitor wrote no screen dump"
# "P6\n640 480\n255\n", byte for byte.
HEADER="$(head -c 15 "$PPM" | od -An -tx1 | tr -d ' \n')"
test "$HEADER" = "50360a363430203438300a3235350a" || fail "the screen dump is not a 640x480 binary PPM (header $HEADER)"
pixel() { od -An -tx1 -j $((15 + ($2 * 640 + $1) * 3)) -N 3 "$PPM" | tr -s ' ' | sed 's/^ //; s/ $//'; }
expect() { # x y "rr gg bb" what
  local got
  got="$(pixel "$1" "$2")"
  test "$got" = "$3" || fail "the screen's pixel ($1, $2) is ($got), not the $4 ($3)"
  echo "pixel ($1, $2) = ($got): $4"
}
# The clear step's 120 x 64 target at (16, 16): cobalt, with an amber 64 x 32 inset at (24, 12).
expect 16 16 "1e 40 af" "full clear, first texel"
expect 135 79 "1e 40 af" "full clear, last texel"
expect 40 28 "f5 9e 0b" "scissored clear, first texel"
expect 103 59 "f5 9e 0b" "scissored clear, last texel"
expect 39 28 "1e 40 af" "texel left of the scissor"
expect 104 59 "1e 40 af" "texel right of the scissor"
# The swap chain's last frame at (160, 160), 320 x 240: emerald, top half and bottom half.
expect 160 160 "10 b9 81" "swap chain front, first texel"
expect 320 170 "10 b9 81" "swap chain front, top half"
expect 320 390 "10 b9 81" "swap chain front, bottom half"
expect 479 399 "10 b9 81" "swap chain front, last texel"
beside="$(pixel 159 160)"
test "$beside" != "10 b9 81" || fail "the swap chain was shown past its rectangle: pixel (159, 160) is ($beside)"
grep -E '^MAKEPADOS_SLICE6A_PASS: ' "$LOG" | tail -n 1
echo "MAKEPADOS_SLICE6A_KVM_GATE_PASS"
