//! Desk Link's screen encoder for the Rigol's desktop head: the newest frame the Mali worker
//! published (`hal_mali::WM_SCANOUT`), copied out on the CPU and coded as Constrained Baseline
//! H.264 whose changed macroblocks carry their pixels verbatim (I_PCM). Only the WM's domain may
//! read the desktop.
#![forbid(unsafe_code)]

use crate::hwenc_bridge::{HwEncCaps, HwEncProvider, HwEncSurface, EAGAIN, EINVAL, EOPNOTSUPP, EPERM, FORMAT_BGRA8888, KIND_RK3399_VEPU};
use crate::wm_scanout::{DesktopFrame, DesktopScanout};
use makepad_os_desklink::h264_ipcm::H264IpcmEncoder;

const NAME: &str = "Mali desktop scanout, H.264 I_PCM (CPU)";
/// Only sizes the viewers' buffers: unchanged macroblocks cost nothing, changed ones 384 bytes.
const NOMINAL_KBPS: u32 = 35_000;

/// Copies a published desktop frame out of its DMA buffer.
pub trait FrameSource: Send {
    /// Fills `out` with `frame.height` rows of `frame.width * 4` bytes (BGRA), tightly packed.
    fn read(&self, frame: &DesktopFrame, out: &mut [u8]);
}

/// One picture size's encoder and the scratch it reads into, kept across frames.
struct Stream {
    size: [u32; 2],
    encoder: H264IpcmEncoder,
    bytes: Vec<u8>,
    pixels: Vec<u32>,
}

impl Stream {
    /// The stream for `size`: the current one, or a new one (its first picture is a keyframe).
    fn at(slot: &mut Option<Stream>, size: [u32; 2]) -> Result<&mut Stream, i32> {
        if slot.as_ref().is_none_or(|s| s.size != size) {
            let encoder = H264IpcmEncoder::new(size[0], size[1]).map_err(|_| -EOPNOTSUPP)?;
            let pixels = size[0] as usize * size[1] as usize;
            *slot = Some(Stream { size, encoder, bytes: vec![0; pixels * 4], pixels: vec![0; pixels] });
        }
        Ok(slot.as_mut().expect("stream just set"))
    }
}

pub struct DesktopEncoder<S: FrameSource> {
    scanout: &'static DesktopScanout,
    source: S,
    /// Whether domain `owner` is the WM (`wm_authority::is_owner`).
    is_wm: fn(u64) -> bool,
    desktop: Option<Stream>,
    /// `mkp_hwenc_encode_frame` pictures: a caller's own pixels, with their own references.
    frames: Option<Stream>,
}

impl<S: FrameSource> DesktopEncoder<S> {
    pub fn new(scanout: &'static DesktopScanout, source: S, is_wm: fn(u64) -> bool) -> Self {
        Self { scanout, source, is_wm, desktop: None, frames: None }
    }
}

impl<S: FrameSource> HwEncProvider for DesktopEncoder<S> {
    /// Up while a desktop head exists, at the size it renders.
    fn caps(&self) -> Option<HwEncCaps> {
        let size = self.scanout.size()?;
        Some(HwEncCaps {
            kind: KIND_RK3399_VEPU, name: NAME, nominal_kbps: NOMINAL_KBPS,
            zero_copy_surface: true, is_hevc: false, fixed_size: Some(size),
        })
    }

    fn encode_rgbx(&mut self, rgbx: &[u32], width: u32, height: u32, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
        if rgbx.len() != width as usize * height as usize { return Err(-EINVAL) }
        let stream = Stream::at(&mut self.frames, [width, height])?;
        Ok(stream.encoder.encode_frame(rgbx, force_key, out).0)
    }

    /// Handle 0, the desktop, for the WM alone. `-EAGAIN` (skip this picture) while nothing is
    /// published at the asked size or the previous read still holds a frame.
    fn encode_surface(&mut self, owner: u64, surface: HwEncSurface, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
        if surface.handle != 0 || !(self.is_wm)(owner) { return Err(-EPERM) }
        if surface.format != FORMAT_BGRA8888 { return Err(-EOPNOTSUPP) }
        let size = [surface.width, surface.height];
        let stream = {
            let read = self.scanout.try_read().ok_or(-EAGAIN)?;
            // A resize in flight: the stream keeps its references for the size it has.
            if [read.frame.width, read.frame.height] != size { return Err(-EAGAIN) }
            let stream = Stream::at(&mut self.desktop, size)?;
            self.source.read(&read.frame, &mut stream.bytes);
            stream
        };
        // Little-endian BGRA is 0xAARRGGBB: the encoder's 0x00RRGGBB without alpha.
        for (px, bgra) in stream.pixels.iter_mut().zip(stream.bytes.chunks_exact(4)) {
            *px = u32::from_le_bytes([bgra[0], bgra[1], bgra[2], 0]);
        }
        Ok(stream.encoder.encode_frame(&stream.pixels, force_key, out).0)
    }
}

/// The live desktop buffers: physically contiguous DMA memory the CPU maps uncached.
#[cfg(not(test))]
struct DmaFrames(crate::hal_mali::PalGpuAlloc);

#[cfg(not(test))]
impl FrameSource for DmaFrames {
    fn read(&self, frame: &DesktopFrame, out: &mut [u8]) {
        use makepad_os_mali::GpuAlloc;
        let buf = makepad_os_mali::GpuBuf { va: frame.va, pa: frame.pa, len: frame.len };
        self.0.read_rows(&buf, 0, frame.stride_bytes as usize, frame.width as usize * 4, out);
    }
}

/// Installs the desktop encoder. Its caps stay `None` until the WM takes the desktop head.
#[cfg(not(test))]
pub fn register(pal: &'static makepad_os_core::abi::KernelPalTable) {
    let is_wm = |owner| crate::wm_authority::is_owner(owner, relax_compiler::domain::default_base());
    let source = DmaFrames(crate::hal_mali::PalGpuAlloc::new(pal));
    crate::hwenc_bridge::register_provider(Box::new(DesktopEncoder::new(&crate::hal_mali::WM_SCANOUT, source, is_wm)));
}
