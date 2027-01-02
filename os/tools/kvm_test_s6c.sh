#!/usr/bin/env bash
# Slice 6C: makepad-hal inside the resident image, and its channel backend drawing for three
# sessions on three hardware channels, inside a four-core MakepadOS guest against the
# Mock-Blackwell GPU of `makepad-kvm --mock-nv`. Needs what kvm_test_s6b.sh needs.
#
# Where each half of the path runs:
#   - On the host, the driver's own suite compiles the scenes' Splash draw shaders into
#     `MKPGFX1` containers, draws both scenes on the mock the way a HAL frame says to, and
#     works out every frame on the CPU. With MAKEPAD_S6C_EMIT_DIR set it writes two scene
#     files (pipelines, textures, buffers, every frame's draws and the CPU's frame), six
#     containers the loader must refuse and one it takes whose vertex program never ends.
#   - The checkpoints, the first on the host and the rest in one virtual machine:
#      1. s6c_hal_links_no_desktop_ok: the image's dependency tree has no window system,
#         Vulkan, D-Bus or accessibility bus in it; the image has no undefined symbol and no
#         AVX instruction.
#      2. s6c_hal_headless_session_ok: a Hal in the image opens a headless session and its
#         pump answers a frame.
#      3. s6c_ui_scene_matches_cpu_reference_ok: a session on the channel backend gets the
#         interface scene as HAL commands (thirteen draws of instanced quads, two textures,
#         blending, scissors, runs of instance rows); its window is the CPU's frame, byte for
#         byte.
#      4. s6c_mesh_depth_frames_match_cpu_reference_ok: a second session draws an indexed,
#         depth-tested mesh from three angles; each frame is the CPU's, byte for byte.
#      5. s6c_one_pixel_perturbation_caught_ok: the control. One bit of one texel of the shown
#         frame changed in VRAM is exactly one differing pixel.
#      6. s6c_two_sessions_two_channels_ok: the two sessions draw in turn on channels of their
#         own; each one's flips, frames shown and FrameDone events are the frames it drew.
#      7. s6c_no_wait_under_hal_lock_ok: across every submit and step so far the device
#         entered no fence wait under the HAL lock or the GPU bridge.
#      8. s6c_static_hostile_blobs_refused_ok: six containers with right checksums (an
#         unknown uniform block, a changed header, a global store, a register past the count,
#         no final exit, an out-of-range branch) are each answered PipelineFailed; the session's next frame is exact.
#      9. s6c_runaway_blob_faults_own_channel_ok: a third session's program never ends; the
#         mock stops its channel after 2^22 steps, its frame is answered and never shown,
#         and the other two sessions draw eight more exact frames each.
#     10. s6c_unmapped_target_faults_own_channel_ok: a domain that draws into VRAM its address
#         space does not map stops on the fault at that address; the two sessions go on.
#     11. s6c_teardown_zero_leak_ok: three open and close cycles, the first with the stopped
#         session: VRAM blocks, pinned buffers, domain channels and page-table pages are what
#         they were before the first session, nothing in quarantine; and the verdict line.
#
# MAKEPADOS_S6C_TARGET overrides the build directory (default: target/makepados-s6c).
# DEVHUB_KEEP retains serial and audit logs even if the gate fails.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
for tool in nm objdump; do command -v "$tool" >/dev/null || fail "missing $tool"; done
SRC="$(mktemp -d /tmp/makepados_slice6c.XXXXXXXX)"
EMIT="$SRC/emit"
DISK="$SRC/guest.img"
LOG="$SRC/serial.log"
TREE="$SRC/tree.txt"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
mkdir "$EMIT"
new_locks=()
for crate in kernel relax_host platforms/x86_64/nv_sass platforms/x86_64/nv kvm_run; do
  if [[ ! -e "$OS/$crate/Cargo.lock" ]]; then new_locks+=("$OS/$crate/Cargo.lock"); fi
done
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log "$SRC"/*.txt; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  for lock in ${new_locks[@]+"${new_locks[@]}"}; do rm -f -- "${lock:?}"; done
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

BUILD="${MAKEPADOS_S6C_TARGET:-$ROOT/target/makepados-s6c}"
mkdir -p "$BUILD"
BUILD="$(cd "$BUILD" && pwd)"
SASS_TARGET="$BUILD/nv_sass"
NV_TARGET="$BUILD/nv"
PROD_TARGET="$BUILD/kernel"
VMM_TARGET="$BUILD/vmm"
JIT_TARGET="$BUILD/jit"

# The compiler's and the driver's own suites first: they run on any host. The driver's scene
# test leaves the gate's scenes and containers in $EMIT.
(cd "$OS/platforms/x86_64/nv_sass" && RUSTFLAGS="-D warnings" cargo test --offline --release --target-dir "$SASS_TARGET" --lib --test unit_pipeline --test unit_gfx)
(cd "$OS/platforms/x86_64/nv" && MAKEPAD_S6C_EMIT_DIR="$EMIT" RUSTFLAGS="-D warnings" cargo test --offline --release --target-dir "$NV_TARGET")
SCENES="ui mesh"
HOSTILE="bad_block bad_header bad_stg bad_register bad_exit bad_branch"
for name in $SCENES; do
  test -s "$EMIT/$name.scene" || fail "the driver's suite wrote no $name.scene"
done
for name in $HOSTILE loop; do
  test -s "$EMIT/$name.gfx" || fail "the driver's suite wrote no $name.gfx"
done

(cd "$OS/kernel"   && cargo --config 'target.x86_64-unknown-none.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$OS/kvm_run"  && RUSTFLAGS="-D warnings" cargo build --offline --release --target-dir "$VMM_TARGET")
# This gate inspects the linked HAL symbols with nm. Keep them in the
# selftest image only, leaving the shipping profile's strip policy intact.
(cd "$OS/relax_host" && CARGO_PROFILE_RELEASE_STRIP=none cargo --config 'target.x86_64-unknown-linux-gnu.rustflags=["-Dwarnings"]' build --offline --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$KERNEL" || { echo "ERROR: the kernel was not built under $PROD_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-relax was not built under $JIT_TARGET" >&2; exit 2; }

# Checkpoint 1, and the static audits of the earlier gates. makepad-hal is in the image, and
# nothing of a desktop came with it.
(cd "$OS/relax_host" && cargo tree --target x86_64-unknown-linux-gnu --prefix none) | sed 's/ (.*//' | sort -u > "$TREE"
grep -q '^makepad-hal ' "$TREE" || fail "makepad-hal is not in the image's dependency tree"
# Cx uses the input and serialization types in makepad-studio-protocol. Its
# dependencies still pass through the same desktop audit.
DESKTOP="$(grep -vE '^makepad-studio-protocol v[0-9]' "$TREE" | grep -iE 'wayland|vulkan|dbus|atspi|xkb|x11|studio-protocol' | tr '\n' ' ' || true)"
test -z "$DESKTOP" || fail "the image's dependency tree has desktop crates: $DESKTOP"
test "$(nm "$JIT" | grep -c makepad_hal)" -gt 0 || fail "the image holds no makepad-hal symbol"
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
HAL_LINKS="[PASS] s6c_hal_links_no_desktop_ok ($(wc -l < "$TREE" | tr -d ' ') crates in the image's tree with makepad-hal and no window system, Vulkan, D-Bus or accessibility bus; 0 undefined symbols, 0 AVX instructions)"
echo "$HAL_LINKS"

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
printf 'verify\n' > "$SRC/verify"
"$VMM" disk put "$DISK" /s6c/verify "$SRC/verify"
for name in $SCENES; do
  "$VMM" disk put "$DISK" "/s6c/$name.scene" "$EMIT/$name.scene"
done
for name in $HOSTILE loop; do
  "$VMM" disk put "$DISK" "/s6c/$name.gfx" "$EMIT/$name.gfx"
done

# The mock gives a program 2^22 steps before it stops its channel: enough for every scene
# here, and the endless one ends in well under a second.
set +e
MAKEPAD_MOCK_NV_STEP_BUDGET=4194304 "$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 300 --mock-nv > "$SRC/serial.raw" 2>&1
code=$?
set -e
# The guest's console ends its lines with CR LF.
{ echo "$HAL_LINKS"; tr -d '\r' < "$SRC/serial.raw"; } > "$LOG"
cat "$LOG"

require() { grep -Eq "$1" "$LOG" || fail "missing: $1"; }
! grep -q "KVM_SIGNAL_MSI" "$LOG" || fail "KVM_SIGNAL_MSI was refused (see the log above)"
! grep -q '^\[FAIL\]' "$LOG" || fail "a guest step failed: $(grep -m1 '^\[FAIL\]' "$LOG")"
for name in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok \
            s6c_hal_links_no_desktop_ok s6c_hal_headless_session_ok \
            s6c_ui_scene_matches_cpu_reference_ok s6c_mesh_depth_frames_match_cpu_reference_ok \
            s6c_one_pixel_perturbation_caught_ok s6c_two_sessions_two_channels_ok \
            s6c_no_wait_under_hal_lock_ok s6c_static_hostile_blobs_refused_ok \
            s6c_runaway_blob_faults_own_channel_ok s6c_unmapped_target_faults_own_channel_ok \
            superseded_window_frame_is_answered_undrawn pressed_session_slows_only_itself \
            s6c_teardown_zero_leak_ok; do
  require "^\[PASS\] $name "
done
for name in hal_step_never_waits_for_any_op stalled_owner_does_not_delay_another \
            owner_jobs_finish_in_arrival_order lent_texture_draws_through_share_and_frees_in_order; do
  require "^\[PASS\] $name$"
done
require '^\[PASS\] s6c_no_wait_under_hal_lock_ok .*waits_under_hal_lock=0 waits_under_bridge=0'
require '^MAKEPADOS_SLICE6C_PASS: hal=in_image ui=bit_exact mesh=bit_exact sessions=3 channels=3 waits_under_hal_lock=0 waits_under_bridge=0 hostile=refused runaway=isolated leak=0$'
test "$code" -eq 0 || fail "the monitor exited with $code"
grep -E '^MAKEPADOS_SLICE6C_PASS: ' "$LOG" | tail -n 1
echo "MAKEPADOS_SLICE6C_KVM_GATE_PASS"
