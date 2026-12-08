#!/usr/bin/env bash
# MakepadOS Slice 2A end-to-end gate, on 4 vCPUs under /dev/kvm: the network stack as a domain
# of the resident compiler, serving std's sockets to another domain; TCP and TLS with the host
# through the monitor's forwards; the stack patched live; page tables given back in full.
# Needs what kvm_test_s1c.sh needs, and python3 and openssl (OpenSSL, not LibreSSL) on the
# host.
#
# Static audits: as kvm_test_s1c.sh (makepad-jit: 0 undefined symbols and 0 AVX instructions;
# 0 crates from outside this repository and 0 nightly features under os/makepad_os; 0 SIMD or
# x87 in the kernel), and makepad-os-net depends on nothing at all.
#
# The live run, one virtual machine from start to end:
#   1. The disk gets the store, Relax's std, the network stack's sources as the program
#      /apps/makepad_net (domain/main.rs beside the crate's tcp.rs, crypto.rs and tls13.rs)
#      and the test program /apps/s2a_test with the digest of the host's TLS certificate.
#      Before the boot the host listens on 18081 (plain TCP) and 18444 (openssl s_server -tls1_3).
#   2. The image runs 20 crash cycles of a domain on the quiet machine (the free frames end
#      exactly where they began), starts the network domain, and the test program, through
#      std: 64 KiB over loopback; a connection out to the host's 18081; an echo server on 8080
#      the host sends 64 KiB to; a TLS server on 8443 that openssl s_client reaches in TLS 1.3
#      and in TLS 1.2 (ECDHE-ECDSA-AES128-GCM-SHA256); a TLS 1.3 client to the host's s_server.
#   3. The network stack's banner (port 7070) reads v1; a source patch of tcp.rs arrives over
#      UDP and is installed in under 50 ms; the banner reads v2, in the guest and from the
#      host; Ring 2 answers a ping; the host says it is done and the image prints the verdict.
#
# With DEVHUB_KEEP set, the logs are copied there, also when the run fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
TOOLS="$ROOT/os/makepad_os/tools"
test -r /dev/kvm -a -w /dev/kvm || { echo "ERROR: /dev/kvm is not readable and writable here" >&2; exit 2; }
for tool in nm objdump od python3 openssl sha256sum; do
  command -v "$tool" >/dev/null || { echo "ERROR: $tool not found" >&2; exit 2; }
done
openssl version | grep -q '^OpenSSL' || { echo "ERROR: openssl is not OpenSSL: $(openssl version)" >&2; exit 2; }

PROD_TARGET="$ROOT/os/makepad_os/kernel/target/production"
VMM_TARGET="$ROOT/os/makepad_os/kvm_run/target"
JIT_TARGET="$ROOT/os/makepad_os/jit_host/target"
(cd "$ROOT/os/makepad_os/kernel"   && cargo build --release --target x86_64-unknown-none --target-dir "$PROD_TARGET")
(cd "$ROOT/os/makepad_os/kvm_run"  && cargo build --release --target-dir "$VMM_TARGET")
(cd "$ROOT/os/makepad_os/jit_host" && cargo build --release --target x86_64-unknown-linux-gnu --target-dir "$JIT_TARGET")

KERNEL="$PROD_TARGET/x86_64-unknown-none/release/makepados"
JIT="$JIT_TARGET/x86_64-unknown-linux-gnu/release/makepad-jit"
VMM="$VMM_TARGET/release/makepad-kvm"
if [ ! -x "$VMM" ]; then
  VMM="$(find "$VMM_TARGET" -maxdepth 3 -type f -name makepad-kvm -path '*/release/*' | head -n 1)"
fi
test -x "$VMM" || { echo "ERROR: makepad-kvm was not built under $VMM_TARGET" >&2; exit 2; }
test -f "$KERNEL" || { echo "ERROR: the kernel was not built under $PROD_TARGET" >&2; exit 2; }
test -f "$JIT" || { echo "ERROR: makepad-jit was not built under $JIT_TARGET" >&2; exit 2; }

SRC="/tmp/makepados_slice2a_src"
DISK="/tmp/makepados_slice2a_disk.img"
LOG="/tmp/makepados_slice2a_run.log"
SHOW="/tmp/makepados_slice2a_disk.txt"
OTA="/tmp/makepados_slice2a_ota.log"
HOST="/tmp/makepados_slice2a_host.log"
UNDEFINED="/tmp/makepados_slice2a_undefined.txt"
AVX="/tmp/makepados_slice2a_avx.txt"
rm -rf /tmp/makepados_slice2a_src
rm -f /tmp/makepados_slice2a_disk.img /tmp/makepados_slice2a_run.log /tmp/makepados_slice2a_disk.txt \
  /tmp/makepados_slice2a_ota.log /tmp/makepados_slice2a_host.log /tmp/makepados_slice2a_undefined.txt \
  /tmp/makepados_slice2a_avx.txt
mkdir -p "$SRC"

VMM_PID=""
OUT_PID=""
SSERVER_PID=""
finish() {
  for pid in "$VMM_PID" "$OUT_PID" "$SSERVER_PID"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then kill "$pid" 2>/dev/null || true; fi
  done
  if [ -n "${DEVHUB_KEEP:-}" ]; then
    mkdir -p "$DEVHUB_KEEP"
    for f in "$LOG" "$SHOW" "$OTA" "$HOST" "$UNDEFINED" "$AVX" /tmp/makepados_slice2a_src/s_server.log; do
      if [ -f "$f" ]; then cp -f "$f" "$DEVHUB_KEEP/"; fi
    done
  fi
  rm -rf /tmp/makepados_slice2a_src
  rm -f /tmp/makepados_slice2a_disk.img
}
trap finish EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { grep -Eq -- "$2" "$1" || fail "$3"; }

# --- static audits -----------------------------------------------------------------------

nm -u "$JIT" > "$UNDEFINED"
test ! -s "$UNDEFINED" || fail "makepad-jit has $(wc -l < "$UNDEFINED") undefined symbols (first: $(head -n 3 "$UNDEFINED" | tr -s ' \n' ' '))"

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
test ! -s "$AVX" || fail "makepad-jit holds $(wc -l < "$AVX") AVX instructions (first: $(head -n 1 "$AVX"))"

OUTSIDE="$(awk '
  FNR == 1 { deps = 0 }
  /^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next }
  deps && /^[A-Za-z0-9_-]+ *=/ && $0 !~ /path *=/ { print FILENAME ": " $0 }
' "$ROOT"/os/makepad_os/*/Cargo.toml)"
test -z "$OUTSIDE" || fail "a crate under os/makepad_os depends on a crate outside this repository: $OUTSIDE"
NET_DEPS="$(awk '/^\[/ { deps = ($0 ~ /dependencies(\]|\.)/) ; next } deps && /^[A-Za-z0-9_-]+ *=/ { print }' "$ROOT/os/makepad_os/net/Cargo.toml")"
test -z "$NET_DEPS" || fail "makepad-os-net has dependencies: $NET_DEPS"
FEATURES="$(grep -rnE '^[[:space:]]*#!\[feature\(' --include='*.rs' "$ROOT/os/makepad_os" || true)"
test -z "$FEATURES" || fail "a nightly feature is turned on under os/makepad_os: $FEATURES"
bash "$TOOLS/check_no_simd.sh" "$KERNEL"
echo "static audits: 0 undefined symbols, 0 AVX instructions, 0 outside crates, 0 net dependencies, 0 nightly features"

# --- the programs and the host's side ----------------------------------------------------

cat > "$SRC/s2a_test.rs" <<'EOF'
// s2a_test: std's sockets as a program sees them, served by the network domain; the network
// stack's TLS over them; and a recursion that crashes its domain. Each `pub fn` here is called
// by the image on a thread of its own: it writes its account into `out` and returns 1 when
// everything held.
use makepad_net::crypto;
use makepad_net::tls13::{NegotiatedVersion, TlsClientConfig, TlsServerConfig, TlsStream};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::Duration;

extern "C" {
    fn mkp_getrandom(out: *mut u8, len: usize) -> usize;
}

/// The monitor's side of the link: what `--tcp-out` ports are reached at.
const GATEWAY: [u8; 4] = [10, 0, 2, 2];

/// `gateway:port` as text: std resolves it as a program's own address strings are.
fn gateway(port: u16) -> String {
    format!("{}:{port}", std::net::Ipv4Addr::from(GATEWAY))
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    unsafe { mkp_getrandom(bytes.as_mut_ptr(), N) };
    bytes
}

fn report(out: &mut [u8; 512], result: Result<String, String>) -> u64 {
    let (code, text) = match result {
        Ok(text) => (1, text),
        Err(text) => (0, text),
    };
    // Byte 0 carries the verdict ('+' or '-'): the runner reads it from here, not from the
    // return value. The account follows, NUL-terminated.
    out[0] = if code == 1 { b'+' } else { b'-' };
    let n = text.len().min(out.len() - 2);
    out[1..1 + n].copy_from_slice(&text.as_bytes()[..n]);
    out[1 + n] = 0;
    code
}

fn ready(what: &str) {
    println!("[s2a] ready: {what}");
    let _ = std::io::stdout().flush();
}

/// `n` bytes that differ from offset to offset (a shifted or dropped piece shows).
fn pattern(n: usize) -> Vec<u8> {
    (0..n as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 ^ (i >> 8) as u8).collect()
}

fn read_line(s: &mut impl Read) -> Result<String, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\n") {
        match s.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => line.push(byte[0]),
            Err(e) => return Err(format!("read: {e}")),
        }
    }
    String::from_utf8(line).map_err(|_| "a line that is not UTF-8".to_string())
}

pub fn tcp_loopback(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("loopback bind: {e}"))?;
        let addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
        let data = pattern(64 << 10);
        let sent = data.clone();
        let client = std::thread::spawn(move || -> Result<Vec<u8>, String> {
            let mut s = TcpStream::connect(addr).map_err(|e| format!("loopback connect: {e}"))?;
            s.write_all(&sent).map_err(|e| format!("loopback write: {e}"))?;
            s.shutdown(Shutdown::Write).map_err(|e| format!("loopback shutdown: {e}"))?;
            let mut back = Vec::new();
            s.read_to_end(&mut back).map_err(|e| format!("loopback read back: {e}"))?;
            Ok(back)
        });
        let (mut conn, _) = listener.accept().map_err(|e| format!("loopback accept: {e}"))?;
        let mut got = Vec::new();
        conn.read_to_end(&mut got).map_err(|e| format!("loopback read: {e}"))?;
        conn.write_all(&got).map_err(|e| format!("loopback echo: {e}"))?;
        drop(conn);
        let back = client.join().map_err(|_| "the loopback client panicked".to_string())??;
        if got != data || back != data {
            return Err(format!("loopback: the server read {} bytes, the client read back {} (want {} each, byte-exact)", got.len(), back.len(), data.len()));
        }
        Ok(format!("loopback {addr}: 64 KiB each way, byte-exact"))
    })())
}

pub fn tcp_connect_out(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let mut s = TcpStream::connect(gateway(18081)).map_err(|e| format!("connect to {}: {e}", gateway(18081)))?;
        s.set_read_timeout(Some(Duration::from_secs(20))).map_err(|e| e.to_string())?;
        s.write_all(b"hello from makepados\n").map_err(|e| format!("write: {e}"))?;
        let reply = read_line(&mut s)?;
        if reply != "hello from the host\n" {
            return Err(format!("the host's listener answered {reply:?}"));
        }
        let peer = s.peer_addr().map_err(|e| e.to_string())?;
        Ok(format!("connected out to {peer}, the host answered"))
    })())
}

pub fn tcp_echo_server(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let listener = TcpListener::bind("0.0.0.0:8080").map_err(|e| format!("bind 0.0.0.0:8080: {e}"))?;
        ready("tcp echo on 8080");
        let (mut conn, peer) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let mut buf = vec![0u8; 16 << 10];
        let mut total = 0usize;
        loop {
            let n = conn.read(&mut buf).map_err(|e| format!("read after {total} bytes: {e}"))?;
            if n == 0 {
                break;
            }
            conn.write_all(&buf[..n]).map_err(|e| format!("echo after {total} bytes: {e}"))?;
            total += n;
        }
        if total != 64 << 10 {
            return Err(format!("echoed {total} bytes, want 65536"));
        }
        Ok(format!("echoed {total} bytes to {peer} on 8080"))
    })())
}

pub fn tls_server(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let secret = crypto::p256_secret_from(|d| *d = random::<32>());
        let key = crypto::p256_key_from_secret(&secret).ok_or("no P-256 key from the secret")?;
        let cfg = TlsServerConfig { cert_der: crypto::build_p256_x509_cert(&key, "makepados", None), key_x963: key };
        let listener = TcpListener::bind("0.0.0.0:8443").map_err(|e| format!("bind 0.0.0.0:8443: {e}"))?;
        ready("tls on 8443");
        let mut seen = Vec::new();
        for want in [NegotiatedVersion::Tls13, NegotiatedVersion::Tls12Compat] {
            let (sock, peer) = listener.accept().map_err(|e| format!("accept: {e}"))?;
            sock.set_read_timeout(Some(Duration::from_secs(20))).map_err(|e| e.to_string())?;
            let mut tls = TlsStream::accept(sock, cfg.clone(), &random::<96>()).map_err(|e| format!("TLS accept from {peer}: {e}"))?;
            let line = read_line(&mut tls)?;
            tls.write_all(format!("echo: {line}").as_bytes()).map_err(|e| format!("TLS write: {e}"))?;
            tls.close().map_err(|e| format!("TLS close: {e}"))?;
            let version = tls.conn().version();
            if version != Some(want) {
                return Err(format!("connection {} negotiated {version:?}, want {want:?}", seen.len() + 1));
            }
            seen.push(format!("{want:?} echoed {} bytes", line.len()));
        }
        Ok(format!("TLS server on 8443: {}", seen.join(", ")))
    })())
}

pub fn tls_client(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let pin_hex = std::fs::read_to_string("/apps/s2a_test/host_cert.sha256").map_err(|e| format!("the host certificate's digest: {e}"))?;
        let pin_hex = pin_hex.trim();
        if pin_hex.len() != 64 {
            return Err(format!("the host certificate's digest is {pin_hex:?}"));
        }
        let mut pin = [0u8; 32];
        for (i, byte) in pin.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&pin_hex[2 * i..2 * i + 2], 16).map_err(|_| "the digest is not hex".to_string())?;
        }
        let sock = TcpStream::connect(gateway(18444)).map_err(|e| format!("connect to {}: {e}", gateway(18444)))?;
        sock.set_read_timeout(Some(Duration::from_secs(20))).map_err(|e| e.to_string())?;
        let mut tls = TlsStream::connect(sock, TlsClientConfig { server_name: Some("localhost".into()), pinned_sha256: Some(pin) }, &random::<96>()).map_err(|e| format!("TLS handshake with s_server: {e}"))?;
        tls.write_all(b"GET / HTTP/1.0\r\n\r\n").map_err(|e| format!("TLS write: {e}"))?;
        let mut page = Vec::new();
        tls.read_to_end(&mut page).map_err(|e| format!("TLS read after {} bytes: {e}", page.len()))?;
        tls.close().map_err(|e| format!("TLS close: {e}"))?;
        let version = tls.conn().version();
        let page = String::from_utf8_lossy(&page);
        if !page.starts_with("HTTP/1.0 200 ok") || !page.contains("TLSv1.3") || version != Some(NegotiatedVersion::Tls13) {
            return Err(format!("s_server's page ({version:?}): {:?}", &page[..page.len().min(200)]));
        }
        Ok(format!("TLS 1.3 client to s_server on {}, pinned certificate, {} bytes of page", gateway(18444), page.len()))
    })())
}

pub fn banner(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let mut s = TcpStream::connect("127.0.0.1:7070").map_err(|e| format!("connect to the banner: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
        let mut text = String::new();
        s.read_to_string(&mut text).map_err(|e| format!("read the banner: {e}"))?;
        Ok(text.trim().to_string())
    })())
}

pub fn wait_host_done(out: &mut [u8; 512]) -> u64 {
    report(out, (|| -> Result<String, String> {
        let listener = TcpListener::bind("0.0.0.0:8090").map_err(|e| format!("bind 0.0.0.0:8090: {e}"))?;
        ready("host checks on 8090");
        let (mut conn, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let line = read_line(&mut conn)?;
        if line != "done\n" {
            return Err(format!("the host said {line:?}"));
        }
        Ok("the host read the v2 banner and Ring 2 answered its ping".to_string())
    })())
}

/// A recursion that never ends, on whatever stack its thread has: it runs into the guard page.
pub fn recurse_native(n: u64) -> u64 {
    if n == 0 { 0 } else { 1u64.wrapping_add(recurse_native(n.wrapping_add(1))) }
}

pub fn main() {}
EOF

cat > "$SRC/host.py" <<'EOF'
# The host's side of the Slice 2A gate.
import socket, sys, threading

def pattern(n):
    return bytes((((i * 2654435761) & 0xFFFFFFFF) >> 13 ^ (i >> 8)) & 0xFF for i in range(n))

def echo_client(port):
    data = pattern(64 << 10)
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    back = bytearray()
    def reader():
        while True:
            chunk = s.recv(65536)
            if not chunk:
                return
            back.extend(chunk)
    t = threading.Thread(target=reader)
    t.start()
    s.sendall(data)
    s.shutdown(socket.SHUT_WR)
    t.join(60)
    s.close()
    if bytes(back) != data:
        print(f"host echo: sent {len(data)} bytes, got {len(back)} back, not byte-exact")
        return 1
    print(f"host echo: {len(data)} bytes back, byte-exact")
    return 0

def listen_once(port):
    l = socket.socket()
    l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    l.bind(("127.0.0.1", port))
    l.listen(1)
    print("listening", flush=True)
    c, _ = l.accept()
    c.settimeout(60)
    line = b""
    while not line.endswith(b"\n"):
        chunk = c.recv(1)
        if not chunk:
            break
        line += chunk
    c.sendall(b"hello from the host\n")
    c.close()
    print(f"host listener: the guest said {line!r}")
    return 0 if line == b"hello from makepados\n" else 1

def banner(port, want):
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    text = b""
    while True:
        chunk = s.recv(4096)
        if not chunk:
            break
        text += chunk
    s.close()
    text = text.decode().strip()
    print(f"host banner: {text}")
    return 0 if text == want else 1

def done(port):
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    s.sendall(b"done\n")
    s.close()
    return 0

cmd = sys.argv[1]
if cmd == "echo-client":
    sys.exit(echo_client(int(sys.argv[2])))
elif cmd == "listen-once":
    sys.exit(listen_once(int(sys.argv[2])))
elif cmd == "banner":
    sys.exit(banner(int(sys.argv[2]), sys.argv[3]))
elif cmd == "done":
    sys.exit(done(int(sys.argv[2])))
sys.exit(2)
EOF

# The live patch: the banner function's text, nothing else.
sed '/^pub fn banner/,/^}/ s/"makepad-net v1"/"makepad-net v2"/' "$ROOT/os/makepad_os/net/src/tcp.rs" > "$SRC/tcp_v2.rs"
test "$(diff "$ROOT/os/makepad_os/net/src/tcp.rs" "$SRC/tcp_v2.rs" | grep -c '^>')" -eq 1 || fail "the patched tcp.rs differs in other than one line"
grep -q '"makepad-net v2"' "$SRC/tcp_v2.rs" || fail "the patched tcp.rs was not made"

# The host's TLS server: a P-256 key and a certificate of its own; the guest pins its digest.
openssl ecparam -name prime256v1 -genkey -noout -out "$SRC/host_key.pem" 2>/dev/null
openssl req -new -x509 -key "$SRC/host_key.pem" -subj /CN=localhost -days 2 -out "$SRC/host_cert.pem" 2>/dev/null
openssl x509 -in "$SRC/host_cert.pem" -outform DER | sha256sum | cut -c1-64 > "$SRC/host_cert.sha256"

"$VMM" disk create "$DISK" 64
"$VMM" disk format "$DISK" > /dev/null
"$VMM" disk pack-std "$DISK" "$ROOT/libs/relax/compiler/std"
"$VMM" disk put "$DISK" /apps/makepad_net/src/main.rs "$ROOT/os/makepad_os/net/domain/main.rs"
for f in tcp crypto tls13; do
  "$VMM" disk put "$DISK" "/apps/makepad_net/src/$f.rs" "$ROOT/os/makepad_os/net/src/$f.rs"
done
"$VMM" disk put "$DISK" /apps/s2a_test/src/main.rs "$SRC/s2a_test.rs"
"$VMM" disk put "$DISK" /apps/s2a_test/host_cert.sha256 "$SRC/host_cert.sha256"
"$VMM" disk show "$DISK" > "$SHOW"
need "$SHOW" "^extent: id=0x4d4b505354443031 .* kind=5$" "the disk image has no standard-library bundle extent"
for key in /apps/makepad_net/src/main.rs /apps/makepad_net/src/tcp.rs /apps/makepad_net/src/crypto.rs /apps/makepad_net/src/tls13.rs /apps/s2a_test/src/main.rs /apps/s2a_test/host_cert.sha256; do
  need "$SHOW" "^key: name=$key " "the disk image has no $key"
done

# The host's servers the guest connects out to, up before the boot.
python3 -I "$SRC/host.py" listen-once 18081 >> "$HOST" 2>&1 &
OUT_PID=$!
openssl s_server -accept 127.0.0.1:18444 -naccept 1 -www -tls1_3 -cert "$SRC/host_cert.pem" -key "$SRC/host_key.pem" \
  < /dev/null > "$SRC/s_server.log" 2>&1 &
SSERVER_PID=$!
# (s_server takes one connection: a probe would use it up. It says ACCEPT once it listens.)
for _ in $(seq 1 100); do
  grep -q listening "$HOST" 2>/dev/null && grep -q ACCEPT "$SRC/s_server.log" 2>/dev/null && break
  sleep 0.1
done
grep -q listening "$HOST" || fail "the host listener on 18081 did not start"
grep -q ACCEPT "$SRC/s_server.log" || fail "openssl s_server on 18444 did not start: $(cat "$SRC/s_server.log")"

# --- the live run ------------------------------------------------------------------------

"$VMM" --kernel "$KERNEL" --initrd "$JIT" --cpus 4 --mem-mb 512 --disk "$DISK" --timeout 300 \
  --udp-fwd 19000:9000 --tcp-fwd 18080:8080 --tcp-fwd 18443:8443 --tcp-fwd 17070:7070 --tcp-fwd 18090:8090 \
  --tcp-out 18081 --tcp-out 18444 > "$LOG" 2>&1 &
VMM_PID=$!
reached() {
  while ! grep -q -- "$1" "$LOG" && kill -0 "$VMM_PID" 2>/dev/null; do sleep 0.05; done
  grep -q -- "$1" "$LOG" || { cat "$LOG"; fail "$2"; }
}
ota() { "$VMM" ota --to 127.0.0.1:19000 --timeout-ms 2000 --retries 5 "$@" | tee -a "$OTA"; }

reached "\[s2a\] ready: tcp echo on 8080" "the image's echo server never listened"
python3 -I "$SRC/host.py" echo-client 18080 | tee -a "$HOST" || { cat "$LOG"; fail "the 64 KiB echo through --tcp-fwd 18080:8080 failed"; }

reached "\[s2a\] ready: tls on 8443" "the image's TLS server never listened"
printf 'hello tls13\n' | timeout 60 openssl s_client -connect 127.0.0.1:18443 -tls1_3 -ign_eof > "$SRC/s_client13.log" 2>&1 \
  || { cat "$SRC/s_client13.log"; cat "$LOG"; fail "openssl s_client -tls1_3 failed"; }
need "$SRC/s_client13.log" "^echo: hello tls13" "s_client -tls1_3 did not read the guest's echo"
need "$SRC/s_client13.log" "TLSv1\.3" "s_client -tls1_3 did not negotiate TLS 1.3"
printf 'hello tls12\n' | timeout 60 openssl s_client -connect 127.0.0.1:18443 -tls1_2 -cipher ECDHE-ECDSA-AES128-GCM-SHA256 -ign_eof > "$SRC/s_client12.log" 2>&1 \
  || { cat "$SRC/s_client12.log"; cat "$LOG"; fail "openssl s_client -tls1_2 failed"; }
need "$SRC/s_client12.log" "^echo: hello tls12" "s_client -tls1_2 did not read the guest's echo"
need "$SRC/s_client12.log" "ECDHE-ECDSA-AES128-GCM-SHA256" "s_client -tls1_2 did not negotiate ECDHE-ECDSA-AES128-GCM-SHA256"
need "$SRC/s_client12.log" "TLSv1\.2" "s_client -tls1_2 did not negotiate TLS 1.2"
{ echo "s_client -tls1_3: $(grep -m1 -E 'New, TLSv1\.3|Protocol *: *TLSv1\.3' "$SRC/s_client13.log")"; \
  echo "s_client -tls1_2: $(grep -m1 -E 'New, TLSv1\.2|Cipher is' "$SRC/s_client12.log")"; } | tee -a "$HOST"

reached "\[s2a\] ready for udp patch" "the image never got ready for the patch"
python3 -I "$SRC/host.py" banner 17070 "makepad-net v1" | tee -a "$HOST" || { cat "$LOG"; fail "the banner through --tcp-fwd 17070:7070 did not read v1"; }
ota patch /apps/makepad_net/src/tcp.rs "$SRC/tcp_v2.rs" || { cat "$LOG"; fail "the source patch was not answered with Ok"; }
reached "\[s2a\] ready: host checks on 8090" "the image did not confirm the patched banner"
python3 -I "$SRC/host.py" banner 17070 "makepad-net v2" | tee -a "$HOST" || { cat "$LOG"; fail "the banner through --tcp-fwd 17070:7070 did not read v2 after the patch"; }
ota ping || { cat "$LOG"; fail "Ring 2 did not answer a ping after the patch"; }
python3 -I "$SRC/host.py" done 18090 || { cat "$LOG"; fail "the image's done port did not take the host's word"; }

CODE=0
wait "$VMM_PID" || CODE=$?
VMM_PID=""
OUT_CODE=0
wait "$OUT_PID" || OUT_CODE=$?
OUT_PID=""
if kill -0 "$SSERVER_PID" 2>/dev/null; then kill "$SSERVER_PID" 2>/dev/null || true; fi
SSERVER_PID=""
cat "$LOG"
test "$CODE" -eq 0 || fail "the monitor exited with status $CODE"
test "$OUT_CODE" -eq 0 || fail "the host listener on 18081 did not hear the guest"

need "$OTA" "^ota_ack request=patch status=Ok .* detail=[0-9]+$" "no Ok answer to the source patch"
PATCH_US="$(sed -nE 's/^ota_ack request=patch status=Ok .* detail=([0-9]+)$/\1/p' "$OTA" | head -n 1)"
test "$PATCH_US" -lt 50000 || fail "the live patch took $PATCH_US us, the limit is 50000"
need "$OTA" "^ota_ack request=ping status=Ok " "no Ok answer to the ping"

if grep -Eq '^\[FAIL\]' "$LOG"; then fail "a step of the JIT image failed"; fi
for step in jit_host_std_tls_and_unwind_ok jit_verify_std_from_store_ok s2a_pt_reclaim_20_cycle_zero_leak_ok \
  s2a_net_domain_registers_socket_ops s2a_std_tcp_loopback_and_fwd_ok s2a_tls13_server_and_client_openssl_ok \
  s2a_live_patch_makepad_net_under_50ms_ok; do
  need "$LOG" "^\[PASS\] $step " "missing [PASS] $step"
done
count() { grep -Ec -- "$1" "$LOG" || true; }
test "$(count '^\[PASS\] s2a_hard_rt_core_zero_ipis_ok ')" -eq 2 || fail "the realtime core was not checked twice"
need "$LOG" "cycle20_frame_delta=0" "the crash cycles' frame delta is not 0"
need "$LOG" "^\[s2a\] patched ok \(patch_us=$PATCH_US, patch_ms=[0-9]+, banner=v2\)"$'\r?$' "the image's own account of the patch differs from the answer it sent"
need "$LOG" "^MAKEPADOS_SLICE2A_PASS: pt_leak=0 tcp=ok tls13=ok tls12_compat=ok patch_ms=[0-9]+ rt_no_ipi=ok"$'\r?$' "missing the Slice 2A verdict"
PATCH_MS="$(tr -d '\r' < "$LOG" | sed -nE 's/^MAKEPADOS_SLICE2A_PASS: .* patch_ms=([0-9]+) rt_no_ipi=ok$/\1/p' | tail -n 1)"
test "$PATCH_MS" -lt 50 || fail "the verdict's patch_ms is $PATCH_MS, the limit is 50"

echo "live patch: $PATCH_US us"
grep -E '^MAKEPADOS_SLICE2A_PASS: ' "$LOG" | tail -n 1 | tr -d '\r'
