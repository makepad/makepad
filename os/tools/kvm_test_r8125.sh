#!/usr/bin/env bash
# MakepadOS lane 5C end-to-end gate, on 4 vCPUs under /dev/kvm: the kernel's driver for the
# 2.5 GbE NIC against the mock NIC of `makepad-kvm --mock-r8125`. With that flag the machine
# has no VirtIO network device: every frame of the steps below crosses the driver's rings.
# Needs what kvm_test_s2c.sh needs for its live run: Linux x86_64 with read/write access to
# /dev/kvm, the x86_64-unknown-none and x86_64-unknown-linux-gnu Rust targets, python3 and
# openssl.
#
# Runs 1 and 2, UDP (the steps of kvm_test_s1a.sh's run 2, same arguments): the self-test
# kernel boots a trial of slot B from a disk; its NIC self-test finds the gateway (ARP, ping),
# then the host sends Ping, ReadPstore, a source patch (the kernel's own image, hundreds of
# full frames, compared byte for byte in the guest) and CommitSlot. Run 1 has the NIC alone on
# the PCIe bus, run 2 has it beside the mock GPU of `--mock-nv`.
#
# Run 3, TCP and Desk Link (the live run of kvm_test_s2c.sh, same arguments): the production
# kernel and the resident compiler bring up the network stack, the window manager and the
# Desk Link server as domains; the stock viewers connect through `--tcp-fwd`, authenticate
# over TLS 1.3, decode the stream, send input, and see a live UDP source patch on screen.
#
# In every run the kernel must report the NIC on the bus and its link, no frame dropped on
# send, and the monitor must have counted frames both ways through the mock.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OS="$ROOT/os"
WM="$OS/wm"
DESK="$OS/desklink"
test -r /dev/kvm && test -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }
for tool in python3 openssl; do command -v "$tool" >/dev/null || fail "missing $tool"; done

SRC="$(mktemp -d /tmp/makepados_r8125.XXXXXXXX)"
VMM_PID=""
finish() {
  # The monitor of a UDP run, if a failed check left it running.
  if [ -n "$VMM_PID" ] && kill -0 "$VMM_PID" 2>/dev/null; then kill "$VMM_PID" 2>/dev/null || true; fi
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log "$SRC"/*.txt "$SRC"/*.png; do
      if [ -f "$f" ]; then cp "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf -- "${SRC:?}"
}
trap finish EXIT

cargo build --release -p makepad-desk-link --features drive --bin desk-link-probe --bin desk-link-drive
host_tool() {
  local base="${CARGO_TARGET_DIR:-$ROOT/target}"
  if [ -x "$base/release/$1" ]; then echo "$base/release/$1"; return; fi
  find "$base" -maxdepth 3 -type f -path "*/release/$1" -executable -print -quit
}
PROBE="$(host_tool desk-link-probe)"
DRIVE="$(host_tool desk-link-drive)"
test -x "$DRIVE" && test -x "$PROBE" || fail "viewer binaries missing after build"

# Each crate builds into its own target directory, whatever CARGO_TARGET_DIR the caller has.
KERNEL_TARGET="$OS/kernel/target"
PROD_TARGET="$OS/kernel/target/production"
VMM_TARGET="$OS/kvm_run/target"
JIT_TARGET="$OS/relax_host/target"
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --features selftest --target-dir "$KERNEL_TARGET")
(cd "$OS/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$OS/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$OS/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

ELF="$KERNEL_TARGET/x86_64-unknown-none/release/makepados"
KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$VMM_TARGET/release/makepad-kvm"
# A caller that names a default build target gets the host binary one level down.
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$ELF" -a -f "$KERNEL" || { echo "ERROR: the kernels were not built under $KERNEL_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-relax was not built under $JIT_TARGET" >&2; exit 2; }

# What every run's log must show: the NIC found on the bus and started with its link, no
# VirtIO network device, no frame dropped on send, and frames both ways through the mock with
# none lost in it.
nic_checks() {
  local name="$1" log="$2"
  need "$log" "\[pci\] 0000:00:02\.0 10ec:8125 class 02:00 " "$name: the kernel does not list the NIC at 00:02.0"
  need "$log" "\[r8125\] function [0-9]+ XID 0x641 started" "$name: the NIC's driver did not start"
  need "$log" "\[r8125\] link up, 2500 Mb/s full duplex" "$name: the NIC's link is not up at 2.5 Gb/s"
  if grep -q "\[virtio-net\]" "$log"; then fail "$name: the kernel has a VirtIO network device beside the NIC"; fi
  if grep -q "\[r8125\] tx_dropped=" "$log"; then fail "$name: the NIC's driver dropped frames on send"; fi
  need "$log" "\[makepad-kvm\] mock-r8125: tx_frames=[1-9][0-9]* rx_frames=[1-9][0-9]* rx_dropped=0 " "$name: the mock NIC did not carry frames both ways, or lost some"
}

# ---- Runs 1 and 2: trial boot of slot B, the NIC's self-test, UDP Ping and OTA ----------------
# udp_run <name> <monitor flags...>
udp_run() {
  local name="$1"
  shift
  local disk="$SRC/$name.img" log="$SRC/$name.log" ota_log="$SRC/$name.ota.txt" pstore="$SRC/$name.pstore.txt" show="$SRC/$name.disk.txt"
  "$VMM" disk create "$disk" 64
  "$VMM" disk format "$disk" > /dev/null
  "$VMM" disk boot-slot "$disk" stage b 1 | tee "$show"
  "$VMM" --kernel "$ELF" --cpus 4 --mem-mb 256 --timeout 60 --disk "$disk" --udp-fwd 19000:9000 "$@" > "$log" 2>&1 &
  VMM_PID=$!
  # The kernel says when its network test is listening; nothing is sent before.
  for _ in $(seq 1 400); do
    if grep -q "\[r8125-test\] waiting" "$log" || ! kill -0 "$VMM_PID" 2>/dev/null; then break; fi
    sleep 0.05
  done
  grep -q "\[r8125-test\] waiting" "$log" || { cat "$log"; fail "$name: the kernel never reached the NIC's network test"; }
  ota() { "$VMM" ota --to 127.0.0.1:19000 --timeout-ms 500 --retries 20 "$@" | tee -a "$ota_log"; }
  ota ping
  ota read-pstore "$pstore"
  ota patch test/kernel.elf "$ELF"
  ota commit-slot
  local code=0
  wait "$VMM_PID" || code=$?
  VMM_PID=""
  cat "$log"
  test "$code" -eq 0 || fail "$name: the monitor exited with status $code"

  need "$ota_log" "^ota_ack request=ping status=Ok " "$name: no Ok answer to Ping"
  need "$ota_log" "^ota_ack request=read-pstore status=Ok " "$name: no Ok answer to ReadPstore"
  need "$pstore" "^\[BOOT\] epoch=0 slot=1 " "$name: the crash log does not hold this boot's line"
  need "$ota_log" "^ota_ack request=patch status=Ok .* detail=$(wc -c < "$ELF" | tr -d ' ')$" "$name: the source patch did not arrive whole"
  need "$ota_log" "^ota_ack request=commit-slot status=Ok .* detail=1$" "$name: CommitSlot did not answer Ok with slot B"
  nic_checks "$name" "$log"
  need "$log" "\[r8125\] self-test: the gateway answered ARP and ping" "$name: the gateway's ARP reply and echo reply did not come through the NIC"
  need "$log" "\[r8125\] self-test: Ping, ReadPstore, a [0-9]+ byte source patch and CommitSlot arrived" "$name: the kernel did not see the host's four requests"
  need "$log" "\[r8125\] self-test: link_mbps=2500 tx_dropped=0 rx_bad=0[[:space:]]*\$" "$name: the NIC's counters are not clean"
  need "$log" "\[PASS\] dev_r8125_selftest_ok" "$name: no PASS line for the NIC's self-test"
  "$VMM" disk show "$disk" | tee -a "$show"
  need "$show" "^boot_slot: .* active=B pending=B tries=0 .* confirmed=yes " "$name: the disk's boot-slot record is not slot B, confirmed"
  rm -f -- "$disk"
}

udp_run udp --mock-r8125
udp_run udp_mock_nv --mock-r8125 --mock-nv
need "$SRC/udp_mock_nv.log" "\[pci\] 0000:00:01\.0 10de:" "udp_mock_nv: the mock GPU is not on the bus beside the NIC"
if grep -q "\[pci\] 0000:00:01\.0 " "$SRC/udp.log"; then fail "udp: a function answers at 00:01.0 of a bus that has the NIC alone"; fi
echo "r8125_udp_ping_ota_ok r8125_with_mock_nv_ok"

# ---- Run 3: TCP forwards and Desk Link through the NIC ----------------------------------------
DISK="$SRC/guest.img"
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
for module in encoder wire fleet_auth server; do
  "$VMM" disk put "$DISK" "/apps/desklink_srv/src/$module.rs" "$DESK/src/$module.rs"
done
"$VMM" disk put "$DISK" /apps/desklink_srv/src/main.rs "$DESK/domain/main.rs"
printf 'verify\n' > "$SRC/verify"
"$VMM" disk put "$DISK" /s2c/verify "$SRC/verify"
sed 's/0x0022_CC88/0x00E0_5522/' "$WM/domain/demo_live.rs" > "$SRC/demo_live_v2.rs"

# A fleet root, the guest's node credential and the viewer's device credential, for this run.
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
    if offset + size > len(data):
        raise ValueError("truncated DER")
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
    assert len(bits) == 66 and bits[:2] == bytes([0,4]) and len(scalar) == 32
    return bits[1:], scalar

root, _ = key("root")
expiry = int(time.time()) + 86400
for folder, name, role, bound in [("guest","makepados","node","-"), ("viewer","test-admin","device","0a000202")]:
    public, scalar = key(folder)
    path = directory / folder
    path.mkdir()
    fields = [name, role, str(expiry), bound, public.hex()]
    signature = openssl("dgst", "-sha256", "-sign", directory/"root.pem", data=("mkid1 cred|"+"|".join(fields)).encode())
    body, _ = tlv(signature, 48)
    r, rest = tlv(body, 2)
    s, rest = tlv(rest, 2)
    assert not rest
    raw = b"".join(int.from_bytes(n, "big").to_bytes(32, "big") for n in (r,s))
    (path/"root.pub").write_text(root.hex()+"\n")
    (path/"id.key").write_text((public+scalar).hex()+"\n")
    os.chmod(path/"id.key", 0o600)
    (path/"id.cred").write_text(".".join(["mkid1", *fields, raw.hex()])+"\n")
PY
for name in root.pub id.key id.cred; do "$VMM" disk put "$DISK" "/etc/fleet/$name" "$SRC/guest/$name"; done

export MAKEPAD_FLEET_DIR="$SRC/viewer"
export GST_PLUGIN_FEATURE_RANK="avdec_h264:MAX"
python3 -I -u - "$SRC" "$VMM" "$KERNEL" "$JIT" "$PROBE" "$DRIVE" <<'PY'
import concurrent.futures, pathlib, queue, re, socket, struct, subprocess, sys, threading, time, zlib
src = pathlib.Path(sys.argv[1])
vmm, kernel, jit, probe, drive = sys.argv[2:]
addr = "127.0.0.1:18790"

def run(*cmd, timeout=100, **kw):
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout, **kw)
    text = p.stdout.decode(errors="replace")
    print(text, end="")
    p.check_returncode()
    return text

def require(text, pattern):
    m = re.search(pattern, text, re.MULTILINE)
    if not m:
        raise RuntimeError(f"missing {pattern!r}")
    return m

def check_pixels(path, checks):
    png = path.read_bytes()
    assert png[:8] == b"\x89PNG\r\n\x1a\n"
    pos, compressed = 8, bytearray()
    while pos < len(png):
        size, kind = struct.unpack_from(">I4s", png, pos)
        data = png[pos+8:pos+8+size]
        if kind == b"IHDR":
            w,h,depth,color,comp,filt,interlace = struct.unpack(">IIBBBBB", data)
            assert (w,h,depth,color,comp,filt,interlace) == (640,480,8,2,0,0,0)
        elif kind == b"IDAT":
            compressed.extend(data)
        pos += size+12
    raw = zlib.decompress(compressed)
    stride = w*3
    assert len(raw) == h*(1+stride)
    prev = bytearray(stride)
    for y in range(1+max(y for _,y,_ in checks)):
        at = y*(stride+1)
        f = raw[at]
        row = bytearray(raw[at+1:at+1+stride])
        for i,v in enumerate(row):
            a,b,c = row[i-3] if i>=3 else 0, prev[i], prev[i-3] if i>=3 else 0
            if f == 4:
                p = a+b-c
                pa,pb,pc = abs(p-a),abs(p-b),abs(p-c)
                k = a if pa<=pb and pa<=pc else b if pb<=pc else c
            else:
                k = (0,a,b,(a+b)//2)[f]
            row[i] = (v+k)&255
        for x,cy,rgb in checks:
            if cy == y:
                got = tuple(row[3*x:3*x+3])
                assert all(abs(n-m)<=4 for n,m in zip(got,rgb)), (path.name,x,y,got,rgb)
                print(f"{path.name} ({x},{y}) decoded {got}")
        prev = row

def driver_finished(future):
    error = future.exception()
    if error is not None:
        events.put(f"[FAIL] desk-link-drive: {error}")

vm = subprocess.Popen([vmm,"--kernel",kernel,"--initrd",jit,"--cpus","4","--mem-mb","512",
                       "--disk",src/"guest.img","--timeout","300","--udp-fwd","19000:9000",
                       "--tcp-fwd","18790:8790","--tcp-fwd","18090:8090","--dump-fb",src/"screen.ppm",
                       "--mock-r8125"],
                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
events = queue.Queue()
def serial():
    with (src/"desklink.log").open("wb") as out:
        for line in vm.stdout:
            out.write(line)
            text = line.decode(errors="replace").rstrip()
            print(text)
            events.put(text)
    events.put(None)
reader = threading.Thread(target=serial)
reader.start()

def reached(pattern):
    until = time.monotonic()+300
    while True:
        line = events.get(timeout=max(0,until-time.monotonic()))
        if line is None or "[FAIL]" in line:
            raise RuntimeError(f"guest ended before {pattern!r}: {line}")
        match = re.search(pattern, line)
        if match:
            return match

try:
    reached(r"\[s2c\] ready: desklink on 8790")
    log = run(probe,addr,"--h264only","--420","--input","--dump",src/"dump","--secs","3")
    for pattern in [r"desktop makepados \(node\)",r"welcome from makepados: screen 0 of 1 \(\[640, 480\]\), input true",
                    r"bitstream OK: SPS profile_idc 66",r"0 pictures before a key frame, 0 key frames without SPS/PPS/IDR, 0 wrong key flags",
                    r"pointer -> cursor round trip median [\d.]+ ms over [1-9]\d* moves"]:
        require(log, pattern)
    pics, keys = map(int,require(log,r"probe: (\d+) pictures \((\d+) key\)").groups())
    assert pics > keys >= 1, (pics,keys)
    reached(r"authenticated over Some\(Tls13\)")
    print("r8125_desklink_tls_fleet_auth_and_stream_ok")
    with concurrent.futures.ThreadPoolExecutor(1) as work:
        drive_session = work.submit(run,drive,addr,"info",",","shot",src/"v1.png",",","click","482","260",",","type","OK",",","wait","200",
                                    ",","wait","2000",",","shot",src/"continuous.png")
        drive_session.add_done_callback(driver_finished)
        reached(r'\[demo_input\] focused=true click=\(160,216\) text="OK"')
        check_pixels(src/"v1.png",[(80,120,(34,204,136))])
        print("r8125_desklink_input_roundtrip_into_wm_ok")
        ota = run(vmm,"ota","--to","127.0.0.1:19000","--timeout-ms","2000","--retries","5","patch","/apps/demo_live/src/main.rs",src/"demo_live_v2.rs")
        us = int(require(ota,r"ota_ack request=patch status=Ok .* detail=(\d+)").group(1))
        assert us < 50000, us
        reached(rf"\[s2c\] patched ok \(patch_us={us}\)")
        drive_session.result()
    orange = (80,120,(224,85,34))
    blue = (320,300,(51,153,255))
    check_pixels(src/"continuous.png",[orange,blue])
    run(drive,addr,"shot",src/"v2.png")
    check_pixels(src/"v2.png",[orange,blue])
    print(f"r8125_live_udp_patch_visible_in_desklink_stream_ok: {us} us")
    tls = run("openssl","s_client","-brief","-connect",addr,"-tls1_2","-cipher","ECDHE-ECDSA-AES128-GCM-SHA256",input=b"")
    require(tls,r"TLSv1\.2")
    require(tls,r"Ciphersuite:\s*ECDHE-ECDSA-AES128-GCM-SHA256")
    print("r8125_tcp_fwd_tls12_probe_ok")
    with socket.create_connection(("127.0.0.1",18090),timeout=5) as conn:
        conn.sendall(b"done\n")
    reached(rf"^MAKEPADOS_SLICE2C_PASS: domains=6 desklink=ok h264_decoded=ok input_rt=ok patch_ms={us//1000} rt_no_ipi=ok$")
    if vm.wait(timeout=20):
        raise RuntimeError(f"monitor exited with {vm.returncode}")
finally:
    if vm.poll() is None:
        vm.terminate()
        try: vm.wait(timeout=5)
        except subprocess.TimeoutExpired: vm.kill(); vm.wait()
    reader.join()
PY
nic_checks desklink "$SRC/desklink.log"
need "$SRC/desklink.log" "^MAKEPADOS_SLICE2C_PASS: domains=6 desklink=ok h264_decoded=ok input_rt=ok " "desklink: no verdict line from the guest"

echo "MAKEPADOS_R8125_GATE_PASS: udp=ok tcp=ok desklink=ok tx_dropped=0 with_mock_nv=ok"
