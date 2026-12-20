//! `makepad-kvm ota`: the host end of the kernel's safe-mode responder. Sends one OTA frame
//! over UDP and prints the kernel's answer. A frame that fits a datagram goes as it is; a
//! longer one goes as a chunk stream, one chunk at a time, each repeated until the kernel
//! says it has it.

use makepad_os_core::net_proto::{build_chunk, parse_chunk, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA, UDP_MAX_PAYLOAD};
use makepad_os_core::ota::{OtaAck, OtaHeader, OtaStatus, PushKind, OTA_ACK_LEN, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK};
use makepad_os_core::arm64::sign_ota_header;
use makepad_os_core::ota::{challenge_key, OTA_CHALLENGE};
use std::io::Write;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

pub const USAGE: &str = "makepad-kvm ota --to <host:port> [--key-file FILE] [--timeout-ms N] [--retries N] <request>
requests:
  ping
  read-pstore [<out-file>]
  console [<out-file>]
  commit-slot
  patch <path-in-guest> <source-file>
  kexec <kernel.elf> [--dry-run]
  reboot";

struct Client {
    socket: UdpSocket,
    timeout: Duration,
    retries: u32,
    seq: u32,
    key: Option<[u8; 32]>,
}

fn peer_offline(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    // Darwin can return EHOSTDOWN while ARP is unresolved during a reboot.
    // Rust does not classify it as HostUnreachable. On Linux 64 is ENONET.
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(64) {
        return true;
    }
    matches!(error.kind(), ConnectionRefused | HostUnreachable | NetworkUnreachable)
}

#[test]
fn firmware_wait_recognizes_darwin_host_down() {
    use std::io::{Error, ErrorKind};
    assert_eq!(peer_offline(&Error::from_raw_os_error(64)), cfg!(target_os = "macos"));
    assert!(peer_offline(&ErrorKind::ConnectionRefused.into()));
    assert!(!peer_offline(&ErrorKind::PermissionDenied.into()));
}

impl Client {
    // The target may still be in firmware, or the previous OS can answer with
    // ICMP port-unreachable. Preserve the retry interval across either case.
    fn send(&self, bytes: &[u8]) -> Result<(), String> {
        match self.socket.send(bytes) {
            Ok(_) => Ok(()),
            Err(e) if peer_offline(&e) => Ok(()),
            Err(e) => Err(format!("send: {e}")),
        }
    }

    fn receive(&self, buf: &mut [u8], deadline: Instant) -> Option<usize> {
        use std::io::ErrorKind::*;
        loop {
            let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
            self.socket.set_read_timeout(Some(left)).ok()?;
            match self.socket.recv(buf) {
                Ok(n) => return Some(n),
                Err(e) if e.kind() == Interrupted || peer_offline(&e) => continue,
                Err(_) => return None,
            }
        }
    }

    /// The next acknowledgement, skipping datagrams that are none. `None` on timeout.
    fn recv_ack(&self, deadline: Instant) -> Option<OtaAck> {
        let mut buf = [0u8; 2048];
        loop {
            let len = self.receive(&mut buf, deadline)?;
            if let Some(ack) = buf[..len].first_chunk::<OTA_ACK_LEN>().filter(|_| len == OTA_ACK_LEN).and_then(OtaAck::from_bytes) {
                return Some(ack);
            }
        }
    }

    /// Sends `frame` (header + payload) and returns the kernel's verdict on it.
    fn request(&self, frame: &[u8]) -> Result<OtaAck, String> {
        if frame.len() <= UDP_MAX_PAYLOAD {
            for _ in 0..=self.retries {
                self.send(frame)?;
                let deadline = Instant::now() + self.timeout;
                while let Some(ack) = self.recv_ack(deadline) {
                    if ack.seq == self.seq && OtaStatus::from_u16(ack.status) != OtaStatus::ChunkAck {
                        return Ok(ack);
                    }
                }
            }
            return Err(format!("no answer after {} tries of {} ms", self.retries + 1, self.timeout.as_millis()));
        }
        // Stop-and-wait: the kernel answers every chunk with the bytes it has in order.
        let total = u32::try_from(frame.len()).map_err(|_| "the frame is longer than 4 GiB".to_string())?;
        let mut offset = 0usize;
        let mut tries = 0;
        let mut datagram = [0u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
        loop {
            let end = (offset + CHUNK_MAX_DATA).min(frame.len());
            let header = ChunkHeader { seq: (offset / CHUNK_MAX_DATA) as u32, offset: offset as u32, total_len: total };
            let len = build_chunk(&mut datagram, header, &frame[offset..end]).ok_or("chunk")?;
            self.send(&datagram[..len])?;
            let deadline = Instant::now() + self.timeout;
            let mut advanced = false;
            while let Some(ack) = self.recv_ack(deadline) {
                if OtaStatus::from_u16(ack.status) != OtaStatus::ChunkAck {
                    return Ok(ack); // the verdict on the whole frame, or a refusal of the stream
                }
                let received = ack.detail as usize;
                if received >= end && end < frame.len() {
                    offset = end;
                    advanced = true;
                    break;
                }
                if received < offset && received % CHUNK_MAX_DATA == 0 {
                    offset = received; // the kernel started over (or lost its place): follow it
                    advanced = true;
                    break;
                }
            }
            if advanced {
                tries = 0;
            } else {
                tries += 1;
                if tries > self.retries {
                    return Err(format!("no answer to the chunk at byte {offset} after {tries} tries of {} ms", self.timeout.as_millis()));
                }
            }
        }
    }

    fn challenge(&self) -> Result<[u8; 32], String> {
        let mut reply = [0; 2048];
        for _ in 0..=self.retries {
            self.send(OTA_CHALLENGE)?;
            let deadline = Instant::now() + self.timeout;
            while let Some(n) = self.receive(&mut reply, deadline) {
                if n == 36 && reply.starts_with(OTA_CHALLENGE) {
                    return Ok(reply[4..36].try_into().unwrap());
                }
            }
        }
        Err("no challenge from target, check the address and provisioning".into())
    }

    fn frame(&mut self, kind: PushKind, flags: u16, payload: &[u8]) -> Result<Vec<u8>, String> {
        self.seq = self.seq.wrapping_add(1);
        let mut h = OtaHeader::for_payload(kind, flags | OTA_FLAG_EXPECT_ACK, self.seq, payload);
        if let Some(key) = &self.key {
            sign_ota_header(&challenge_key(key, &self.challenge()?), &mut h);
        }
        let mut frame = h.to_bytes().to_vec();
        frame.extend_from_slice(payload);
        Ok(frame)
    }

    /// The crash log: an acknowledgement that carries its length, then the text in chunks.
    /// The chunks are not acknowledged, so a lost one means asking again.
    fn read_pstore(&mut self, payload: &[u8]) -> Result<(OtaAck, Vec<u8>), String> {
        let mut last = String::from("no answer");
        for _ in 0..=self.retries {
            let frame = self.frame(PushKind::ReadPstore, 0, payload)?;
            let ack = match self.request(&frame) {
                Ok(ack) => ack,
                Err(why) => {
                    last = why;
                    continue;
                }
            };
            if OtaStatus::from_u16(ack.status) != OtaStatus::Ok {
                return Ok((ack, Vec::new()));
            }
            let total = ack.detail as usize;
            let mut text = Vec::new();
            let mut have = 0;
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + self.timeout;
            while have < total {
                let Some(len) = self.receive(&mut buf, deadline) else { break };
                if let Some((header, data)) = parse_chunk(&buf[..len]) {
                    let at = header.offset as usize;
                    if header.total_len as usize == total && at == have && at + data.len() <= total {
                        text.extend_from_slice(data);
                        have += data.len();
                    }
                }
            }
            if have == total {
                return Ok((ack, text));
            }
            last = format!("{have} of {total} crash-log bytes arrived");
        }
        Err(last)
    }
}

fn report(what: &str, ack: &OtaAck) -> i32 {
    let status = OtaStatus::from_u16(ack.status);
    println!("ota_ack request={what} status={status:?} seq={} epoch={} detail={}", ack.seq, ack.boot_epoch, ack.detail);
    i32::from(status != OtaStatus::Ok)
}

/// `makepad-kvm ota ...`. Exit status 0 when the kernel answered `Ok`.
pub fn command(args: &[String]) -> Result<i32, String> {
    let usage = || format!("usage:\n{USAGE}");
    let (mut to, mut timeout_ms, mut retries) = (None, 250u64, 20u32);
    let mut rest = Vec::new();
    let mut key = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut number = |flag: &str| args.next().and_then(|v| v.parse::<u64>().ok()).ok_or_else(|| format!("{flag} needs a number"));
        match arg.as_str() {
            "--key-file" => {
                let file = args.next().ok_or("--key-file needs a path to the raw 32-byte key")?;
                let bytes = std::fs::read(file).map_err(|e| format!("read key: {e}"))?;
                key = Some(bytes.try_into().map_err(|_| "expected a raw 32-byte key")?);
            }
            "--to" => to = Some(args.next().ok_or("--to needs <host:port>")?.clone()),
            "--timeout-ms" => timeout_ms = number("--timeout-ms")?.max(1),
            "--retries" => retries = number("--retries")? as u32,
            _ => rest.push(arg.as_str()),
        }
    }
    let to = to.ok_or_else(usage)?;
    let socket = UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| format!("socket: {e}"))?;
    socket.connect(&to).map_err(|e| format!("{to}: {e}"))?;
    // Sequence numbers differ between runs so an answer to an earlier request is recognised.
    let seq = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.subsec_nanos() & 0x00FF_FFFF) << 4;
    let mut client = Client { socket, timeout: Duration::from_millis(timeout_ms), retries, seq, key };
    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    match rest[..] {
        ["ping"] => {
            let frame = client.frame(PushKind::Ping, 0, &[])?;
            Ok(report("ping", &client.request(&frame)?))
        }
        ["read-pstore" | "console"] | ["read-pstore" | "console", _] => {
            let (ack, text) = client.read_pstore(if rest[0] == "console" { b"console" } else { b"" })?;
            let code = report(rest[0], &ack);
            match rest.get(1) {
                Some(path) => std::fs::write(path, &text).map_err(|e| format!("{path}: {e}"))?,
                None => std::io::stdout().write_all(&text).map_err(|e| e.to_string())?,
            }
            Ok(code)
        }
        ["commit-slot"] => {
            let frame = client.frame(PushKind::CommitSlot, 0, &[])?;
            Ok(report("commit-slot", &client.request(&frame)?))
        }
        ["patch", guest_path, file] => {
            let path_len = u16::try_from(guest_path.len()).ok().filter(|&n| n != 0).ok_or("the path in the guest must be 1..=65535 bytes")?;
            let mut payload = path_len.to_le_bytes().to_vec();
            payload.extend_from_slice(guest_path.as_bytes());
            payload.extend_from_slice(&read(file)?);
            let frame = client.frame(PushKind::JitSourcePatch, 0, &payload)?;
            Ok(report("patch", &client.request(&frame)?))
        }
        ["kexec", elf] | ["kexec", elf, "--dry-run"] => {
            let flags = if rest.len() == 3 { OTA_FLAG_DRY_RUN } else { 0 };
            let frame = client.frame(PushKind::KernelKexec, flags, &read(elf)?)?;
            Ok(report("kexec", &client.request(&frame)?))
        }
        ["reboot"] => {
            let frame = client.frame(PushKind::Reboot, 0, &[])?;
            Ok(report("reboot", &client.request(&frame)?))
        }
        _ => Err(usage()),
    }
}
