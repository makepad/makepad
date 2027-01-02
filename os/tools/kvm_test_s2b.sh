#!/usr/bin/env bash
# MakepadOS Slice 2B end-to-end gate, on 4 vCPUs under /dev/kvm: the window manager as a
# domain of the resident compiler, two apps tiled on the screen, input from the virtio-input
# device, a crashing app contained with its memory given back, an app patched live on screen.
# Needs what kvm_test_s1c.sh needs, and python3 on the host.
#
# Static audits: as kvm_test_s2a.sh (makepad-relax: 0 undefined symbols and 0 AVX instructions;
# 0 crates from outside this repository and 0 nightly features under os; 0 SIMD or
# x87 in the kernel), makepad-os-wm depends on nothing at all, its sources and the apps hold
# no `unsafe`.
#
# The live run, one virtual machine from start to end:
#   1. The disk gets the store, Relax's std, the host API crate (wm/domain/host_api.rs with the
#      window manager's surface.rs, input.rs and font8x16.rs beside it), the window manager as
#      /apps/makepad_wm (domain/main.rs beside the crate's four sources) and the apps
#      /apps/demo_live, /apps/demo_input and /apps/demo_crash.
#   2. s2b_wm_multi_window_gop_ok: makepad_wm, demo_live (left tile) and demo_input (right tile)
#      run in one unit; the top bar and both tiles are on the screen.
#   3. s2b_virtio_input_click_and_type_ok: the host sends virtio-input events over
#      --input-udp 19001 (pointer to screen (482, 260), a left click, Shift+H, Shift+I,
#      Shift+1); demo_input logs `focused=true click=(160,216) text="HI!"`.
#   4. s2b_app_crash_wm_survives_ok: demo_crash opens a third window, is tiled, crashes on its
#      stack's guard page; makepad_wm tiles the two left; the free frames end where they began.
#   5. s2b_live_patch_demo_live_under_50ms_ok: a source patch of demo_live's fill_color
#      (emerald to orange) arrives over UDP and is installed in under 50 ms; the screen dump
#      has orange at (80, 120) in the left tile and demo_input's focused border at (320, 300).
#   6. s2b_hard_rt_core_zero_ipis_ok, and the verdict line.
#
# With DEVHUB_KEEP set, the logs and the screen dump are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TOOLS="$ROOT/os/tools"
WM="$ROOT/os/wm"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
for tool in nm objdump od python3; do
  command -v "$tool" >/dev/null || { echo "ERROR: $tool not found" >&2; exit 2; }
done

PROD_TARGET="$ROOT/os/kernel/target/production"
VMM_TARGET="$ROOT/os/kvm_run/target"
JIT_TARGET="$ROOT/os/relax_host/target"
(cd "$ROOT/os/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$ROOT/os/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$ROOT/os/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$KERNEL" || { echo "ERROR: the kernel was not built under $PROD_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-relax was not built under $JIT_TARGET" >&2; exit 2; }

SRC="/tmp/makepados_slice2b_src"
DISK="/tmp/makepados_slice2b_disk.img"
LOG="/tmp/makepados_slice2b_run.log"
SHOW="/tmp/makepados_slice2b_disk.txt"
OTA="/tmp/makepados_slice2b_ota.log"
PPM="/tmp/makepados_slice2b_fb.ppm"
UNDEFINED="/tmp/makepados_slice2b_undefined.txt"
AVX="/tmp/makepados_slice2b_avx.txt"
rm -rf /tmp/makepados_slice2b_src
rm -f /tmp/makepados_slice2b_disk.img /tmp/makepados_slice2b_run.log /tmp/makepados_slice2b_disk.txt \
  /tmp/makepados_slice2b_ota.log /tmp/makepados_slice2b_fb.ppm /tmp/makepados_slice2b_undefined.txt \
  /tmp/makepados_slice2b_avx.txt
mkdir -p "$SRC"

VMM_PID=""
finish() {
  if [ -n "$VMM_PID" ] && kill -0 "$VMM_PID" 2>/dev/null; then kill "$VMM_PID" 2>/dev/null || true; fi
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG" "$SHOW" "$OTA" "$PPM" "$UNDEFINED" "$AVX"; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf /tmp/makepados_slice2b_src
  rm -f /tmp/makepados_slice2b_disk.img
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

# --- static audits -----------------------------------------------------------------------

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
UNSAFE="$(grep -nw unsafe "$WM"/src/*.rs "$WM/domain/main.rs" "$WM/domain/demo_live.rs" "$WM/domain/demo_input.rs" "$WM/domain/demo_crash.rs" || true)"
test -z "$UNSAFE" || fail "the window manager or an app holds unsafe code: $UNSAFE"
FEATURES="$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$ROOT/os" || true)"
test -z "$FEATURES" || fail "a nightly feature is turned on under os: $FEATURES"
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits: 0 undefined symbols, 0 AVX instructions, 0 outside crates, 0 wm dependencies, 0 unsafe in the wm and the apps, 0 nightly features"

# --- the programs and the host's side ----------------------------------------------------

# The live patch: fill_color's text, nothing else.
sed 's/pub fn fill_color() -> u32 { 0x0022_CC88 }/pub fn fill_color() -> u32 { 0x00E0_5522 }/' "$WM/domain/demo_live.rs" > "$SRC/demo_live_v2.rs"
test "$(diff "$WM/domain/demo_live.rs" "$SRC/demo_live_v2.rs" | grep -c '^>')" -eq 1 || fail "the patched demo_live differs in other than one line"
grep -q 'fn fill_color() -> u32 { 0x00E0_5522 }' "$SRC/demo_live_v2.rs" || fail "the patched demo_live was not made"

cat > "$SRC/input.py" << 'EOF'
# The host's input for the Slice 2B gate: virtio-input events (u16 type, u16 code, i32 value,
# little-endian) in one datagram to makepad-kvm's --input-udp port.
import socket, struct, sys
EV_SYN, EV_KEY, EV_ABS = 0, 1, 3
ABS_X, ABS_Y, BTN_LEFT = 0, 1, 0x110
KEY_LEFTSHIFT, KEY_H, KEY_I, KEY_1 = 42, 35, 23, 2
def ev(t, c, v):
    return struct.pack("<HHi", t, c, v)
SYN = ev(EV_SYN, 0, 0)
def key(code, down):
    return ev(EV_KEY, code, 1 if down else 0) + SYN
# Screen (482, 260) on 640x480: content-local (160, 216) of the right tile.
events = ev(EV_ABS, ABS_X, 49357) + ev(EV_ABS, ABS_Y, 35499) + SYN
events += key(BTN_LEFT, True) + key(BTN_LEFT, False)
events += key(KEY_LEFTSHIFT, True)
for code in (KEY_H, KEY_I, KEY_1):
    events += key(code, True) + key(code, False)
events += key(KEY_LEFTSHIFT, False)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.sendto(events, ("127.0.0.1", int(sys.argv[1])))
print(f"host input: {len(events) // 8} virtio-input events sent")
EOF

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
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
for app in demo_live demo_input demo_crash; do
  "$VMM" disk put "$DISK" "/apps/$app/src/main.rs" "$WM/domain/$app.rs"
done
"$VMM" disk show "$DISK" > "$SHOW"
need "$SHOW" "^extent: id=0x4d4b505354443031 .* kind=5$" "the disk image has no standard-library bundle extent"
for key in /apps/host_api/src/lib.rs /apps/host_api/src/surface.rs /apps/host_api/src/input.rs /apps/host_api/src/font8x16.rs \
  /apps/makepad_wm/src/main.rs /apps/makepad_wm/src/font8x16.rs /apps/makepad_wm/src/surface.rs /apps/makepad_wm/src/input.rs \
  /apps/makepad_wm/src/compositor.rs /apps/demo_live/src/main.rs /apps/demo_input/src/main.rs /apps/demo_crash/src/main.rs; do
  need "$SHOW" "^key: name=$key " "the disk image has no $key"
done

# --- the live run ------------------------------------------------------------------------

"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 300 \
  --udp-fwd 19000:9000 --input-udp 19001 --dump-fb "$PPM" > "$LOG" 2>&1 &
VMM_PID=$!
reached() {
  while ! grep -q -- "$1" "$LOG" && kill -0 "$VMM_PID" 2>/dev/null; do sleep 0.05; done
  grep -q -- "$1" "$LOG" || { cat "$LOG"; fail "$2"; }
}
ota() { "$VMM" ota --to 127.0.0.1:19000 --timeout-ms 2000 --retries 5 "$@" | tee -a "$OTA"; }

reached "\[s2b\] ready for input" "the image never got ready for input"
python3 -I "$SRC/input.py" 19001 || { cat "$LOG"; fail "the input events could not be sent"; }
reached '\[demo_input\] focused=true click=(160,216) text="HI!"' "demo_input never reported the click and the keys"
reached "\[s2b\] ready for udp patch" "the image never got ready for the patch"
ota patch /apps/demo_live/src/main.rs "$SRC/demo_live_v2.rs" || { cat "$LOG"; fail "the source patch was not answered with Ok"; }

CODE=0
wait "$VMM_PID" || CODE=$?
VMM_PID=""
cat "$LOG"
test "$CODE" -eq 0 || fail "the monitor exited with status $CODE"

need "$OTA" "^ota_ack request=patch status=Ok .* detail=[0-9]+$" "no Ok answer to the source patch"
PATCH_US="$(sed -nE 's/^ota_ack request=patch status=Ok .* detail=([0-9]+)$/\1/p' "$OTA" | head -n 1)"
test "$PATCH_US" -lt 50000 || fail "the live patch took $PATCH_US us, the limit is 50000"

if grep -Eq '^\[FAIL\]' "$LOG"; then fail "a step of the JIT image failed"; fi
for step in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok ipc_mpsc_multi_producer_order \
  s2b_wm_multi_window_gop_ok s2b_virtio_input_click_and_type_ok s2b_app_crash_wm_survives_ok \
  s2b_live_patch_demo_live_under_50ms_ok; do
  need "$LOG" "^\[PASS\] $step " "missing [PASS] $step"
done
count() { grep -Ec -- "$1" "$LOG" || true; }
test "$(count '^\[PASS\] s2b_hard_rt_core_zero_ipis_ok ')" -eq 3 || fail "the realtime core was not checked three times"
need "$LOG" "\[makepad-wm\] virtio-input: events arriving" "the window manager's input pump saw no virtio-input event"
need "$LOG" "crash_reclaim=0" "the crash cycle's frame delta is not 0"
need "$LOG" "^\[s2b\] patched ok \(patch_us=$PATCH_US, patch_ms=[0-9]+, fill=e05522\)"$'\r?$' "the image's own account of the patch differs from the answer it sent"
need "$LOG" "^MAKEPADOS_SLICE2B_PASS: wm_windows=2 virtio_input=ok crash_reclaim=0 patch_ms=[0-9]+ rt_no_ipi=ok"$'\r?$' "missing the Slice 2B verdict"
PATCH_MS="$(tr -d '\r' < "$LOG" | sed -nE 's/^MAKEPADOS_SLICE2B_PASS: .* patch_ms=([0-9]+) rt_no_ipi=ok$/\1/p' | tail -n 1)"
test "$PATCH_MS" -lt 50 || fail "the verdict's patch_ms is $PATCH_MS, the limit is 50"

# The screen as the monitor dumped it: a binary PPM of 640x480 (a 15-byte header).
test -s "$PPM" || fail "the monitor wrote no screen dump"
test "$(head -c 15 "$PPM" | tr '\n' ' ')" = "P6 640 480 255 " || fail "the screen dump is not a 640x480 binary PPM"
pixel() { od -An -tx1 -j $((15 + ($2 * 640 + $1) * 3)) -N 3 "$PPM" | tr -s ' ' | sed 's/^ //; s/ $//'; }
LIVE="$(pixel 80 120)"
test "$LIVE" = "e0 55 22" || fail "the screen's pixel (80, 120) in demo_live's tile is ($LIVE), not the patched orange (e0 55 22)"
BORDER="$(pixel 320 300)"
test "$BORDER" = "33 99 ff" || fail "the screen's pixel (320, 300) on demo_input's border is ($BORDER), not the focused border (33 99 ff)"
RING="$(pixel 323 300)"
test "$RING" = "ff cc 00" || fail "the screen's pixel (323, 300) on demo_input's focus ring is ($RING), not (ff cc 00)"

echo "s2b_wm_multi_window_gop_ok: ok"
echo "s2b_virtio_input_click_and_type_ok: ok"
echo "s2b_app_crash_wm_survives_ok: ok"
echo "s2b_live_patch_demo_live_under_50ms_ok: ok ($PATCH_US us)"
echo "s2b_hard_rt_core_zero_ipis_ok: ok"
echo "screen: (80, 120) = ($LIVE), (320, 300) = ($BORDER), (323, 300) = ($RING)"
grep -E '^MAKEPADOS_SLICE2B_PASS: ' "$LOG" | tail -n 1 | tr -d '\r'
