//! Linux hidraw bridge. Only the FIDO HID usage page and application
//! collection are eligible. A report is exactly one hidraw write or read.
use crate::{Error::{Data, NotAllowed, NotSupported}, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

const INIT: u8 = 0x86;
const CBOR: u8 = 0x90;
const KEEPALIVE: u8 = 0xbb;
const MAX_PAYLOAD: usize = 57 + 128 * 59;

fn ready(file: &File, until: Instant) -> Result<()> {
    use std::ffi::{c_int, c_short, c_ulong};
    #[repr(C)]
    struct PollFd { fd: c_int, events: c_short, revents: c_short }
    unsafe extern "C" { fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int; }
    let mut fd = PollFd { fd: file.as_raw_fd(), events: 1, revents: 0 };
    let ms = until.saturating_duration_since(Instant::now()).as_millis() as c_int;
    if ms <= 0 { return Err(NotAllowed); }
    // SAFETY: fd is a single writable Linux pollfd, the File outlives the
    // synchronous call, and the kernel retains no pointer after it returns.
    let n = unsafe { poll(&mut fd, 1, ms) };
    if n == 1 && fd.revents == 1 { Ok(()) } else { Err(NotAllowed) }
}

fn exchange(device: &mut File, channel: [u8; 4], command: u8, data: &[u8], until: Instant) -> Result<Vec<u8>> {
    if data.len() > MAX_PAYLOAD { return Err(NotSupported); }
    let mut packet = [0; 65];
    packet[1..5].copy_from_slice(&channel);
    packet[5] = command;
    packet[6..8].copy_from_slice(&(data.len() as u16).to_be_bytes());
    let first = data.len().min(57);
    packet[8..8 + first].copy_from_slice(&data[..first]);
    let send = |dev: &mut File, msg: &[u8]| {
        if dev.write(msg).ok() == Some(msg.len()) { Ok(()) } else { Err(NotAllowed) }
    };
    send(device, &packet)?;
    for (seq, bytes) in data[first..].chunks(59).enumerate() {
        packet[5] = seq as u8;
        packet[6..].fill(0);
        packet[6..6 + bytes.len()].copy_from_slice(bytes);
        send(device, &packet)?;
    }
    let mut bytes = vec![];
    let mut expected = 0;
    let mut seq = 0;
    loop {
        ready(device, until)?;
        let mut frame = [0; 64];
        if device.read(&mut frame).ok() != Some(frame.len()) { return Err(NotAllowed); }
        if frame[..4] != channel { continue; }
        let offset = if expected == 0 {
            if frame[4] == KEEPALIVE { continue; }
            if frame[4] != command { return Err(NotAllowed); }
            expected = usize::from(u16::from_be_bytes([frame[5], frame[6]]));
            if expected > MAX_PAYLOAD { return Err(Data); }
            7
        } else {
            if frame[4] != seq { return Err(Data); }
            seq += 1;
            5
        };
        let count = (expected - bytes.len()).min(frame.len() - offset);
        bytes.extend_from_slice(&frame[offset..offset + count]);
        if bytes.len() == expected { return Ok(bytes); }
    }
}

pub fn transact(command: &[u8]) -> Result<Vec<u8>> {
    let mut devices = fs::read_dir("/sys/class/hidraw").map_err(|_| NotSupported)?.flatten().filter_map(|entry| {
        let path = std::path::Path::new("/dev").join(entry.file_name());
        let descriptor = entry.path().join("device/report_descriptor");
        let usage = [0x06, 0xd0, 0xf1, 0x09, 0x01, 0xa1, 0x01];
        if !fs::read(&descriptor).ok()?.starts_with(&usage) { return None; }
        let file = OpenOptions::new().read(true).write(true).open(path).ok()?;
        fs::read(descriptor).ok()?.starts_with(&usage).then_some(file)
    });
    let mut file = devices.next().ok_or(NotAllowed)?;
    if devices.next().is_some() { return Err(NotAllowed); }
    let mut nonce = [0; 8];
    File::open("/dev/urandom").and_then(|mut rng| rng.read_exact(&mut nonce)).map_err(|_| NotAllowed)?;
    let init = exchange(&mut file, [255; 4], INIT, &nonce, Instant::now() + Duration::from_secs(3))?;
    if init.len() < 17 || init[..8] != nonce || init[16] & 4 == 0 { return Err(NotSupported); }
    let channel = init[8..12].try_into().map_err(|_| Data)?;
    if channel == [0; 4] || channel == [255; 4] { return Err(Data); }
    exchange(&mut file, channel, CBOR, command, Instant::now() + Duration::from_secs(120))
}
