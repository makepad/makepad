#!/usr/bin/env bash
# MakepadOS Slice 4A end-to-end gate, on 4 vCPUs under /dev/kvm with the Mock-Blackwell GPU of
# `makepad-kvm --mock-nv`: the window manager composes on the GPU. Two CPU apps (demo_live,
# demo_input) and a GPU app (demo_gpu, whose pixels a kernel draws into VRAM it shows with
# `commit_gpu`) are tiled and composed into a desktop in VRAM by one command graph per scene,
# replayed behind one doorbell a frame (fills on the copy engine and `wm_fill_rect`, opaque
# windows as 2D copies, a floating window through `wm_blend_rect`), and read back into the
# composited frame and the screen. Needs what kvm_test_s3f.sh needs, and python3 on the host.
#
# Static audits: as kvm_test_s2b.sh (makepad-relax: 0 undefined symbols and 0 AVX instructions;
# 0 crates from outside this repository and 0 nightly features under os; 0 SIMD or
# x87 in the kernel; makepad-os-wm depends on nothing and forbids unsafe code), and neither the
# window manager's sources nor any of its six domain programs holds the word `unsafe`.
#
# The live run, one virtual machine from start to end:
#   1. The disk gets the store, Relax's std, /s4a/verify, the host API crate, the window manager
#      and the apps demo_live, demo_input, demo_gpu and demo_gpu_crash. The image puts the
#      MKPSASS1 kernels in the store itself (wm_fill_rect, wm_blend_rect, fb_gradient, the last
#      also in demo_gpu's and demo_gpu_crash's folders).
#   2. s4a_gpu_compositor_boot_and_3tile_mixed_windows_ok: three tiles, the right one demo_gpu's
#      VRAM; the composited frame and the screen agree.
#   3. s4a_nv_graph_steady_state_1doorbell_replay_ok: while the apps animate, every frame is a
#      replay of the same graph behind one doorbell, and no graph is built.
#   4. s4a_virtio_input_click_type_and_gpu_floating_blend_ok: over --input-udp 19001 the host
#      clicks screen (320, 260) and types Shift+H, Shift+I, Shift+1 (demo_input logs
#      `focused=true click=(105,216) text="HI!"`); then drags demo_gpu's titlebar from (530, 34)
#      to (470, 134): demo_gpu floats at (366, 124), blended at 216/255 over demo_input.
#   5. s4a_gpu_app_crash_isolation_security_and_zero_leak_ok: demo_gpu_crash is refused what is
#      not its own (-ENOMEM, -EPERM), crashes on its stack's guard page and is reclaimed to the
#      last free frame and VRAM block.
#   6. s4a_live_patch_demo_live_under_50ms_on_gpu_graph_ok: a source patch of demo_live's
#      fill_color over UDP, installed in under 50 ms with no hold on the GPU (the image has no
#      `hold_gpu`: the mock GPU runs a doorbell's work on a thread of its own), and on the
#      screen through the same graph.
#   7. s4a_gpu_wm_teardown_zero_leak_and_rt_zero_ipis_ok and the verdict line; the screen dump
#      has demo_live orange, demo_gpu's focused floating border, the blend and the top bar.
#
# With DEVHUB_KEEP set, the logs and the screen dump are copied there, also when the run fails.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
WM="$OS/wm"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
for tool in nm objdump od python3; do
  command -v "$tool" >/dev/null || { echo "ERROR: $tool not found" >&2; exit 2; }
done
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

SRC="$(mktemp -d /tmp/makepados_slice4a.XXXXXXXX)"
DISK="$SRC/guest.img"
RAW="$SRC/serial.raw"
LOG="$SRC/serial.log"
SHOW="$SRC/disk.txt"
OTA="$SRC/ota.log"
PPM="$SRC/screen.ppm"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
VMM_PID=""
finish() {
  if [ -n "$VMM_PID" ] && kill -0 "$VMM_PID" 2>/dev/null; then kill "$VMM_PID" 2>/dev/null || true; fi
  if [ -f "$RAW" ] && [ ! -f "$LOG" ]; then tr -d '\r' < "$RAW" > "$LOG" || true; fi
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG" "$SHOW" "$OTA" "$PPM" "$UNDEFINED" "$AVX"; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

# --- the suites that run on any host ---------------------------------------------------------

(cd "$OS/platforms/x86_64/nv" && RUSTFLAGS="-D warnings" cargo test --release --target-dir "$OS/platforms/x86_64/nv/target")
(cd "$OS/wm" && RUSTFLAGS="-D warnings" cargo test --release --target-dir "$OS/wm/target")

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

# --- static audits -----------------------------------------------------------------------------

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
' "$ROOT"/os/*/Cargo.toml "$ROOT"/os/platforms/*/*/Cargo.toml "$ROOT"/os/drivers/*/*/Cargo.toml "$ROOT"/os/platforms/*/drivers/*/Cargo.toml)"
test -z "$OUTSIDE" || fail "a crate under os depends on a crate outside this repository: $OUTSIDE"
WM_DEPS="$(awk '/^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next } deps && /^[A-Za-z0-9_-]+ *=/ { print }' "$WM/Cargo.toml")"
test -z "$WM_DEPS" || fail "makepad-os-wm has dependencies: $WM_DEPS"
grep -q '^#!\[forbid(unsafe_code)\]' "$WM/src/lib.rs" || fail "makepad-os-wm does not forbid unsafe code"
APPS="main demo_live demo_input demo_crash demo_gpu demo_gpu_crash"
for app in $APPS; do test -f "$WM/domain/$app.rs" || fail "the domain program $app.rs is missing"; done
UNSAFE="$(grep -nw unsafe "$WM"/src/*.rs "$WM/domain/main.rs" "$WM/domain/demo_live.rs" "$WM/domain/demo_input.rs" "$WM/domain/demo_crash.rs" "$WM/domain/demo_gpu.rs" "$WM/domain/demo_gpu_crash.rs" || true)"
test -z "$UNSAFE" || fail "the window manager or an app holds unsafe code: $UNSAFE"
# The live patch runs with no hold on the GPU (the mock GPU's doorbells are asynchronous).
if grep -q "hold_gpu" "$OS/relax_host/src/nv_bridge.rs" "$OS/relax_host/src/main.rs"; then fail "the image still holds the GPU around the live patch (hold_gpu)"; fi
FEATURES="$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$OS" || true)"
test -z "$FEATURES" || fail "a nightly feature is turned on under os: $FEATURES"
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits: 0 undefined symbols, 0 AVX instructions, 0 outside crates, 0 wm dependencies, 0 unsafe in the wm and its six programs, 0 hold_gpu, 0 nightly features"

# --- the programs and the host's side -----------------------------------------------------------

# The live patch: fill_color's text, nothing else.
sed 's/pub fn fill_color() -> u32 { 0x0022_CC88 }/pub fn fill_color() -> u32 { 0x00E0_5522 }/' "$WM/domain/demo_live.rs" > "$SRC/demo_live_v2.rs"
test "$(diff "$WM/domain/demo_live.rs" "$SRC/demo_live_v2.rs" | grep -c '^>')" -eq 1 || fail "the patched demo_live differs in other than one line"
grep -q 'fn fill_color() -> u32 { 0x00E0_5522 }' "$SRC/demo_live_v2.rs" || fail "the patched demo_live was not made"

cat > "$SRC/input.py" << 'EOF'
# The host's input for the Slice 4A gate: virtio-input events (u16 type, u16 code, i32 value,
# little-endian) in one datagram to makepad-kvm's --input-udp port. `click`: the pointer to
# screen (320, 260) on 640x480 (content-local (105, 216) of the middle tile), a left click and
# Shift+H, Shift+I, Shift+1. `drag`: demo_gpu's titlebar from (530, 34) to (470, 134) with the
# left button held.
import socket, struct, sys
EV_SYN, EV_KEY, EV_ABS = 0, 1, 3
ABS_X, ABS_Y, BTN_LEFT = 0, 1, 0x110
KEY_LEFTSHIFT, KEY_H, KEY_I, KEY_1 = 42, 35, 23, 2
def ev(t, c, v):
    return struct.pack("<HHi", t, c, v)
SYN = ev(EV_SYN, 0, 0)
def key(code, down):
    return ev(EV_KEY, code, 1 if down else 0) + SYN
def move(ax, ay):
    return ev(EV_ABS, ABS_X, ax) + ev(EV_ABS, ABS_Y, ay) + SYN
if sys.argv[2] == "click":
    events = move(32768, 35499)
    events += key(BTN_LEFT, True) + key(BTN_LEFT, False)
    events += key(KEY_LEFTSHIFT, True)
    for code in (KEY_H, KEY_I, KEY_1):
        events += key(code, True) + key(code, False)
    events += key(KEY_LEFTSHIFT, False)
else:
    events = move(54272, 4642) + key(BTN_LEFT, True) + move(48128, 18295) + key(BTN_LEFT, False)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.sendto(events, ("127.0.0.1", int(sys.argv[1])))
print(f"host input ({sys.argv[2]}): {len(events) // 8} virtio-input events sent")
EOF

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
printf 'verify\n' > "$SRC/verify"
"$VMM" disk put "$DISK" /s4a/verify "$SRC/verify"
"$VMM" disk put "$DISK" /apps/host_api/src/lib.rs "$WM/domain/host_api.rs"
"$VMM" disk put "$DISK" "/apps/host_api/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
for f in surface input font8x16; do
  "$VMM" disk put "$DISK" "/apps/host_api/src/$f.rs" "$WM/src/$f.rs"
done
"$VMM" disk put "$DISK" /apps/makepad_wm/src/main.rs "$WM/domain/main.rs"
"$VMM" disk put "$DISK" "/apps/makepad_wm/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
for f in font8x16 surface input compositor; do
  "$VMM" disk put "$DISK" "/apps/makepad_wm/src/$f.rs" "$WM/src/$f.rs"
done
for app in demo_live demo_input demo_gpu demo_gpu_crash; do
  "$VMM" disk put "$DISK" "/apps/$app/src/main.rs" "$WM/domain/$app.rs"
done
"$VMM" disk show "$DISK" > "$SHOW"
need "$SHOW" "^extent: id=0x4d4b505354443031 .* kind=5$" "the disk image has no standard-library bundle extent"
for key in /s4a/verify /apps/host_api/src/lib.rs /apps/host_api/src/surface.rs /apps/host_api/src/input.rs /apps/host_api/src/font8x16.rs \
  /apps/makepad_wm/src/main.rs /apps/makepad_wm/src/font8x16.rs /apps/makepad_wm/src/surface.rs /apps/makepad_wm/src/input.rs \
  /apps/makepad_wm/src/compositor.rs /apps/demo_live/src/main.rs /apps/demo_input/src/main.rs /apps/demo_gpu/src/main.rs \
  /apps/demo_gpu_crash/src/main.rs; do
  need "$SHOW" "^key: name=$key " "the disk image has no $key"
done

# --- the live run ------------------------------------------------------------------------------

"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 900 --mock-nv \
  --udp-fwd 19000:9000 --input-udp 19001 --dump-fb "$PPM" > "$RAW" 2>&1 &
VMM_PID=$!
reached() {
  while ! grep -q -- "$1" "$RAW" && kill -0 "$VMM_PID" 2>/dev/null; do sleep 0.05; done
  grep -q -- "$1" "$RAW" || { tr -d '\r' < "$RAW"; fail "$2"; }
}
ota() { "$VMM" ota --to 127.0.0.1:19000 --timeout-ms 2000 --retries 5 "$@" | tee -a "$OTA"; }

reached "\[s4a\] ready for input" "the image never got ready for input"
python3 -I "$SRC/input.py" 19001 click || { tr -d '\r' < "$RAW"; fail "the click and the keys could not be sent"; }
reached '\[demo_input\] focused=true click=(105,216) text="HI!"' "demo_input never reported the click and the keys"
reached "\[s4a\] ready for drag" "the image never got ready for the drag"
python3 -I "$SRC/input.py" 19001 drag || { tr -d '\r' < "$RAW"; fail "the drag could not be sent"; }
reached "\[s4a\] ready for udp patch" "the image never got ready for the patch"
ota patch /apps/demo_live/src/main.rs "$SRC/demo_live_v2.rs" || { tr -d '\r' < "$RAW"; fail "the source patch was not answered with Ok"; }

CODE=0
wait "$VMM_PID" || CODE=$?
VMM_PID=""
# The guest's console ends its lines with CR LF.
tr -d '\r' < "$RAW" > "$LOG"
cat "$LOG"
test "$CODE" -eq 0 || fail "the monitor exited with status $CODE"

need "$OTA" "^ota_ack request=patch status=Ok .* detail=[0-9]+$" "no Ok answer to the source patch"
PATCH_US="$(sed -nE 's/^ota_ack request=patch status=Ok .* detail=([0-9]+)$/\1/p' "$OTA" | head -n 1)"
test "$PATCH_US" -lt 50000 || fail "the live patch took $PATCH_US us, the limit is 50000"

! grep -q "KVM_SIGNAL_MSI" "$LOG" || fail "KVM_SIGNAL_MSI was refused (see the log above)"
if grep -Eq '^\[FAIL\]' "$LOG"; then fail "a step of the JIT image failed: $(grep -m1 '^\[FAIL\]' "$LOG")"; fi
for step in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok \
  s4a_gpu_compositor_boot_and_3tile_mixed_windows_ok s4a_nv_graph_steady_state_1doorbell_replay_ok \
  s4a_virtio_input_click_type_and_gpu_floating_blend_ok s4a_gpu_app_crash_isolation_security_and_zero_leak_ok \
  s4a_live_patch_demo_live_under_50ms_on_gpu_graph_ok s4a_gpu_wm_teardown_zero_leak_and_rt_zero_ipis_ok; do
  need "$LOG" "^\[PASS\] $step " "missing [PASS] $step"
done
need "$LOG" "^makepad-wm: up on a 640x480 screen, composing on the GPU" "the window manager did not compose on the GPU"
need "$LOG" "\[makepad-wm\] virtio-input: events arriving" "the window manager's input pump saw no virtio-input event"
need "$LOG" "^\[demo_gpu\] first frame [0-9]+x[0-9]+ drawn on the GPU and committed$" "demo_gpu never committed a GPU frame"
need "$LOG" "^\[demo_gpu_crash\] probes enomem=2 eperm=[0-9]+ foreign_accepted=0$" "demo_gpu_crash's probes were not all refused"
need "$LOG" "^\[s4a\] patched ok \(patch_us=$PATCH_US, patch_ms=[0-9]+, fill=e05522\)$" "the image's own account of the patch differs from the answer it sent"
need "$LOG" "^MAKEPADOS_SLICE4A_PASS: gpu_wm=ok windows=3 gpu_surface=ok graph_replays=[0-9]+ alpha_blend=ok virtio_input=ok crash_reclaim=0 patch_ms=[0-9]+ rt_no_ipi=ok$" "missing the Slice 4A verdict"
PATCH_MS="$(sed -nE 's/^MAKEPADOS_SLICE4A_PASS: .* patch_ms=([0-9]+) rt_no_ipi=ok$/\1/p' "$LOG" | tail -n 1)"
test "$PATCH_MS" -lt 50 || fail "the verdict's patch_ms is $PATCH_MS, the limit is 50"
REPLAYS="$(sed -nE 's/^MAKEPADOS_SLICE4A_PASS: .* graph_replays=([0-9]+) .*$/\1/p' "$LOG" | tail -n 1)"
test "$REPLAYS" -ge 3 || fail "the compositor replayed its graph $REPLAYS times"

# The screen as the monitor dumped it: a binary PPM of 640x480 (a 15-byte header), R G B.
test -s "$PPM" || fail "the monitor wrote no screen dump"
HEADER="$(head -c 15 "$PPM" | od -An -tx1 | tr -d ' \n')"
test "$HEADER" = "50360a363430203438300a3235350a" || fail "the screen dump is not a 640x480 binary PPM (header $HEADER)"
pixel() { od -An -tx1 -j $((15 + ($2 * 640 + $1) * 3)) -N 3 "$PPM" | tr -s ' ' | sed 's/^ //; s/ $//'; }
expect() { # x y "rr gg bb" what
  local got
  got="$(pixel "$1" "$2")"
  test "$got" = "$3" || fail "the screen's pixel ($1, $2) is ($got), not the $4 ($3)"
  echo "pixel ($1, $2) = ($got): $4"
}
expect 80 120 "e0 55 22" "patched demo_live"
expect 366 200 "33 99 ff" "focused border of the floating demo_gpu"
expect 384 160 "c3 2f 3e" "demo_gpu's crimson marker at 216/255 over demo_input"
expect 630 20 "10 14 18" "top bar"

echo "s4a live patch: $PATCH_US us; graph replays: $REPLAYS"
grep -E '^MAKEPADOS_SLICE4A_PASS: ' "$LOG" | tail -n 1
echo "MAKEPADOS_SLICE4A_KVM_GATE_PASS"
