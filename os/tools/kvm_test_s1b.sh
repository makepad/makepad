#!/usr/bin/env bash
# MakepadOS Slice 1B end-to-end gate, on 4 vCPUs under /dev/kvm: the resident JIT image.
# Needs Linux x86_64 with read/write access to /dev/kvm, the x86_64-unknown-none and
# x86_64-unknown-linux-gnu Rust targets, a C compiler driver that knows where libgcc_eh.a is,
# and binutils (readelf, nm, objdump).
#
# Static audits of the image (makepad-relax):
#   - a static executable (ET_EXEC, x86-64) whose entry lies in the JIT host window at 1 GiB;
#   - separate read+execute, read-only and read-write PT_LOADs, none writable and executable;
#     a PT_TLS and a PT_GNU_EH_FRAME; no PT_DYNAMIC and no PT_INTERP;
#   - no undefined symbol: every C library name is answered by makepad-os-std-shim;
#   - no AVX instruction (the kernel turns AVX on only where the CPU has it), but in the three
#     relax-lex routines that are picked at run time where the CPU reports AVX2;
#   - nothing under os depends on a crate outside this repository or turns on a
#     nightly feature; the production kernel holds no SIMD or x87 instruction.
#
# The live run: a 64 MiB disk image gets a store, Relax's standard-library sources as one
# bundle extent and one program's source under a key. The production kernel boots with the
# image handed over by the loader; the image proves std on this system (threads, locks,
# unwinding, thread-locals), reads the sources back from the store and checks their digest,
# compiles the program on the device and runs it.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TOOLS="$ROOT/os/tools"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
for tool in readelf nm objdump; do
  command -v "$tool" >/dev/null || { echo "ERROR: $tool not found (binutils)" >&2; exit 2; }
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

DISK="/tmp/makepados_slice1b_disk.img"
APP="/tmp/makepados_slice1b_hello_live.rs"
LOG="/tmp/makepados_slice1b_run.log"
SHOW="/tmp/makepados_slice1b_disk.txt"
HEADERS="/tmp/makepados_slice1b_readelf.txt"
UNDEFINED="/tmp/makepados_slice1b_undefined.txt"
AVX="/tmp/makepados_slice1b_avx.txt"
rm -f /tmp/makepados_slice1b_disk.img /tmp/makepados_slice1b_hello_live.rs /tmp/makepados_slice1b_run.log \
  /tmp/makepados_slice1b_disk.txt /tmp/makepados_slice1b_readelf.txt /tmp/makepados_slice1b_undefined.txt \
  /tmp/makepados_slice1b_avx.txt

finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG" "$SHOW" "$HEADERS" "$UNDEFINED" "$AVX"; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -f /tmp/makepados_slice1b_disk.img /tmp/makepados_slice1b_hello_live.rs
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

# --- static audits -----------------------------------------------------------------------

{ readelf -hW "$JIT"; readelf -lW "$JIT"; } > "$HEADERS"
need "$HEADERS" "^ *Type: +EXEC " "makepad-relax is not a static executable (ET_EXEC)"
need "$HEADERS" "^ *Machine: +Advanced Micro Devices X86-64" "makepad-relax is not an x86-64 image"
ENTRY="$(awk '/Entry point address:/ { print $4 }' "$HEADERS")"
if [ "$((ENTRY))" -lt "$((0x40000000))" ] || [ "$((ENTRY))" -ge "$((0x80000000))" ]; then
  fail "makepad-relax's entry $ENTRY is outside the JIT host window 0x40000000..0x80000000"
fi
# Program header lines: Type Offset VirtAddr PhysAddr FileSiz MemSiz Flg Align, the flags
# being the text between the sixth field and the alignment.
awk '$1 == "LOAD" { flags = $0; sub(/^ *LOAD +(0x[0-9a-f]+ +){5}/, "", flags); sub(/ +0x[0-9a-f]+ *$/, "", flags); gsub(/ /, "", flags); print flags }' "$HEADERS" | sort | uniq -c > "$HEADERS.loads"
cat "$HEADERS.loads" >> "$HEADERS"
grep -Eq '^ *1 RE$' "$HEADERS.loads" || fail "makepad-relax has no single read+execute PT_LOAD"
grep -Eq '^ *1 R$' "$HEADERS.loads" || fail "makepad-relax has no single read-only PT_LOAD"
grep -Eq '^ *1 RW$' "$HEADERS.loads" || fail "makepad-relax has no single read-write PT_LOAD"
if grep -Eq 'RWE' "$HEADERS.loads"; then fail "makepad-relax has a writable and executable PT_LOAD"; fi
rm -f "$HEADERS.loads"
need "$HEADERS" "^ *TLS " "makepad-relax has no PT_TLS"
need "$HEADERS" "^ *GNU_EH_FRAME " "makepad-relax has no PT_GNU_EH_FRAME"
if grep -Eq '^ *(DYNAMIC|INTERP) ' "$HEADERS"; then fail "makepad-relax has a PT_DYNAMIC or PT_INTERP: it is not static"; fi

nm -u "$JIT" > "$UNDEFINED"
test ! -s "$UNDEFINED" || fail "makepad-relax has $(wc -l < "$UNDEFINED") undefined symbols (first: $(head -n 3 "$UNDEFINED" | tr -s ' \n' ' '))"

# AVX: a ymm or zmm register, or a VEX-encoded mnemonic (they start with v; the few
# non-vector instructions that do are named). The kernel turns AVX state on only where
# the CPU has it, so an AVX instruction outside a run-time choice would trap on the others.
# Three routines of relax-lex are compiled for AVX2 whatever the build's target CPU is
# (`#[target_feature]`, chosen at run time by `is_x86_feature_detected!`); they are the one
# exception, counted here. AVX-512 stays off: the image's first step proves on the live
# machine that the detection says so.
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
    if (line ~ /[yz]mm[0-9]/ || (m ~ /^v/ && !plain)) {
      if (fn ~ /9relax_lex(9skip_body3x86(6mask32|7equal32)|5lexer9delim_x864avx2)>:$/) print "DISPATCHED " fn " " line
      else print "FORBIDDEN " fn " " line
    }
  }' > "$AVX"
if grep -q '^FORBIDDEN ' "$AVX"; then
  fail "makepad-relax holds $(grep -c '^FORBIDDEN ' "$AVX") AVX instructions outside the run-time dispatched routines (first: $(grep -m 1 '^FORBIDDEN ' "$AVX"))"
fi
DISPATCHED="$(grep -c '^DISPATCHED ' "$AVX" || true)"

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

echo "static audits: ET_EXEC entry $ENTRY, PT_LOAD R+X / R / R+W, PT_TLS, PT_GNU_EH_FRAME, 0 undefined symbols, 0 AVX instructions ($DISPATCHED more in relax-lex routines that run only where AVX2 is detected), 0 outside crates, 0 nightly features"

# --- the live run ------------------------------------------------------------------------

cat > "$APP" <<'EOF'
// hello_live: the first program compiled on the device. Its answer comes out of a heap
// allocation and an iterator chain, so the standard library is really there.
fn main() {
    let values: Vec<u32> = (1..=6).collect();
    let sum: u32 = values.iter().map(|value| value * 2).sum();
    println!("hello_live v1: {}", sum);
}
EOF

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /apps/hello_live/src/main.rs "$APP"
"$VMM" disk show "$DISK" > "$SHOW"
need "$SHOW" "^extent: id=0x4d4b505354443031 .* kind=5$" "the disk image has no standard-library bundle extent"
need "$SHOW" "^key: name=/apps/hello_live/src/main.rs " "the disk image has no hello_live source"

# pipefail: the monitor's exit status (0 pass, 1 fail, 2 timeout or setup error) is the
# pipeline's.
"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 60 | tee "$LOG"

if grep -Eq '^\[FAIL\]' "$LOG"; then fail "a step of the JIT image failed"; fi
for step in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok jit_compile_and_run_first_app_ok; do
  need "$LOG" "^\[PASS\] $step " "missing [PASS] $step"
done
need "$LOG" "^hello_live v1: 42"$'\r?$' "the program compiled on the device did not print its line"
need "$LOG" "^MAKEPADOS_SLICE1B_PASS: jit_elf=ok std_digest=ok hello_live=42 unwind=ok tls=ok rt_no_ipi=ok"$'\r?$' "missing the Slice 1B verdict"

grep -E '^MAKEPADOS_SLICE1B_PASS: ' "$LOG" | tail -n 1 | tr -d '\r'
