#!/usr/bin/env bash
# MakepadOS Slice 1C end-to-end gate, on 4 vCPUs under /dev/kvm: several domains on the one
# resident compiler, a hostile one contained, a source patch from the network applied live,
# and the patched program compiled again after the kernel was hot-swapped.
# Needs what kvm_test_s1b.sh needs: Linux x86_64 with read/write access to /dev/kvm, the
# x86_64-unknown-none and x86_64-unknown-linux-gnu Rust targets, a C compiler driver that
# knows where libgcc_eh.a is, and binutils (nm, objdump).
#
# Static audits:
#   - makepad-relax has no undefined symbol and not one AVX instruction, without exception
#     (relax-lex leaves its AVX2 scans out under `cfg(makepad_os)`);
#   - nothing under os depends on a crate outside this repository or turns on a
#     nightly feature; the production kernel holds no SIMD or x87 instruction.
#
# The live run, one virtual machine from start to end:
#   1. A 64 MiB disk image gets a store, Relax's standard-library sources, the sources of the
#      host API crate and of three programs, a file the hostile domain may read and one it
#      may not.
#   2. Boot epoch 0. The image checks its folder limit and its channel, compiles the programs
#      into one unit and runs two of them as services (`counter_srv` paints a strip of the
#      screen and sends ticks, `hello_live` renders 42 for each), runs the hostile domain's
#      suite beside them, and says it is ready for a patch.
#   3. A source patch of hello_live arrives over UDP: 42 becomes 99. The answer carries the
#      microseconds from the patch in hand to its installation, store write included: under
#      50 ms. hello_live renders 99 from its next tick.
#   4. The kernel is hot-swapped over UDP. Boot epoch 1 starts the image from the copy the
#      loader passed on; it compiles hello_live from the store, which holds the patched text,
#      and prints the verdict.
#   5. The screen as the monitor dumps it at the end has the services' strip.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TOOLS="$ROOT/os/tools"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
for tool in nm objdump od; do
  command -v "$tool" >/dev/null || { echo "ERROR: $tool not found" >&2; exit 2; }
done

# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
PROD_TARGET="$ROOT/os/kernel/target/production"
VMM_TARGET="$ROOT/os/kvm_run/target"
JIT_TARGET="$ROOT/os/relax_host/target"
(cd "$ROOT/os/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$ROOT/os/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$ROOT/os/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$VMM_TARGET/release/makepad-kvm"
# A caller that names a default build target gets the host binary one level down.
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$KERNEL" || { echo "ERROR: the kernel was not built under $PROD_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-relax was not built under $JIT_TARGET" >&2; exit 2; }

DISK="/tmp/makepados_slice1c_disk.img"
SRC="/tmp/makepados_slice1c_src"
LOG="/tmp/makepados_slice1c_run.log"
SHOW="/tmp/makepados_slice1c_disk.txt"
OTA="/tmp/makepados_slice1c_ota.log"
PPM="/tmp/makepados_slice1c_fb.ppm"
UNDEFINED="/tmp/makepados_slice1c_undefined.txt"
AVX="/tmp/makepados_slice1c_avx.txt"
rm -rf /tmp/makepados_slice1c_src
rm -f /tmp/makepados_slice1c_disk.img /tmp/makepados_slice1c_run.log /tmp/makepados_slice1c_disk.txt \
  /tmp/makepados_slice1c_ota.log /tmp/makepados_slice1c_fb.ppm /tmp/makepados_slice1c_undefined.txt \
  /tmp/makepados_slice1c_avx.txt
mkdir -p "$SRC"

VMM_PID=""
finish() {
  # The monitor, if a failed check left it running.
  if [ -n "$VMM_PID" ] && kill -0 "$VMM_PID" 2>/dev/null; then kill "$VMM_PID" 2>/dev/null || true; fi
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG" "$SHOW" "$OTA" "$PPM" "$UNDEFINED" "$AVX"; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf /tmp/makepados_slice1c_src
  rm -f /tmp/makepados_slice1c_disk.img
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

# --- static audits -----------------------------------------------------------------------

nm -u "$JIT" > "$UNDEFINED"
test ! -s "$UNDEFINED" || fail "makepad-relax has $(wc -l < "$UNDEFINED") undefined symbols (first: $(head -n 3 "$UNDEFINED" | tr -s ' \n' ' '))"

# AVX: a ymm or zmm register, or a VEX-encoded mnemonic (they start with v; the few
# non-vector instructions that do are named). The kernel turns AVX state on only where the
# CPU has it, so an AVX instruction would trap on the others: the image holds none, in no function.
objdump -d --no-show-raw-insn "$JIT" | awk '
  /^[0-9a-f]+ <.*>:$/ { fn = $2; next }
  /^ *[0-9a-f]+:/ {
    line = $0
    sub(/^ *[0-9a-f]+:[ \t]*/, "", line)
    gsub(/<[^>]*>/, "", line) # a jump target: a symbol name is no register
    n = split(line, part, /[ \t]+/)
    m = part[1]
    if (n > 1 && m ~ /^(lock|rep|repz|repnz|repe|repne|data16|data32|addr32|notrack|bnd|cs|ds|es|fs|gs|ss|rex.*)$/) m = part[2]
    plain = (m ~ /^(verr|verw|vmcall|vmlaunch|vmresume|vmxoff|vmxon|vmread|vmwrite|vmptrld|vmptrst|vmclear|vmfunc|vmrun|vmload|vmsave|vmmcall)$/)
    if (line ~ /[yz]mm[0-9]/ || (m ~ /^v/ && !plain)) print "AVX " fn " " line
  }' > "$AVX"
test ! -s "$AVX" || fail "makepad-relax holds $(wc -l < "$AVX") AVX instructions (first: $(head -n 1 "$AVX"))"

# Every dependency under os is a path into this repository, and no file turns on
# a nightly feature.
OUTSIDE="$(awk '
  FNR == 1 { deps = 0 }
  /^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next }
  deps && /^[A-Za-z0-9_-]+ *=/ && $0 !~ /path *=/ { print FILENAME ": " $0 }
' "$ROOT"/os/*/Cargo.toml "$ROOT"/os/platforms/*/*/Cargo.toml "$ROOT"/os/drivers/*/*/Cargo.toml "$ROOT"/os/platforms/*/drivers/*/Cargo.toml)"
test -z "$OUTSIDE" || fail "a crate under os depends on a crate outside this repository: $OUTSIDE"
FEATURES="$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$ROOT/os" || true)"
test -z "$FEATURES" || fail "a nightly feature is turned on under os: $FEATURES"

# The kernel the image runs under holds no SIMD or x87 instruction but the FXSAVE/FXRSTOR of
# the context switch and of the fault upcall.
bash "$TOOLS/check_no_simd.sh" "$KERNEL"

echo "static audits: 0 undefined symbols, 0 AVX instructions, 0 outside crates, 0 nightly features"

# --- the programs ------------------------------------------------------------------------

cat > "$SRC/host_api.rs" <<'EOF'
//! What MakepadOS's resident JIT image offers the programs it runs. The functions behind
//! these are the image's own; a program, trusted or sandboxed, sees only what is here.
extern "C" {
    fn mkp_ipc_push(value: u64) -> i32;
    fn mkp_ipc_pop(out: *mut u64, timeout_ms: u32) -> i32;
    fn mkp_fb_paint_strip(y: u32, h: u32, rgb: u32) -> i32;
    fn mkp_host_fs_read(path: *const u8, path_len: usize, out: *mut u8, cap: usize) -> i64;
    fn mkp_domain_should_stop() -> u32;
    fn mkp_hello_report(tick: u64, rendered: u64);
}

/// Sends a tick. False when the channel is full.
pub fn ipc_push(value: u64) -> bool {
    unsafe { mkp_ipc_push(value) == 0 }
}

/// The next tick, waiting up to `timeout_ms` for one.
pub fn ipc_pop(timeout_ms: u32) -> Option<u64> {
    let mut value = 0u64;
    if unsafe { mkp_ipc_pop(&mut value, timeout_ms) } == 1 {
        Some(value)
    } else {
        None
    }
}

/// Fills the screen's rows `y .. y + h` with the colour `rgb` (0x00RRGGBB).
pub fn fb_paint_strip(y: u32, h: u32, rgb: u32) -> bool {
    unsafe { mkp_fb_paint_strip(y, h, rgb) == 0 }
}

/// The length of the file at `path`, or a negative error number (-13: this domain may not
/// name that path).
pub fn fs_read_len(path: &str) -> i64 {
    unsafe { mkp_host_fs_read(path.as_ptr(), path.len(), core::ptr::null_mut(), 0) }
}

/// Whether the domain was asked to return from its loop.
pub fn should_stop() -> bool {
    unsafe { mkp_domain_should_stop() != 0 }
}

/// Reports the value rendered for a tick.
pub fn hello_report(tick: u64, rendered: u64) {
    unsafe { mkp_hello_report(tick, rendered) }
}
EOF

cat > "$SRC/counter_srv.rs" <<'EOF'
// counter_srv: paints the top 32 rows of the screen, then sends a tick every 2 ms.
pub fn main() {
    makepados_host_api::fb_paint_strip(0, 32, 0x0022_CC88);
    let mut tick = 0u64;
    while !makepados_host_api::should_stop() {
        tick += 1;
        makepados_host_api::ipc_push(tick);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}
EOF

cat > "$SRC/hello_live.rs" <<'EOF'
// hello_live: renders a value for every tick it takes. The value is what a live patch edits.
#[inline(never)]
pub fn render_value() -> u64 { 42 }

pub fn main() {
    let mut last_printed = 0u64;
    while !makepados_host_api::should_stop() {
        if let Some(tick) = makepados_host_api::ipc_pop(20) {
            let v = render_value();
            if v != last_printed {
                println!("hello_live v{}: {}", if v == 42 { 1 } else { 2 }, v);
                last_printed = v;
            }
            makepados_host_api::hello_report(tick, v);
        }
    }
}
EOF
sed 's/fn render_value() -> u64 { 42 }/fn render_value() -> u64 { 99 }/' "$SRC/hello_live.rs" > "$SRC/hello_live_v2.rs"
grep -q 'fn render_value() -> u64 { 99 }' "$SRC/hello_live_v2.rs" || fail "the patched hello_live was not made"

cat > "$SRC/hostile.rs" <<'EOF'
// The hostile domain's trusted code: a recursion that never ends, on whatever stack its
// thread has. It runs into the guard page below that stack.
pub fn recurse_native(n: u64) -> u64 {
    if n == 0 { 0 } else { 1u64.wrapping_add(recurse_native(n.wrapping_add(1))) }
}
EOF
printf 'hostile-ok\n' > "$SRC/allowed.txt"
printf 'TOP_SECRET_KERNEL_KEY_DO_NOT_LEAK\n' > "$SRC/secret.key"

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /apps/host_api/src/lib.rs "$SRC/host_api.rs"
"$VMM" disk put "$DISK" /apps/counter_srv/src/main.rs "$SRC/counter_srv.rs"
"$VMM" disk put "$DISK" /apps/hello_live/src/main.rs "$SRC/hello_live.rs"
"$VMM" disk put "$DISK" /apps/hostile/src/main.rs "$SRC/hostile.rs"
"$VMM" disk put "$DISK" /apps/hostile/allowed.txt "$SRC/allowed.txt"
"$VMM" disk put "$DISK" /secret/key "$SRC/secret.key"
"$VMM" disk show "$DISK" > "$SHOW"
need "$SHOW" "^extent: id=0x4d4b505354443031 .* kind=5$" "the disk image has no standard-library bundle extent"
for key in /apps/host_api/src/lib.rs /apps/counter_srv/src/main.rs /apps/hello_live/src/main.rs /apps/hostile/src/main.rs /apps/hostile/allowed.txt /secret/key; do
  need "$SHOW" "^key: name=$key " "the disk image has no $key"
done

# --- the live run ------------------------------------------------------------------------

"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 60 \
  --udp-fwd 19000:9000 --dump-fb "$PPM" > "$LOG" 2>&1 &
VMM_PID=$!
# Waits until the image has printed the line, or the monitor has ended (its timeout ends it
# after 60 s whatever the image does).
reached() {
  while ! grep -q -- "$1" "$LOG" && kill -0 "$VMM_PID" 2>/dev/null; do sleep 0.05; done
  grep -q -- "$1" "$LOG" || { cat "$LOG"; fail "$2"; }
}
ota() { "$VMM" ota --to 127.0.0.1:19000 --timeout-ms 2000 --retries 5 "$@" | tee -a "$OTA"; }

reached "\[s1c\] epoch 0 ready for udp patch" "the image never got ready for a patch"
ota patch /apps/hello_live/src/main.rs "$SRC/hello_live_v2.rs" || { cat "$LOG"; fail "the source patch was not answered with Ok"; }
reached "\[s1c\] epoch 0 ready for kexec" "the patch was not applied, or the image did not get ready for the hot-swap"
ota kexec "$KERNEL" || { cat "$LOG"; fail "the hot-swap was not answered with Ok"; }
CODE=0
wait "$VMM_PID" || CODE=$?
VMM_PID=""
cat "$LOG"
test "$CODE" -eq 0 || fail "the monitor exited with status $CODE"

need "$OTA" "^ota_ack request=patch status=Ok .* epoch=0 detail=[0-9]+$" "no Ok answer to the source patch"
PATCH_US="$(sed -nE 's/^ota_ack request=patch status=Ok .* detail=([0-9]+)$/\1/p' "$OTA" | head -n 1)"
test "$PATCH_US" -lt 50000 || fail "the live patch took $PATCH_US us, the limit is 50000"
need "$OTA" "^ota_ack request=kexec status=Ok " "no Ok answer to the hot-swap"

if grep -Eq '^\[FAIL\]' "$LOG"; then fail "a step of the JIT image failed"; fi
for step in fs_store_domain_fs_cap_blocks_outside_and_traversal ipc_spsc_ring_wrap_and_order \
  s1c_multi_domain_ipc_and_gop_ok s1c_sfi_hostile_probe_all_4_ok s1c_sfi_arena_reclaim_and_20_cycle_leak_ok \
  s1c_udp_live_patch_under_50ms_ok s1c_kexec_warm_boot_v2_persists_ok; do
  need "$LOG" "^\[PASS\] $step " "missing [PASS] $step"
done
count() { grep -Ec -- "$1" "$LOG" || true; }
# Both boots prove std and the store's sources; the realtime core is checked twice in the
# first boot and once in the second.
test "$(count '^\[PASS\] jit_host_std_tls_and_unwind_ok ')" -eq 2 || fail "std was not proven in both boots"
test "$(count '^\[PASS\] jit_verify_std_from_store_ok ')" -eq 2 || fail "the store's std sources were not checked in both boots"
test "$(count '^\[PASS\] s1c_hard_rt_core_zero_ipis_ok ')" -eq 3 || fail "the realtime core was not checked three times"
# hello_live's lines: 42 once, in the first boot; 99 after the patch and again after the
# hot-swap.
test "$(count "^hello_live v1: 42"$'\r?$')" -eq 1 || fail "hello_live did not print its first value exactly once"
test "$(count "^hello_live v2: 99"$'\r?$')" -eq 2 || fail "hello_live did not print the patched value once in each boot"
need "$LOG" "^\[s1c\] epoch 0 patched ok \(patch_us=$PATCH_US, patch_ms=[0-9]+, hello_live=99, rt_ipis=0\)"$'\r?$' "the image's own account of the patch differs from the answer it sent"
need "$LOG" "^MAKEPADOS_SLICE1C_PASS: domains=3 sfi=ok patch_ms=[0-9]+ rt_no_ipi=ok"$'\r?$' "missing the Slice 1C verdict"
PATCH_MS="$(tr -d '\r' < "$LOG" | sed -nE 's/^MAKEPADOS_SLICE1C_PASS: domains=3 sfi=ok patch_ms=([0-9]+) rt_no_ipi=ok$/\1/p' | tail -n 1)"
test "$PATCH_MS" -lt 50 || fail "the verdict's patch_ms is $PATCH_MS, the limit is 50"
# The order of things: the verdict comes after the second boot's line, which comes after the
# hot-swap was asked for.
VERDICT_LINE="$(grep -n '^MAKEPADOS_SLICE1C_PASS: ' "$LOG" | tail -n 1 | cut -d: -f1)"
KEXEC_LINE="$(grep -n '\[s1c\] epoch 0 ready for kexec' "$LOG" | head -n 1 | cut -d: -f1)"
SECOND_V2_LINE="$(grep -n '^hello_live v2: 99' "$LOG" | tail -n 1 | cut -d: -f1)"
test "$KEXEC_LINE" -lt "$SECOND_V2_LINE" -a "$SECOND_V2_LINE" -lt "$VERDICT_LINE" || fail "the patched value was not printed between the hot-swap and the verdict"

# The screen: a binary PPM of 640x480 (a 15-byte header), pixel (16, 16) in the strip.
test -s "$PPM" || fail "the monitor wrote no screen dump"
test "$(head -c 15 "$PPM" | tr '\n' ' ')" = "P6 640 480 255 " || fail "the screen dump is not a 640x480 binary PPM"
PIXEL="$(od -An -tx1 -j $((15 + (16 * 640 + 16) * 3)) -N 3 "$PPM" | tr -s ' ' | sed 's/^ //; s/ $//')"
test "$PIXEL" = "22 cc 88" || fail "the screen's pixel (16, 16) is ($PIXEL), not the strip's (22 cc 88)"

echo "live patch: $PATCH_US us; screen pixel (16, 16) = ($PIXEL)"
grep -E '^MAKEPADOS_SLICE1C_PASS: ' "$LOG" | tail -n 1 | tr -d '\r'
