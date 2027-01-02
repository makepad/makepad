//! Desk Link's screen encoder for the Rigol's desktop head: the RK3399's hardware H.264 encoder
//! codes the newest frame the Mali worker published (`hal_mali::WM_SCANOUT`) in place. The kernel
//! owns the encoder; no CPU reads a pixel. Only the WM's domain may see the desktop.
#![forbid(unsafe_code)]

use crate::hwenc_bridge::{HwEncCaps, HwEncProvider, HwEncSurface, EAGAIN, EOPNOTSUPP, EPERM, FORMAT_BGRA8888, KIND_RK3399_VEPU};
use crate::wm_scanout::DesktopScanout;
use makepad_os_core::abi::H264EncodeRequest;

const NAME: &str = "RK3399 VEPU H.264 (hardware)";
const NOMINAL_KBPS: u32 = 12_000;
/// The driver's stream buffer: no picture is longer.
const STREAM_BYTES: usize = 4 << 20;

/// The kernel's hardware encoder.
pub trait H264Engine: Send {
    /// Whether there is one and it works.
    fn is_up(&self) -> bool;
    /// Codes the picture in place into `out`: the length and whether it is an IDR.
    fn encode(&mut self, request: &H264EncodeRequest, out: &mut [u8]) -> Result<(usize, bool), i32>;
}

pub struct DesktopEncoder<E: H264Engine> {
    scanout: &'static DesktopScanout,
    engine: E,
    /// Whether domain `owner` is the WM (`wm_authority::is_owner`).
    is_wm: fn(u64) -> bool,
    /// Where the kernel puts a stream, allocated for the first picture.
    stream: Vec<u8>,
}

impl<E: H264Engine> DesktopEncoder<E> {
    pub fn new(scanout: &'static DesktopScanout, engine: E, is_wm: fn(u64) -> bool) -> Self {
        Self { scanout, engine, is_wm, stream: Vec::new() }
    }
}

impl<E: H264Engine> HwEncProvider for DesktopEncoder<E> {
    /// Up while a desktop head exists, at the size it renders, and the encoder works.
    fn caps(&self) -> Option<HwEncCaps> {
        let size = self.scanout.size()?;
        self.engine.is_up().then_some(HwEncCaps {
            kind: KIND_RK3399_VEPU, name: NAME, nominal_kbps: NOMINAL_KBPS,
            zero_copy_surface: true, is_hevc: false, fixed_size: Some(size),
        })
    }

    /// The encoder reads DMA memory only; a caller's own pixels would have to be copied there.
    fn encode_rgbx(&mut self, _: &[u32], _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<bool, i32> {
        Err(-EOPNOTSUPP)
    }

    /// Handle 0, the desktop, for the WM alone. `-EAGAIN` (skip this picture) while nothing is
    /// published at the asked size or the previous read still holds a frame.
    fn encode_surface(&mut self, owner: u64, surface: HwEncSurface, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
        if surface.handle != 0 || !(self.is_wm)(owner) { return Err(-EPERM) }
        if surface.format != FORMAT_BGRA8888 { return Err(-EOPNOTSUPP) }
        // Held until the hardware is done: the worker must not draw into a frame being read.
        let read = self.scanout.try_read().ok_or(-EAGAIN)?;
        let frame = &read.frame;
        if [frame.width, frame.height] != [surface.width, surface.height] { return Err(-EAGAIN) }
        if self.stream.is_empty() { self.stream = vec![0; STREAM_BYTES]; }
        let request = H264EncodeRequest {
            dma: frame.pa, stride_bytes: frame.stride_bytes, width: frame.width, height: frame.height,
            kbps: surface.bitrate_kbps, force_key: u32::from(force_key), reserved: 0,
        };
        let (len, key) = self.engine.encode(&request, &mut self.stream)?;
        out.extend_from_slice(&self.stream[..len]);
        Ok(key)
    }
}

/// The encoder behind the PAL.
#[cfg(not(test))]
struct Kernel(&'static makepad_os_core::abi::KernelPalTable);

#[cfg(not(test))]
impl Kernel {
    /// A kernel without the flag has a table that ends before the encoder's entries.
    fn has_entries(&self) -> bool {
        self.0.boot_flags & makepad_os_core::abi::BOOT_FLAG_H264_ENCODER != 0
    }
}

#[cfg(not(test))]
impl H264Engine for Kernel {
    fn is_up(&self) -> bool {
        self.has_entries() && (self.0.h264_encoder_id)() != 0
    }

    fn encode(&mut self, request: &H264EncodeRequest, out: &mut [u8]) -> Result<(usize, bool), i32> {
        if !self.has_entries() { return Err(-crate::hwenc_bridge::ENODEV) }
        let mut key = 0;
        let len = (self.0.h264_encode_dma)(request, out.as_mut_ptr(), out.len(), &mut key);
        usize::try_from(len).map(|len| (len, key != 0)).map_err(|_| len as i32)
    }
}

/// Installs the desktop encoder. Its caps stay `None` until the WM takes the desktop head.
#[cfg(not(test))]
pub fn register(pal: &'static makepad_os_core::abi::KernelPalTable) {
    let is_wm = |owner| crate::wm_authority::is_owner(owner, relax_compiler::domain::default_base());
    crate::hwenc_bridge::register_provider(Box::new(DesktopEncoder::new(&crate::hal_mali::WM_SCANOUT, Kernel(pal), is_wm)));
}
