#!/usr/bin/env bash
# MakepadOS Slice 5 closing gate: the three bare-metal drivers together, on the `makepad-kvm`
# monitor's mock PCIe devices under /dev/kvm. No emulator and no firmware is involved: the
# monitor is the machine. Needs Linux x86_64 with read/write access to /dev/kvm, the
# x86_64-unknown-none Rust target and sha256sum.
#
#   kvm_test_baremetal_all.sh
#
# Every pass has the mock SSD at 00:03.0 (`--mock-nvme`), the mock xHCI controller with an
# external hub, a keyboard and a mouse at 00:04.0 (`--mock-xhci`) and the mock 2.5 GbE NIC at
# 00:02.0 (`--mock-r8125`) on one PCIe bus. Each mock is also a witness: it counts what a
# driver must never do (a write outside the MakepadOS partition, a command a shared SSD must
# never get, a write into memory by a stopped device, a request a controller does not take),
# prints its counts when the monitor ends, and a count that is not zero fails the run.
#
# Pass 1, the monitor's own machine (4 CPUs, a kexec from epoch 0 to epoch 1), an SSD with
# three foreign partitions and the MakepadOS one:
#   - NVMe: the driver finds the partition, the store is mounted from it, a key written in
#     epoch 0 is found in epoch 1, and afterwards no byte outside the partition has changed;
#   - xHCI: the firmware hands the controller over, the hub's two halves, the keyboard and the
#     mouse come up, and the scripted input arrives at the far end of the input ring: keys,
#     six keys at once with a roll-over report, the mouse, keys held while the hub is pulled
#     (released, no slot or DMA buffer leaked), the hub plugged in again, and in epoch 1 keys
#     held while the controller fails (released, controller resets and restarts itself, all
#     devices restored with zero leaked DMA buffers);
#   - NIC: the link comes up 1.5 s after the driver started and is reported by the chip's link
#     interrupt (frames that come earlier are lost, as on a cable); the gateway answers ARP
#     and ping in both epochs; UDP Pings sent by the host for the whole run are answered in
#     epoch 0 and in epoch 1; and the NIC, whenever it was off (before its driver started it,
#     and stopped for the kexec with those Pings still coming), wrote nothing into memory;
#   - the seven platform self-tests of the bare-metal lane pass in both epochs.
#
# Pass 2, the machine as the UEFI loader leaves a desktop (`--baremetal-sim`: no
# `BOOT_FLAG_KVM`, no VirtIO device, 8 logical CPUs as 4 cores of 2 threads), an SSD with
# foreign partitions only and a store image in RAM: the Hard-RT core's sibling is parked, the
# SSD is read-only, the store is mounted from RAM, the SSD takes no write at all and its image
# is byte for byte what it was.
#
# Pass 3, the machine of pass 2 without COM1 (`--no-serial`): nothing can be read from the
# kernel, so the pass is judged by the exit status (given only after every self-test passed
# with no serial line to print to), the framebuffer, and the mocks' own lines, which show the
# input script played and the SSD untouched.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
test -r /dev/kvm && test -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
command -v sha256sum > /dev/null || { echo "ERROR: sha256sum (coreutils) is missing" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
# need <file> <pattern> <message>: the file has a line that matches.
need() {
  grep -Eq -- "$2" "$1" || { echo "--- the last lines of $1 ---" >&2; tail -n 40 "$1" >&2; fail "$3"; }
}
# count <file> <pattern> <times> <message>: exactly that many lines match.
count() {
  local n
  n="$(grep -Ec -- "$2" "$1" || true)"
  [ "$n" = "$3" ] || { echo "--- the last lines of $1 ---" >&2; tail -n 40 "$1" >&2; fail "$4 ($n lines, expected $3)"; }
}
no_failures() {
  if grep -Eq '\[(FAIL|PANIC)\]|\[makepad-kvm\] (FAIL|TIMEOUT)' "$1"; then
    grep -E '\[(FAIL|PANIC)\]|\[makepad-kvm\] (FAIL|TIMEOUT)' "$1" >&2
    tail -n 40 "$1" >&2
    fail "a [FAIL], [PANIC] or monitor failure line in $1"
  fi
}

SRC="$(mktemp -d /tmp/makepados_baremetal_all.XXXXXXXX)"
VMM_PID=""
PING_PID=""
finish() {
  for pid in "$PING_PID" "$VMM_PID"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then kill "$pid" 2>/dev/null || true; fi
  done
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log "$SRC"/*.txt; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
KERNEL_TARGET="$OS/kernel/target"
VMM_TARGET="$OS/kvm_run/target"
(cd "$OS/kernel"  && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
(cd "$OS/kvm_run" && cargo build --release --target-dir "$VMM_TARGET")
ELF="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
VMM="$VMM_TARGET/release/makepad-kvm"
# A caller that names a default build target gets the host binary one level down.
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$ELF" || { echo "ERROR: the kernel was not built under $KERNEL_TARGET" >&2; exit 2; }

PLATFORM_TESTS="time_sources_agree_within_1pct_ok serial_absent_or_stalled_never_blocks_ok console_ring_wraps_and_fatal_reclaims_ok mm_alloc_above_4g_and_dma_below_4g_ok pci_bridge_walk_parent_windows_and_bar64_ok smp_rt_sibling_parked_ok iommu_translation_off_ok"
PERSIST_KEY=/selftest/nvme_persist
PERSIST_VALUE='MakepadOS NVMe persist v1'
UDP_PORT=19055

# The three functions on the bus, as the kernel lists them.
bus_checks() {
  local name="$1" log="$2"
  need "$log" '\[pci\] 0000:00:02\.0 10ec:8125 class 02:00 ' "$name: the kernel does not list the NIC at 00:02.0"
  need "$log" '\[pci\] 0000:00:03\.0 1b36:0010 class 01:08 ' "$name: the kernel does not list the SSD at 00:03.0"
  need "$log" '\[pci\] 0000:00:04\.0 1b36:4d58 class 0c:03 ' "$name: the kernel does not list the USB controller at 00:04.0"
  need "$log" '\[r8125\] function [0-9]+ XID 0x641 started' "$name: the NIC's driver did not start"
  need "$log" '\[xhci\] controller 0: pci function [0-9]+, 4 root ports, ' "$name: the USB controller's driver did not start"
}

# ---- Pass 1: all three drivers, an SSD shared with foreign partitions, a kexec -----------------
SSD="$SRC/ssd.img"
"$VMM" disk gpt create "$SSD" 64 > "$SRC/ssd_created.txt"
need "$SRC/ssd_created.txt" '^partition: index=3 type=makepados-store ' "the image has no MakepadOS partition"
need "$SRC/ssd_created.txt" '^store: generation=1 ' "the MakepadOS partition holds no formatted store"
"$VMM" disk gpt verify "$SSD" | grep -Eq ' foreign_changed=0$' || fail "the fresh image does not verify"
FIRST_LBA="$(sed -n 's/^window: first_lba=\([0-9]*\) last_lba=\([0-9]*\) .*/\1/p' "$SRC/ssd_created.txt")"
LAST_LBA="$(sed -n 's/^window: first_lba=\([0-9]*\) last_lba=\([0-9]*\) .*/\2/p' "$SRC/ssd_created.txt")"
[ -n "$FIRST_LBA" ] && [ -n "$LAST_LBA" ] || fail "the image names no write window"
# Every byte of the image outside the MakepadOS partition: both tables and the foreign partitions.
foreign_sha() { { head -c "$((FIRST_LBA * 512))" "$1"; tail -c "+$(((LAST_LBA + 1) * 512 + 1))" "$1"; } | sha256sum | cut -d ' ' -f 1; }
FOREIGN_SHA="$(foreign_sha "$SSD")"

LOG="$SRC/pass1.log"
"$VMM" --kernel "$ELF" --kexec-elf "$ELF" --cpus 4 --mem-mb 256 --timeout 120 --dump-fb "$SRC/pass1.ppm" \
  --mock-nvme "$SSD" --mock-xhci --mock-r8125 --mock-r8125-link-ms 1500 --udp-fwd "$UDP_PORT:9000" > "$SRC/pass1.raw" 2>&1 &
VMM_PID=$!
# UDP for the whole run, across the kexec: a Ping about every 50 ms, each waiting at most
# 40 ms for its answer. An unanswered one (the kernel is not up yet, the link is still down,
# or the NIC is stopped for the kexec) is simply followed by the next.
(
  while kill -0 "$VMM_PID" 2>/dev/null; do
    "$VMM" ota --to "127.0.0.1:$UDP_PORT" --timeout-ms 40 --retries 0 ping >> "$SRC/pass1.ota.txt" 2>/dev/null || true
    sleep 0.05
  done
) &
PING_PID=$!
RC=0
wait "$VMM_PID" || RC=$?
VMM_PID=""
wait "$PING_PID" 2>/dev/null || true
PING_PID=""
# The kernel ends its serial lines with a carriage return and a line feed.
tr -d '\r' < "$SRC/pass1.raw" > "$LOG"
cat "$LOG"
no_failures "$LOG"
[ "$RC" = 0 ] || fail "pass 1: the monitor exited with status $RC"
bus_checks "pass 1" "$LOG"
count "$LOG" '^MakepadOS: epoch [01] slot 0 via makepad-kvm' 2 "pass 1: not two epochs on the monitor's own machine"
need "$LOG" '\[PASS\] kexec_hot_swap_ok' "pass 1: missing [PASS] kexec_hot_swap_ok"
need "$LOG" '^MAKEPADOS_SLICE0_PASS: .* kexec=ok epoch=1$' "pass 1: missing the kernel verdict of epoch 1"
for t in $PLATFORM_TESTS; do count "$LOG" "^\[PASS\] $t\$" 2 "pass 1: [PASS] $t not in both epochs"; done
# NVMe.
count "$LOG" '^\[nvme\] ns 1: MakepadOS partition of [0-9]+ blocks of 4 KiB$' 2 "pass 1: the driver did not find the MakepadOS partition in both epochs"
count "$LOG" '^\[nvme\] 1 namespaces, [0-9]+ MiB, writable$' 2 "pass 1: the driver did not report the SSD writable in both epochs"
count "$LOG" '^\[store\] nvme: generation ' 2 "pass 1: the store was not mounted from the SSD in both epochs"
count "$LOG" '^\[PASS\] nvme_identify_prp_rw_flush_ok$' 2 "pass 1: [PASS] nvme_identify_prp_rw_flush_ok not in both epochs"
count "$LOG" '^\[PASS\] nvme_store_write_persist_ok$' 2 "pass 1: [PASS] nvme_store_write_persist_ok not in both epochs"
count "$LOG" '^\[nvme\] the key of an earlier boot is on the disk$' 1 "pass 1: epoch 1 did not find the key epoch 0 wrote"
count "$LOG" '^\[PASS\] dev_nvme_selftest_ok$' 2 "pass 1: [PASS] dev_nvme_selftest_ok not in both epochs"
need "$LOG" '^\[makepad-kvm\] mock-nvme: .* writes=[1-9][0-9]* flushes=[1-9][0-9]* .* writes_outside_store=0 forbidden_opcodes=0 dma_writes_while_off=0 ' "pass 1: the mock SSD saw no write, or one it must never see"
# xHCI.
need "$LOG" '^MAKEPADOS_XHCI_MOCK_GATE_PASS: epoch=0 hub_children=2 kbd=ok rollover=ok mouse=ok unplug_releases=ok replug=ok dma_leak=0 stop_releases=not_run$' "pass 1: the USB input script did not pass in epoch 0"
need "$LOG" '^MAKEPADOS_XHCI_MOCK_GATE_PASS: epoch=1 hub_children=2 kbd=ok rollover=ok mouse=ok unplug_releases=ok replug=ok dma_leak=0 stop_releases=ok$' "pass 1: the USB input script did not pass in epoch 1"
count "$LOG" '^\[xhci\] mock selftest: host error recovered with keys released, 4 slots and [0-9]+ DMA buffers restored$' 1 "pass 1: the failed controller did not recover with keys released and DMA buffers restored"
count "$LOG" '^\[PASS\] dev_xhci_selftest_ok$' 2 "pass 1: [PASS] dev_xhci_selftest_ok not in both epochs"
need "$LOG" '^\[makepad-kvm\] mock-xhci: resets=5 handoffs=1 addressed=20 slots_disabled=8 slots_in_use=4 reports=25 .* host_errors=1 script_left=0 dma_writes_while_off=0 driver_faults=0 ' "pass 1: the mock controller's counts are not those of two kernels playing the script with host-error recovery"
# The NIC.
need "$LOG" '^\[r8125\] link down$' "pass 1: the NIC's link was up before its PHY had negotiated"
count "$LOG" '^\[r8125\] self-test: the gateway answered ARP and ping$' 2 "pass 1: the gateway did not answer ARP and ping in both epochs"
count "$LOG" '^\[r8125\] self-test: link_events=1$' 1 "pass 1: epoch 0 did not get its link from one link interrupt"
count "$LOG" '^\[r8125\] self-test: link_events=0$' 1 "pass 1: epoch 1 did not find the link up as epoch 0 left it"
count "$LOG" '^\[r8125\] self-test: link_mbps=2500 tx_dropped=0 rx_bad=0$' 2 "pass 1: the NIC's counters are not clean in both epochs"
count "$LOG" '^\[PASS\] dev_r8125_selftest_ok$' 2 "pass 1: [PASS] dev_r8125_selftest_ok not in both epochs"
if grep -q '\[r8125\] tx_dropped=' "$LOG"; then fail "pass 1: the NIC's driver dropped frames on send"; fi
need "$SRC/pass1.ota.txt" '^ota_ack request=ping status=Ok .* epoch=0 ' "pass 1: no UDP Ping was answered in epoch 0"
need "$SRC/pass1.ota.txt" '^ota_ack request=ping status=Ok .* epoch=1 ' "pass 1: no UDP Ping was answered in epoch 1, after the kexec"
need "$LOG" '^\[makepad-kvm\] mock-r8125: tx_frames=[1-9][0-9]* rx_frames=[1-9][0-9]* .* autoneg_restarts=0 link_changes=1 rx_while_off=[0-9]+ dma_writes_while_off=0 no_link=[1-9][0-9]*$' "pass 1: the mock NIC did not carry frames both ways, lost no frame before its link was up, negotiated more than once, or wrote into memory while it was off"
# The disk afterwards.
"$VMM" disk gpt verify "$SSD" > "$SRC/ssd_verify.txt" || { cat "$SRC/ssd_verify.txt" >&2; fail "pass 1: LBAs outside the MakepadOS partition changed"; }
need "$SRC/ssd_verify.txt" ' foreign_changed=0$' "pass 1: the image does not verify"
[ "$(foreign_sha "$SSD")" = "$FOREIGN_SHA" ] || fail "pass 1: the SHA-256 of everything outside the MakepadOS partition changed"
[ "$("$VMM" disk gpt get "$SSD" "$PERSIST_KEY")" = "$PERSIST_VALUE" ] || fail "pass 1: $PERSIST_KEY on the image is not what the kernel wrote"
test "$(wc -c < "$SRC/pass1.ppm")" -gt 921600 || fail "pass 1: the framebuffer dump is too small"
echo "pass 1 ok: $(grep -c '^\[PASS\] ' "$LOG") [PASS] lines in two epochs; $(cat "$SRC/ssd_verify.txt"); $(grep -c ' epoch=1 ' "$SRC/pass1.ota.txt") UDP Pings answered after the kexec"
grep -E '^\[makepad-kvm\] mock-' "$LOG"

# ---- Pass 2: a bare-metal machine, a foreign SSD, the store in RAM -----------------------------
PLAIN="$SRC/foreign.img"
"$VMM" disk gpt create "$PLAIN" 64 --no-store > "$SRC/foreign_created.txt"
need "$SRC/foreign_created.txt" '^window: refused \(NoStorePartition\)$' "the foreign image has a write window"
PLAIN_SHA="$(sha256sum "$PLAIN" | cut -d ' ' -f 1)"
"$VMM" disk create "$SRC/store.img" 16 > /dev/null
"$VMM" disk format "$SRC/store.img" > /dev/null
# What the mocks must say of a run on the foreign SSD, with or without a serial line: no
# write reached it, and the input script played to its end (one kernel, no controller error).
foreign_checks() {
  local name="$1" log="$2"
  need "$log" '^\[makepad-kvm\] mock-nvme: .* no write is allowed anywhere \(NoStorePartition\)$' "$name: the monitor found a write window on the foreign SSD"
  need "$log" '^\[makepad-kvm\] mock-nvme: commands=[1-9][0-9]* reads=[1-9][0-9]* writes=0 flushes=0 lbas_written=0 written_range=none store_range=none writes_outside_store=0 forbidden_opcodes=0 dma_writes_while_off=0 ' "$name: the foreign SSD was not read, or something was written or tried"
  need "$log" '^\[makepad-kvm\] mock-xhci: resets=1 handoffs=1 addressed=8 slots_disabled=4 slots_in_use=4 reports=12 .* host_errors=0 script_left=0 dma_writes_while_off=0 driver_faults=0 ' "$name: the USB input script did not play to its end"
  need "$log" '^\[makepad-kvm\] mock-r8125: .* dma_writes_while_off=0 ' "$name: the mock NIC wrote into memory while it was stopped"
  need "$log" '^\[makepad-kvm\] exit 0 after ' "$name: the monitor did not end with the kernel's PASS"
  [ "$(sha256sum "$PLAIN" | cut -d ' ' -f 1)" = "$PLAIN_SHA" ] || fail "$name: the foreign SSD's image changed"
}
baremetal() {
  local name="$1"
  shift
  RC=0
  "$VMM" --kernel "$ELF" --baremetal-sim --cpus 8 --mem-mb 512 --timeout 120 --dump-fb "$SRC/$name.ppm" \
    --mock-nvme "$PLAIN" --ram-store "$SRC/store.img" --mock-xhci --mock-r8125 "$@" > "$SRC/$name.raw" 2>&1 || RC=$?
  tr -d '\r' < "$SRC/$name.raw" > "$SRC/$name.log"
  cat "$SRC/$name.log"
}

baremetal pass2
LOG="$SRC/pass2.log"
no_failures "$LOG"
[ "$RC" = 0 ] || fail "pass 2: the monitor exited with status $RC"
bus_checks "pass 2" "$LOG"
need "$LOG" '^MakepadOS: epoch 0 slot 0 via UEFI$' "pass 2: the kernel did not take the machine for a UEFI boot"
need "$LOG" '^\[smp\] 8 of 8 cores online, all OsJit, identity map dropped$' "pass 2: not 8 cores online in OsJit"
need "$LOG" '^MAKEPADOS_SLICE0_PASS: cpus=8 ' "pass 2: missing the kernel verdict with 8 cores"
need "$LOG" '^\[nvme\] ns 1: no MakepadOS partition, read-only$' "pass 2: the driver did not refuse the SSD for having no MakepadOS partition"
need "$LOG" '^\[nvme\] 1 namespaces, [0-9]+ MiB, read-only$' "pass 2: the driver did not report the SSD read-only"
need "$LOG" '^\[store\] ramdisk: generation ' "pass 2: the store was not mounted from RAM"
need "$LOG" '^\[PASS\] nvme_identify_and_read_only_ok$' "pass 2: missing [PASS] nvme_identify_and_read_only_ok"
need "$LOG" '^MAKEPADOS_XHCI_MOCK_GATE_PASS: epoch=0 .* stop_releases=not_run$' "pass 2: the USB input script did not pass"
for t in $PLATFORM_TESTS gop_framebuffer_draw_ok dev_nvme_selftest_ok dev_r8125_selftest_ok dev_xhci_selftest_ok; do need "$LOG" "^\[PASS\] $t\$" "pass 2: missing [PASS] $t"; done
foreign_checks "pass 2" "$LOG"
echo "pass 2 ok: $(grep -c '^\[PASS\] ' "$LOG") [PASS] lines; 7 cores and 1 parked; the foreign SSD is byte for byte what it was"

# ---- Pass 3: the same machine with no serial port ----------------------------------------------
baremetal pass3 --no-serial
LOG="$SRC/pass3.log"
no_failures "$LOG"
[ "$RC" = 0 ] || fail "pass 3: without a serial port the monitor exited with status $RC: the kernel did not get through its self-tests"
if grep -Eq '^MakepadOS: |^\[PASS\] ' "$LOG"; then fail "pass 3: the kernel printed on a serial port the machine does not have"; fi
foreign_checks "pass 3" "$LOG"
# The console's screen: the self-test's banner and colour bars are on it.
test "$(wc -c < "$SRC/pass3.ppm")" -gt 921600 || fail "pass 3: the framebuffer dump is too small"
[ "$(tail -c +16 "$SRC/pass3.ppm" | tr -d '\000' | wc -c)" -gt 100000 ] || fail "pass 3: the framebuffer is blank"
echo "pass 3 ok: the self-tests passed with no serial line; the framebuffer holds the console's picture"

echo "MAKEPADOS_BAREMETAL_ALL_KVM_GATE_PASS: nvme=ok foreign_changed=0 ro_fallback=ok xhci=ok r8125_kexec=ok platform=ok"
