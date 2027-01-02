#!/usr/bin/env bash
# Slice 3F: GPU compute batching and the GPU as a domain resource, inside a four-core MakepadOS
# guest against the Mock-Blackwell GPU of `makepad-kvm --mock-nv`. MKPSASS1 kernel containers
# in the store; an ML pipeline (rms_norm -> silu_mul -> vec_add) as one command buffer behind
# one doorbell, and as a VRAM graph replayed one doorbell each; a framebuffer shader shown on
# the screen through a 2D copy-engine blit; two Relax domains on the GPU through the image's
# `mkp_gpu_*` functions (one draws a banner, one is refused, crashes and is reclaimed); and
# boot/graph/shutdown cycles that leave the free memory where it was.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
for tool in nm objdump od; do command -v "$tool" >/dev/null || fail "missing $tool"; done
SRC="$(mktemp -d /tmp/makepados_slice3f.XXXXXXXX)"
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

# The driver's own suite first: it runs on any host.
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

# gpu_app: vec_add through the image's GPU functions, then a 128 x 64 emerald banner on the
# screen at (256, 208). Any failure panics, which the gate sees as a crash, not a return.
cat > "$SRC/gpu_app.rs" <<'RS'
//! gpu_app: a domain on the GPU through the image's `mkp_gpu_*` functions.

#[repr(C)]
pub struct GpuDeviceInfoAbi {
    pub vram_bytes: u64,
    pub sm_count: u32,
    pub cc_major: u32,
    pub cc_minor: u32,
    pub compute_class: u32,
    pub copy_class: u32,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_format: u32,
}

extern "C" {
    fn mkp_gpu_info(out: *mut GpuDeviceInfoAbi) -> i32;
    fn mkp_gpu_alloc(bytes: u64, align: u64, out_handle: *mut u32, out_gpu_va: *mut u64) -> i32;
    fn mkp_gpu_free(handle: u32) -> i32;
    fn mkp_gpu_upload(handle: u32, offset: u64, src: *const u8, len: usize) -> i32;
    fn mkp_gpu_download(handle: u32, offset: u64, dst: *mut u8, len: usize) -> i32;
    fn mkp_gpu_load_kernel(bin: *const u8, bin_len: usize, out_pipe: *mut u32) -> i32;
    fn mkp_gpu_unload_kernel(pipe: u32) -> i32;
    fn mkp_gpu_dispatch(pipe: u32, gx: u32, gy: u32, gz: u32, params: *const u8, params_len: usize, out_fence: *mut u64) -> i32;
    fn mkp_gpu_wait_fence(fence: u64, timeout_ms: u32) -> i32;
    fn mkp_gpu_present_vram_to_fb(handle: u32, src_pitch: u32, dst_x: u32, dst_y: u32, width: u32, height: u32) -> i32;
    fn mkp_gpu_domain_bytes() -> u64;
}

const N: u32 = 1024;
const BANNER_X: u32 = 256;
const BANNER_Y: u32 = 208;
const BANNER_W: u32 = 128;
const BANNER_H: u32 = 64;

fn alloc(bytes: u64) -> (u32, u64) {
    let mut handle = 0u32;
    let mut va = 0u64;
    let r = unsafe { mkp_gpu_alloc(bytes, 256, &mut handle, &mut va) };
    assert!(r == 0, "mkp_gpu_alloc of {} bytes: {}", bytes, r);
    (handle, va)
}

fn upload(handle: u32, bytes: &[u8]) {
    let r = unsafe { mkp_gpu_upload(handle, 0, bytes.as_ptr(), bytes.len()) };
    assert!(r == 0, "mkp_gpu_upload: {}", r);
}

fn f32_bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

pub fn main() {
    let mut info = GpuDeviceInfoAbi { vram_bytes: 0, sm_count: 0, cc_major: 0, cc_minor: 0, compute_class: 0, copy_class: 0, fb_width: 0, fb_height: 0, fb_format: 0 };
    let r = unsafe { mkp_gpu_info(&mut info) };
    assert!(r == 0, "mkp_gpu_info: {}", r);
    assert!(info.cc_major == 12 && info.sm_count > 0, "a GPU of cc {}.{} with {} SMs", info.cc_major, info.cc_minor, info.sm_count);
    assert!(info.fb_width >= BANNER_X + BANNER_W && info.fb_height >= BANNER_Y + BANNER_H, "a screen of {}x{}", info.fb_width, info.fb_height);

    let bin = std::fs::read("/apps/gpu_app/vec_add.mkpsass").expect("/apps/gpu_app/vec_add.mkpsass");
    let mut pipe = 0u32;
    let r = unsafe { mkp_gpu_load_kernel(bin.as_ptr(), bin.len(), &mut pipe) };
    assert!(r == 0, "mkp_gpu_load_kernel: {}", r);

    let a: Vec<f32> = (0..N).map(|i| i as f32 * 0.5 + 0.25).collect();
    let b: Vec<f32> = (0..N).map(|i| 1000.0 - i as f32).collect();
    let bytes = (N * 4) as u64;
    let (ha, va_a) = alloc(bytes);
    let (hb, va_b) = alloc(bytes);
    let (hc, va_c) = alloc(bytes);
    upload(ha, &f32_bytes(&a));
    upload(hb, &f32_bytes(&b));
    // vec_add's parameter slots, in its container's order: c, a, b, n.
    let params: [u64; 4] = [va_c, va_a, va_b, N as u64];
    let mut fence = 0u64;
    let r = unsafe { mkp_gpu_dispatch(pipe, (N + 255) / 256, 1, 1, params.as_ptr() as *const u8, 32, &mut fence) };
    assert!(r == 0, "mkp_gpu_dispatch: {}", r);
    let r = unsafe { mkp_gpu_wait_fence(fence, 2000) };
    assert!(r == 0, "mkp_gpu_wait_fence: {}", r);
    let mut out = vec![0u8; bytes as usize];
    let r = unsafe { mkp_gpu_download(hc, 0, out.as_mut_ptr(), out.len()) };
    assert!(r == 0, "mkp_gpu_download: {}", r);
    for i in 0..N as usize {
        let got = u32::from_le_bytes([out[4 * i], out[4 * i + 1], out[4 * i + 2], out[4 * i + 3]]);
        let want = (a[i] + b[i]).to_bits();
        assert!(got == want, "c[{}] = {:#x}, a + b = {:#x}", i, got, want);
    }

    // The banner: emerald (20 c8 60) in the screen's own pixel order.
    let px: u32 = if info.fb_format == 1 { 0x20 | (0xC8 << 8) | (0x60 << 16) } else { 0x60 | (0xC8 << 8) | (0x20 << 16) };
    let pitch = BANNER_W * 4;
    let (hbn, _) = alloc((pitch * BANNER_H) as u64);
    let mut pixels = Vec::with_capacity((pitch * BANNER_H) as usize);
    for _ in 0..BANNER_W * BANNER_H {
        pixels.extend_from_slice(&px.to_le_bytes());
    }
    upload(hbn, &pixels);
    let r = unsafe { mkp_gpu_present_vram_to_fb(hbn, pitch, BANNER_X, BANNER_Y, BANNER_W, BANNER_H) };
    assert!(r == 0, "mkp_gpu_present_vram_to_fb: {}", r);

    for h in [ha, hb, hc, hbn] {
        let r = unsafe { mkp_gpu_free(h) };
        assert!(r == 0, "mkp_gpu_free({}): {}", h, r);
    }
    let r = unsafe { mkp_gpu_unload_kernel(pipe) };
    assert!(r == 0, "mkp_gpu_unload_kernel: {}", r);
    let left = unsafe { mkp_gpu_domain_bytes() };
    assert!(left == 0, "{} bytes of VRAM still held", left);
    println!("[s3f] gpu_app: vec_add {} bit-exact, banner {}x{} at ({}, {})", N, BANNER_W, BANNER_H, BANNER_X, BANNER_Y);
}
RS

# gpu_crash: takes two buffers and a kernel, is refused an allocation past its 2 MiB quota and
# every other domain's buffer, then runs its stack into the guard page. The image reclaims it.
cat > "$SRC/gpu_crash.rs" <<'RS'
//! gpu_crash: a domain that reaches for what is not its own on the GPU, then crashes.

extern "C" {
    fn mkp_gpu_alloc(bytes: u64, align: u64, out_handle: *mut u32, out_gpu_va: *mut u64) -> i32;
    fn mkp_gpu_free(handle: u32) -> i32;
    fn mkp_gpu_load_kernel(bin: *const u8, bin_len: usize, out_pipe: *mut u32) -> i32;
}

const EPERM: i32 = -1;
const ENOMEM: i32 = -12;

/// A recursion that never ends, on whatever stack its thread has: it runs into the guard page.
pub fn recurse_native(n: u64) -> u64 {
    if n == 0 { 0 } else { 1u64.wrapping_add(recurse_native(n.wrapping_add(1))) }
}

fn alloc(bytes: u64) -> i32 {
    let mut handle = 0u32;
    let mut va = 0u64;
    let r = unsafe { mkp_gpu_alloc(bytes, 256, &mut handle, &mut va) };
    if r == 0 { handle as i32 } else { r }
}

pub fn main() {
    let h1 = alloc(1 << 20);
    let h2 = alloc(512 << 10);
    assert!(h1 > 0 && h2 > 0, "the first 1.5 MiB was refused: {} {}", h1, h2);
    let bin = std::fs::read("/apps/gpu_crash/vec_add.mkpsass").expect("/apps/gpu_crash/vec_add.mkpsass");
    let mut pipe = 0u32;
    let r = unsafe { mkp_gpu_load_kernel(bin.as_ptr(), bin.len(), &mut pipe) };
    assert!(r == 0, "mkp_gpu_load_kernel: {}", r);
    let over = alloc(1 << 20);
    assert!(over == ENOMEM, "an allocation past the quota gave {}, not -ENOMEM", over);
    let mut refused = 0;
    for h in 1..=64u32 {
        if h as i32 == h1 || h as i32 == h2 || h == pipe {
            continue;
        }
        let r = unsafe { mkp_gpu_free(h) };
        assert!(r != 0, "handle {} of another domain was freed", h);
        if r == EPERM {
            refused += 1;
        }
    }
    assert!(refused >= 1, "no other domain's buffer was refused");
    println!("[s3f] gpu_crash: over quota -ENOMEM, {} foreign handles -EPERM; crashing", refused);
    recurse_native(1);
}
RS

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
printf 'verify\n' > "$SRC/verify"
"$VMM" disk put "$DISK" /s3f/verify "$SRC/verify"
"$VMM" disk put "$DISK" /apps/gpu_app/src/main.rs "$SRC/gpu_app.rs"
"$VMM" disk put "$DISK" /apps/gpu_crash/src/main.rs "$SRC/gpu_crash.rs"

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
            s3f_gsp_abi_profile_and_mkpsass_store_ok s3f_cmd_encoder_ml_pipeline_and_inline_sem_ok \
            s3f_nv_graph_single_doorbell_replay_ok s3f_gpu_compute_fb_shader_2d_blit_gop_ok \
            s3f_jit_domain_gpu_bridge_and_crash_reclaim_ok s3f_teardown_zero_leak_and_rt_zero_ipis_ok; do
  require "^\[PASS\] $name "
done
require '^\[nv\] firmware inspect: '
require '^MAKEPADOS_SLICE3F_PASS: gsp_abi=ok mkpsass=ok cmd_graph=ok ml_pipeline=ok gpu_fb=640x480 domain_cap=ok crash_reclaim=0leak dma_leak=0 rt_no_ipi=ok$'
test "$code" -eq 0 || fail "the monitor exited with $code"

# The screen: a binary 640x480 PPM (a 15-byte header). The guest's framebuffer is BGRX, so its
# 0x00RRGGBB words are [B, G, R, 0] in memory; the dump turns them into R G B.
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
expect 16 16 "e0 30 40" "crimson top-left marker"
expect 624 16 "20 c8 60" "emerald top-right marker"
expect 16 464 "30 70 f0" "azure bottom-left marker"
expect 624 464 "f0 c0 20" "gold bottom-right marker"
# The gradient at (128, 128), seed 0x5a: r = 128 ^ 0x5a, g = 128, b = (128 + 128) >> 2.
expect 128 128 "da 80 40" "gradient"
expect 320 240 "20 c8 60" "gpu_app's emerald banner"
grep -E '^MAKEPADOS_SLICE3F_PASS: ' "$LOG" | tail -n 1
echo "MAKEPADOS_SLICE3F_KVM_GATE_PASS"
