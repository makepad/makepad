#!/usr/bin/env bash
# Direct window-channel scanout with the firmware mode, including independent boots for
# allocation refusal, a missing class, a missing latch and a stopped window channel.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
SRC="$(mktemp -d /tmp/s6d_gate.XXXXXXXX)"
# Standalone Cargo workspaces generate lockfiles in their manifest directories.
new_locks=()
for crate in kernel relax_host kvm_run platforms/x86_64/nv; do
    if [[ ! -e "$OS/$crate/Cargo.lock" ]]; then new_locks+=("$OS/$crate/Cargo.lock"); fi
done
finish() {
    for lock in "${new_locks[@]}"; do rm -f -- "${lock:?}"; done
    rm -rf -- "${SRC:?}"
}
trap finish EXIT
BUILD="$ROOT/target/makepados-s6d"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
# Append the warning gate to the image's configured freestanding target flags.
(cd "$OS/kernel" && cargo --config 'target.x86_64-unknown-none.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-none --target-dir "$BUILD/kernel")
(cd "$OS/relax_host" && cargo --config 'target.x86_64-unknown-linux-gnu.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$BUILD/jit")
(cd "$OS/kvm_run" && RUSTFLAGS="-D warnings" cargo build --offline --release --target-dir "$BUILD/vmm")
(cd "$OS/platforms/x86_64/nv" && RUSTFLAGS="-D warnings" cargo test --offline --release --lib --features mock-hw --target-dir "$BUILD/nv")
KERNEL="$BUILD/kernel/x86_64-unknown-none/release/makepados"
JIT="$BUILD/jit/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$BUILD/vmm/release/makepad-kvm"
if [[ ! -x "$VMM" ]]; then VMM="$BUILD/vmm/x86_64-unknown-linux-gnu/release/makepad-kvm"; fi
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

DISK="$SRC/guest.img"
"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" >/dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
for scenario in firmware normal no-class refuse-window no-latch exception transfer; do
    printf '%s\n' "$scenario" > "$SRC/verify"
    "$VMM" disk put "$DISK" /s6d/verify "$SRC/verify"
    display="$scenario"
    case "$scenario" in firmware|exception|transfer) display=normal ;; esac
    serial="$SRC/$scenario.serial"
    code=0
    "$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 120 \
        --mock-nv-display "$display" --dump-fb "$SRC/$scenario.ppm" >"$serial" 2>&1 || code=$?
    tr -d '\r' < "$serial" | tee "$SRC/$scenario.log"
    test "$code" -eq 0 || fail "$scenario exited with $code"
    grep -qx MAKEPADOS_SLICE6D_PASS "$SRC/$scenario.log" || fail "$scenario guest verdict"
    if grep -Eq '^\[FAIL\]|KVM_SIGNAL_MSI' "$serial"; then fail "$scenario reported an error"; fi
    if [[ "$scenario" == transfer ]]; then
        # The guest checks each scan against its boot and app images, and
        # checks the hidden window separately before the app takes over.
        grep -qx '\[PASS\] hal_nv_resolve_blend_matrix_and_additive_boot_handoff' "$SRC/$scenario.log" || fail "hidden capture and display transfer"
        continue
    fi
    # Compare every pixel of the actual --dump-fb PPM against a host-side reference.
    python3 - "$SRC/$scenario.ppm" "$scenario" <<'PYREF'
import pathlib, sys
w, h = 640, 480
if sys.argv[2] == "firmware":
    pixels = bytes(v for y in range(h) for x in range(w) for v in (x & 255, y & 255, (x ^ y) & 255))
else:
    n = 62 if sys.argv[2] == "normal" else 8
    pixels = bytes((n, 3 * n & 255, n ^ 0xA5)) * (w * h)
if pathlib.Path(sys.argv[1]).read_bytes() != b"P6\n640 480\n255\n" + pixels:
    sys.exit("scanout PPM differs from the CPU reference: " + sys.argv[2])
PYREF
done
for name in firmware_scanout_before_takeover takeover_first_flip_latches zero_copy_flip \
    vblank_cadence no_half_frame_scanned no_wait_under_bridge_lock no_display_class_falls_back \
    rm_refusal_falls_back first_flip_never_latches_dual_present window_exception_degrades teardown_zero_leak; do
    grep -q "^\[PASS\] s6d_${name}_ok " "$SRC"/*.log || fail "missing checkpoint s6d_${name}_ok"
done
echo MAKEPADOS_SLICE6D_KVM_GATE_PASS
