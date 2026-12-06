#!/usr/bin/env bash
# MakepadOS Slice 0 end-to-end gate: builds the self-test kernel and the makepad-kvm monitor, boots
# the kernel on 4 vCPUs under /dev/kvm, pushes the same kernel over the serial line (a kexec
# from epoch 0 to epoch 1) and checks every self-test line, the verdict line and the
# framebuffer dump. Needs Linux x86_64 with read/write access to /dev/kvm.
#
# With DEVHUB_KEEP set, the serial log, the framebuffer picture and the kernel ELF are copied
# there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm not rw on $(hostname)" >&2; exit 2; }

# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
KERNEL_TARGET="$ROOT/os/makepad_os/kernel/target"
VMM_TARGET="$ROOT/os/makepad_os/kvm_run/target"
(cd "$ROOT/os/makepad_os/kernel"  && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
(cd "$ROOT/os/makepad_os/kvm_run" && cargo build --release --target-dir "$VMM_TARGET")

ELF="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
VMM="$VMM_TARGET/release/makepad-kvm"
# A caller that names a default build target gets the host binary one level down.
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$ELF" || { echo "ERROR: the kernel was not built under $KERNEL_TARGET" >&2; exit 2; }
LOG="/tmp/makepados_slice0_kvm.log"
FB="/tmp/makepados_slice0_fb.ppm"
rm -f /tmp/makepados_slice0_kvm.log /tmp/makepados_slice0_fb.ppm

keep_artifacts() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG" "$FB" "$ELF"; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
}
trap keep_artifacts EXIT

# pipefail: the monitor's exit status (0 pass, 1 fail, 2 timeout or setup error) is the
# pipeline's, not tee's.
"$VMM" --kernel "$ELF" --kexec-elf "$ELF" --cpus 4 --mem-mb 256 --timeout 15 --dump-fb "$FB" | tee "$LOG"

for t in \
  boot_gdt_idt_ok mm_buddy_and_slab_ok wx_dual_view_jit_emit_and_exec_ok \
  wx_write_to_rx_page_faults_cleanly smp_4_cores_online_ok futex_wake_cross_core_ok \
  rt_core_no_ipi_and_in_rt_mode_trap_ok gop_framebuffer_draw_ok kexec_hot_swap_ok; do
  grep -q "\[PASS\] $t" "$LOG" || { echo "MISSING PASS: $t" >&2; exit 1; }
done
grep -q "MAKEPADOS_SLICE0_PASS:.*kexec=ok epoch=1" "$LOG" || { echo "MISSING VERDICT LINE" >&2; exit 1; }
test "$(wc -c < "$FB")" -gt 921600 || { echo "FRAMEBUFFER DUMP TOO SMALL" >&2; exit 1; }
echo "kvm_test: all 9 self-tests passed, kexec epoch 0 -> 1 ok"
