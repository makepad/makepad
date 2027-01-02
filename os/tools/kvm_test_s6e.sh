#!/usr/bin/env bash
# Boot the widget guest with independently compiled Splash references on its disk.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
SRC="$(mktemp -d /tmp/s6e_gate.XXXXXXXX)"
# Standalone Cargo workspaces generate lockfiles in their manifest directories.
new_locks=()
for crate in kernel relax_host kvm_run platforms/x86_64/nv platforms/x86_64/nv/tests/cx_reference; do
    if [[ ! -e "$OS/$crate/Cargo.lock" ]]; then new_locks+=("$OS/$crate/Cargo.lock"); fi
done
finish() {
    for lock in "${new_locks[@]}"; do rm -f -- "${lock:?}"; done
    rm -rf -- "${SRC:?}"
}
trap finish EXIT
BUILD="$ROOT/target/makepados-s6e"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
mkdir -p "$SRC/references" "$SRC/scenes"
REF="$OS/platforms/x86_64/nv/tests/cx_reference"
(cd "$REF" && RUSTFLAGS=-Dwarnings cargo build --offline --release --target-dir "$BUILD/reference")
COMPILER="$BUILD/reference/release/makepad-os-cx-shader-reference"
if [[ ! -x "$COMPILER" ]]; then COMPILER="$BUILD/reference/x86_64-unknown-linux-gnu/release/makepad-os-cx-shader-reference"; fi
(cd "$REF" && RUSTFLAGS=-Dwarnings cargo test --offline --release --target-dir "$BUILD/reference")
(cd "$OS/platforms/x86_64/nv" && MAKEPAD_S6C_EMIT_DIR="$SRC/scenes" RUSTFLAGS=-Dwarnings cargo test --offline --release --lib --target-dir "$BUILD/nv")
MAKEPAD_REMOTE=0 "$COMPILER" "$SRC/references"
# Append the warning gate to the image's configured freestanding target flags.
(cd "$OS/kernel" && cargo --config 'target.x86_64-unknown-none.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-none --target-dir "$BUILD/kernel")
(cd "$OS/relax_host" && cargo --config 'target.x86_64-unknown-linux-gnu.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$BUILD/jit")
(cd "$OS/kvm_run" && RUSTFLAGS="-D warnings" cargo build --offline --release --target-dir "$BUILD/vmm")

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

(cd "$OS/relax_host" && cargo tree --offline --target x86_64-unknown-linux-gnu --prefix none) | sed 's/ (.*//' | sort -u > "$SRC/tree"
for crate in makepad-platform makepad-draw makepad-widgets; do
    grep -q "^$crate " "$SRC/tree" || fail "missing $crate in image tree"
done
if grep -vE '^makepad-studio-protocol v[0-9]' "$SRC/tree" | grep -iE 'wayland|vulkan|dbus|atspi|xkb|x11|studio-protocol'; then fail "desktop dependency"; fi
echo "[PASS] s6e_cx_links_no_desktop_ok (platform, draw, widgets; 0 undefined symbols, 0 AVX instructions)"

DISK="$SRC/guest.img"
"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" >/dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
for name in DrawQuad DrawColor DrawText ButtonFace ButtonText LabelText DrawSvg; do
    test -s "$SRC/references/$name.gfx" || fail "missing host reference $name"
    "$VMM" disk put "$DISK" "/s6e/$name.gfx" "$SRC/references/$name.gfx"
done
for fixture in ui.scene loop.gfx bad_block.gfx bad_header.gfx bad_stg.gfx bad_register.gfx bad_exit.gfx bad_branch.gfx; do
    "$VMM" disk put "$DISK" "/s6c/$fixture" "$SRC/scenes/$fixture"
done
for scenario in live degraded; do
    echo "$scenario" > "$SRC/verify"
    "$VMM" disk put "$DISK" /s6e/verify "$SRC/verify"
    code=0
    "$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 1024 --disk "$DISK" --timeout 180 \
        --mock-nv-display normal --dump-fb "$SRC/$scenario.ppm" >"$SRC/$scenario.raw" 2>&1 || code=$?
    tr -d '\r' < "$SRC/$scenario.raw" | tee "$SRC/$scenario.log"
    test "$code" -eq 0 || fail "$scenario guest exited with $code"
    if grep -Eq '^\[FAIL\]|KVM_SIGNAL_MSI|retiring stalled in-flight slot|"level":"error"|direct window flip:|SASS compile:|draw dialect [0-9]+ shader:' "$SRC/$scenario.log"; then fail "$scenario guest reported an error"; fi
done
for name in hostile_draws_refused shaders_compiled_in_image first_frame_pixels glyphs_rasterised \
    frame_deterministic hover_redraw click_state_transition text_heavy_frame_one_ring no_wait_under_locks \
    scanout_flip backpressure teardown_zero_leak; do
    grep -q "^\[PASS\] s6e_${name}_ok " "$SRC/live.log" || fail "missing s6e_${name}_ok"
done
grep -Fxq 'MAKEPADOS_SLICE6E_PASS: cx=in_image shaders=3_compiled_in_image widgets=real frame=pixels_ok glyphs=ink_ok hover=ok click=ok instancing=o1 waits_under_hal_lock=0 waits_under_bridge=0 scanout=flip leak=0' "$SRC/live.log" || fail "missing guest verdict"
grep -q '^\[PASS\] s6e_window_degraded_ok ' "$SRC/degraded.log" || fail "missing degraded window checkpoint"
grep -Fxq 'MAKEPADOS_SLICE6E_DEGRADED_PASS waits_under_hal_lock=0 waits_under_bridge=0' "$SRC/degraded.log" || fail "missing degraded verdict"
echo MAKEPADOS_SLICE6E_CX_DOMAIN_KVM_GATE_PASS
