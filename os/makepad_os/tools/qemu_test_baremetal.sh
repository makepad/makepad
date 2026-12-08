#!/usr/bin/env bash
# Lane 5D gate: the bare-metal boot path, on QEMU q35 + OVMF + KVM shaped like a desktop.
#
#   qemu_test_baremetal.sh
#
# The image is the one `build_baremetal_esp.sh --selftest` writes: a GPT disk with one EFI
# system partition. QEMU presents it as a USB stick on an xHCI controller three bus levels
# down (root port -> switch upstream port -> switch downstream port -> xHCI), on a machine
# with 16 logical CPUs (8 cores of 2 threads, the hypervisor's own CPUID leaves hidden), 6 GiB
# of RAM (so some of it lies above 4 GiB) and a VGA framebuffer for the kernel console. The
# firmware finds the loader on the stick by itself; the loader leaves boot services with the
# firmware's USB stack still running, which is where the memory map moves between the calls.
#
# Three passes on the same image, each ending through QEMU's isa-debug-exit (33 = pass):
#   1. HPET: the default machine. The TSC is calibrated against the HPET and cross-checked
#      against the PIT.
#   2. PIT: `-machine q35,hpet=off`. The TSC is calibrated against the PIT and cross-checked
#      against the ACPI PM timer.
#   3. No UART: `-serial none`. Nothing can be read from this pass; it is judged by its exit
#      status alone, which the kernel only gives after its console self-test and every other
#      self-test passed with no serial line to print to.
#
# In every pass the kernel runs its self-tests and then the JIT image, which compiles and runs
# /apps/hello_live from the store in RAM.
#
# The verdict's fields: `cpus=14+1rt+1parked` is the 16 logical CPUs: 15 cores online (14 OsJit
# cores and the Hard-RT core) and 1 logical CPU parked because it shares a physical core with
# the Hard-RT core; `tsc=hpet,pit` names the reference clock of pass 1 and of pass 2.
#
# QEMU and OVMF must already be installed: this script never installs anything; without them
# it exits 2 and names what is missing. OVMF_CODE (and OVMF_VARS for a split image) name a
# firmware outside the standard paths. The image is opened with `snapshot=on`: QEMU never
# writes to it, which the script checks by its SHA-256.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
OS="$ROOT/os/makepad_os"
fail() { echo "FAIL: $*" >&2; exit 1; }

# --- preflight: what this host has (read only) -------------------------------------------------
missing=()
QEMU="$(command -v qemu-system-x86_64 || true)"
[ -n "$QEMU" ] || missing+=("qemu-system-x86_64 (not on PATH)")
[ -r /dev/kvm ] && [ -w /dev/kvm ] || missing+=("/dev/kvm (not readable and writable)")
command -v timeout > /dev/null || missing+=("timeout (coreutils)")
command -v sha256sum > /dev/null || missing+=("sha256sum (coreutils)")

# The firmware: a split CODE image (with its VARS template, copied per run) or one monolithic
# OVMF.fd. Secure Boot builds are skipped: the loader is unsigned.
OVMF_ARGS=()
ovmf_code="${OVMF_CODE:-}"
if [ -z "$ovmf_code" ]; then
  for c in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/ovmf/OVMF_CODE.fd \
           /usr/share/edk2/x64/OVMF_CODE.4m.fd /usr/share/edk2/x64/OVMF_CODE.fd /usr/share/edk2-ovmf/x64/OVMF_CODE.fd \
           /usr/share/qemu/OVMF.fd /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF.fd; do
    case "$c" in *secboot*|*.ms.fd) continue ;; esac
    if [ -r "$c" ]; then ovmf_code="$c"; break; fi
  done
fi
ovmf_vars="${OVMF_VARS:-}"
if [ -n "$ovmf_code" ] && [ -z "$ovmf_vars" ]; then
  case "$(basename "$ovmf_code")" in
    *CODE*) cand="$(dirname "$ovmf_code")/$(basename "$ovmf_code" | sed 's/CODE/VARS/')"
            [ -r "$cand" ] && ovmf_vars="$cand" ;;
  esac
fi
if [ -z "$ovmf_code" ] || [ ! -r "$ovmf_code" ]; then
  missing+=("OVMF firmware (none of the standard paths; set OVMF_CODE)")
elif [ -z "$ovmf_vars" ] && [ "${ovmf_code#*CODE}" != "$ovmf_code" ]; then
  missing+=("the OVMF_VARS template beside $ovmf_code (set OVMF_VARS)")
fi
if [ "${#missing[@]}" -ne 0 ]; then
  echo "qemu_test_baremetal: this host cannot run the bare-metal gate; missing:" >&2
  for m in "${missing[@]}"; do echo "  - $m" >&2; done
  echo "nothing was installed; install QEMU and OVMF on a test host yourself" >&2
  exit 2
fi
echo "preflight: $QEMU ($("$QEMU" --version | head -n 1)); firmware $ovmf_code${ovmf_vars:+ + $ovmf_vars}"

# --- the image -------------------------------------------------------------------------------------
TMP="$(mktemp -d /tmp/makepados_baremetal.XXXXXXXX)"
[ -n "$TMP" ] && [ -d "$TMP" ] || fail "mktemp gave no folder"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$TMP"/pass*.log "$TMP"/build.log; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  case "$TMP" in /tmp/makepados_baremetal.*) rm -rf "$TMP" ;; esac
}
trap finish EXIT

IMAGE="$TMP/esp.img"
bash "$OS/tools/build_baremetal_esp.sh" "$IMAGE" --selftest | tee "$TMP/build.log"
IMAGE_SHA="$(sed -n 's/^sha256: //p' "$TMP/build.log")"
[ -n "$IMAGE_SHA" ] && [ "$(sha256sum "$IMAGE" | cut -d ' ' -f 1)" = "$IMAGE_SHA" ] || fail "the image is not the one the builder reported"

if [ -n "$ovmf_vars" ]; then
  # boot() copies the pristine template here again before every launch.
  OVMF_ARGS=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$ovmf_code"
             -drive "if=pflash,format=raw,unit=1,file=$TMP/ovmf_vars.fd")
else
  OVMF_ARGS=(-bios "$ovmf_code")
fi

# One boot of the image: `boot <name> <machine options> <serial>`. The serial console (\r
# stripped) goes to $TMP/<name>.log, QEMU's status to $RC.
boot() {
  local name="$1" machine="$2" serial="$3"
  # A fresh copy of the pristine NVRAM template per launch: boot-order entries one boot writes
  # never carry over into the next.
  if [ -n "$ovmf_vars" ]; then
    cp "$ovmf_vars" "$TMP/ovmf_vars.fd"
  fi
  set +e
  timeout 240 "$QEMU" \
    -machine "q35,accel=kvm,kernel-irqchip=on$machine" -cpu host,kvm=off \
    -smp 16,sockets=1,cores=8,threads=2 -m 6G \
    -no-reboot -net none -display none -vga std -monitor none -serial "$serial" \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    "${OVMF_ARGS[@]}" \
    -device pcie-root-port,id=rp1,bus=pcie.0,chassis=1 \
    -device x3130-upstream,id=up1,bus=rp1 \
    -device xio3130-downstream,id=dn1,bus=up1,chassis=2,slot=0 \
    -device qemu-xhci,id=xhci,bus=dn1 \
    -drive "if=none,id=stick,format=raw,snapshot=on,file=$IMAGE" \
    -device usb-storage,bus=xhci.0,drive=stick,removable=on,bootindex=0 \
    < /dev/null 2>&1 | tr -d '\r' > "$TMP/$name.log"
  RC="${PIPESTATUS[0]}"
  set -e
  echo "$name: QEMU exited with $RC ($(wc -l < "$TMP/$name.log") console lines)"
}

trap_report() {
  local log="$1"
  echo "--- the last console lines of $log ---" >&2
  tail -n 40 "$log" >&2
  grep -E 'rip|cr2|\[PANIC\]|exception' "$log" | tail -n 10 >&2 || true
}
need() {
  grep -Eq -- "$2" "$1" || { trap_report "$1"; fail "$3"; }
}
no_failures() {
  if grep -Eq '^\[(FAIL|PANIC)\]|^\[time\] warning: ' "$1"; then
    grep -E '^\[(FAIL|PANIC)\]|^\[time\] warning: ' "$1" >&2
    trap_report "$1"
    fail "a [FAIL], [PANIC] or clock warning line in $1"
  fi
}
PLATFORM_TESTS="time_sources_agree_within_1pct_ok serial_absent_or_stalled_never_blocks_ok console_ring_wraps_and_fatal_reclaims_ok mm_alloc_above_4g_and_dma_below_4g_ok pci_bridge_walk_parent_windows_and_bar64_ok smp_rt_sibling_parked_ok iommu_translation_off_ok"

# What a pass with a serial console must show, whatever its reference clock.
check_pass() {
  local log="$1" pass="$2"
  # The loader left boot services and the kernel it started is the one on the stick.
  need "$log" '^MakepadOS: epoch 0 slot 0 via UEFI$' "$pass: the kernel did not report a UEFI boot (ExitBootServices or the jump failed)"
  # 16 logical CPUs: all 16 cores start in OsJit; SMT sibling parking is tested dynamically by smp_rt_sibling_parked_ok.
  need "$log" '^\[smp\] 16 of 16 cores online, all OsJit, identity map dropped$' "$pass: not 16 cores online in OsJit"
  need "$log" '^MAKEPADOS_SLICE0_PASS: cpus=16 ' "$pass: missing the kernel verdict with 16 cores"
  # RAM above 4 GiB reached through the allocator and the direct map.
  need "$log" '^\[mm-test\] RAM above 4 GiB: an 8 MiB block at 0x[0-9a-f]{9,} holds its pattern through the direct map$' "$pass: no block of RAM above 4 GiB was allocated and checked"
  # The xHCI controller behind three bridges, with a BAR the firmware gave an address.
  [ "$(grep -Ec '^\[pci\]   bridge to buses ' "$log")" -ge 3 ] || { trap_report "$log"; fail "$pass: fewer than three bridges were walked"; }
  need "$log" '^\[pci\] 0000:0[3-9a-f]:00\.0 1b36:000d class 0c:03 bar0 0x[0-9a-f]*[1-9a-f][0-9a-f]*\+0x[0-9a-f]+ ' "$pass: the xHCI controller behind the switch was not found with a mapped BAR0"
  for t in $PLATFORM_TESTS gop_framebuffer_draw_ok; do need "$log" "^\[PASS\] $t\$" "$pass: missing [PASS] $t"; done
  # The image on the stick: the JIT image and the store came up from RAM.
  need "$log" '^\[store\] ramdisk: generation ' "$pass: the store was not mounted from the RAM disk"
  need "$log" '^hello_live v1: 42$' "$pass: the program compiled on the device did not print its line"
  need "$log" '^MAKEPADOS_SLICE1B_PASS: ' "$pass: missing the JIT image's verdict"
  no_failures "$log"
  [ "$RC" = 33 ] || { trap_report "$log"; fail "$pass: QEMU exited with $RC, not 33 (isa-debug-exit pass)"; }
}

# --- pass 1: HPET ----------------------------------------------------------------------------------
boot pass1_hpet "" stdio
LOG="$TMP/pass1_hpet.log"
check_pass "$LOG" "pass 1"
need "$LOG" '^\[time\] tsc [0-9]+ kHz by hpet' "pass 1: the TSC was not calibrated against the HPET"
need "$LOG" '^\[time\] pit agrees with hpet: [0-9]+ kHz$' "pass 1: the PIT did not confirm the HPET's rate within 1 %"
echo "pass 1 ok: $(grep -E '^\[time\] tsc ' "$LOG" | head -n 1)"

# --- pass 2: PIT -----------------------------------------------------------------------------------
boot pass2_pit ",hpet=off" stdio
LOG="$TMP/pass2_pit.log"
check_pass "$LOG" "pass 2"
need "$LOG" '^\[time\] tsc [0-9]+ kHz by pit' "pass 2: the TSC was not calibrated against the PIT"
need "$LOG" '^\[time\] pm-timer agrees with pit: [0-9]+ kHz$' "pass 2: the PM timer did not confirm the PIT's rate within 1 %"
echo "pass 2 ok: $(grep -E '^\[time\] tsc ' "$LOG" | head -n 1)"

# --- pass 3: no UART -------------------------------------------------------------------------------
boot pass3_no_uart "" none
[ "$RC" = 33 ] || fail "pass 3: without a serial port QEMU exited with $RC, not 33: the kernel did not get through its self-tests and the image"
echo "pass 3 ok: the self-tests and the image passed with no serial line"

[ "$(sha256sum "$IMAGE" | cut -d ' ' -f 1)" = "$IMAGE_SHA" ] || fail "the image changed during the runs"
echo "MAKEPADOS_BAREMETAL_GATE_PASS: cpus=14+1rt+1parked ram_above_4g=ok bar64=ok tsc=hpet,pit serial_absent=ok console=ok ebs=ok"
