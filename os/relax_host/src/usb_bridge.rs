//! USB class devices for the resident image and the programs it compiles.

use makepad_os_core::abi::{
    KernelPalTable, UsbAudioDeviceInfo, UsbAudioStreamCfg, UsbBlkDeviceInfo, UsbDeviceSummary,
    UsbMidiEvent, UsbMidiPortInfo, UsbSerialPortInfo, UsbVideoDeviceInfo, UsbVideoFrameMeta,
    UsbVideoStreamCfg, UsbXferReq, USB_AUDIO_DIR_CAPTURE, USB_AUDIO_DIR_PLAYBACK, USB_XFER_BULK,
    USB_XFER_CONTROL, USB_XFER_INTERRUPT,
};
use makepad_os_core::drv::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::{DeviceDesc, SetupPacket, UsbSpeed, DESC_CONFIG};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

#[cfg(feature = "selftest")]
pub use crate::driver_pal::bind_pal_usb_device;

// PAL calls return negative errno values.
const EPERM: i32 = -1;
const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const ENOMEM: i32 = -12;
const EBUSY: i32 = -16;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const ENOSPC: i32 = -28;
const EPIPE: i32 = -32;
const ETIMEDOUT: i32 = -110;

static PAL: OnceLock<&'static KernelPalTable> = OnceLock::new();

fn pal() -> &'static KernelPalTable {
    PAL.get().expect("the USB bridge is installed at boot")
}

/// JIT programs call these entries directly through the image's symbol table.
pub(super) fn init(table: &'static KernelPalTable) -> Result<(), String> {
    PAL.set(table).map_err(|_| "the USB bridge was already installed")?;
    let symbols = [
        ("mkp_usb_audio_list", table.usb_audio_list as *const () as usize),
        ("mkp_usb_audio_open", table.usb_audio_open as *const () as usize),
        ("mkp_usb_audio_io", table.usb_audio_io as *const () as usize),
        ("mkp_usb_audio_close", table.usb_audio_close as *const () as usize),
        ("mkp_usb_midi_list", table.usb_midi_list as *const () as usize),
        ("mkp_usb_midi_recv", table.usb_midi_recv as *const () as usize),
        ("mkp_usb_midi_send", table.usb_midi_send as *const () as usize),
        ("mkp_usb_video_list", table.usb_video_list as *const () as usize),
        ("mkp_usb_video_open", table.usb_video_open as *const () as usize),
        ("mkp_usb_video_read_frame", table.usb_video_read_frame as *const () as usize),
        ("mkp_usb_video_close", table.usb_video_close as *const () as usize),
        ("mkp_usb_blk_list", table.usb_blk_list as *const () as usize),
        ("mkp_usb_blk_read", table.usb_blk_read as *const () as usize),
        ("mkp_usb_blk_write", table.usb_blk_write as *const () as usize),
        ("mkp_usb_serial_list", table.usb_serial_list as *const () as usize),
        ("mkp_usb_serial_config", table.usb_serial_config as *const () as usize),
        ("mkp_usb_serial_io", table.usb_serial_io as *const () as usize),
        ("mkp_usb_device_list", table.usb_device_list as *const () as usize),
        ("mkp_usb_device_xfer", table.usb_device_xfer as *const () as usize),
    ];
    for (name, addr) in symbols {
        if !makepad_os_std_shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    Ok(())
}

/// Most lists fit in the first read. Devices may come or go before the second.
fn list<T: Copy + Default>(read: extern "C" fn(*mut T, usize) -> usize) -> Vec<T> {
    let mut first = [T::default(); 8];
    let total = read(first.as_mut_ptr(), first.len());
    if total <= first.len() {
        return first[..total].to_vec();
    }
    let mut devices = vec![T::default(); total];
    let total = read(devices.as_mut_ptr(), devices.len());
    devices.truncate(total);
    devices
}

pub fn audio_devices() -> Vec<UsbAudioDeviceInfo> {
    list(pal().usb_audio_list)
}

pub fn midi_ports() -> Vec<UsbMidiPortInfo> {
    list(pal().usb_midi_list)
}

pub fn video_devices() -> Vec<UsbVideoDeviceInfo> {
    list(pal().usb_video_list)
}

pub fn blk_devices() -> Vec<UsbBlkDeviceInfo> {
    list(pal().usb_blk_list)
}

pub fn serial_ports() -> Vec<UsbSerialPortInfo> {
    list(pal().usb_serial_list)
}

pub fn usb_devices() -> Vec<UsbDeviceSummary> {
    list(pal().usb_device_list)
}

/// The sequence of `usb_devices`, once it is not `seen` or after `timeout_ms`
/// (`makepad_os_audio_host::wait_usb_topology`).
pub fn wait_topology(seen: u32, timeout_ms: u32) -> Option<u32> {
    makepad_os_audio_host::wait_usb_topology(pal(), seen, timeout_ms)
}

pub fn name_str(name: &[u8]) -> &str {
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    std::str::from_utf8(&name[..end]).unwrap_or("")
}

struct AudioState {
    stop: AtomicBool,
    disconnected: AtomicBool,
}

pub struct UsbAudioStream {
    handle: Option<u32>,
    dir: u32,
    channels: usize,
    state: Arc<AudioState>,
    worker: Option<JoinHandle<Result<(), i32>>>,
}

pub fn open_audio(dev_id: u32, dir: u32, rate: u32, channels: u16) -> Result<UsbAudioStream, i32> {
    if !matches!(dir, USB_AUDIO_DIR_PLAYBACK | USB_AUDIO_DIR_CAPTURE) {
        return Err(EINVAL);
    }
    // The sample buffer must use the same channel count the kernel opens.
    let channels = if channels == 0 {
        let device = audio_devices().into_iter().find(|d| d.dev_id == dev_id).ok_or(ENODEV)?;
        u16::from(if dir == USB_AUDIO_DIR_PLAYBACK { device.playback_channels } else { device.capture_channels })
    } else {
        channels
    };
    if channels == 0 {
        return Err(EINVAL);
    }
    let cfg = UsbAudioStreamCfg { dir, sample_rate: rate, channels, ..Default::default() };
    let handle = (pal().usb_audio_open)(dev_id, &cfg);
    if handle <= 0 {
        return Err(if handle == 0 { EIO } else { handle });
    }
    Ok(UsbAudioStream {
        handle: Some(handle as u32),
        dir,
        channels: usize::from(channels),
        state: Arc::new(AudioState { stop: AtomicBool::new(false), disconnected: AtomicBool::new(false) }),
        worker: None,
    })
}

impl UsbAudioStream {
    pub fn start(&mut self, mut callback: Box<dyn FnMut(&mut [f32]) + Send>) -> Result<(), i32> {
        let handle = self.handle.ok_or(ENODEV)?;
        if self.worker.is_some() {
            return Err(EBUSY);
        }
        let state = self.state.clone();
        let channels = self.channels;
        let playback = self.dir == USB_AUDIO_DIR_PLAYBACK;
        let io = pal().usb_audio_io;
        let worker = thread::Builder::new().name("usb-audio".into()).spawn(move || {
            const FRAMES: usize = 256;
            const TIMEOUT_NS: i64 = 100_000_000;
            let mut samples = vec![0.0; FRAMES * channels];
            // A short write keeps its tail, even across a timeout.
            let mut offset = if playback { FRAMES } else { 0 };
            while !state.stop.load(Ordering::Acquire) {
                if offset == FRAMES {
                    callback(&mut samples);
                    offset = 0;
                }
                let frames = FRAMES - offset;
                let moved = io(handle, samples[offset * channels..].as_mut_ptr(), frames, TIMEOUT_NS);
                match moved {
                    n if n == i64::from(ENODEV) => {
                        state.disconnected.store(true, Ordering::Release);
                        break;
                    }
                    n if n == i64::from(ETIMEDOUT) || n == i64::from(EAGAIN) => continue,
                    n if n < 0 => return Err(n as i32),
                    // The kernel waits until frames moved, or says why none did.
                    n if n == 0 || n as usize > frames => return Err(EIO),
                    n if playback => offset += n as usize,
                    n => callback(&mut samples[..n as usize * channels]),
                }
            }
            Ok(())
        }).map_err(|e| e.raw_os_error().map_or(EIO, |errno| -errno))?;
        self.worker = Some(worker);
        Ok(())
    }

    pub fn is_disconnected(&self) -> bool {
        self.state.disconnected.load(Ordering::Acquire)
    }

    /// Finish any pending I/O before giving its handle back to the kernel.
    pub fn stop(&mut self) -> Result<(), i32> {
        self.state.stop.store(true, Ordering::Release);
        let pumped = self.worker.take().map_or(Ok(()), |worker| worker.join().unwrap_or(Err(EIO)));
        if let Some(handle) = self.handle.take() {
            let rc = (pal().usb_audio_close)(handle);
            if rc == ENODEV {
                self.state.disconnected.store(true, Ordering::Release);
            } else if rc < 0 {
                return Err(rc);
            }
        }
        pumped
    }
}

impl Drop for UsbAudioStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Replace the last batch with the packets the PAL received, oldest first.
pub fn midi_recv(out: &mut Vec<UsbMidiEvent>, timeout_ns: i64) -> Result<usize, i32> {
    out.clear();
    if out.capacity() == 0 {
        out.reserve(32);
    }
    let count = (pal().usb_midi_recv)(out.as_mut_ptr(), out.capacity(), timeout_ns);
    if count < 0 {
        return Err(count as i32);
    }
    if count as usize > out.capacity() {
        return Err(EIO);
    }
    // The PAL wrote this many whole events into the reserved space.
    unsafe { out.set_len(count as usize) };
    Ok(out.len())
}

pub fn midi_send(port_id: u32, packets: &[[u8; 4]]) -> Result<usize, i32> {
    let count = (pal().usb_midi_send)(port_id, packets.as_ptr(), packets.len());
    if count < 0 {
        return Err(count as i32);
    }
    if count as usize > packets.len() {
        return Err(EIO);
    }
    Ok(count as usize)
}

pub struct UsbVideoStream {
    handle: u32,
}

pub fn open_video(dev_id: u32, cfg: UsbVideoStreamCfg) -> Result<UsbVideoStream, i32> {
    let handle = (pal().usb_video_open)(dev_id, &cfg);
    if handle < 0 {
        return Err(handle);
    }
    Ok(UsbVideoStream { handle: handle as u32 })
}

impl UsbVideoStream {
    pub fn read_frame(&mut self, out: &mut Vec<u8>, timeout_ns: i64) -> Result<UsbVideoFrameMeta, i32> {
        out.clear();
        let mut meta = UsbVideoFrameMeta::default();
        let read = pal().usb_video_read_frame;
        let started = (timeout_ns > 0).then(Instant::now);
        let mut bytes = read(self.handle, &mut meta, out.as_mut_ptr(), out.capacity(), timeout_ns);
        if bytes == i64::from(ENOSPC) {
            out.try_reserve_exact(meta.bytes as usize).map_err(|_| ENOMEM)?;
            // Both reads share the caller's timeout, even if a newer frame arrives between them.
            let remaining = started.map_or(timeout_ns, |t| {
                timeout_ns - t.elapsed().as_nanos().min(timeout_ns as u128) as i64
            });
            bytes = read(self.handle, &mut meta, out.as_mut_ptr(), out.capacity(), remaining);
            if remaining == 0 && timeout_ns > 0 && bytes == i64::from(EAGAIN) {
                return Err(ETIMEDOUT);
            }
        }
        if bytes < 0 {
            return Err(bytes as i32);
        }
        if bytes != i64::from(meta.bytes) || bytes as usize > out.capacity() {
            return Err(EIO);
        }
        // Only the bytes the PAL filled belong to this frame.
        unsafe { out.set_len(bytes as usize) };
        Ok(meta)
    }
}

impl Drop for UsbVideoStream {
    fn drop(&mut self) {
        (pal().usb_video_close)(self.handle);
    }
}

/// Convert each Y0 U Y1 V pair to two opaque RGBA pixels, skipping camera row padding.
pub fn yuy2_to_rgba(src: &[u8], width: usize, height: usize, stride: usize, dst: &mut [u8]) -> Result<(), i32> {
    let row = width.checked_mul(2).ok_or(EINVAL)?;
    let rgba_row = width.checked_mul(4).ok_or(EINVAL)?;
    if width == 0 || width % 2 != 0 || height == 0 || stride < row {
        return Err(EINVAL);
    }
    let input_len = (height - 1).checked_mul(stride).and_then(|n| n.checked_add(row)).ok_or(EINVAL)?;
    let src = src.get(..input_len).ok_or(EINVAL)?;
    let dst = dst.get_mut(..height.checked_mul(rgba_row).ok_or(EINVAL)?).ok_or(ENOSPC)?;
    for (line, pixels) in src.chunks(stride).zip(dst.chunks_exact_mut(rgba_row)) {
        for (pair, rgba) in line[..row].chunks_exact(4).zip(pixels.chunks_exact_mut(8)) {
            let u = i32::from(pair[1]) - 128;
            let v = i32::from(pair[3]) - 128;
            for (y, pixel) in [pair[0], pair[2]].into_iter().zip(rgba.chunks_exact_mut(4)) {
                let luma = 298 * (i32::from(y) - 16) + 128;
                let channel = |chroma: i32| ((luma + chroma) >> 8).clamp(0, 255) as u8;
                pixel.copy_from_slice(&[channel(409 * v), channel(-100 * u - 208 * v), channel(516 * u), 255]);
            }
        }
    }
    Ok(())
}

fn usb_error(errno: i32) -> UsbError {
    match errno {
        ENODEV => UsbError::Disconnected,
        ETIMEDOUT => UsbError::Timeout,
        EPIPE => UsbError::Stall,
        EINVAL => UsbError::InvalidArg,
        EPERM | EBUSY => UsbError::PermissionDenied,
        _ => UsbError::Io,
    }
}

/// One unclaimed device. Its kernel id stays retired after unplug.
pub struct PalUsbCap {
    dev_id: u32,
    desc: DeviceDesc,
    speed: UsbSpeed,
    config: Vec<u8>,
    connected: bool,
}

enum EndpointBuffer<'a> {
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

impl PalUsbCap {
    pub fn open(dev_id: u32) -> Result<Self, i32> {
        let d = usb_devices().into_iter().find(|d| d.dev_id == dev_id).ok_or(ENODEV)?;
        if d.bound != 0 {
            return Err(EBUSY);
        }
        let mut cap = Self {
            dev_id,
            desc: DeviceDesc {
                usb_bcd: d.usb_bcd,
                class: d.class,
                max_packet0: d.max_packet0,
                vendor: d.vendor,
                product: d.product,
                configs: d.configs,
            },
            speed: UsbSpeed::from_port_speed(u32::from(d.speed)).ok_or(EINVAL)?,
            config: Vec::new(),
            connected: true,
        };
        // The nine-byte header gives the length including all interface and endpoint records.
        let mut header = [0; 9];
        let setup = SetupPacket::get_descriptor(DESC_CONFIG, 0, header.len() as u16);
        if cap.control(setup, &mut header, 1000)? != header.len() || header[0] != 9 || header[1] != DESC_CONFIG {
            return Err(EIO);
        }
        let length = u16::from_le_bytes([header[2], header[3]]);
        if usize::from(length) < header.len() {
            return Err(EIO);
        }
        let mut config = vec![0; usize::from(length)];
        let setup = SetupPacket::get_descriptor(DESC_CONFIG, 0, length);
        if cap.control(setup, &mut config, 1000)? != config.len() || !config.starts_with(&header) {
            return Err(EIO);
        }
        cap.config = config;
        Ok(cap)
    }

    fn transfer(&mut self, mut req: UsbXferReq) -> Result<usize, i32> {
        if !self.connected {
            return Err(ENODEV);
        }
        let rc = (pal().usb_device_xfer)(self.dev_id, &mut req);
        if rc < 0 {
            if rc == ENODEV {
                self.connected = false;
            }
            return Err(rc);
        }
        if req.actual > req.len {
            return Err(EIO);
        }
        Ok(req.actual as usize)
    }

    fn control(&mut self, setup: SetupPacket, data: &mut [u8], timeout_ms: u32) -> Result<usize, i32> {
        if data.len() != usize::from(setup.length) {
            return Err(EINVAL);
        }
        self.transfer(UsbXferReq {
            kind: USB_XFER_CONTROL,
            setup: setup.to_u64().to_le_bytes(),
            data: data.as_mut_ptr() as u64,
            len: u32::from(setup.length),
            timeout_ms,
            ..Default::default()
        })
    }

    fn endpoint(&mut self, kind: u32, ep: u8, buffer: EndpointBuffer<'_>, timeout_ms: u32) -> Result<usize, UsbError> {
        if !(1..=15).contains(&(ep & 0x7f)) {
            return Err(UsbError::InvalidArg);
        }
        // Only a mutable slice can back an endpoint that writes into caller memory.
        let (data, len) = match buffer {
            EndpointBuffer::In(buf) if ep & 0x80 != 0 => (buf.as_mut_ptr() as u64, buf.len()),
            EndpointBuffer::Out(buf) if ep & 0x80 == 0 => (buf.as_ptr() as u64, buf.len()),
            _ => return Err(UsbError::InvalidArg),
        };
        self.transfer(UsbXferReq {
            kind,
            endpoint: ep,
            data,
            len: u32::try_from(len).map_err(|_| UsbError::InvalidArg)?,
            timeout_ms,
            ..Default::default()
        }).map_err(usb_error)
    }
}

/// The devices of this machine, for a driver in the library half of the image.
pub struct PalUsbHost;

impl makepad_os_relax_host::wifi_host::UsbHost for PalUsbHost {
    type Device = PalUsbCap;
    fn devices(&self) -> Vec<UsbDeviceSummary> { usb_devices() }
    fn open(&self, dev_id: u32) -> Result<PalUsbCap, i32> { PalUsbCap::open(dev_id) }
    fn watch(&self, waiter: thread::Thread) -> bool {
        use makepad_os_relax_host::host_net::usb_changed;
        // The network stack waits for a card the same way.
        let watched = makepad_os_audio_host::watch_usb_topology(pal(), "net-hotplug", move || {
            waiter.unpark();
            usb_changed();
        });
        if watched { usb_changed(); }
        watched
    }
}

impl UsbDeviceCap for PalUsbCap {
    fn device_desc(&self) -> DeviceDesc {
        self.desc
    }

    fn speed(&self) -> UsbSpeed {
        self.speed
    }

    fn config_desc(&self) -> &[u8] {
        &self.config
    }

    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.control(setup, data, timeout_ms).map_err(usb_error)
    }

    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.endpoint(USB_XFER_BULK, ep, EndpointBuffer::In(buf), timeout_ms)
    }

    fn bulk_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.endpoint(USB_XFER_BULK, ep, EndpointBuffer::Out(data), timeout_ms)
    }

    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.endpoint(USB_XFER_INTERRUPT, ep, EndpointBuffer::In(buf), timeout_ms)
    }

    fn interrupt_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        self.endpoint(USB_XFER_INTERRUPT, ep, EndpointBuffer::Out(data), timeout_ms)
    }

    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        self.control_transfer(SetupPacket::clear_endpoint_halt(ep), &mut [], 1000).map(|_| ())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yuy2_converts_bt601_pairs_and_skips_row_padding() {
        let src = [235, 128, 16, 128, 81, 90, 81, 240, 13, 37,
                   145, 54, 145, 34, 16, 128, 235, 128];
        let mut rgba = [0; 32];
        yuy2_to_rgba(&src, 4, 2, 10, &mut rgba).unwrap();
        let white = [255, 255, 255, 255];
        let black = [0, 0, 0, 255];
        let red = [255, 0, 0, 255];
        let green = [0, 255, 1, 255];
        assert_eq!(rgba.as_chunks::<4>().0, [white, black, red, red, green, green, black, white]);
        assert_eq!(yuy2_to_rgba(&src[..17], 4, 2, 10, &mut rgba), Err(EINVAL));
        assert_eq!(yuy2_to_rgba(&src, 4, 2, 10, &mut rgba[..31]), Err(ENOSPC));
    }

    #[test]
    fn name_ends_at_first_nul_or_end_of_field() {
        assert_eq!(name_str(b"Keyboard"), "Keyboard");
        assert_eq!(name_str(b"Port\0\0\0\0"), "Port");
        assert_eq!(name_str(b"\0unused"), "");
    }

    #[test]
    fn transfer_errors_match_the_safe_capability() {
        for (errno, expected) in [
            (-19, UsbError::Disconnected), (-110, UsbError::Timeout), (-32, UsbError::Stall),
            (-22, UsbError::InvalidArg), (-1, UsbError::PermissionDenied), (-16, UsbError::PermissionDenied),
            (-5, UsbError::Io), (-11, UsbError::Io),
        ] {
            assert_eq!(usb_error(errno), expected, "errno {errno}");
        }
    }
}
