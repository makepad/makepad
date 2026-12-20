#!/usr/bin/env bash
# End-to-end KVM gate for bare-metal x86_64 MakepadOS bring-up + Desk Link + safety loop:
#
#   Pass A: boot_node_makepados.sh --dry-run + build_baremetal_esp.sh --desklink --subdir
#           verifies the non-destructive \EFI\makepados\ staging bundle + ESP image layout.
#   Pass B: Return-to-Linux failsafe watchdog keepalive + expiry reboot under KVM:
#           boots with `watchdog_secs=4`, proves `ota ping` feeds the watchdog past 4s,
#           then stops pinging and verifies automatic port-0xCF9 hardware reboot!
#   Pass C: Production Desk Link (without /s2c/verify) + TLS 1.3 + H.264 Annex-B IDR/P
#           + pointer/keyboard input + UDP `ota kexec` (epoch 0 -> epoch 1) + `ota reboot`!
#   Pass D: (when QEMU + OVMF are installed) UEFI boot loading ONLY from \EFI\makepados\
#           (zero MakepadOS files at ESP root \) including makepados.net propagation!
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
TOOLS="$OS/tools"
WM="$OS/wm"
DESK="$OS/desklink"
test -r /dev/kvm && test -w /dev/kvm || { echo "a writable /dev/kvm is required" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
for tool in python3 openssl; do command -v "$tool" >/dev/null || fail "missing $tool"; done

SRC="$(mktemp -d /tmp/makepados_desklink_e2e.XXXXXXXX)"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  case "$SRC" in /tmp/makepados_desklink_e2e.*) rm -rf -- "$SRC" ;; esac
}
trap finish EXIT

# --- Build viewers + MakepadOS binaries ----------------------------------------------------------
cargo build --release -p makepad-desk-link --features drive --bin desk-link-probe --bin desk-link-drive
host_tool() {
  local base="${CARGO_TARGET_DIR:-$ROOT/target}"
  if [ -x "$base/release/$1" ]; then echo "$base/release/$1"; return; fi
  find "$base" -maxdepth 3 -type f -path "*/release/$1" -executable -print -quit
}
PROBE="$(host_tool desk-link-probe)"
DRIVE="$(host_tool desk-link-drive)"
test -x "$PROBE" && test -x "$DRIVE" || fail "viewer binaries missing after build"

PROD_TARGET="$OS/kernel/target/production"
VMM_TARGET="$OS/kvm_run/target"
JIT_TARGET="$OS/jit_host/target"
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$OS/platforms/x86_64/boot"     && cargo build --release --target x86_64-unknown-uefi --target-dir "$OS/platforms/x86_64/boot/target")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$OS/jit_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
EFI="$OS/platforms/x86_64/boot/target/x86_64-unknown-uefi/release/BOOTX64.efi"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-jit"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
for f in "$KERNEL" "$EFI" "$JIT" "$VMM"; do test -f "$f" || fail "missing build output $f"; done

# --- Generate ephemeral fleet credentials for KVM test -------------------------------------------
python3 -I - "$SRC" <<'PY'
import os, pathlib, subprocess, sys, time
directory = pathlib.Path(sys.argv[1])

def openssl(*args, data=None):
    return subprocess.run(["openssl", *args], input=data, stdout=subprocess.PIPE, check=True).stdout

def tlv(data, tag):
    if data[0] != tag:
        raise ValueError(f"expected ASN.1 tag {tag}")
    size, offset = data[1], 2
    if size & 128:
        count = size & 127
        size = int.from_bytes(data[offset:offset+count], "big")
        offset += count
    return data[offset:offset+size], data[offset+size:]

def key(name):
    pem = directory / (name + ".pem")
    openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", pem)
    der = openssl("ec", "-in", pem, "-outform", "DER")
    body, _ = tlv(der, 48)
    _, body = tlv(body, 2)
    scalar, _ = tlv(body, 4)
    spki, _ = tlv(openssl("ec", "-in", pem, "-pubout", "-outform", "DER"), 48)
    _, spki = tlv(spki, 48)
    bits, _ = tlv(spki, 3)
    return bits[1:], scalar

root, _ = key("root")
expiry = int(time.time()) + 86400
for folder, name, role, bound in [("guest", "makepados-node", "node", "-"), ("viewer", "test-admin", "device", "0a000202")]:
    public, scalar = key(folder)
    path = directory / folder
    path.mkdir()
    fields = [name, role, str(expiry), bound, public.hex()]
    sig = openssl("dgst", "-sha256", "-sign", directory/"root.pem", data=("mkid1 cred|"+"|".join(fields)).encode())
    body, _ = tlv(sig, 48)
    r, rest = tlv(body, 2)
    s, rest = tlv(rest, 2)
    raw = b"".join(int.from_bytes(n, "big").to_bytes(32, "big") for n in (r, s))
    (path/"root.pub").write_text(root.hex()+"\n")
    (path/"id.key").write_text((public+scalar).hex()+"\n")
    os.chmod(path/"id.key", 0o600)
    (path/"id.cred").write_text(".".join(["mkid1", *fields, raw.hex()])+"\n")
PY

# --- Pass A: boot_node_makepados.sh --dry-run + build_baremetal_esp.sh --desklink --subdir -------
echo "=== Pass A: staging dry-run and subdir ESP image ==="
bash "$TOOLS/boot_node_makepados.sh" --dry-run \
  --out-dir "$SRC/stage" \
  --fleet-dir "$SRC/guest" \
  --ip 192.0.2.10/24 --gw 192.0.2.1 --watchdog-secs 120 > "$SRC/pass_a_stage.log"
for f in BOOTX64.EFI makepados.elf makepad-jit store.img makepados.net; do
  test -f "$SRC/stage/EFI/makepados/$f" || fail "Pass A: missing $f in staged EFI/makepados/"
done
grep -q "ip=192.0.2.10/24 gw=192.0.2.1 watchdog_secs=120" "$SRC/stage/EFI/makepados/makepados.net" \
  || fail "Pass A: unexpected makepados.net content"

printf 'ip=192.0.2.10/24 gw=192.0.2.1\n' > "$SRC/target.net"
bash "$TOOLS/build_baremetal_esp.sh" "$SRC/desklink_subdir.img" \
  --desklink --fleet-dir "$SRC/guest" --net "$SRC/target.net" --watchdog-secs 120 --subdir \
  > "$SRC/pass_a_esp.log"
"$VMM" disk esp show "$SRC/desklink_subdir.img" > "$SRC/pass_a_esp_show.log"
grep -q '\\EFI\\makepados\\BOOTX64.EFI' "$SRC/pass_a_esp_show.log" || fail "Pass A: missing subdir BOOTX64.EFI"
grep -q '\\EFI\\makepados\\makepados.net' "$SRC/pass_a_esp_show.log" || fail "Pass A: missing subdir makepados.net"
if grep -Eq '^\\(makepados\.elf|makepad-jit|store\.img|makepados\.net) ' "$SRC/pass_a_esp_show.log"; then
  fail "Pass A: subdir ESP unexpectedly wrote files at root \\"
fi
grep -E '^(bundle_dir|net_cfg|mode|  BOOTX64|  makepados|  makepad-jit|  store|total_size):?' "$SRC/pass_a_stage.log" || true
echo "pass_a_staging_and_subdir_esp_ok"

# Build reusable production Desk Link store disk (NO /s2c/verify -> exercises bare-metal path!).
DISK="$SRC/desklink_prod.img"
"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /apps/host_api/src/lib.rs "$WM/domain/host_api.rs"
"$VMM" disk put "$DISK" "/apps/host_api/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
for f in surface input font8x16; do
  "$VMM" disk put "$DISK" "/apps/host_api/src/$f.rs" "$WM/src/$f.rs"
done
"$VMM" disk put "$DISK" /apps/makepad_wm/src/main.rs "$WM/domain/main.rs"
"$VMM" disk put "$DISK" "/apps/makepad_wm/src/input_abi.rs" "$ROOT/os/abi/src/wm.rs"
for f in font8x16 surface input compositor; do
  "$VMM" disk put "$DISK" "/apps/makepad_wm/src/$f.rs" "$WM/src/$f.rs"
done
for app in demo_live demo_input; do
  "$VMM" disk put "$DISK" "/apps/$app/src/main.rs" "$WM/domain/$app.rs"
done
for module in tcp crypto tls13; do
  "$VMM" disk put "$DISK" "/apps/makepad_net/src/$module.rs" "$OS/net/src/$module.rs"
done
"$VMM" disk put "$DISK" /apps/makepad_net/src/main.rs "$OS/net/domain/main.rs"
for module in encoder h264_ipcm wire fleet_auth server; do
  "$VMM" disk put "$DISK" "/apps/desklink_srv/src/$module.rs" "$DESK/src/$module.rs"
done
"$VMM" disk put "$DISK" /apps/desklink_srv/src/main.rs "$DESK/domain/main.rs"
for f in root.pub id.key id.cred; do
  "$VMM" disk put "$DISK" "/etc/fleet/$f" "$SRC/guest/$f"
done

# --- Pass B & Pass C: Watchdog failsafe + Full Desk Link + kexec + reboot under KVM --------------
export MAKEPAD_FLEET_DIR="$SRC/viewer"
export GST_PLUGIN_FEATURE_RANK="avdec_h264:MAX"
python3 -I -u - "$SRC" "$VMM" "$KERNEL" "$JIT" "$DISK" "$PROBE" "$DRIVE" <<'PY'
import pathlib, queue, re, subprocess, sys, threading, time

src = pathlib.Path(sys.argv[1])
vmm, kernel, jit, disk, probe, drive = sys.argv[2:]

def run(*cmd, timeout=90):
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
    text = p.stdout.decode(errors="replace")
    print(text, end="")
    p.check_returncode()
    return text

def require(text, pat):
    m = re.search(pat, text, re.MULTILINE)
    if not m:
        raise RuntimeError(f"missing expected pattern {pat!r}")
    return m

def start_vm(args, log_name):
    vm = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    q = queue.Queue()
    def pump():
        with (src / log_name).open("wb") as out:
            for line in vm.stdout:
                out.write(line)
                txt = line.decode(errors="replace").rstrip()
                print(txt)
                q.put(txt)
        q.put(None)
    t = threading.Thread(target=pump, daemon=True)
    t.start()
    return vm, q, t

def wait_for(q, pat, timeout=120):
    end = time.monotonic() + timeout
    while True:
        left = max(0.05, end - time.monotonic())
        line = q.get(timeout=left)
        if line is None:
            raise RuntimeError(f"guest exited before {pat!r}")
        if "[FAIL]" in line or "[PANIC]" in line:
            raise RuntimeError(f"guest failure line before {pat!r}: {line}")
        m = re.search(pat, line)
        if m:
            return m

# === Pass B: Watchdog keepalive + expiry auto-reboot ===
print("=== Pass B: return-to-Linux failsafe watchdog keepalive + expiry ===")
vm, q, t = start_vm([
    vmm, "--kernel", kernel, "--cpus", "2", "--mem-mb", "256",
    "--watchdog-secs", "4",
    "--udp-fwd", "19100:9000", "--expect-reboot", "--timeout", "30",
], "pass_b_watchdog.log")
try:
    wait_for(q, r"\[watchdog\] return-to-Linux failsafe armed: 4s", timeout=20)
    wait_for(q, r"\[net-safe\] thread \d+ answers on UDP port 9000", timeout=20)
    armed_at = time.monotonic()
    # Feed watchdog twice via authenticated UDP ping so guest stays alive past 4s!
    time.sleep(1.5)
    ack1 = run(vmm, "ota", "--to", "127.0.0.1:19100", "--timeout-ms", "1500", "--retries", "3", "ping")
    require(ack1, r"ota_ack request=ping status=Ok")
    time.sleep(2.0)
    ack2 = run(vmm, "ota", "--to", "127.0.0.1:19100", "--timeout-ms", "1500", "--retries", "3", "ping")
    require(ack2, r"ota_ack request=ping status=Ok")
    time.sleep(1.5)
    assert vm.poll() is None, "watchdog fired early despite ping keepalives!"
    assert time.monotonic() - armed_at > 4.5
    # Now stop pinging and verify watchdog expires and triggers clean port-0xCF9 reboot.
    wait_for(q, r"\[WATCHDOG\] return-to-Linux failsafe expired after 4s; rebooting", timeout=15)
    rc = vm.wait(timeout=15)
    assert rc == 0, f"Pass B: expected clean reboot exit 0, got {rc}"
    print("pass_b_watchdog_keepalive_and_auto_reboot_ok")
finally:
    if vm.poll() is None:
        vm.kill()
        vm.wait()
    t.join(timeout=5)

# === Pass C: Production Desk Link + TLS 1.3 + H.264 + input + ota kexec + ota reboot ===
print("=== Pass C: production Desk Link + input + ota kexec + ota reboot ===")
vm, q, t = start_vm([
    vmm, "--kernel", kernel, "--initrd", jit, "--cpus", "4", "--mem-mb", "512",
    "--disk", disk, "--udp-fwd", "19101:9000", "--tcp-fwd", "18890:8790",
    "--expect-reboot", "--timeout", "240",
], "pass_c_desklink.log")
try:
    wait_for(q, r"\[s2c\] ready: desklink on 8790", timeout=120)
    probe_out = run(probe, "127.0.0.1:18890", "--h264only", "--420", "--input", "--secs", "2")
    require(probe_out, r"desktop makepados-node \(node\)")
    require(probe_out, r"welcome from makepados-node: screen 0 of 1 \(\[640, 480\]\), input true")
    require(probe_out, r"bitstream OK: SPS profile_idc 66")
    require(probe_out, r"0 pictures before a key frame, 0 key frames without SPS/PPS/IDR, 0 wrong key flags")
    require(probe_out, r"pointer -> cursor round trip median [\d.]+ ms over [1-9]\d* moves")
    pics, keys = map(int, require(probe_out, r"probe: (\d+) pictures \((\d+) key\)").groups())
    assert pics > keys >= 1, (pics, keys)

    drive_out = run(drive, "127.0.0.1:18890", "info", ",", "click", "482", "260", ",", "type", "HI", ",", "wait", "250")
    wait_for(q, r'\[demo_input\] focused=true click=\(160,216\) text="HI"', timeout=30)
    print("pass_c_desklink_tls13_h264_and_input_ok")

    # Verify epoch 0 -> UDP ota kexec -> epoch 1 -> Desk Link back up -> UDP ota reboot!
    ping0 = run(vmm, "ota", "--to", "127.0.0.1:19101", "--timeout-ms", "2000", "--retries", "5", "ping")
    require(ping0, r"ota_ack request=ping status=Ok .* epoch=0 ")
    kexec_out = run(vmm, "ota", "--to", "127.0.0.1:19101", "--timeout-ms", "5000", "--retries", "5", "kexec", kernel)
    require(kexec_out, r"ota_ack request=kexec status=Ok")
    wait_for(q, r"MakepadOS: epoch 1 slot 0", timeout=60)
    wait_for(q, r"\[s2c\] ready: desklink on 8790", timeout=120)
    ping1 = run(vmm, "ota", "--to", "127.0.0.1:19101", "--timeout-ms", "2000", "--retries", "5", "ping")
    require(ping1, r"ota_ack request=ping status=Ok .* epoch=1 ")
    print("pass_c_udp_ota_kexec_epoch1_desklink_ok")

    reboot_out = run(vmm, "ota", "--to", "127.0.0.1:19101", "--timeout-ms", "2000", "--retries", "5", "reboot")
    require(reboot_out, r"ota_ack request=reboot status=Ok")
    rc = vm.wait(timeout=20)
    assert rc == 0, f"Pass C: expected clean ota reboot exit 0, got {rc}"
    print("pass_c_udp_ota_reboot_clean_exit_ok")
finally:
    if vm.poll() is None:
        vm.kill()
        vm.wait()
    t.join(timeout=5)
PY

# --- Pass D: OVMF UEFI boot from \EFI\makepados\ ONLY (zero files at ESP root \) ----------------
QEMU="$(command -v qemu-system-x86_64 || true)"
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

PASS_D_STATUS="skipped_no_ovmf"
if [ -n "$QEMU" ] && [ -n "$ovmf_code" ] && [ -r "$ovmf_code" ]; then
  echo "=== Pass D: OVMF UEFI subdir boot (\\EFI\\makepados\\ only, empty root \\) ==="
  mkdir -p "$SRC/uefi_esp/EFI/BOOT" "$SRC/uefi_esp/EFI/makepados"
  cp "$EFI" "$SRC/uefi_esp/EFI/BOOT/BOOTX64.EFI"
  cp "$KERNEL" "$SRC/uefi_esp/EFI/makepados/makepados.elf"
  cp "$JIT" "$SRC/uefi_esp/EFI/makepados/makepad-jit"
  printf 'ip=192.0.2.10/24 gw=192.0.2.1 watchdog_secs=0\n' > "$SRC/uefi_esp/EFI/makepados/makepados.net"

  printf 'uefi\n' > "$SRC/uefi_verify"
  U_STORE="$SRC/uefi_esp/EFI/makepados/store.img"
  "$VMM" disk create "$U_STORE" 32
  "$VMM" disk format "$U_STORE" > /dev/null
  "$VMM" disk pack-std "$U_STORE" "$ROOT/libs/relax/compiler/std"
  cat > "$SRC/hello_uefi.rs" <<'EOF'
fn main() {
    let values: Vec<u32> = (1..=6).collect();
    let sum: u32 = values.iter().map(|value| value * 2).sum();
    println!("hello_live v1: {}", sum);
}
EOF
  "$VMM" disk put "$U_STORE" /apps/hello_live/src/main.rs "$SRC/hello_uefi.rs"
  "$VMM" disk put "$U_STORE" /s3d/uefi_verify "$SRC/uefi_verify"

  OVMF_ARGS=()
  if [ -n "$ovmf_vars" ]; then
    cp "$ovmf_vars" "$SRC/ovmf_vars.fd"
    OVMF_ARGS=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$ovmf_code"
               -drive "if=pflash,format=raw,unit=1,file=$SRC/ovmf_vars.fd")
  else
    OVMF_ARGS=(-bios "$ovmf_code")
  fi

  set +e
  timeout 120 "$QEMU" \
    -machine q35,accel=kvm,kernel-irqchip=on -cpu host,kvm=on -smp 4 -m 1G \
    -no-reboot -net none -display none -vga none -serial stdio -monitor none \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    "${OVMF_ARGS[@]}" \
    -drive "if=virtio,format=raw,readonly=on,file=fat:$SRC/uefi_esp" < /dev/null 2>&1 | tr -d '\r' > "$SRC/pass_d_uefi.log"
  QRC="${PIPESTATUS[0]}"
  set -e
  if ! grep -q '^MakepadOS: epoch 0 slot 0 via UEFI$' "$SRC/pass_d_uefi.log"; then
    if [ -n "$ovmf_vars" ]; then cp "$ovmf_vars" "$SRC/ovmf_vars.fd"; fi
    set +e
    timeout 120 "$QEMU" \
      -machine q35,accel=kvm,kernel-irqchip=on -cpu host,kvm=on -smp 4 -m 1G \
      -no-reboot -net none -display none -vga none -serial stdio -monitor none \
      -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
      "${OVMF_ARGS[@]}" \
      -drive "if=ide,format=raw,snapshot=on,file=fat:$SRC/uefi_esp" < /dev/null 2>&1 | tr -d '\r' > "$SRC/pass_d_uefi.log"
    QRC="${PIPESTATUS[0]}"
    set -e
  fi
  grep -Eq '^MakepadOS: epoch 0 slot 0 via UEFI$' "$SRC/pass_d_uefi.log" || { tail -n 40 "$SRC/pass_d_uefi.log" >&2; fail "Pass D: UEFI subdir boot did not reach kernel"; }
  grep -Eq '^\[boot\] net cfg: ip=192\.0\.2\.10/24 gw=192\.0\.2\.1 watchdog_secs=0$' "$SRC/pass_d_uefi.log" || { tail -n 40 "$SRC/pass_d_uefi.log" >&2; fail "Pass D: missing net cfg from \\EFI\\makepados\\makepados.net"; }
  grep -Eq '^MAKEPADOS_SLICE3D_UEFI_PASS:' "$SRC/pass_d_uefi.log" || { tail -n 40 "$SRC/pass_d_uefi.log" >&2; fail "Pass D: missing UEFI verdict"; }
  [ "$QRC" = 33 ] || { tail -n 40 "$SRC/pass_d_uefi.log" >&2; fail "Pass D: QEMU exited $QRC, expected 33"; }
  PASS_D_STATUS="ok"
  echo "pass_d_uefi_subdir_boot_ok"
fi

echo "MAKEPADOS_X86_DESKLINK_E2E_PASS: staging=ok watchdog=ok desklink=ok kexec=ok reboot=ok uefi_subdir=$PASS_D_STATUS"
