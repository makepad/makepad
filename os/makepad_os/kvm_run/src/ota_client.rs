//! `makepad-kvm ota`: the host end of the kernel's safe-mode responder. Sends one OTA frame
//! over UDP and prints the kernel's answer. A frame that fits a datagram goes as it is; a
//! longer one goes as a chunk stream, one chunk at a time, each repeated until the kernel
//! says it has it.

use makepad_os_core::net_proto::{build_chunk, parse_chunk, ChunkHeader, CHUNK_HDR_LEN, CHUNK_MAX_DATA, UDP_MAX_PAYLOAD};
use makepad_os_core::ota::{OtaAck, OtaHeader, OtaStatus, PushKind, OTA_ACK_LEN, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK};
use std::io::Write;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

pub const USAGE: &str = "makepad-kvm ota --to <host:port> [--timeout-ms N] [--retries N] <request>
requests:
  ping
  read-pstore [<out-file>]
  commit-slot
  patch <path-in-guest> <source-file>
  kexec <kernel.elf> [--dry-run]
  reboot";

struct Client {
    socket: UdpSocket,
    timeout: Duration,
    retries: u32,
    seq: u32,
}

impl Client {
    /// The next acknowledgement, skipping datagrams that are none. `None` on timeout.
    fn recv_ack(&self, deadline: Instant) -> Option<OtaAck> {
        let mut buf = [0u8; 2048];
        loop {
            let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
            self.socket.set_read_timeout(Some(left)).ok()?;
            let len = self.socket.recv(&mut buf).ok()?;
            if let Some(ack) = buf[..len].first_chunk::<OTA_ACK_LEN>().filter(|_| len == OTA_ACK_LEN).and_then(OtaAck::from_bytes) {
                return Some(ack);
            }
        }
    }

    /// Sends `frame` (header + payload) and returns the kernel's verdict on it.
    fn request(&self, frame: &[u8]) -> Result<OtaAck, String> {
        if frame.len() <= UDP_MAX_PAYLOAD {
            for _ in 0..=self.retries {
                self.socket.send(frame).map_err(|e| format!("send: {e}"))?;
                let deadline = Instant::now() + self.timeout;
                while let Some(ack) = self.recv_ack(deadline) {
                    if OtaStatus::from_u16(ack.status) != OtaStatus::ChunkAck {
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
            self.socket.send(&datagram[..len]).map_err(|e| format!("send: {e}"))?;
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

    fn frame(&mut self, kind: PushKind, flags: u16, payload: &[u8]) -> Vec<u8> {
        self.seq += 1;
        let mut frame = OtaHeader::for_payload(kind, flags | OTA_FLAG_EXPECT_ACK, self.seq, payload).to_bytes().to_vec();
        frame.extend_from_slice(payload);
        frame
    }

    /// The crash log: an acknowledgement that carries its length, then the text in chunks.
    /// The chunks are not acknowledged, so a lost one means asking again.
    fn read_pstore(&mut self) -> Result<(OtaAck, Vec<u8>), String> {
        let mut last = String::from("no answer");
        for _ in 0..=self.retries {
            let frame = self.frame(PushKind::ReadPstore, 0, &[]);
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
            let mut text = vec![0u8; total];
            let mut have = 0;
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + self.timeout;
            while have < total {
                let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else { break };
                let _ = self.socket.set_read_timeout(Some(left));
                let Ok(len) = self.socket.recv(&mut buf) else { break };
                if let Some((header, data)) = parse_chunk(&buf[..len]) {
                    let at = header.offset as usize;
                    if header.total_len as usize == total && at == have && at + data.len() <= total {
                        text[at..at + data.len()].copy_from_slice(data);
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
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut number = |flag: &str| args.next().and_then(|v| v.parse::<u64>().ok()).ok_or_else(|| format!("{flag} needs a number"));
        match arg.as_str() {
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
    let mut client = Client { socket, timeout: Duration::from_millis(timeout_ms), retries, seq };
    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    match rest[..] {
        ["ping"] => {
            let frame = client.frame(PushKind::Ping, 0, &[]);
            Ok(report("ping", &client.request(&frame)?))
        }
        ["read-pstore"] | ["read-pstore", _] => {
            let (ack, text) = client.read_pstore()?;
            let code = report("read-pstore", &ack);
            match rest.get(1) {
                Some(path) => std::fs::write(path, &text).map_err(|e| format!("{path}: {e}"))?,
                None => std::io::stdout().write_all(&text).map_err(|e| e.to_string())?,
            }
            Ok(code)
        }
        ["commit-slot"] => {
            let frame = client.frame(PushKind::CommitSlot, 0, &[]);
            Ok(report("commit-slot", &client.request(&frame)?))
        }
        ["patch", guest_path, file] => {
            let path_len = u16::try_from(guest_path.len()).ok().filter(|&n| n != 0).ok_or("the path in the guest must be 1..=65535 bytes")?;
            let mut payload = path_len.to_le_bytes().to_vec();
            payload.extend_from_slice(guest_path.as_bytes());
            payload.extend_from_slice(&read(file)?);
            let frame = client.frame(PushKind::JitSourcePatch, 0, &payload);
            Ok(report("patch", &client.request(&frame)?))
        }
        ["kexec", elf] | ["kexec", elf, "--dry-run"] => {
            let flags = if rest.len() == 3 { OTA_FLAG_DRY_RUN } else { 0 };
            let frame = client.frame(PushKind::KernelKexec, flags, &read(elf)?);
            Ok(report("kexec", &client.request(&frame)?))
        }
        ["reboot"] => {
            let frame = client.frame(PushKind::Reboot, 0, &[]);
            Ok(report("reboot", &client.request(&frame)?))
        }
        _ => Err(usage()),
    }
}
