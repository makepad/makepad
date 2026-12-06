#!/usr/bin/env bash
# MakepadOS Slice 1A end-to-end gate, on 4 vCPUs under /dev/kvm. Needs Linux x86_64 with
# read/write access to /dev/kvm and nothing else: the disk tool and the UDP client are
# subcommands of the makepad-kvm monitor this script builds.
#
# Run 1, storage across a kexec: the kernel formats a blank disk image, writes a key and a
# 2 MiB-aligned extent, is replaced by a pushed kernel (epoch 0 -> 1), and the new epoch
# reads both back bit for bit. The host then reads the store the guest made.
#
# Run 2, the network responder and the A/B commit: the image is staged for one trial boot of
# slot B and booted again with a UDP forward. The host sends Ping, ReadPstore, a source patch
# (the kernel's own image, 100 times the static reassembly buffer) and CommitSlot; the kernel
# checks each from its side, and the host reads the boot-slot record straight from the image's
# blocks 2 and 3: slot B active and confirmed.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
TOOLS="$ROOT/os/makepad_os/tools"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }

# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
KERNEL_TARGET="$ROOT/os/makepad_os/kernel/target"
PROD_TARGET="$ROOT/os/makepad_os/kernel/target/production"
VMM_TARGET="$ROOT/os/makepad_os/kvm_run/target"
(cd "$ROOT/os/makepad_os/kernel"  && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
(cd "$ROOT/os/makepad_os/kernel"  && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$ROOT/os/makepad_os/kvm_run" && cargo build --release --target-dir "$VMM_TARGET")

ELF="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
PROD_ELF="$PROD_TARGET/x86_64-unknown-none/release/makepados"
VMM="$VMM_TARGET/release/makepad-kvm"
# A caller that names a default build target gets the host binary one level down.
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$ELF" -a -f "$PROD_ELF" || { echo "ERROR: the kernels were not built under $KERNEL_TARGET" >&2; exit 2; }

DISK="/tmp/makepados_slice1a_disk.img"
LOG1="/tmp/makepados_slice1a_run1.log"
LOG2="/tmp/makepados_slice1a_run2.log"
SHOW="/tmp/makepados_slice1a_disk.txt"
OTA="/tmp/makepados_slice1a_ota.log"
PSTORE="/tmp/makepados_slice1a_pstore.txt"
rm -f /tmp/makepados_slice1a_disk.img /tmp/makepados_slice1a_run1.log /tmp/makepados_slice1a_run2.log \
  /tmp/makepados_slice1a_disk.txt /tmp/makepados_slice1a_ota.log /tmp/makepados_slice1a_pstore.txt

VMM_PID=""
finish() {
  # The monitor of run 2, if a failed check left it running.
  if [ -n "$VMM_PID" ] && kill -0 "$VMM_PID" 2>/dev/null; then kill "$VMM_PID" 2>/dev/null || true; fi
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG1" "$LOG2" "$SHOW" "$OTA" "$PSTORE"; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -f /tmp/makepados_slice1a_disk.img
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

# The kernel holds no SIMD or x87 instruction but the context switch's FXSAVE/FXRSTOR.
if command -v objdump >/dev/null; then
  bash "$TOOLS/check_no_simd.sh" "$ELF"
  bash "$TOOLS/check_no_simd.sh" "$PROD_ELF"
else
  echo "note: no objdump on this box; check_no_simd.sh was not run here"
fi

# ---- Run 1: makepad-store on virtio-blk, across a kexec --------------------------------------
"$VMM" disk create "$DISK" 64
# pipefail: the monitor's exit status (0 pass, 1 fail, 2 timeout or setup error) is the
# pipeline's, not tee's.
"$VMM" --kernel "$ELF" --kexec-elf "$ELF" --cpus 4 --mem-mb 256 --timeout 30 --disk "$DISK" | tee "$LOG1"
for t in \
  boot_gdt_idt_ok mm_buddy_and_slab_ok wx_dual_view_jit_emit_and_exec_ok \
  wx_write_to_rx_page_faults_cleanly smp_4_cores_online_ok futex_wake_cross_core_ok \
  rt_core_no_ipi_and_in_rt_mode_trap_ok gop_framebuffer_draw_ok kexec_hot_swap_ok \
  vmm_demand_paged_vma_and_large_heap_ok virtio_blk_store_write_ok virtio_net_arp_icmp_gateway_ok \
  virtio_blk_store_kexec_persistence_ok; do
  need "$LOG1" "\[PASS\] $t" "run 1: no PASS line for $t"
done
need "$LOG1" "MAKEPADOS_SLICE0_PASS:.*kexec=ok epoch=1" "run 1: no Slice 0 verdict line"
need "$LOG1" "MAKEPADOS_SLICE1A_KERNEL: vma=ok blk=ok store=kexec_ok net=gateway_ok epoch=1" "run 1: no Slice 1A kernel verdict line"

# The host mounts the store the guest formatted and wrote.
"$VMM" disk show "$DISK" | tee "$SHOW"
need "$SHOW" "^key: name=/test/epoch0 bytes=49 " "the host does not find the guest's key"
need "$SHOW" "^extent: id=0x7e57000000000001 start_block=[0-9]+ blocks=512 bytes=2097152 align_2m=1 " "the host does not find the guest's extent"
START_BLOCK="$(sed -n 's/^extent: id=0x7e57000000000001 start_block=\([0-9]*\) .*/\1/p' "$SHOW")"
test $((START_BLOCK % 512)) -eq 0 || fail "the extent starts at block $START_BLOCK, not on a 2 MiB boundary"
"$VMM" disk get "$DISK" /test/epoch0 | grep -q "^written by epoch 0, read back by the next kernel$" || fail "the host reads a different value for the guest's key"
need "$SHOW" "^boot_slot: none$" "run 1 left a boot-slot record nobody asked for"

# ---- Run 2: trial boot of slot B, UDP responder, CommitSlot -----------------------------------
"$VMM" disk boot-slot "$DISK" stage b 1 | tee -a "$SHOW"
"$VMM" --kernel "$ELF" --cpus 4 --mem-mb 256 --timeout 60 --disk "$DISK" --udp-fwd 19000:9000 > "$LOG2" 2>&1 &
VMM_PID=$!
# The kernel says when its network test is listening; nothing is sent before.
for _ in $(seq 1 400); do
  if grep -q "\[net-test\] waiting" "$LOG2" || ! kill -0 "$VMM_PID" 2>/dev/null; then break; fi
  sleep 0.05
done
grep -q "\[net-test\] waiting" "$LOG2" || { cat "$LOG2"; fail "run 2: the kernel never reached its network test"; }
ota() { "$VMM" ota --to 127.0.0.1:19000 --timeout-ms 500 --retries 20 "$@" | tee -a "$OTA"; }
ota ping
ota read-pstore "$PSTORE"
ota patch test/kernel.elf "$ELF"
ota commit-slot
CODE=0
wait "$VMM_PID" || CODE=$?
VMM_PID=""
cat "$LOG2"
test "$CODE" -eq 0 || fail "run 2: the monitor exited with status $CODE"

need "$OTA" "^ota_ack request=ping status=Ok " "no Ok answer to Ping"
need "$OTA" "^ota_ack request=read-pstore status=Ok " "no Ok answer to ReadPstore"
need "$PSTORE" "^\[BOOT\] epoch=0 slot=1 " "the crash log does not hold this boot's line"
need "$OTA" "^ota_ack request=patch status=Ok .* detail=$(wc -c < "$ELF" | tr -d ' ')$" "the source patch did not arrive whole"
need "$OTA" "^ota_ack request=commit-slot status=Ok .* detail=1$" "CommitSlot did not answer Ok with slot B"
for t in vmm_demand_paged_vma_and_large_heap_ok virtio_blk_store_cold_boot_persistence_ok virtio_net_arp_icmp_gateway_ok virtio_net_udp_ping_pstore_and_commit_slot_ok; do
  need "$LOG2" "\[PASS\] $t" "run 2: no PASS line for $t"
done
need "$LOG2" "MAKEPADOS_SLICE1A_KERNEL: vma=ok blk=ok store=cold_ok net=commit_ok epoch=0" "run 2: no Slice 1A kernel verdict line"

# The record as it lies on the disk, read without any of our own code: two copies, in blocks
# 2 and 3; the one with the higher sequence number counts. Bytes of a copy: magic 0..8 (the
# number 0x4D4B504346473031, "MKPCFG01", little-endian), active slot 12, pending slot 13,
# tries left 14, flags 15 (bit 1 = confirmed), sequence number 64..72.
BEST_SEQ=0
BEST_BLOCK=""
for block in 2 3; do
  base=$((block * 4096))
  if [ "$(od -An -tx8 -j "$base" -N 8 "$DISK" | tr -d ' ')" = "4d4b504346473031" ]; then
    seq_no="$(od -An -tu8 -j $((base + 64)) -N 8 "$DISK" | tr -d ' ')"
    if [ "$seq_no" -gt "$BEST_SEQ" ]; then BEST_SEQ="$seq_no"; BEST_BLOCK="$block"; fi
  fi
done
test -n "$BEST_BLOCK" || fail "no boot-slot record in blocks 2 and 3 of the image"
read -r ACTIVE PENDING TRIES FLAGS <<< "$(od -An -tu1 -j $((BEST_BLOCK * 4096 + 12)) -N 4 "$DISK")"
echo "raw boot-slot record: block=$BEST_BLOCK seq=$BEST_SEQ active=$ACTIVE pending=$PENDING tries=$TRIES flags=$FLAGS" | tee -a "$SHOW"
test "$ACTIVE" -eq 1 || fail "the record's active slot is $ACTIVE, not 1 (slot B)"
test $((FLAGS & 2)) -ne 0 || fail "the record's flags $FLAGS do not carry the confirmed bit"
test "$PENDING" -eq 1 -a "$TRIES" -eq 0 || fail "the record still has a pending trial (pending=$PENDING tries=$TRIES)"
"$VMM" disk show "$DISK" | tee -a "$SHOW"
need "$SHOW" "^boot_slot: seq=$BEST_SEQ copy=$BEST_BLOCK active=B pending=B tries=0 .* confirmed=yes " "makepad-kvm reads a different record than the raw bytes say"

echo "MAKEPADOS_SLICE1A_PASS: store_kexec=ok store_cold_boot=ok udp_ping=ok pstore=ok patch=ok commit_slot=ok lba23=B_confirmed"
