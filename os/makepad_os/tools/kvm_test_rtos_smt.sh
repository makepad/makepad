#!/usr/bin/env bash
# MakepadOS Hard-RT threads created and destroyed at run time, under each SMT policy (Gate A).
# Builds the self-test kernel and the makepad-kvm monitor and boots the kernel twice under
# /dev/kvm on a machine of 2 physical cores of 2 threads each (`--baremetal-sim --cpus 4`:
# CPUID leaf 0xB says two threads per core, APIC ids 0 1 | 2 3):
#
#   1. SMT on. Every core boots OsJit. A ParkSibling thread takes core 3 and parks its sibling
#      (core 2), runs >= 1,000 quiescent ticks with 0 IPIs and 0 RT-mode traps while the OsJit
#      cores shoot TLBs down, and is stopped, joined and destroyed: both cores run OsJit threads
#      again and no frame is leaked. A PairCoRun pair takes cores 2 and 3 (one physical core)
#      and plays >= 1,000 lock-free ping-pong exchanges, both at once; destroyed the same way.
#      DisableGlobal is refused while SMT siblings are online. Every other self-test passes.
#   2. SMT off (`--smt-off`, BOOT_FLAG_DISABLE_SMT). One logical CPU per physical core is
#      started (cores 0 and 1, APIC ids 0 and 2); APIC ids 1 and 3 are reported DisabledSmt. A
#      DisableGlobal thread runs; a pair is refused for want of an SMT pair.
#
# Needs Linux x86_64 with read/write access to /dev/kvm. With DEVHUB_KEEP set, the serial logs
# are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }

KERNEL_TARGET="$ROOT/os/makepad_os/kernel/target"
VMM_TARGET="$ROOT/os/makepad_os/kvm_run/target"
(cd "$ROOT/os/makepad_os/kernel"  && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
(cd "$ROOT/os/makepad_os/kvm_run" && cargo build --release --target-dir "$VMM_TARGET")

ELF="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$ELF" || { echo "ERROR: the kernel was not built under $KERNEL_TARGET" >&2; exit 2; }

WORK="/tmp/makepados_rtos_smt"
rm -rf "$WORK"
mkdir -p "$WORK"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$WORK"/*.log; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf "$WORK"
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

boot() {
  local name="$1"
  shift
  local rc=0
  "$VMM" --kernel "$ELF" --baremetal-sim --cpus 4 --mem-mb 512 --timeout 60 "$@" > "$WORK/$name.raw" 2>&1 || rc=$?
  tr -d '\r' < "$WORK/$name.raw" > "$WORK/$name.log"
  cat "$WORK/$name.log"
  if grep -q '^\[FAIL\] ' "$WORK/$name.log"; then fail "$name: $(grep -m1 '^\[FAIL\] ' "$WORK/$name.log")"; fi
  [ "$rc" = 0 ] || fail "$name: the monitor exited with status $rc"
}

# A number from the first line matching $2, after the word $3.
field() { grep -E -m1 -- "$2" "$1" | sed -E "s/.* $3 ([0-9]+).*/\1/"; }

RT_TESTS="rt_dynamic_park_sibling_lifecycle_ok rt_dynamic_pair_corun_lifecycle_ok smt_disable_global_ok"
SLICE0_TESTS="boot_gdt_idt_ok mm_buddy_and_slab_ok wx_dual_view_jit_emit_and_exec_ok wx_write_to_rx_page_faults_cleanly smp_4_cores_online_ok futex_wake_cross_core_ok rt_core_no_ipi_and_in_rt_mode_trap_ok gop_framebuffer_draw_ok"
PLATFORM_TESTS="time_sources_agree_within_1pct_ok serial_absent_or_stalled_never_blocks_ok console_ring_wraps_and_fatal_reclaims_ok mm_alloc_above_4g_and_dma_below_4g_ok pci_bridge_walk_parent_windows_and_bar64_ok smp_rt_sibling_parked_ok iommu_translation_off_ok"

# ---- Boot 1: SMT on --------------------------------------------------------------------------
boot smt_on
LOG="$WORK/smt_on.log"
for core in 0 1 2 3; do
  need "$LOG" "^\[smp\] core $core apic $core phys $((core / 2)) smt $((core % 2)) class [0-9]+ OsJit$" "smt on: core $core is not apic $core, phys $((core / 2)), smt $((core % 2)), OsJit at boot"
done
need "$LOG" '^\[smp\] 4 of 4 cores online, all OsJit, identity map dropped$' "smt on: not 4 OsJit cores online"
for t in $SLICE0_TESTS $RT_TESTS $PLATFORM_TESTS; do need "$LOG" "^\[PASS\] $t\$" "smt on: missing [PASS] $t"; done
need "$LOG" '^\[rt\] park_sibling: core 3 phys 1 parked 0b100 ticks [0-9]+ loops [0-9]+ ipis 0 traps 0 leaked_frames 0$' "smt on: the ParkSibling thread did not take core 3 and park core 2 with 0 IPIs, 0 traps, 0 leaked frames"
TICKS="$(field "$LOG" '^\[rt\] park_sibling: ' ticks)"
[ "$TICKS" -ge 1000 ] || fail "smt on: the ParkSibling thread ran $TICKS ticks, fewer than 1000"
need "$LOG" '^\[rt\] pair_co_run: cores 2 and 3 phys 1 exchanges [0-9]+ moves [0-9]+\+[0-9]+ ipis 0 traps 0 leaked_frames 0$' "smt on: the PairCoRun pair did not take cores 2 and 3 of phys 1 with 0 IPIs, 0 traps, 0 leaked frames"
EXCHANGES="$(field "$LOG" '^\[rt\] pair_co_run: ' exchanges)"
[ "$EXCHANGES" -ge 1000 ] || fail "smt on: the pair made $EXCHANGES exchanges, fewer than 1000"
need "$LOG" '^\[rt\] smt_off=0 online=4 disabled=0 shared_phys=1$' "smt on: the topology is not 4 online CPUs sharing physical cores"
need "$LOG" '^MAKEPADOS_SLICE0_PASS: cpus=4 .* rt_no_ipi=ok ' "smt on: missing the kernel verdict with 4 cores"
echo "boot 1 ok: $(grep -c '^\[PASS\] ' "$LOG") [PASS] lines; ParkSibling $TICKS ticks, PairCoRun $EXCHANGES exchanges, 0 IPIs, 0 leaked frames"

# ---- Boot 2: SMT off (BOOT_FLAG_DISABLE_SMT) -------------------------------------------------
boot smt_off --smt-off
LOG="$WORK/smt_off.log"
need "$LOG" '^\[smp\] cpu 1 \(apic 1\) not started: SMT is off \(smt=off\)$' "smt off: APIC id 1 was started"
need "$LOG" '^\[smp\] cpu 3 \(apic 3\) not started: SMT is off \(smt=off\)$' "smt off: APIC id 3 was started"
need "$LOG" '^\[smp\] core 0 apic 0 phys 0 smt 0 class [0-9]+ OsJit$' "smt off: core 0 is not apic 0 of phys 0"
need "$LOG" '^\[smp\] core 1 apic 2 phys 1 smt 0 class [0-9]+ OsJit$' "smt off: core 1 is not apic 2 of phys 1"
need "$LOG" '^\[smp\] 2 of 2 cores online, all OsJit, 2 SMT siblings disabled, identity map dropped$' "smt off: not 2 cores online with 2 siblings disabled"
for t in $SLICE0_TESTS $RT_TESTS $PLATFORM_TESTS; do need "$LOG" "^\[PASS\] $t\$" "smt off: missing [PASS] $t"; done
need "$LOG" '^\[rt\] smt_off=1 online=2 disabled=2 shared_phys=0$' "smt off: the topology is not 2 online CPUs and 2 DisabledSmt siblings"
need "$LOG" '^\[rt\] pair_co_run: no SMT pair on this machine, refused with NoSmtPair$' "smt off: a pair was not refused"
need "$LOG" '^\[rt\] park_sibling: core 1 phys 1 parked 0b0 ticks [0-9]+ loops [0-9]+ ipis 0 traps 0 leaked_frames 0$' "smt off: the ParkSibling thread did not run alone on core 1"
need "$LOG" '^MAKEPADOS_SLICE0_PASS: cpus=2 ' "smt off: missing the kernel verdict with 2 cores"
echo "boot 2 ok: $(grep -c '^\[PASS\] ' "$LOG") [PASS] lines; 2 cores online, 2 SMT siblings DisabledSmt"
echo "MAKEPADOS_RTOS_SMT_GATE_PASS: park_sibling_ticks=$TICKS pair_exchanges=$EXCHANGES ipis=0 leaked_frames=0 smt_off=ok"
