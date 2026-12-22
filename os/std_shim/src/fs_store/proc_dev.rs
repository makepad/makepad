//! Synthesized files: `/proc`, the USB nodes under `/dev`, and the console.

use super::*;

/// Virtual read-only Linux-compatible boot identity synthesized from `pal().boot_epoch`.
pub(super) const PROC_BOOT_ID_PATH: &[u8] = b"/proc/sys/kernel/random/boot_id";
/// The machine's memory as Linux tells it, for whoever sizes a budget by it.
pub(super) const PROC_MEMINFO_PATH: &[u8] = b"/proc/meminfo";

pub(super) fn meminfo_bytes() -> Vec<u8> {
    let total = pal().total_ram_bytes;
    let free = (pal().free_frames)().saturating_mul(crate::heap::page_size() as u64).min(total);
    let (total, free) = (total / 1024, free / 1024);
    alloc::format!("MemTotal:       {total:8} kB\nMemFree:        {free:8} kB\nMemAvailable:   {free:8} kB\n").into_bytes()
}

/// Cached `(boot_epoch, uuid_with_newline)` so `/proc/sys/kernel/random/boot_id` is stable within
/// a single boot and changes across kexecs and cold power-cycles.
pub(super) static BOOT_ID_CACHE: Lock<Option<(u64, [u8; 37])>> = Lock::new(None);

/// Synthesizes a 37-byte RFC 4122 UUID line (`xxxxxxxx-xxxx-4xxx-8xxx-xxxxxxxxxxxx\n`) from
/// `pal().boot_epoch` plus once-per-boot entropy from `pal().getrandom`.
pub(super) fn boot_id_bytes() -> [u8; 37] {
    let epoch = pal().boot_epoch;
    let mut cache = BOOT_ID_CACHE.lock();
    if let Some((cached_epoch, bytes)) = *cache {
        if cached_epoch == epoch {
            return bytes;
        }
    }
    let mut rand = [0u8; 8];
    let _ = (pal().getrandom)(rand.as_mut_ptr(), rand.len());
    let mut h = Sha256::new();
    h.update(b"MKPBOOTID1");
    h.update(&epoch.to_le_bytes());
    h.update(&rand);
    let digest = h.finalize();
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&digest[..16]);
    uuid[6] = (uuid[6] & 0x0f) | 0x40; // version 4
    uuid[8] = (uuid[8] & 0x3f) | 0x80; // RFC 4122 variant

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 37];
    let mut pos = 0usize;
    for (i, &b) in uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out[pos] = b'-';
            pos += 1;
        }
        out[pos] = HEX[(b >> 4) as usize];
        out[pos + 1] = HEX[(b & 0x0f) as usize];
        pos += 2;
    }
    out[36] = b'\n';
    *cache = Some((epoch, out));
    out
}
const USB_NODE_COUNT: usize = 8;
pub(super) const USB_BLOCK_TRANSFER: usize = 64 * 1024;
const ACM_PREFIX: &[u8] = b"ttyACM";
const BRIDGE_PREFIX: &[u8] = b"ttyUSB";
pub(super) const BLOCK_PREFIX: &[u8] = b"usb-blk";

pub(super) fn usb_node_name(name: &[u8]) -> Option<(&[u8], usize)> {
    let prefix = [ACM_PREFIX, BRIDGE_PREFIX, BLOCK_PREFIX].into_iter().find(|p| name.starts_with(p))?;
    let suffix = &name[prefix.len()..];
    if suffix.is_empty() || (suffix.len() > 1 && suffix[0] == b'0') || !suffix.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let index = core::str::from_utf8(suffix).ok()?.parse::<usize>().ok()?;
    (prefix != BLOCK_PREFIX || index < USB_NODE_COUNT).then_some((prefix, index))
}

// Take one snapshot per lookup so listing and open agree even with mixed transports.
// Handles keep their attachment id when a different port later acquires the same name.
pub(super) fn serial_nodes() -> impl Iterator<Item = (&'static [u8], usize, UsbSerialPortInfo)> {
    let list = pal().usb_serial_list;
    let mut records = alloc::vec![UsbSerialPortInfo::default(); list(core::ptr::NonNull::dangling().as_ptr(), 0)];
    let count = list(records.as_mut_ptr(), records.len());
    records.truncate(count);
    let mut acm = 0;
    let mut bridge = 0;
    records.into_iter().filter_map(move |port| {
        let (prefix, next) = match port.transport {
            USB_SERIAL_ACM => (ACM_PREFIX, &mut acm),
            USB_SERIAL_BRIDGE => (BRIDGE_PREFIX, &mut bridge),
            _ => return None,
        };
        let index = *next;
        *next += 1;
        Some((prefix, index, port))
    })
}

// Each list returns the total device count, even if only a prefix fits in the buffer.
pub(super) fn usb_record<T: Default + Copy>(list: extern "C" fn(*mut T, usize) -> usize, index: usize) -> Option<T> {
    let mut records = [T::default(); USB_NODE_COUNT];
    (list(records.as_mut_ptr(), index + 1) > index).then_some(records[index])
}

pub(super) fn list_usb_nodes(entries: &mut Vec<(Vec<u8>, u8)>) {
    entries.retain(|(name, _)| usb_node_name(name).is_none());
    for (prefix, index, _) in serial_nodes() {
        let mut name = prefix.to_vec();
        name.extend_from_slice(alloc::format!("{index}").as_bytes());
        entries.push((name, DT_CHR));
    }
    let count = (pal().usb_blk_list)(core::ptr::NonNull::dangling().as_ptr(), 0);
    for index in 0..count.min(USB_NODE_COUNT) {
        let mut name = BLOCK_PREFIX.to_vec();
        name.push(b'0' + index as u8);
        entries.push((name, DT_BLK));
    }
}

pub(super) fn usb_blk_mode(writable: bool) -> u32 {
    S_IFBLK | if writable { 0o660 } else { 0o440 }
}

// File offsets and stat sizes in this shim are signed 64-bit byte counts.
pub(super) fn usb_blk_size(info: &UsbBlkDeviceInfo) -> Result<u64, i32> {
    info.blocks.checked_mul(u64::from(info.block_size)).filter(|&n| n <= i64::MAX as u64).ok_or(EINVAL)
}

// Two opens of the same disk must not read-modify-write the same block at once. Key the
// locks by stable device id so unplugging a disk cannot change its lock. Colliding ids
// just take turns. Waiters sleep while the owner is in the driver.
static USB_BLOCK_LOCKS: [RawFutexMutex; USB_NODE_COUNT] = [const { RawFutexMutex::new() }; USB_NODE_COUNT];
pub(super) struct UsbBlockGuard(#[allow(dead_code)] RawFutexMutexGuard<'static>);

impl UsbBlockGuard {
    pub(super) fn lock(id: u32) -> Self {
        Self(USB_BLOCK_LOCKS[id as usize % USB_NODE_COUNT].lock())
    }
}

pub(super) enum UsbBuffer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

pub(super) fn usb_io(file: &OpenFile, offset: Option<u64>, mut buf: UsbBuffer<'_>) -> isize {
    let flags = file.flags();
    let len = match &buf {
        UsbBuffer::Read(_) if flags & O_ACCMODE == 1 => return fail_long(EBADF),
        UsbBuffer::Write(_) if flags & O_ACCMODE == 0 => return fail_long(EBADF),
        UsbBuffer::Read(out) => out.len(),
        UsbBuffer::Write(data) => data.len(),
    };
    if let Node::UsbSerial { port_id, ref line } = file.node {
        if offset.is_some() {
            return fail_long(ESPIPE);
        }
        if len == 0 {
            return 0;
        }
        if !line.ready() { return fail_long(EPERM); }
        let (ptr, direction) = match buf {
            UsbBuffer::Read(out) => (out.as_mut_ptr(), 0),
            UsbBuffer::Write(data) => (data.as_ptr().cast_mut(), USB_SERIAL_IO_WRITE),
        };
        let timeout = if flags & O_NONBLOCK != 0 { 0 } else { -1 };
        let rc = (pal().usb_serial_io)(port_id, ptr, len, direction, timeout);
        // An unplugged port reads as EOF, as a tty does after a hangup (the kernel answers
        // ENODEV once the port is gone). Other negative results carry the kernel's errno.
        if rc == -i64::from(ENODEV) && direction == 0 {
            return 0;
        }
        return if rc < 0 { fail_long(-rc as i32) } else { rc as isize };
    }

    let Node::UsbBlk { dev_id, block_size, .. } = file.node else { unreachable!() };
    let _guard = UsbBlockGuard::lock(dev_id);
    let at = offset.unwrap_or_else(|| *file.pos.lock());
    let available = node_len(&file.node).saturating_sub(at);
    if len != 0 && available == 0 && matches!(buf, UsbBuffer::Write(_)) {
        return fail_long(ENOSPC);
    }
    let len = len.min(available as usize);
    if len == 0 {
        return 0;
    }
    let size = block_size as usize;
    let window = USB_BLOCK_TRANSFER / size * size;
    let mut skip = (at % u64::from(block_size)) as usize;
    let mut block = at / u64::from(block_size);
    let mut scratch = Vec::new();
    let mut done = 0;
    while done < len {
        let n = (len - done).min(window - skip);
        let whole = (skip + n).next_multiple_of(size);
        // Preserve the bytes on either side of a partial write. A whole-block write can
        // go straight from the caller's buffer to the disk.
        let mut rc = 0;
        if matches!(buf, UsbBuffer::Read(_)) || n != whole {
            scratch.resize(whole, 0);
            rc = (pal().usb_blk_read)(dev_id, block, scratch.as_mut_ptr(), whole);
        }
        if rc == 0 {
            match &mut buf {
                UsbBuffer::Read(out) => out[done..done + n].copy_from_slice(&scratch[skip..skip + n]),
                UsbBuffer::Write(data) => {
                    let src = &data[done..done + n];
                    let ptr = if n == whole { src.as_ptr() } else {
                        scratch[skip..skip + n].copy_from_slice(src);
                        scratch.as_ptr()
                    };
                    rc = (pal().usb_blk_write)(dev_id, block, ptr, whole, USB_BLK_WRITE_ALLOW);
                }
            }
        }
        if rc < 0 {
            if done == 0 { return fail_long(-rc); }
            break;
        }
        done += n;
        block += (whole / size) as u64;
        skip = 0;
    }
    if offset.is_none() {
        *file.pos.lock() = at + done as u64;
    }
    done as isize
}

pub(super) fn usb_serial_poll(port_id: u32, events: i16) -> i16 {
    const POLLERR: i16 = 8;
    const POLLHUP: i16 = 0x10;
    let ready = (pal().usb_serial_io)(port_id, core::ptr::null_mut(), 0, USB_SERIAL_IO_POLL, 0);
    if ready < 0 {
        return match -ready as i32 {
            EAGAIN => 0,
            ENODEV => POLLERR | POLLHUP,
            _ => POLLERR,
        };
    }
    let mut revents = 0;
    if ready & USB_SERIAL_READY_READ != 0 { revents |= events & POLLIN; }
    if ready & USB_SERIAL_READY_WRITE != 0 { revents |= events & POLLOUT; }
    if ready & USB_SERIAL_READY_HANGUP != 0 { revents |= POLLHUP; }
    revents
}

const RING: usize = 16 << 10;

pub(super) struct Capture {
    pub(super) total: u64,
    pub(super) ring: [u8; RING],
}

static STDOUT: Lock<Capture> = Lock::new(Capture { total: 0, ring: [0; RING] });

pub(crate) fn stdout_total() -> u64 {
    STDOUT.lock().total
}

pub(crate) fn stdout_tail(since: u64, out: &mut [u8]) -> usize {
    let capture = STDOUT.lock();
    let len = ((capture.total - since.min(capture.total)) as usize).min(RING).min(out.len());
    let start = capture.total - len as u64;
    for (i, byte) in out[..len].iter_mut().enumerate() {
        *byte = capture.ring[((start + i as u64) % RING as u64) as usize];
    }
    len
}

pub(super) fn write_console(bytes: &[u8], capture: bool) -> isize {
    #[cfg(not(test))]
    if let Some(written) = crate::pthread::with_console_sink(|sink| {
        // SAFETY: this thread pins its OpenFile throughout the call.
        write_file(unsafe { &*sink }, None, bytes)
    }) {
        return written;
    }
    if capture {
        let mut kept = STDOUT.lock();
        for &byte in bytes {
            let at = (kept.total % RING as u64) as usize;
            kept.ring[at] = byte;
            kept.total += 1;
        }
    }
    console(bytes);
    bytes.len() as isize
}
