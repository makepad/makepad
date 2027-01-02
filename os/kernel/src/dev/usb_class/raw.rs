//! The version 8 table entries as the JIT image calls them: its pointers turned into slices,
//! then the safe functions of `registry`. Both architectures' tables (`pal.rs`,
//! `pal_arm64.rs`) call these from their `extern "C"` entries with their `Platform`.
//!
//! A null or misaligned pointer with a non-zero count is refused (-EINVAL, or 0 for a list). The image
//! shares the kernel's address space and owns the memory it passes, as for every other entry.

use super::registry::{self as reg, EINVAL};
use super::Platform;
use core::slice;
use makepad_os_core::abi::*;

/// # Safety
/// `ptr` is null or valid for `len` elements of `T` for the call.
unsafe fn out<'a, T>(ptr: *mut T, len: usize) -> Option<&'a mut [T]> {
    match (ptr.is_null() || !ptr.is_aligned(), len) {
        (_, 0) => Some(&mut []),
        (true, _) => None,
        // Safety: the caller's contract.
        (false, _) => Some(unsafe { slice::from_raw_parts_mut(ptr, len) }),
    }
}

/// # Safety
/// As `out`, read-only.
unsafe fn inp<'a, T>(ptr: *const T, len: usize) -> Option<&'a [T]> {
    match (ptr.is_null() || !ptr.is_aligned(), len) {
        (_, 0) => Some(&[]),
        (true, _) => None,
        // Safety: the caller's contract.
        (false, _) => Some(unsafe { slice::from_raw_parts(ptr, len) }),
    }
}

/// # Safety
/// `ptr` is null or valid for one `T`.
unsafe fn one<'a, T>(ptr: *const T) -> Option<&'a T> {
    if !ptr.is_aligned() {
        return None;
    }
    // Safety: the caller's contract.
    unsafe { ptr.as_ref() }
}

macro_rules! lister {
    ($($name:ident: $t:ty => $f:ident;)*) => {$(
        /// # Safety
        /// `out` is null or valid for `cap` records.
        pub unsafe fn $name<P: Platform>(out: *mut $t, cap: usize) -> usize {
            // Safety: the caller's contract.
            match unsafe { self::out(out, cap) } {
                Some(out) => reg::$f::<P>(out),
                None => 0,
            }
        }
    )*};
}

lister! {
    audio_list: UsbAudioDeviceInfo => audio_list;
    midi_list: UsbMidiPortInfo => midi_list;
    video_list: UsbVideoDeviceInfo => video_list;
    blk_list: UsbBlkDeviceInfo => blk_list;
    serial_list: UsbSerialPortInfo => serial_list;
    device_list: UsbDeviceSummary => device_list;
}

/// # Safety
/// `cfg` is null or valid.
pub unsafe fn audio_open<P: Platform>(dev_id: u32, cfg: *const UsbAudioStreamCfg) -> i32 {
    // Safety: the caller's contract.
    unsafe { one(cfg) }.map_or(-EINVAL, |cfg| reg::audio_open::<P>(dev_id, cfg))
}

/// # Safety
/// `buf` is null or valid for `frames` frames of the stream's channels.
pub unsafe fn audio_io<P: Platform>(handle: u32, buf: *mut f32, frames: usize, timeout_ns: i64) -> i64 {
    let channels = match reg::audio_channels::<P>(handle) {
        Ok(c) => usize::from(c),
        Err(e) => return i64::from(e),
    };
    let Some(samples) = frames.checked_mul(channels) else { return -i64::from(EINVAL) };
    // Safety: the caller's contract; an `f32` and a `u32` have one size and alignment, and
    // only the bits move.
    match unsafe { out(buf.cast::<u32>(), samples) } {
        Some(bits) => reg::audio_io::<P>(handle, bits, timeout_ns),
        None => -i64::from(EINVAL),
    }
}

pub fn audio_close<P: Platform>(handle: u32) -> i32 {
    reg::audio_close::<P>(handle)
}

/// # Safety
/// `out` is null or valid for `cap` events.
pub unsafe fn midi_recv<P: Platform>(out: *mut UsbMidiEvent, cap: usize, timeout_ns: i64) -> i64 {
    // Safety: the caller's contract.
    unsafe { self::out(out, cap) }.map_or(-i64::from(EINVAL), |out| reg::midi_recv::<P>(out, timeout_ns))
}

/// # Safety
/// `packets` is null or valid for `count` packets.
pub unsafe fn midi_send<P: Platform>(port_id: u32, packets: *const [u8; 4], count: usize) -> i64 {
    // Safety: the caller's contract.
    unsafe { inp(packets, count) }.map_or(-i64::from(EINVAL), |p| reg::midi_send::<P>(port_id, p))
}

/// # Safety
/// `cfg` is null or valid.
pub unsafe fn video_open<P: Platform>(dev_id: u32, cfg: *const UsbVideoStreamCfg) -> i32 {
    // Safety: the caller's contract.
    unsafe { one(cfg) }.map_or(-EINVAL, |cfg| reg::video_open::<P>(dev_id, cfg))
}

/// # Safety
/// `meta` is null or valid; `dst` is null or valid for `cap` bytes.
pub unsafe fn video_read_frame<P: Platform>(handle: u32, meta: *mut UsbVideoFrameMeta, dst: *mut u8, cap: usize, timeout_ns: i64) -> i64 {
    // Safety: the caller's contract.
    let meta = if meta.is_aligned() { unsafe { meta.as_mut() } } else { None };
    // Safety: the caller's contract.
    let (Some(meta), Some(dst)) = (meta, unsafe { out(dst, cap) }) else { return -i64::from(EINVAL) };
    reg::video_read_frame::<P>(handle, meta, dst, timeout_ns)
}

pub fn video_close<P: Platform>(handle: u32) -> i32 {
    reg::video_close::<P>(handle)
}

/// # Safety
/// `dst` is null or valid for `bytes`.
pub unsafe fn blk_read<P: Platform>(dev_id: u32, start_block: u64, dst: *mut u8, bytes: usize) -> i32 {
    // Safety: the caller's contract.
    unsafe { out(dst, bytes) }.map_or(-EINVAL, |dst| reg::blk_read::<P>(dev_id, start_block, dst))
}

/// # Safety
/// `src` is null or valid for `bytes`.
pub unsafe fn blk_write<P: Platform>(dev_id: u32, start_block: u64, src: *const u8, bytes: usize, flags: u32) -> i32 {
    // Safety: the caller's contract.
    unsafe { inp(src, bytes) }.map_or(-EINVAL, |src| reg::blk_write::<P>(dev_id, start_block, src, flags))
}

/// # Safety
/// `cfg` is null or valid.
pub unsafe fn serial_config<P: Platform>(port_id: u32, cfg: *const UsbSerialConfig) -> i32 {
    // Safety: the caller's contract.
    unsafe { one(cfg) }.map_or(-EINVAL, |cfg| reg::serial_config::<P>(port_id, cfg))
}

/// # Safety
/// `buf` is null or valid for `len` bytes (read from for a write, written for a read).
pub unsafe fn serial_io<P: Platform>(port_id: u32, buf: *mut u8, len: usize, flags: u32, timeout_ns: i64) -> i64 {
    if flags & USB_SERIAL_IO_POLL != 0 {
        return reg::serial_poll::<P>(port_id, timeout_ns);
    }
    if flags & USB_SERIAL_IO_WRITE != 0 {
        // Safety: the caller's contract.
        return unsafe { inp(buf.cast_const(), len) }.map_or(-i64::from(EINVAL), |src| reg::serial_write::<P>(port_id, src, timeout_ns));
    }
    // Safety: the caller's contract.
    unsafe { out(buf, len) }.map_or(-i64::from(EINVAL), |dst| reg::serial_read::<P>(port_id, dst, timeout_ns))
}

/// # Safety
/// `req` is null or valid, and its `data` null or valid for `len` bytes. `caller` is the thread
/// that made the call.
pub unsafe fn device_xfer<P: Platform>(caller: reg::Caller, dev_id: u32, req: *mut UsbXferReq) -> i32 {
    // Safety: the caller's contract.
    let Some(req) = (if req.is_aligned() { unsafe { req.as_mut() } } else { None }) else { return -EINVAL };
    // Safety: the caller's contract for `data`.
    match unsafe { out(req.data as usize as *mut u8, req.len as usize) } {
        Some(data) => reg::device_xfer::<P>(caller, dev_id, req, data),
        None => {
            req.status = -EINVAL;
            -EINVAL
        }
    }
}
