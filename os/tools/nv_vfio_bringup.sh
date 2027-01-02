#!/usr/bin/env bash
# Slice 3B/3D, Layer B: the NVIDIA driver (os/platforms/x86_64/nv) on a real Blackwell GPU (GB20x,
# sm_120), the same `NvDevice<PalNvTransport>` image the KVM gate runs on the Mock-Blackwell.
#
#   nv_vfio_bringup.sh --bdf 0000:01:00.0 --fw <signed gsp_gb20x.bin> [--out <dir>] [--ovmf <OVMF_CODE.fd>]
#                      [--esp-bus virtio|ide]
#       preflight, build, stage a UEFI boot folder, and boot it on QEMU q35 + OVMF with the GPU
#       passed through (vfio-pci behind a PCIe root port); the verdict is read from its console.
#       --esp-bus ide puts the boot folder on an IDE disk for an OVMF without a VirtIO driver
#   nv_vfio_bringup.sh --stage-only --fw <signed gsp_gb20x.bin> [--out <dir>]
#       build and stage the boot folder only (no device is looked at)
#   nv_vfio_bringup.sh --probe-fw <gsp_gb20x.bin>
#       read-only firmware check: ELF64 little-endian header, size, .fwversion (no device, no
#       build, no approval needed)
#   nv_vfio_bringup.sh --verdict <serial log>
#       the five hardware checkpoints from the target's serial console
#
# The boot folder (Option B): esp/EFI/BOOT/BOOTX64.EFI, esp/makepados.elf, esp/makepad-jit and
# esp/store.img; the UEFI loader passes the JIT image and the store (in RAM) to the kernel.
#
# Checkpoints (guest steps of relax_host/src/nv_bridge.rs, run when the disk holds /s3b/hw):
#   HW-1 hw_pci_bar_msix_ok             MCFG finds the GB20x, BAR0/BAR1/ReBAR, MSI-X entries
#   HW-2 hw_gsp_fmc_init_done_ok        Radix3 firmware load, GSP-FMC, CPU sequencer, INIT_DONE
#   HW-3 hw_gmmu_ce_dma_roundtrip_ok    4-level GPU VAS, copy engine 64 KiB H2D -> D2D -> D2H
#   HW-4 hw_qmdv5_sass_canary_ok        raw SM120 canary through QMDV05 and the doorbell
#   HW-5 hw_qmdv5_splash_vec_add_ok + hw_dma_teardown_zero_leak_and_rt_zero_ipis_ok
#        vec_add n=65537 bit-exact; five teardown cycles with no frame leak, no realtime IPIs
#
# Safety: this script never binds, unbinds or resets a device, never touches a GPU a driver
# other than vfio-pci holds, and refuses to run unless MAKEPADOS_NV_HW_APPROVED=yes says the
# operator reserved this machine and its GPU for the bring-up (never a shared build box). The
# operator hands the GPU to vfio-pci beforehand; QEMU then opens it through VFIO. Staging
# (--stage-only) and --verdict look at no device. The firmware is the operator's copy; it goes
# into the staged store image only, never into the repository. A signed firmware whose ABI the
# driver has no locked profile for stops at HW-2 with FirmwareAbiMismatch (fail closed).
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
fail() { echo "FAIL: $*" >&2; exit 1; }
usage() { sed -n '4,17p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }

BDF="" FW="" OUT="" VERDICT="" OVMF="" STAGE_ONLY=0 ESP_BUS="virtio" PROBE_FW=""
while [ $# -gt 0 ]; do
  case "$1" in
    --bdf) BDF="${2:-}"; shift 2 ;;
    --fw) FW="${2:-}"; shift 2 ;;
    --out) OUT="${2:-}"; shift 2 ;;
    --verdict) VERDICT="${2:-}"; shift 2 ;;
    --ovmf) OVMF="${2:-}"; shift 2 ;;
    --stage-only) STAGE_ONLY=1; shift ;;
    --esp-bus) ESP_BUS="${2:-}"; shift 2 ;;
    --probe-fw) PROBE_FW="${2:-}"; shift 2 ;;
    *) usage ;;
  esac
done

case "$ESP_BUS" in virtio|ide) ;; *) fail "--esp-bus takes virtio or ide" ;; esac

# --- read-only firmware probe (no device, no build, no approval: it only reads the file) -------
if [ -n "$PROBE_FW" ]; then
  test -r "$PROBE_FW" || fail "cannot read the firmware $PROBE_FW"
  case "$(readlink -f "$PROBE_FW")" in "$(readlink -f "$ROOT")"/*) fail "the firmware must live outside the repository" ;; esac
  # ELF magic, ELFCLASS64 (02), ELFDATA2LSB (01).
  ident="$(head -c 6 "$PROBE_FW" | od -An -tx1 | tr -d ' \n')"
  [ "$ident" = "7f454c460201" ] || fail "$PROBE_FW is no ELF64 little-endian image (ident $ident)"
  echo "probe-fw: $PROBE_FW is ELF64 little-endian, $(wc -c < "$PROBE_FW" | tr -d ' ') bytes"
  if command -v readelf > /dev/null 2>&1; then
    echo "probe-fw: sections: $(readelf -S -W "$PROBE_FW" 2>/dev/null | grep -cE '^ *\[ *[0-9]+\]' || true)"
    if readelf -S -W "$PROBE_FW" 2>/dev/null | grep -q ' \.fwversion '; then
      echo "probe-fw: .fwversion: $(readelf -p .fwversion "$PROBE_FW" 2>/dev/null | sed -n 's/^ *\[ *[0-9a-f]*\] *//p' | head -n 1)"
    else
      echo "probe-fw: no .fwversion section"
    fi
  elif command -v objcopy > /dev/null 2>&1; then
    tmp="$(mktemp /tmp/makepados_fwversion.XXXXXXXX)"
    if objcopy -O binary --only-section=.fwversion "$PROBE_FW" "$tmp" 2>/dev/null && [ -s "$tmp" ]; then
      echo "probe-fw: .fwversion: $(tr -d '\000' < "$tmp" | head -c 64)"
    else
      echo "probe-fw: no .fwversion section"
    fi
    rm -f "$tmp"
  else
    echo "probe-fw: neither readelf nor objcopy is on PATH; .fwversion not read (this script installs nothing)"
  fi
  exit 0
fi

# --- the verdict from a serial log -----------------------------------------------------------
if [ -n "$VERDICT" ]; then
  test -r "$VERDICT" || fail "cannot read $VERDICT"
  status=0
  check() {
    local id="$1"; shift
    local name
    for name in "$@"; do
      if ! grep -Eq "^\[PASS\] $name " "$VERDICT"; then
        echo "$id FAILED: $name"
        grep -E "^\[FAIL\] $name" "$VERDICT" || echo "  (no line for it: the run stopped before)"
        status=1
        return
      fi
    done
    echo "$id ok: $*"
  }
  check HW-1 hw_pci_bar_msix_ok
  check HW-2 hw_gsp_fmc_init_done_ok
  check HW-3 hw_gmmu_ce_dma_roundtrip_ok
  check HW-4 hw_qmdv5_sass_canary_ok
  check HW-5 hw_qmdv5_splash_vec_add_ok hw_dma_teardown_zero_leak_and_rt_zero_ipis_ok
  if [ "$status" -ne 0 ]; then
    echo "--- the driver's own lines (GSP logs on a failed boot) ---"
    grep -E '^\[nv\]' "$VERDICT" || true
    exit 1
  fi
  grep -E '^MAKEPADOS_SLICE3B_HW_PASS: ' "$VERDICT" || fail "every checkpoint passed but the verdict line is missing"
  exit 0
fi

# --- preflight ---------------------------------------------------------------------------------
[ -n "$FW" ] || usage
test -r "$FW" || fail "cannot read the firmware $FW"
case "$(readlink -f "$FW")" in "$(readlink -f "$ROOT")"/*) fail "the firmware must live outside the repository" ;; esac
[ "$(head -c 4 "$FW" | od -An -tx1 | tr -d ' \n')" = "7f454c46" ] || fail "$FW is no ELF image"
if [ "$STAGE_ONLY" -eq 0 ]; then
[ -n "$BDF" ] || usage
[ "${MAKEPADOS_NV_HW_APPROVED:-}" = "yes" ] || fail "set MAKEPADOS_NV_HW_APPROVED=yes only on a machine reserved and approved for GPU bring-up"
[ "$(uname -s)" = "Linux" ] || fail "the preflight reads Linux sysfs"
case "$BDF" in
  [0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f].[0-7]) ;;
  *) fail "--bdf takes a full address such as 0000:01:00.0" ;;
esac
DEV="/sys/bus/pci/devices/$BDF"
test -d "$DEV" || fail "no PCI function $BDF"
vendor="$(cat "$DEV/vendor")" class="$(cat "$DEV/class")" device="$(cat "$DEV/device")"
[ "$vendor" = "0x10de" ] || fail "$BDF is vendor $vendor, not NVIDIA"
case "$class" in 0x03*) ;; *) fail "$BDF is class $class, not a display controller" ;; esac
driver_of() { if [ -e "$1/driver" ]; then basename "$(readlink -f "$1/driver")"; else echo none; fi; }
driver="$(driver_of "$DEV")"
[ "$driver" = "vfio-pci" ] || fail "$BDF is held by '$driver'; hand it to vfio-pci yourself on the reserved machine (this script never unbinds a GPU)"
group="$(basename "$(readlink -f "$DEV/iommu_group")")"
test -e "/dev/vfio/$group" || fail "no /dev/vfio/$group: the IOMMU is off or vfio is not loaded"
for member in "$DEV"/iommu_group/devices/*; do
  d="$(driver_of "$member")"
  case "$d" in vfio-pci|none|pcieport) ;; *) fail "IOMMU group $group also holds $(basename "$member") under '$d'" ;; esac
done
QEMU="$(command -v qemu-system-x86_64 || true)"
[ -n "$QEMU" ] || fail "qemu-system-x86_64 is not installed (this script installs nothing)"
[ -r /dev/kvm ] && [ -w /dev/kvm ] || fail "/dev/kvm is not readable and writable"
if [ -z "$OVMF" ]; then
  for c in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/ovmf/OVMF_CODE.fd \
           /usr/share/edk2/x64/OVMF_CODE.4m.fd /usr/share/edk2/x64/OVMF_CODE.fd /usr/share/edk2-ovmf/x64/OVMF_CODE.fd \
           /usr/share/qemu/OVMF.fd /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF.fd; do
    case "$c" in *secboot*|*.ms.fd) continue ;; esac
    if [ -r "$c" ]; then OVMF="$c"; break; fi
  done
fi
[ -n "$OVMF" ] && [ -r "$OVMF" ] || fail "no OVMF firmware found; pass --ovmf <OVMF_CODE.fd> (this script installs nothing)"
OVMF_VARS=""
case "$(basename "$OVMF")" in
  *CODE*) OVMF_VARS="$(dirname "$OVMF")/$(basename "$OVMF" | sed 's/CODE/VARS/')"
          [ -r "$OVMF_VARS" ] || fail "no VARS template $OVMF_VARS beside $OVMF" ;;
esac
echo "preflight ok: $BDF $vendor:$device class $class, vfio-pci, IOMMU group $group, firmware $(wc -c < "$FW") bytes, OVMF $OVMF"
fi

# --- build and stage ---------------------------------------------------------------------------
(cd "$OS/platforms/x86_64/nv" && cargo test --release --target-dir "$OS/platforms/x86_64/nv/target")
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$OS/kernel/target/production")
(cd "$OS/platforms/x86_64/boot"     && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$OS/kvm_run/target")
(cd "$OS/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$OS/relax_host/target")
KERNEL="$OS/kernel/target/production/x86_64-unknown-none/release/makepados"
JIT="$OS/relax_host/target/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$OS/kvm_run/target/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  # A CARGO_BUILD_TARGET in the environment puts the host build under target/<triple>/release.
  VMM="$(find "$OS/kvm_run/target" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
EFI="$(find "$OS/platforms/x86_64/boot/target" -type f -name '*.efi' -path '*x86_64-unknown-uefi/release/*' | head -n 1)"
for f in "$KERNEL" "$JIT" "$VMM" "$EFI"; do test -f "$f" || fail "missing build output $f"; done

if [ -z "$OUT" ]; then OUT="$(mktemp -d /tmp/makepados_nv_hw.XXXXXXXX)"; fi
mkdir -p "$OUT/esp/EFI/BOOT"
cp "$EFI" "$OUT/esp/EFI/BOOT/BOOTX64.EFI"
cp "$KERNEL" "$OUT/esp/makepados.elf"
cp "$JIT" "$OUT/esp/makepad-jit"
DISK="$OUT/esp/store.img"
rm -f "$OUT/esp/store.img"
"$VMM" disk create "$DISK" 128
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /lib/firmware/nvidia/gsp_gb20x.bin "$FW"
printf 'hw\n' > "$OUT/hw"
"$VMM" disk put "$DISK" /s3b/hw "$OUT/hw"
echo "staged in $OUT/esp: EFI/BOOT/BOOTX64.EFI, makepados.elf, makepad-jit, store.img (std, firmware, /s3b/hw)"
if [ "$STAGE_ONLY" -eq 1 ]; then
  exit 0
fi

# --- launch ------------------------------------------------------------------------------------
# q35 + OVMF; the GPU behind its own PCIe root port, with a 64 GiB 64-bit MMIO window so OVMF
# can place a 32 GiB BAR1. QEMU opens the device through VFIO (it is already vfio-pci's); the
# guest's console goes to serial.log and the verdict is read from it.
if [ -n "$OVMF_VARS" ]; then
  cp "$OVMF_VARS" "$OUT/ovmf_vars.fd"
  FIRMWARE=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF" -drive "if=pflash,format=raw,unit=1,file=$OUT/ovmf_vars.fd")
else
  FIRMWARE=(-bios "$OVMF")
fi
if [ "$ESP_BUS" = "ide" ]; then
  ESP_DRIVE=(-drive "if=ide,format=raw,snapshot=on,file=fat:$OUT/esp")
else
  ESP_DRIVE=(-drive "if=virtio,format=raw,readonly=on,file=fat:$OUT/esp")
fi
LOG="$OUT/serial.log"
set +e
timeout 900 "$QEMU" \
  -machine q35,accel=kvm,kernel-irqchip=on -cpu host,kvm=on -smp 4 -m 8G \
  -no-reboot -net none -display none -vga none -serial stdio -monitor none \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -fw_cfg name=opt/ovmf/X-PciMmio64Mb,string=65536 \
  "${FIRMWARE[@]}" \
  "${ESP_DRIVE[@]}" \
  -device pcie-root-port,id=rp0,slot=0 \
  -device "vfio-pci,host=$BDF,bus=rp0" < /dev/null 2>&1 | tr -d '\r' > "$LOG"
rc="${PIPESTATUS[0]}"
set -e
echo "QEMU exited with $rc; console in $LOG"
exec bash "$0" --verdict "$LOG"
