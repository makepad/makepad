#!/usr/bin/env bash
# Exercise the stock viewers, fleet TLS, input and live patch in one four-core guest.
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
for tool in nm objdump python3 openssl; do command -v "$tool" >/dev/null || fail "missing $tool"; done
SRC="$(mktemp -d /tmp/makepados_slice2c.XXXXXXXX)"
DISK="$SRC/guest.img"
UNDEFINED="$SRC/undefined.txt"
AVX="$SRC/avx.txt"
finish() {
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$SRC"/*.log "$SRC"/*.png; do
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

PROD_TARGET="$ROOT/os/kernel/target/production"
VMM_TARGET="$ROOT/os/kvm_run/target"
JIT_TARGET="$ROOT/os/relax_host/target"
(cd "$ROOT/os/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$ROOT/os/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$ROOT/os/relax_host" && cargo build --release --target x86_64-unknown-linux-gnu --features selftest --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-relax"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$KERNEL" || { echo "ERROR: the kernel was not built under $PROD_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-relax was not built under $JIT_TARGET" >&2; exit 2; }

nm -u "$JIT" > "$UNDEFINED"
test ! -s "$UNDEFINED" || fail "makepad-relax has $(wc -l < "$UNDEFINED") undefined symbols (first: $(head -n 3 "$UNDEFINED" | tr -s ' \n' ' '))"

objdump -d --no-show-raw-insn "$JIT" | awk '
  /^[0-9a-f]+ <.*>:$/ { fn = $2; next }
  /^ *[0-9a-f]+:/ {
    line = $0
    sub(/^ *[0-9a-f]+:[ \t]*/, "", line)
    gsub(/<[^>]*>/, "", line)
    n = split(line, part, /[ \t]+/)
    m = part[1]
    if (n > 1 && m ~ /^(lock|rep|repz|repnz|repe|repne|data16|data32|addr32|notrack|bnd|cs|ds|es|fs|gs|ss|rex.*)$/) m = part[2]
    plain = (m ~ /^(verr|verw|vmcall|vmlaunch|vmresume|vmxoff|vmxon|vmread|vmwrite|vmptrld|vmptrst|vmclear|vmfunc|vmrun|vmload|vmsave|vmmcall)$/)
    if (line ~ /[yz]mm[0-9]/ || (m ~ /^v/ && !plain)) print "AVX " fn " " line
  }' > "$AVX"
test ! -s "$AVX" || fail "makepad-relax holds $(wc -l < "$AVX") AVX instructions (first: $(head -n 1 "$AVX"))"

OUTSIDE="$(awk '
  FNR == 1 { deps = 0 }
  /^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next }
  deps && /^[A-Za-z0-9_-]+ *=/ && $0 !~ /path *=/ { print FILENAME ": " $0 }
' "$ROOT"/os/*/Cargo.toml "$ROOT"/os/platforms/*/*/Cargo.toml "$ROOT"/os/drivers/*/*/Cargo.toml "$ROOT"/os/platforms/*/drivers/*/Cargo.toml)"
test -z "$OUTSIDE" || fail "a crate under os depends on a crate outside this repository: $OUTSIDE"
for name in core net wm; do
  deps="$(awk '/^\[/ { d = ($0 ~ /dependencies(\]|\.)/); next } d && /^[A-Za-z0-9_-]+ *=/ {print}' "$OS/$name/Cargo.toml")"
  test -z "$deps" || fail "unexpected $name dependency: $deps"
done
test -z "$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$OS" || true)" || fail "nightly feature"
grep -Fxq '#![forbid(unsafe_code)]' "$DESK/src/lib.rs" || fail "unsafe_code lint missing"
if grep -nw unsafe "$DESK"/src/*.rs "$DESK/domain/main.rs"; then fail "unsafe in Desk Link"; fi
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits passed"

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
                       "--tcp-fwd","18790:8790","--tcp-fwd","18090:8090","--dump-fb",src/"screen.ppm"],
                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
events = queue.Queue()
def serial():
    with (src/"serial.log").open("wb") as out:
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
    print("s2c_desklink_tls_fleet_auth_and_stream_ok")
    with concurrent.futures.ThreadPoolExecutor(1) as work:
        drive_session = work.submit(run,drive,addr,"info",",","shot",src/"v1.png",",","click","482","260",",","type","OK",",","wait","200",
                                    ",","wait","2000",",","shot",src/"continuous.png")
        drive_session.add_done_callback(driver_finished)
        reached(r'\[demo_input\] focused=true click=\(160,216\) text="OK"')
        check_pixels(src/"v1.png",[(80,120,(34,204,136))])
        print("s2c_desklink_input_roundtrip_into_wm_ok")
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
    print(f"s2c_live_udp_patch_visible_in_desklink_stream_ok: {us} us")
    tls = run("openssl","s_client","-brief","-connect",addr,"-tls1_2","-cipher","ECDHE-ECDSA-AES128-GCM-SHA256",input=b"")
    require(tls,r"TLSv1\.2")
    require(tls,r"Ciphersuite:\s*ECDHE-ECDSA-AES128-GCM-SHA256")
    print("s2c_macos_tls12_compat_probe_ok")
    with socket.create_connection(("127.0.0.1",18090),timeout=5) as conn:
        conn.sendall(b"done\n")
    reached(rf"^MAKEPADOS_SLICE2C_PASS: domains=6 desklink=ok h264_decoded=ok input_rt=ok patch_ms={us//1000} rt_no_ipi=ok$")
    if vm.wait(timeout=20):
        raise RuntimeError(f"monitor exited with {vm.returncode}")
    print("s2c_hard_rt_core_zero_ipis_ok")
finally:
    if vm.poll() is None:
        vm.terminate()
        try: vm.wait(timeout=5)
        except subprocess.TimeoutExpired: vm.kill(); vm.wait()
    reader.join()
PY
