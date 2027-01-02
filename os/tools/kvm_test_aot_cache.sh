#!/usr/bin/env bash
# MakepadOS source drivers, compiled ahead of time at O3 and kept compiled in the store, on
# 4 vCPUs under /dev/kvm: four boots of one machine on one persistent disk image.
# Needs what kvm_test_s1c.sh needs: Linux x86_64 with read/write access to /dev/kvm, the
# x86_64-unknown-none and x86_64-unknown-linux-gnu Rust targets, a C compiler driver that
# knows where libgcc_eh.a is, and binutils (nm, objdump).
#
# Static audits, as kvm_test_s1c.sh: makepad-relax has no undefined symbol and no AVX
# instruction; nothing under os depends on a crate outside this repository or turns
# on a nightly feature; the production kernel holds no SIMD or x87 instruction.
#
# The disk (64 MiB) holds Relax's std sources, the driver API crate and four source drivers:
#   - host_bridge_probe: a boot driver for present hardware (role boot_diag, or a PCI host
#     bridge), trusted `unsafe` code (raw pointers into a DMA page), probe value v1;
#   - absent_fpga: a boot driver for a PCI function this machine does not have (10ee:7022);
#     its source does not compile, so reaching the compiler at all fails the boot;
#   - hotplug_sensor: a hotplug driver for PCI 1af4:9999, loaded into the running unit when the
#     image simulates that device appearing, then unloaded;
#   - unsigned_rejected: a hotplug driver for PCI 1af4:7777 without a signature, offered under
#     the RequireSigned policy (its source does not compile either).
#
# The boots, each a fresh machine on the same disk:
#   1. cold: no cache. host_bridge_probe is built at O3 (nothing prelinked), absent_fpga skipped,
#      hotplug_sensor built at O3 when its device appears, unsigned_rejected refused; the cache
#      files under /cache/relax are in the store after it (`disk show`);
#   2. warm: nothing built: host_bridge_probe prelinked or linked from the cache (0 at O3, 0
#      fallback), hotplug_sensor linked from the cache (0 at O3);
#   3. host_bridge_probe's source edited on the disk (v1 -> v2): its code built again at O3, less
#      than the cold boot built, the rest linked; the probe gives v2;
#   4. warm after the edit: nothing built, v2.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TOOLS="$ROOT/os/tools"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
for tool in nm objdump; do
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

WORK="/tmp/makepados_aot_cache"
DISK="$WORK/disk.img"
SRC="$WORK/src"
rm -rf "$WORK"
mkdir -p "$SRC"

finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$WORK"/*.log "$WORK"/*.txt; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf "$WORK"
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

# --- static audits -----------------------------------------------------------------------

nm -u "$JIT" > "$WORK/undefined.txt"
test ! -s "$WORK/undefined.txt" || fail "makepad-relax has $(wc -l < "$WORK/undefined.txt") undefined symbols (first: $(head -n 3 "$WORK/undefined.txt" | tr -s ' \n' ' '))"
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
  }' > "$WORK/avx.txt"
test ! -s "$WORK/avx.txt" || fail "makepad-relax holds $(wc -l < "$WORK/avx.txt") AVX instructions (first: $(head -n 1 "$WORK/avx.txt"))"
OUTSIDE="$(awk '
  FNR == 1 { deps = 0 }
  /^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next }
  deps && /^[A-Za-z0-9_-]+ *=/ && $0 !~ /path *=/ { print FILENAME ": " $0 }
' "$ROOT"/os/*/Cargo.toml "$ROOT"/os/platforms/*/*/Cargo.toml "$ROOT"/os/drivers/*/*/Cargo.toml "$ROOT"/os/platforms/*/drivers/*/Cargo.toml)"
test -z "$OUTSIDE" || fail "a crate under os depends on a crate outside this repository: $OUTSIDE"
FEATURES="$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$ROOT/os" || true)"
test -z "$FEATURES" || fail "a nightly feature is turned on under os: $FEATURES"
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits: 0 undefined symbols, 0 AVX instructions, 0 outside crates, 0 nightly features"

# --- the drivers -------------------------------------------------------------------------

mkdir -p "$SRC/host_bridge_probe" "$SRC/absent_fpga" "$SRC/hotplug_sensor" "$SRC/unsigned_rejected"

cat > "$SRC/host_bridge_probe/driver.toml" <<'EOF'
# A boot driver for hardware every machine of the gate has: the boot_diag role, or a PCI host bridge.
name = "host_bridge_probe"
version = "1.0.0"
root = "src/lib.rs"
probe = "driver_probe"
remove = "driver_remove"
deps = ["makepados_driver_api"]
role = "boot_diag"
pci_class = "06:00"
allow_unsafe = true
caps = ["unsafe", "pci", "dma"]
stage = "boot"
EOF
cat > "$SRC/host_bridge_probe/lib.rs" <<'EOF'
//! host_bridge_probe: counts the PCI host bridges the kernel found and proves a DMA page through
//! raw pointers: every byte written, read back and summed.
use makepados_driver_api as api;

/// What the probe reports: "PROB" and the source's version.
#[inline(never)]
pub fn version_tag() -> u64 { 0x5052_4f42_0001 }

/// FNV-1a over `len` bytes at `p`.
unsafe fn checksum(p: *const u8, len: usize) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for i in 0..len {
        h = (h ^ *p.add(i) as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Writes a pattern into the page at `p`, reads it back: whether every byte came back.
unsafe fn pattern_roundtrip(p: *mut u8, len: usize) -> bool {
    for i in 0..len {
        p.add(i).write_volatile((i as u8) ^ 0x5a);
    }
    let mut good = true;
    for i in 0..len {
        if p.add(i).read_volatile() != (i as u8) ^ 0x5a {
            good = false;
        }
    }
    good && checksum(p, len) != 0
}

fn host_bridges() -> Vec<api::PciIdent> {
    (0..api::pci_count()).filter_map(api::pci_ident).filter(|d| d.class == 0x06 && d.subclass == 0x00).collect()
}

pub fn driver_probe() -> u64 {
    let t0 = api::monotonic_ns();
    let bridges = host_bridges();
    let ok = match api::DmaBuffer::alloc(4096) {
        Some(page) => unsafe { pattern_roundtrip(page.as_mut_ptr(), page.len()) },
        None => {
            // no DMA memory on this machine: the same proof on a heap page
            let mut page = vec![0u8; 4096];
            unsafe { pattern_roundtrip(page.as_mut_ptr(), page.len()) }
        }
    };
    if !ok || api::monotonic_ns() < t0 {
        api::log("probe failed: the page did not read back");
        return api::report(0);
    }
    api::log(if bridges.is_empty() { "probe ok: no PCI host bridge, page proven" } else { "probe ok: host bridge found, page proven" });
    api::report(version_tag())
}

pub fn driver_remove() -> u64 {
    api::report(0)
}
EOF
sed 's/pub fn version_tag() -> u64 { 0x5052_4f42_0001 }/pub fn version_tag() -> u64 { 0x5052_4f42_0002 }/' "$SRC/host_bridge_probe/lib.rs" > "$SRC/host_bridge_probe/lib_v2.rs"
grep -q '0x5052_4f42_0002 }' "$SRC/host_bridge_probe/lib_v2.rs" || fail "host_bridge_probe v2 was not made"

cat > "$SRC/absent_fpga/driver.toml" <<'EOF'
# A boot driver for a PCI function this machine does not have: never read, never compiled.
name = "absent_fpga"
version = "1.0.0"
root = "src/lib.rs"
probe = "driver_probe"
deps = ["makepados_driver_api"]
pci = "10ee:7022"
allow_unsafe = true
caps = ["unsafe", "pci", "mmio", "dma", "irq", "fpga"]
stage = "boot"
EOF
cat > "$SRC/absent_fpga/lib.rs" <<'EOF'
compile_error!("absent_fpga reached the compiler: its hardware is not on this machine");
pub fn driver_probe() -> u64 { 0 }
EOF

cat > "$SRC/hotplug_sensor/driver.toml" <<'EOF'
# A hotplug driver: loaded into the running unit when PCI 1af4:9999 appears.
name = "hotplug_sensor"
version = "1.0.0"
root = "src/lib.rs"
probe = "driver_probe"
remove = "driver_remove"
deps = ["makepados_driver_api"]
pci = "1af4:9999"
allow_unsafe = true
caps = ["unsafe"]
stage = "hotplug"
EOF
cat > "$SRC/hotplug_sensor/lib.rs" <<'EOF'
//! hotplug_sensor: fills its reading table through a raw pointer and checks it.
use makepados_driver_api as api;

static mut READINGS: [u32; 16] = [0; 16];

#[inline(never)]
fn sample(i: u32) -> u32 {
    i.wrapping_mul(2_654_435_761) >> 7
}

pub fn driver_probe() -> u64 {
    let mut sum = 0u64;
    unsafe {
        let table = core::ptr::addr_of_mut!(READINGS) as *mut u32;
        for i in 0..16 {
            table.add(i).write(sample(i as u32 + 1));
        }
        for i in 0..16 {
            sum = sum.wrapping_add(*table.add(i) as u64);
        }
    }
    if sum == 0 {
        return api::report(0);
    }
    api::log("sensor up");
    api::report(0x484f_5450_0001)
}

pub fn driver_remove() -> u64 {
    api::log("sensor down");
    api::report(0x484f_5450_00ff)
}
EOF

cat > "$SRC/unsigned_rejected/driver.toml" <<'EOF'
# Unsigned: offered under RequireSigned, it must be refused before its source is read.
name = "unsigned_rejected"
version = "1.0.0"
root = "src/lib.rs"
probe = "driver_probe"
deps = ["makepados_driver_api"]
pci = "1af4:7777"
allow_unsafe = true
caps = ["unsafe"]
stage = "hotplug"
EOF
cat > "$SRC/unsigned_rejected/lib.rs" <<'EOF'
compile_error!("unsigned_rejected reached the compiler under RequireSigned");
pub fn driver_probe() -> u64 { 0 }
EOF

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /drivers/makepados_driver_api/src/lib.rs "$ROOT/os/drivers/api/makepados_driver_api/src/lib.rs"
for d in host_bridge_probe absent_fpga hotplug_sensor unsigned_rejected; do
  "$VMM" disk put "$DISK" "/drivers/$d/driver.toml" "$SRC/$d/driver.toml"
  "$VMM" disk put "$DISK" "/drivers/$d/src/lib.rs" "$SRC/$d/lib.rs"
done
"$VMM" disk show "$DISK" > "$WORK/disk0.txt"
need "$WORK/disk0.txt" "^extent: id=0x4d4b505354443031 .* kind=5$" "the disk image has no standard-library bundle extent"
grep -q '^key: name=/cache/' "$WORK/disk0.txt" && fail "the fresh disk already has cache files"

# --- the four boots ----------------------------------------------------------------------

# Boot N: the image runs the drivers' gate and ends; its log is $WORK/bootN.log.
boot() {
  local n="$1" code=0
  "$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 1024 --disk "$DISK" --timeout 300 > "$WORK/boot$n.log" 2>&1 || code=$?
  tr -d '\r' < "$WORK/boot$n.log" > "$WORK/boot$n.txt"
  cat "$WORK/boot$n.txt"
  test "$code" -eq 0 || fail "boot $n: the monitor exited with status $code"
  if grep -Eq '^\[FAIL\]' "$WORK/boot$n.txt"; then fail "boot $n: a step of the JIT image failed"; fi
  for step in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok aot_driver_boot_matched_o3_ok \
    aot_driver_hotplug_load_o3_ok aot_driver_hotplug_unload_ok aot_driver_require_signed_refuses_unsigned_ok; do
    need "$WORK/boot$n.txt" "^\[PASS\] $step " "boot $n: missing [PASS] $step"
  done
  need "$WORK/boot$n.txt" "^\[driver-mgr\] skip absent_fpga: no matching hardware$" "boot $n: absent_fpga was not skipped"
  need "$WORK/boot$n.txt" "^MAKEPADOS_AOT_DRIVERS_PASS: " "boot $n: missing the boot's verdict"
  "$VMM" disk show "$DISK" > "$WORK/disk$n.txt"
}
# The value of `key=` on the `[aot] <what>` line of boot N.
val() { sed -nE "s/^\[aot\] $2( .*)? $3=([0-9a-fx]+)( .*)?$/\2/p" "$WORK/boot$1.txt" | tail -n 1; }
row() { echo "boot $1 ($2): prelinked=$(val "$1" boot prelinked) linked=$(val "$1" boot linked) compiled_o3=$(val "$1" boot compiled_o3) fallback=$(val "$1" boot fallback) precompile_ms=$(val "$1" boot precompile_ms) boot_ms=$(val "$1" boot boot_ms) probe=$(val "$1" boot probe); hotplug linked=$(val "$1" hotplug linked) compiled_o3=$(val "$1" hotplug compiled_o3) fallback=$(val "$1" hotplug fallback) precompile_ms=$(val "$1" hotplug precompile_ms)"; }

# 1: cold.
boot 1
test "$(val 1 boot prelinked)" -eq 0 || fail "boot 1: the cold boot prelinked $(val 1 boot prelinked) slots"
test "$(val 1 boot compiled_o3)" -gt 0 || fail "boot 1: the cold boot built nothing at O3"
test "$(val 1 boot probe)" = "0x50524f420001" || fail "boot 1: host_bridge_probe gave $(val 1 boot probe), not v1"
test "$(val 1 hotplug compiled_o3)" -gt 0 || fail "boot 1: the cold hotplug built nothing at O3"
test "$(val 1 hotplug probe)" = "0x484f54500001" || fail "boot 1: hotplug_sensor gave $(val 1 hotplug probe)"
test "$(val 1 unload remove)" = "0x484f545000ff" || fail "boot 1: hotplug_sensor's remove gave $(val 1 unload remove)"
need "$WORK/disk1.txt" "^key: name=/cache/relax/cache/[a-z_]+-[0-9a-f]+\.rcs(\.[0-9]+)? " "boot 1: no Relax cache store reached the disk"
need "$WORK/disk1.txt" "^key: name=/cache/relax/cache/host_bridge_probe-[0-9a-f]+\.rcs(\.[0-9]+)? " "boot 1: host_bridge_probe's cache store is not on the disk"
need "$WORK/disk1.txt" "^key: name=/cache/relax/cache/hotplug_sensor-[0-9a-f]+\.rcs(\.[0-9]+)? " "boot 1: hotplug_sensor's cache store is not on the disk"
grep -Eq '^key: name=/cache/.*/\.tmp' "$WORK/disk1.txt" && fail "boot 1: a temporary file of an atomic write was left in the store"
COLD_O3="$(val 1 boot compiled_o3)"

# 2: warm, same disk.
boot 2
test "$(val 2 boot compiled_o3)" -eq 0 || fail "boot 2: the warm boot built $(val 2 boot compiled_o3) slots at O3"
test "$(val 2 boot fallback)" -eq 0 || fail "boot 2: the warm boot compiled $(val 2 boot fallback) slots outside O3"
test "$(( $(val 2 boot prelinked) + $(val 2 boot linked) ))" -gt 0 || fail "boot 2: the warm boot neither prelinked nor linked anything"
test "$(val 2 boot probe)" = "$(val 1 boot probe)" || fail "boot 2: host_bridge_probe gave $(val 2 boot probe)"
test "$(val 2 hotplug compiled_o3)" -eq 0 || fail "boot 2: the warm hotplug built $(val 2 hotplug compiled_o3) slots at O3"
test "$(val 2 hotplug fallback)" -eq 0 || fail "boot 2: the warm hotplug compiled $(val 2 hotplug fallback) slots outside O3"
test "$(val 2 hotplug linked)" -gt 0 || fail "boot 2: the warm hotplug linked nothing from the cache"
test "$(val 2 hotplug probe)" = "0x484f54500001" || fail "boot 2: hotplug_sensor gave $(val 2 hotplug probe)"
test "$(val 2 boot precompile_ms)" -lt "$(val 1 boot precompile_ms)" || fail "boot 2: the warm compile took $(val 2 boot precompile_ms) ms, the cold one $(val 1 boot precompile_ms) ms"

# 3: host_bridge_probe's source edited on the disk.
"$VMM" disk put "$DISK" /drivers/host_bridge_probe/src/lib.rs "$SRC/host_bridge_probe/lib_v2.rs"
boot 3
EDIT_O3="$(val 3 boot compiled_o3)"
test "$EDIT_O3" -gt 0 || fail "boot 3: the edit built nothing again"
test "$EDIT_O3" -lt "$COLD_O3" || fail "boot 3: the edit built $EDIT_O3 slots at O3, the cold boot $COLD_O3: more than the delta"
test "$(val 3 boot probe)" = "0x50524f420002" || fail "boot 3: host_bridge_probe gave $(val 3 boot probe), not v2"
test "$(val 3 hotplug compiled_o3)" -eq 0 || fail "boot 3: the unchanged hotplug driver built $(val 3 hotplug compiled_o3) slots at O3"

# 4: warm after the edit.
boot 4
test "$(val 4 boot compiled_o3)" -eq 0 || fail "boot 4: the warm boot after the edit built $(val 4 boot compiled_o3) slots at O3"
test "$(val 4 boot fallback)" -eq 0 || fail "boot 4: the warm boot after the edit compiled $(val 4 boot fallback) slots outside O3"
test "$(val 4 boot probe)" = "0x50524f420002" || fail "boot 4: host_bridge_probe gave $(val 4 boot probe), not v2"
test "$(val 4 hotplug compiled_o3)" -eq 0 || fail "boot 4: the warm hotplug built $(val 4 hotplug compiled_o3) slots at O3"

echo "store after boot 4: $(grep -c '^key: name=/cache/' "$WORK/disk4.txt") cache files, $(grep '^key: name=/cache/' "$WORK/disk4.txt" | sed -nE 's/.* bytes=([0-9]+) .*/\1/p' | awk '{s+=$1} END {print s+0}') bytes"
row 1 cold
row 2 warm
row 3 edit
row 4 warm-after-edit
echo "MAKEPADOS_AOT_CACHE_PASS: cold_o3=$COLD_O3 warm_o3=0 edit_o3=$EDIT_O3 warm_after_edit_o3=0 hotplug_cold_o3=$(val 1 hotplug compiled_o3) hotplug_warm_o3=0"
