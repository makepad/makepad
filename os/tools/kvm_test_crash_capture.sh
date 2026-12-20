#!/usr/bin/env bash
# MakepadOS crash capture across a reset, end to end on one VirtIO disk: three boots of the
# self-test kernel under /dev/kvm, each a new monitor process, so nothing survives in RAM.
#
#   boot 1  makes the crash extent, then a page fault (the `/selftest/crash` request): the
#           fatal path writes crash slot B (seq 1, odd) through the polled driver and resets.
#   boot 2  harvests boot 1 into /var/crash/<boot 1>.txt and .bin, then panics: slot A (seq 2).
#   boot 3  harvests boot 2, arms seq 3 in slot B again and passes its self-tests.
#
# Then the host reads the store: the index names both boots, each report holds the fault kind,
# the registers, the backtrace, the event rings and the console tail. Needs Linux x86_64 with
# read/write access to /dev/kvm. With DEVHUB_KEEP set, the logs and reports are copied there,
# also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }

# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
KERNEL_TARGET="$ROOT/os/kernel/target"
VMM_TARGET="$ROOT/os/kvm_run/target"
(cd "$ROOT/os/kernel"  && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
(cd "$ROOT/os/kvm_run" && cargo build --release --target-dir "$VMM_TARGET")

ELF="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$ELF" || { echo "ERROR: the kernel was not built under $KERNEL_TARGET" >&2; exit 2; }

WORK="$(mktemp -d /tmp/makepados_crash_capture.XXXXXX)"
DISK="$WORK/disk.img"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$WORK"/*.log "$WORK"/*.txt; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf "${WORK:?}"
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

"$VMM" disk create "$DISK" 64 > /dev/null
"$VMM" disk format "$DISK" > /dev/null

# Boot N with `request` in /selftest/crash (empty: none); `expect` is crash or pass.
boot() {
  local n="$1" request="$2" expect="$3" code=0 flags=()
  if [ -n "$request" ]; then
    printf '%s' "$request" > "$WORK/request"
    "$VMM" disk put "$DISK" /selftest/crash "$WORK/request" > /dev/null
  fi
  if [ "$expect" = crash ]; then flags=(--expect-reboot); fi
  "$VMM" --kernel "$ELF" --cpus 4 --mem-mb 256 --disk "$DISK" --timeout 60 "${flags[@]}" > "$WORK/boot$n.log" 2>&1 || code=$?
  tr -d '\r' < "$WORK/boot$n.log" > "$WORK/boot$n.txt"
  cat "$WORK/boot$n.txt"
  test "$code" -eq 0 || fail "boot $n: the monitor exited with status $code"
  if [ "$expect" = crash ]; then
    need "$WORK/boot$n.txt" "guest hardware reboot" "boot $n: the crash did not reset the machine"
  else
    need "$WORK/boot$n.txt" "self-tests passed" "boot $n: the self-tests did not pass"
  fi
}
# The boot id boot N armed its fatal path with, and the sequence and slot it would write.
armed() { sed -nE 's/^\[crash-harvest\] armed: a crash of boot ([0-9a-f]{16}) writes seq ([0-9]+) \(slot ([AB])\)$/\1 \2 \3/p' "$WORK/boot$1.txt" | tail -n 1; }

# --- boot 1: page fault -------------------------------------------------------------------
boot 1 fault crash
need "$WORK/boot1.txt" '^\[crash-harvest\] crash extent made: blocks [0-9]+\.\.[0-9]+$' "boot 1: the crash extent was not made"
read -r B1 SEQ1 SLOT1 <<< "$(armed 1)"
test "$SEQ1" = 1 -a "$SLOT1" = B || fail "boot 1: armed seq $SEQ1 in slot $SLOT1, not seq 1 in B"
need "$WORK/boot1.txt" '^\[selftest\] crash requested: reading the null page$' "boot 1: the crash request was not taken"
need "$WORK/boot1.txt" 'CPU exception vector=14 ' "boot 1: no page fault report"
need "$WORK/boot1.txt" "^\\[crash-slot\\] boot $B1 seq 1: [0-9]+ bytes written and flushed \\(slot B\\)\$" "boot 1: the crash slot was not written"
"$VMM" disk show "$DISK" > "$WORK/disk1.txt"
need "$WORK/disk1.txt" '^extent: id=0x4d4b504352533031 .* kind=8$' "boot 1: the store lists no crash extent"
grep -q '^key: name=/selftest/crash ' "$WORK/disk1.txt" && fail "boot 1: the crash request was not deleted before the crash"
grep -q '^key: name=/var/crash/' "$WORK/disk1.txt" && fail "boot 1: a report exists before any boot harvested"

# --- boot 2: harvest boot 1, then panic ---------------------------------------------------
boot 2 panic crash
need "$WORK/boot2.txt" "^\\[crash-harvest\\] saved /var/crash/$B1\\.txt \\(MakepadOS crash: SyncFault on x86_64 core [0-9]+ pc=0x[0-9a-f]{16} \\(boot $B1, seq 1, " "boot 2: boot 1's fault was not harvested"
grep -q 'crash extent made' "$WORK/boot2.txt" && fail "boot 2: the crash extent was made a second time"
read -r B2 SEQ2 SLOT2 <<< "$(armed 2)"
test "$SEQ2" = 2 -a "$SLOT2" = A -a "$B2" != "$B1" || fail "boot 2: armed boot $B2 seq $SEQ2 in slot $SLOT2"
need "$WORK/boot2.txt" 'crash requested: panic' "boot 2: the panic request was not taken"
need "$WORK/boot2.txt" "^\\[crash-slot\\] boot $B2 seq 2: [0-9]+ bytes written and flushed \\(slot A\\)\$" "boot 2: the crash slot was not written"

# --- boot 3: harvest boot 2, run clean ----------------------------------------------------
boot 3 "" pass
need "$WORK/boot3.txt" "^\\[crash-harvest\\] saved /var/crash/$B2\\.txt \\(MakepadOS crash: Panic on x86_64 core [0-9]+ pc=.* \\(boot $B2, seq 2, " "boot 3: boot 2's panic was not harvested"
grep -q "saved /var/crash/$B1" "$WORK/boot3.txt" && fail "boot 3: boot 1 was harvested twice"
read -r B3 SEQ3 SLOT3 <<< "$(armed 3)"
test "$SEQ3" = 3 -a "$SLOT3" = B || fail "boot 3: armed seq $SEQ3 in slot $SLOT3, not seq 3 in B"

# --- the reports on the disk --------------------------------------------------------------
"$VMM" disk get "$DISK" /var/crash/index > "$WORK/index.txt"
test "$(cat "$WORK/index.txt")" = "$(printf '%s\n%s' "$B1" "$B2")" || fail "the index holds: $(tr '\n' ' ' < "$WORK/index.txt")"
"$VMM" disk get "$DISK" /var/crash/last_harvested_id > "$WORK/last.txt"
need "$WORK/last.txt" "^seq=2 boot=$B2$" "last_harvested_id holds $(cat "$WORK/last.txt")"
"$VMM" disk get "$DISK" "/var/crash/$B1.txt" > "$WORK/report1.txt"
"$VMM" disk get "$DISK" "/var/crash/$B2.txt" > "$WORK/report2.txt"
"$VMM" disk get "$DISK" "/var/crash/$B1.bin" > "$WORK/report1.bin"

R1="$WORK/report1.txt"
need "$R1" "^MakepadOS crash: SyncFault on x86_64 core [0-9]+ pc=0x[0-9a-f]{16} \\(boot $B1, seq 1, " "report 1: no summary line"
need "$R1" '^source: crash slot B \(seq 1\)' "report 1: not read from slot B"
need "$R1" '^fault_addr=0x0000000000000008 syndrome=0x[0-9a-f]{16} flags=0x[0-9a-f]{16} vector=Some\(14\)$' "report 1: no page-fault state"
need "$R1" '^rax=0x[0-9a-f]{16} rbx=0x[0-9a-f]{16} rcx=0x[0-9a-f]{16} rdx=0x[0-9a-f]{16}$' "report 1: no general registers"
need "$R1" '^r13=0x[0-9a-f]{16} r14=0x[0-9a-f]{16} r15=0x[0-9a-f]{16}$' "report 1: the registers stop early"
need "$R1" '^backtrace \(([2-9]|[1-9][0-9]) frames\):$' "report 1: the backtrace holds no frame past the faulting one"
need "$R1" '^  -- from here a stack scan' "report 1: the stack-scan frames are not labelled"
need "$R1" '^flight record: cause=CpuException ' "report 1: no flight record"
need "$R1" '^ring 0: [0-9]+ events kept' "report 1: no event ring"
need "$R1" ' kind=2 detail=0x' "report 1: the ring lacks the fatal event"
need "$R1" '^console tail \([0-9]+ bytes, [0-9]+ older bytes dropped\):$' "report 1: no console tail"
need "$R1" '^MakepadOS: epoch ' "report 1: the console tail lacks the boot banner"
need "$R1" '^\[selftest\] crash requested: reading the null page$' "report 1: the console tail lacks the request"
need "$R1" 'CPU exception vector=14 ' "report 1: the console tail lacks the fault report"
test "$(wc -c < "$WORK/report1.bin")" -ge 4096 || fail "report 1: the slot image is $(wc -c < "$WORK/report1.bin") bytes"

R2="$WORK/report2.txt"
need "$R2" "^MakepadOS crash: Panic on x86_64 core [0-9]+ .*\\(boot $B2, seq 2, " "report 2: no summary line"
need "$R2" '^source: crash slot A \(seq 2\)' "report 2: not read from slot A"
need "$R2" '^flight record: cause=Panic ' "report 2: no flight record"
need "$R2" '^backtrace \([1-9][0-9]* frames\):$' "report 2: the panic has no backtrace"
need "$R2" 'crash requested: panic' "report 2: the console tail lacks the panic"
need "$R2" "\\[crash-harvest\\] saved /var/crash/$B1\\.txt" "report 2: the console tail lacks boot 2's own harvest"

echo "kvm_test_crash_capture: boot $B1 (page fault, slot B) and boot $B2 (panic, slot A) harvested across resets; $(wc -l < "$R1") report lines"
