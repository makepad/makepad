#!/usr/bin/env bash
# Lane 5B gate: the xHCI driver on QEMU's emulated controller, q35 + OVMF + KVM.
#
#   qemu_test_xhci.sh
#
# The machine has one xHCI controller with a hub on root port 1 (a keyboard and a mouse on the
# hub's ports 1 and 2) and a second keyboard on root port 2. The self-test kernel boots through
# the UEFI loader, brings the four devices up and says so on the console. Its xHCI self-test
# then asks for input; this script types it into QEMU's monitor (a FIFO pair): key A, a pointer
# motion of (10, 5), the left button down and up. The kernel checks the events that arrive
# (key 30 down and up, REL_X 10, REL_Y 5, button 0x110 down and up), prints its verdict and
# ends through QEMU's isa-debug-exit (33 = pass).
#
# No GPU and no VFIO device is touched. QEMU and OVMF must already be installed: this script
# never installs anything; without them it exits 2 and names what is missing. OVMF_CODE (and
# OVMF_VARS for a split image) name a firmware outside the standard paths.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OS="$ROOT/os"
fail() { echo "FAIL: $*" >&2; exit 1; }

# --- preflight: what this host has (read only) -------------------------------------------------
missing=()
QEMU="$(command -v qemu-system-x86_64 || true)"
[ -n "$QEMU" ] || missing+=("qemu-system-x86_64 (not on PATH)")
[ -r /dev/kvm ] && [ -w /dev/kvm ] || missing+=("/dev/kvm (not readable and writable)")
command -v timeout > /dev/null || missing+=("timeout (coreutils)")
command -v mkfifo > /dev/null || missing+=("mkfifo (coreutils)")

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
  echo "qemu_test_xhci: this host cannot run the xHCI gate; missing:" >&2
  for m in "${missing[@]}"; do echo "  - $m" >&2; done
  echo "nothing was installed; install QEMU and OVMF on a test host yourself" >&2
  exit 2
fi
echo "preflight: $QEMU ($("$QEMU" --version | head -n 1)); firmware $ovmf_code${ovmf_vars:+ + $ovmf_vars}"

# --- build ---------------------------------------------------------------------------------------
ST_TARGET="$OS/kernel/target"
(cd "$OS/kernel" && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$ST_TARGET")
(cd "$OS/platforms/x86_64/boot"   && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
ST_KERNEL="$ST_TARGET/x86_64-unknown-none/release/makepados"
EFI="$OS/platforms/x86_64/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
for f in "$ST_KERNEL" "$EFI"; do test -f "$f" || fail "missing build output $f"; done

# --- stage the boot folder and the monitor's FIFO pair ----------------------------------------------
TMP="$(mktemp -d /tmp/makepados_xhci.XXXXXXXX)"
[ -n "$TMP" ] && [ -d "$TMP" ] || fail "mktemp gave no folder"
QPID=""
DRAIN=""
stop_qemu() {
  if [ -n "$QPID" ] && kill -0 "$QPID" 2> /dev/null; then
    kill "$QPID" 2> /dev/null || true
    wait "$QPID" 2> /dev/null || true
  fi
  QPID=""
  exec 3>&-
  if [ -n "$DRAIN" ]; then
    kill "$DRAIN" 2> /dev/null || true
    wait "$DRAIN" 2> /dev/null || true
  fi
  DRAIN=""
}
finish() {
  stop_qemu
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$TMP"/console*.log "$TMP"/monitor*.log; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  case "$TMP" in /tmp/makepados_xhci.*) rm -rf "$TMP" ;; esac
}
trap finish EXIT

mkdir -p "$TMP/esp/EFI/BOOT"
cp "$EFI" "$TMP/esp/EFI/BOOT/BOOTX64.EFI"
cp "$ST_KERNEL" "$TMP/esp/makepados.elf"
# QEMU reads its monitor commands from mon.in and writes its answers to mon.out.
mkfifo "$TMP/mon.in" "$TMP/mon.out"

if [ -n "$ovmf_vars" ]; then
  # launch() copies the pristine template here again before every start.
  OVMF_ARGS=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$ovmf_code"
             -drive "if=pflash,format=raw,unit=1,file=$TMP/ovmf_vars.fd")
else
  OVMF_ARGS=(-bios "$ovmf_code")
fi

# The boot folder is a virtual FAT disk on VirtIO; a firmware without VirtioBlkDxe gets it on IDE.
ESP_BUS=virtio
esp_drive() {
  if [ "$ESP_BUS" = virtio ]; then
    echo "if=virtio,format=raw,readonly=on,file=fat:$TMP/esp"
  else
    echo "if=ide,format=raw,snapshot=on,file=fat:$TMP/esp"
  fi
}

RAW="$TMP/console.raw"
# Starts QEMU in the background: the serial console in $RAW, the monitor on the FIFO pair
# (commands go to descriptor 3, the answers are drained into monitor.log so QEMU never waits
# for a reader).
launch() {
  if [ -n "$ovmf_vars" ]; then
    cp "$ovmf_vars" "$TMP/ovmf_vars.fd"
  fi
  : > "$RAW"
  cat "$TMP/mon.out" >> "$TMP/monitor.log" &
  DRAIN=$!
  exec 3<> "$TMP/mon.in"
  timeout 180 "$QEMU" \
    -machine q35,accel=kvm,kernel-irqchip=on -cpu host,kvm=on -smp 4 -m 1G \
    -no-reboot -net none -display none -vga none -serial stdio -monitor "pipe:$TMP/mon" \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -device qemu-xhci,id=x -device usb-hub,bus=x.0,port=1 -device usb-kbd,bus=x.0,port=1.1 \
    -device usb-mouse,bus=x.0,port=1.2 -device usb-kbd,bus=x.0,port=2 \
    "${OVMF_ARGS[@]}" \
    -drive "$(esp_drive)" < /dev/null > "$RAW" 2>&1 &
  QPID=$!
}
console() { tr -d '\r' < "$RAW"; }
# The console so far has a line that matches.
seen() {
  console > "$TMP/console.now"
  grep -Eq -- "$1" "$TMP/console.now"
}
# Waits until a console line matches, at most this many seconds; gives up at once when QEMU ended.
wait_line() {
  local deadline=$((SECONDS + $2))
  until seen "$1"; do
    if ! kill -0 "$QPID" 2> /dev/null; then
      seen "$1"
      return
    fi
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 0.2
  done
}
monitor() {
  echo "$1" >&3
  sleep 0.3
}
trap_report() {
  console > "$TMP/console.log"
  echo "--- the last console lines ---" >&2
  tail -n 40 "$TMP/console.log" >&2
  grep -E 'rip|cr2|\[PANIC\]|exception' "$TMP/console.log" | tail -n 10 >&2 || true
}
need() {
  grep -Eq -- "$1" "$TMP/console.log" || { trap_report; fail "$2"; }
}

# --- boot -----------------------------------------------------------------------------------------
launch
if ! wait_line '^MakepadOS: epoch' 60; then
  # The firmware never reached the loader: try the boot folder on IDE once.
  echo "the kernel never started with the ESP on VirtIO; retrying on IDE"
  stop_qemu
  console > "$TMP/console_virtio.log"
  ESP_BUS=ide
  launch
  wait_line '^MakepadOS: epoch' 60 || { trap_report; fail "the kernel never started (ESP on VirtIO, then IDE)"; }
fi

# --- the devices come up, then the scripted input ---------------------------------------------------
wait_line '^\[xhci\] hid keyboard ready' 90 || { trap_report; fail "no USB keyboard came up"; }
wait_line '^\[xhci\] hid mouse ready' 30 || { trap_report; fail "no USB mouse came up"; }
wait_line '^\[xhci\] selftest: waiting for scripted input$' 90 || { trap_report; fail "the xHCI self-test never asked for input"; }
monitor "sendkey a"
monitor "mouse_move 10 5"
monitor "mouse_button 1"
monitor "mouse_button 0"

set +e
wait "$QPID"
RC=$?
set -e
QPID=""
console > "$TMP/console.log"
LOG="$TMP/console.log"
echo "QEMU exited with $RC ($(wc -l < "$LOG") console lines, ESP on $ESP_BUS)"

# --- the verdict ------------------------------------------------------------------------------------
need '^MakepadOS: epoch 0 slot 0 via UEFI$' "the kernel did not report a UEFI boot in epoch 0 slot 0"
need '^\[xhci\] 1 controllers started$' "not exactly one xHCI controller was started"
need '^\[xhci\] hub ready: ' "the hub did not come up"
[ "$(grep -c '^\[xhci\] hid keyboard ready' "$LOG")" = 2 ] || { trap_report; fail "not both keyboards came up (one on the hub, one on a root port)"; }
[ "$(grep -c '^\[xhci\] hid mouse ready' "$LOG")" = 1 ] || { trap_report; fail "the hub's mouse did not come up exactly once"; }
need '^MAKEPADOS_XHCI_GATE_PASS: controllers=1 hub_children=2 kbd=ok mouse=ok$' "missing the xHCI gate verdict"
need '^\[PASS\] dev_xhci_selftest_ok$' "missing [PASS] dev_xhci_selftest_ok"
if grep -Eq '^\[(FAIL|PANIC)\]' "$LOG"; then
  grep -E '^\[(FAIL|PANIC)\]' "$LOG" >&2
  trap_report
  fail "a [FAIL] or [PANIC] line on the console"
fi
[ "$RC" = 33 ] || { trap_report; fail "QEMU exited with $RC, not 33 (isa-debug-exit pass)"; }

grep -E '^MAKEPADOS_XHCI_GATE_PASS: ' "$LOG" | tail -n 1
