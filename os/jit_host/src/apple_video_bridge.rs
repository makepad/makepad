//! Apple Silicon zero-copy scanout encoder. SCALER0 converts the presented AGX surface to
//! NV12 and the resident AVE session produces an H.264 or HEVC Annex-B access unit.
#![deny(unsafe_code)]

use crate::hwenc_bridge::{
    self, HwEncCaps, HwEncProvider, HwEncSurface, FORMAT_BGRA8888, FORMAT_NV12, FORMAT_RGBX8888,
    KIND_APPLE_AVE,
};
use makepad_os_core::abi::KernelPalTable;
use std::sync::atomic::{AtomicU64, Ordering};

const EPERM: i32 = 1;
const EAGAIN: i32 = 11;
const EIO: i32 = 5;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;

pub use makepad_os_apple_core::video_handoff::{
    AppleVideoHandoff, APPLE_VIDEO_HANDOFF_KEY, APPLE_VIDEO_HANDOFF_MAGIC,
    APPLE_VIDEO_HANDOFF_VERSION, APPLE_VIDEO_HANDOFF_BYTES, APPLE_VIDEO_FLAG_ZERO_COPY, APPLE_VIDEO_FLAG_HEVC,
};

/// Minimum output buffer capacity reserved once per `HandoffAppleVideoBackend` so steady-state
/// 1080p120 encodes allocate zero heap memory (`3 MiB`, matching `AVE` 1080p `CodedData` slots).
const MIN_ACCESS_UNIT_CAP: usize = 3 * 1024 * 1024;

/// Minimum supported hardware encode dimensions for `SCALER0` + `AVE` (macroblock-aligned).
const MIN_DIM: u32 = 16;

/// Snapshot of the most recently retired linear `AGX` scanout surface (1:1 seam with
/// `makepad_os_hal_agx::AgxPresentedSurface`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentedSurface {
    pub phys_addr: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub frame: u64,
    pub present_ns: u64,
}

/// Hardware backend contract implemented by the bare-metal M1..M5 `SCALER0` + `AVE` pipeline
/// (or a host test double).
pub trait AppleVideoEncBackend: Send {
    /// True while `SCALER0` and `AVE` are powered, initialized, and fault-free.
    fn is_healthy(&self) -> bool;

    /// Nominal target bitrate in kbps reported through `mkp_hwenc_caps`.
    fn nominal_kbps(&self) -> u32;

    /// True when the active `AVE` session emits Annex-B H.265/HEVC (`VPS+SPS+PPS+IDR`) instead of H.264.
    fn is_hevc(&self) -> bool {
        false
    }

    /// `Some(session size)` for an encoder that takes only whole presented scanouts. The
    /// provider then reports the presented scanout's size, and the backend reopens its
    /// session when a picture of another size arrives.
    fn fixed_size(&self) -> Option<[u32; 2]> { None }

    /// Zero-copy encode from a verified physical DMA surface (`phys_addr` + `stride_bytes`).
    /// For `FORMAT_BGRA8888` / `FORMAT_RGBX8888`, hardware `SCALER0` converts directly to NV12
    /// before `AVE` encodes one Annex-B access unit into `out`; for `FORMAT_NV12`, `AVE` encodes
    /// directly from `phys_addr` (`uv_pa = phys_addr + stride_bytes * height`).
    /// Returns `Ok(is_keyframe)` or a negative errno.
    fn encode_dma_surface(
        &mut self,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        bitrate_kbps: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32>;

    /// Staging-buffer fallback for `mkp_hwenc_encode_frame` (`0x00RRGGBB` pixel words).
    fn encode_rgbx(
        &mut self,
        rgbx: &[u32],
        width: u32,
        height: u32,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32>;
}

/// `HwEncProvider` exposing Apple Silicon `SCALER0` + `AVE` behind `mkp_hwenc_*`.
pub struct AppleAveHwEncProvider<B, F> {
    backend: B,
    presented_surface: F,
    /// Size of the last presented scanout seen (`width << 32 | height`, `0` before the first).
    scanout_size: AtomicU64,
}

impl<B, F, Guard> AppleAveHwEncProvider<B, F>
where
    B: AppleVideoEncBackend,
    F: Fn() -> Option<(PresentedSurface, Guard)> + Send,
{
    pub fn new(backend: B, presented_surface: F) -> Self {
        Self { backend, presented_surface, scanout_size: AtomicU64::new(0) }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }
}

fn validate_dims(width: u32, height: u32) -> Result<(), i32> {
    if width < MIN_DIM || height < MIN_DIM || (width & 1) != 0 || (height & 1) != 0 {
        return Err(-EINVAL);
    }
    Ok(())
}

fn min_stride_for(format: u32, width: u32) -> Result<u32, i32> {
    match format {
        FORMAT_BGRA8888 | FORMAT_RGBX8888 => width.checked_mul(4).ok_or(-EINVAL),
        FORMAT_NV12 => Ok(width),
        _ => Err(-EINVAL),
    }
}

impl<B, F, Guard> HwEncProvider for AppleAveHwEncProvider<B, F>
where
    B: AppleVideoEncBackend,
    F: Fn() -> Option<(PresentedSurface, Guard)> + Send,
{
    fn caps(&self) -> Option<HwEncCaps> {
        if !self.backend.is_healthy() {
            return None;
        }
        let is_hevc = self.backend.is_hevc();
        // While a present holds the scanout, the size it had stays the fixed size.
        let fixed_size = self.backend.fixed_size().map(|session| {
            if let Some((s, _guard)) = (self.presented_surface)().filter(|(s, _)| s.phys_addr != 0) {
                self.scanout_size.store(u64::from(s.width) << 32 | u64::from(s.height), Ordering::Relaxed);
            }
            match self.scanout_size.load(Ordering::Relaxed) {
                0 => session,
                packed => [(packed >> 32) as u32, packed as u32],
            }
        });
        Some(HwEncCaps {
            kind: KIND_APPLE_AVE,
            name: if is_hevc { "Apple Silicon AVE H.265" } else { "Apple Silicon AVE H.264" },
            nominal_kbps: self.backend.nominal_kbps(),
            zero_copy_surface: true,
            is_hevc,
            fixed_size,
        })
    }

    fn encode_rgbx(
        &mut self,
        rgbx: &[u32],
        width: u32,
        height: u32,
        force_key: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        if !self.backend.is_healthy() {
            return Err(-ENODEV);
        }
        validate_dims(width, height)?;
        let expected = (width as usize).checked_mul(height as usize).ok_or(-EINVAL)?;
        if rgbx.len() != expected {
            return Err(-EINVAL);
        }
        self.backend.encode_rgbx(rgbx, width, height, force_key, out)
    }

    fn encode_surface(
        &mut self,
        owner: u64,
        surface: HwEncSurface,
        force_key: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        if owner == 0 {
            return Err(-EPERM);
        }
        if !self.backend.is_healthy() {
            return Err(-ENODEV);
        }
        validate_dims(surface.width, surface.height)?;
        let min_stride = min_stride_for(surface.format, surface.width)?;

        // Never allow a JIT domain to supply an unverified physical address: only the currently
        // presented linear AGX scanout surface (`handle == 0` or `handle == surf.phys_addr`) is
        // accepted for zero-copy DMA.
        // The guard excludes AGX writes until the synchronous DMA call returns.
        let (presented, _guard) = (self.presented_surface)().ok_or(-EAGAIN)?;
        if presented.phys_addr == 0 {
            return Err(-EAGAIN);
        }
        if surface.handle != 0 && surface.handle != presented.phys_addr {
            return Err(-EPERM);
        }
        if surface.width > presented.width || surface.height > presented.height {
            return Err(-EINVAL);
        }
        // A whole-scanout encoder takes no crop: the scanout may have changed size since `caps`.
        if self.backend.fixed_size().is_some() && (surface.width, surface.height) != (presented.width, presented.height) {
            return Err(-EAGAIN);
        }
        let stride = if surface.stride_bytes == 0 {
            presented.stride_bytes
        } else if surface.stride_bytes == presented.stride_bytes {
            surface.stride_bytes
        } else {
            return Err(-EINVAL);
        };
        if stride < min_stride {
            return Err(-EINVAL);
        }

        self.backend.encode_dma_surface(
            presented.phys_addr,
            surface.width,
            surface.height,
            stride,
            surface.format,
            force_key,
            surface.bitrate_kbps,
            out,
        )
    }
}

/// Registers an Apple Silicon `SCALER0` + `AVE` encoder as the machine's active `hwenc_bridge`
/// provider (`KIND_APPLE_AVE = 7`, `FLAG_ZERO_COPY_SURFACE`).
pub fn register_apple_ave_provider<B, F, Guard>(backend: B, presented_surface: F)
where
    B: AppleVideoEncBackend + 'static,
    F: Fn() -> Option<(PresentedSurface, Guard)> + Send + 'static,
{
    hwenc_bridge::register_provider(Box::new(AppleAveHwEncProvider::new(backend, presented_surface)));
}

#[allow(unsafe_code)]
mod handoff_abi {
    use super::*;

    pub type IsHealthyFn = extern "C" fn(ctx: u64) -> u32;
    pub type EncodeDmaSurfaceFn = extern "C" fn(
        ctx: u64,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        frame_options: u32,
        out_ptr: *mut u8,
        out_cap: usize,
        out_is_key: *mut u32,
    ) -> i64;
    pub type EncodeRgbxFn = extern "C" fn(
        ctx: u64,
        rgbx_ptr: *const u32,
        width: u32,
        height: u32,
        force_idr: u32,
        out_ptr: *mut u8,
        out_cap: usize,
        out_is_key: *mut u32,
    ) -> i64;

    pub fn call_is_healthy(h: &AppleVideoHandoff) -> bool {
        // SAFETY: `h` is the running kernel's `/sys/apple-video-handoff` record (CRC-32 verified
        // and bound to this boot); `is_healthy_fn` is its non-null entry point of `IsHealthyFn`.
        let f: IsHealthyFn = unsafe { core::mem::transmute(h.is_healthy_fn as usize) };
        f(h.ctx) != 0
    }

    /// Room for one access unit of a `width x height` picture, which the session encodes at
    /// that size whatever size it opened at.
    fn required_access_unit_cap(width: u32, height: u32) -> usize {
        let yuv_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(3)
            / 2;
        MIN_ACCESS_UNIT_CAP.max(yuv_bytes.next_multiple_of(16384))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn call_encode_dma(
        h: &AppleVideoHandoff,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        bitrate_kbps: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        out.clear();
        let req_cap = required_access_unit_cap(width, height);
        if out.capacity() < req_cap {
            out.reserve(req_cap);
        }
        let mut is_key = 0u32;
        // SAFETY: `encode_dma_surface_fn` is this boot's kernel C-ABI entry point; `out`
        // has `out.capacity()` writable bytes and `is_key` is a valid stack `u32`.
        let f: EncodeDmaSurfaceFn = unsafe { core::mem::transmute(h.encode_dma_surface_fn as usize) };
        let rc = f(
            h.ctx,
            phys_addr,
            width,
            height,
            stride_bytes,
            format,
            makepad_os_apple_core::video_handoff::dma_frame_options(h.flags, force_idr, bitrate_kbps),
            out.as_mut_ptr(),
            out.capacity(),
            &mut is_key,
        );
        if rc < 0 {
            return Err(rc as i32);
        }
        let written = rc as usize;
        if written > out.capacity() {
            return Err(-EIO);
        }
        // SAFETY: the kernel callback initialized `out[..written]` and returned `written <= capacity`.
        unsafe { out.set_len(written) };
        Ok(is_key != 0)
    }

    pub fn call_encode_rgbx(
        h: &AppleVideoHandoff,
        rgbx: &[u32],
        width: u32,
        height: u32,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        out.clear();
        let req_cap = required_access_unit_cap(width, height);
        if out.capacity() < req_cap {
            out.reserve(req_cap);
        }
        let mut is_key = 0u32;
        // SAFETY: `encode_rgbx_fn` is this boot's kernel C-ABI entry point; `rgbx` has
        // `width * height` valid pixels and `out` has `out.capacity()` writable bytes.
        let f: EncodeRgbxFn = unsafe { core::mem::transmute(h.encode_rgbx_fn as usize) };
        let rc = f(
            h.ctx,
            rgbx.as_ptr(),
            width,
            height,
            u32::from(force_idr),
            out.as_mut_ptr(),
            out.capacity(),
            &mut is_key,
        );
        if rc < 0 {
            return Err(rc as i32);
        }
        let written = rc as usize;
        if written > out.capacity() {
            return Err(-EIO);
        }
        // SAFETY: the kernel callback initialized `out[..written]` and returned `written <= capacity`.
        unsafe { out.set_len(written) };
        Ok(is_key != 0)
    }
}

/// Live `AppleVideoEncBackend` backed by the kernel-resident `SCALER0 + AVE` pipeline discovered
/// via `/sys/apple-video-handoff`.
pub struct HandoffAppleVideoBackend {
    handoff: AppleVideoHandoff,
}

impl HandoffAppleVideoBackend {
    pub fn new(handoff: AppleVideoHandoff) -> Self {
        Self { handoff }
    }

    pub fn handoff(&self) -> &AppleVideoHandoff {
        &self.handoff
    }
}

impl AppleVideoEncBackend for HandoffAppleVideoBackend {
    fn is_healthy(&self) -> bool {
        handoff_abi::call_is_healthy(&self.handoff)
    }

    fn nominal_kbps(&self) -> u32 {
        self.handoff.nominal_kbps
    }

    /// The kernel opens its session at the boot scanout size given as the handoff's maximum.
    fn fixed_size(&self) -> Option<[u32; 2]> {
        Some([self.handoff.max_width, self.handoff.max_height])
    }

    fn is_hevc(&self) -> bool {
        (self.handoff.flags & APPLE_VIDEO_FLAG_HEVC) != 0
    }

    fn encode_dma_surface(
        &mut self,
        phys_addr: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: u32,
        force_idr: bool,
        bitrate_kbps: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        handoff_abi::call_encode_dma(
            &self.handoff,
            phys_addr,
            width,
            height,
            stride_bytes,
            format,
            force_idr,
            bitrate_kbps,
            out,
        )
    }

    fn encode_rgbx(
        &mut self,
        rgbx: &[u32],
        width: u32,
        height: u32,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool, i32> {
        handoff_abi::call_encode_rgbx(&self.handoff, rgbx, width, height, force_idr, out)
    }
}

/// Discovers the kernel's `/sys/apple-video-handoff` (`MKPVID01`) record via `pal.store_get`,
/// verifies CRC-32, that this boot (`AppleHandoff::crc` = `handoff_crc`) wrote it, and hardware
/// health, and registers [`AppleAveHwEncProvider`] (`KIND_APPLE_AVE = 7`,
/// `FLAG_ZERO_COPY_SURFACE`) on `hwenc_bridge` for zero-copy DeskLink encoding.
pub fn init_apple_video_encoder<F, Guard>(
    pal: &'static KernelPalTable,
    handoff_crc: u32,
    presented_surface: F,
) -> Result<AppleVideoHandoff, String>
where
    F: Fn() -> Option<(PresentedSurface, Guard)> + Send + 'static,
{
    let mut buf = [0u8; APPLE_VIDEO_HANDOFF_BYTES];
    let key = APPLE_VIDEO_HANDOFF_KEY.as_bytes();
    let got = (pal.store_get)(key.as_ptr(), key.len(), buf.as_mut_ptr(), buf.len());
    if got < 0 {
        return Err(format!("read {APPLE_VIDEO_HANDOFF_KEY} failed: errno {}", -got));
    }
    if got as usize != APPLE_VIDEO_HANDOFF_BYTES {
        return Err(format!(
            "unexpected {APPLE_VIDEO_HANDOFF_KEY} size {got} (expected {APPLE_VIDEO_HANDOFF_BYTES})"
        ));
    }
    let handoff = AppleVideoHandoff::decode(&buf, handoff_crc).map_err(String::from)?;
    let backend = HandoffAppleVideoBackend::new(handoff);
    if !backend.is_healthy() {
        return Err(String::from("Apple Silicon SCALER0+AVE encoder reported unhealthy"));
    }
    register_apple_ave_provider(backend, presented_surface);
    Ok(handoff)
}

#[cfg(test)]
#[path = "hal_agx/scanout.rs"]
mod scanout;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const BOOT: u32 = 0x5eed_b007;

    struct MockAveBackend<'a> {
        healthy: bool,
        kbps: u32,
        scanout: Option<&'a scanout::Scanout>,
        dma_error: Option<i32>,
        dma_calls: Vec<(u64, u32, u32, u32, u32, bool, u32)>,
        rgbx_calls: Vec<(usize, u32, u32, bool)>,
    }

    impl MockAveBackend<'_> {
        fn new() -> Self {
            Self { healthy: true, kbps: 8000, scanout: None, dma_error: None, dma_calls: Vec::new(), rgbx_calls: Vec::new() }
        }
    }

    impl AppleVideoEncBackend for MockAveBackend<'_> {
        fn is_healthy(&self) -> bool {
            self.healthy
        }
        fn nominal_kbps(&self) -> u32 {
            self.kbps
        }
        fn encode_dma_surface(
            &mut self,
            phys_addr: u64,
            width: u32,
            height: u32,
            stride_bytes: u32,
            format: u32,
            force_idr: bool,
            bitrate_kbps: u32,
            out: &mut Vec<u8>,
        ) -> Result<bool, i32> {
            self.dma_calls.push((phys_addr, width, height, stride_bytes, format, force_idr, bitrate_kbps));
            if let Some(scanout) = self.scanout {
                assert!(!scanout.try_draw(phys_addr), "encoder source writable during DMA");
                assert!(scanout.try_draw(0x8000), "unrelated render buffer blocked");
            }
            if let Some(e) = self.dma_error { return Err(e); }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, if force_idr { 0x65 } else { 0x41 }, 0x88]);
            Ok(force_idr)
        }
        fn encode_rgbx(
            &mut self,
            rgbx: &[u32],
            width: u32,
            height: u32,
            force_idr: bool,
            out: &mut Vec<u8>,
        ) -> Result<bool, i32> {
            self.rgbx_calls.push((rgbx.len(), width, height, force_idr));
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x64]);
            Ok(true)
        }
    }

    #[test]
    fn scanout_guard_released_after_encode_error_or_validation_failure() {
        let scanout = scanout::Scanout::new();
        let buffer = scanout::AgxPresentedSurface { phys_addr: 0x4000, width: 64, height: 64,
            stride_bytes: 256, frame: 1, present_ns: 1 };
        let mut backend = MockAveBackend::new();
        backend.scanout = Some(&scanout);
        let mut provider = AppleAveHwEncProvider::new(backend, || {
            let guard = scanout.try_read()?;
            let s = guard.surface;
            Some((PresentedSurface { phys_addr: s.phys_addr, width: s.width, height: s.height,
                stride_bytes: s.stride_bytes, frame: s.frame, present_ns: s.present_ns }, guard))
        });
        let frame = HwEncSurface { handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888,
            width: 64, height: 64, bitrate_kbps: 0 };
        for error in [None, Some(-EIO)] {
            assert!(scanout.try_present(buffer, || Ok(())).unwrap());
            provider.backend_mut().dma_error = error;
            assert_eq!(provider.encode_surface(1, frame, false, &mut Vec::new()), error.map_or(Ok(false), Err));
            assert!(scanout.try_draw(buffer.phys_addr));
        }
        assert!(scanout.try_present(buffer, || Ok(())).unwrap());
        let invalid = HwEncSurface { stride_bytes: 16, ..frame };
        assert_eq!(provider.encode_surface(1, invalid, false, &mut Vec::new()), Err(-EINVAL));
        assert!(scanout.try_draw(buffer.phys_addr));
    }

    #[test]
    fn apple_ave_provider_validates_zero_copy_surface_and_rejects_forged_pa() {
        let presented = Arc::new(Mutex::new(Some(PresentedSurface {
            phys_addr: 0x10_4000_0000,
            width: 1920,
            height: 1080,
            stride_bytes: 1920 * 4,
            frame: 42,
            present_ns: 8_333_333,
        })));
        let p_clone = presented.clone();
        let mut prov = AppleAveHwEncProvider::new(MockAveBackend::new(), move || p_clone.lock().unwrap().map(|s| (s, ())));

        let caps = prov.caps().expect("healthy AVE reports caps");
        assert_eq!(caps.kind, KIND_APPLE_AVE);
        assert!(caps.zero_copy_surface);
        assert_eq!(caps.nominal_kbps, 8000);

        let mut out = Vec::new();
        // 1. Implicit current scanout surface (`handle == 0`) with explicit stride.
        let is_key = prov
            .encode_surface(
                1,
                HwEncSurface {
                    bitrate_kbps: 0,
                    handle: 0,
                    stride_bytes: 1920 * 4,
                    format: FORMAT_BGRA8888,
                    width: 1920,
                    height: 1080,
                },
                true,
                &mut out,
            )
            .unwrap();
        assert!(is_key);
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0x88]);

        // 2. Explicit matching `phys_addr` with `stride_bytes == 0` inheriting presented stride.
        out.clear();
        let is_key = prov
            .encode_surface(
                1,
                HwEncSurface {
                    bitrate_kbps: 0,
                    handle: 0x10_4000_0000,
                    stride_bytes: 0,
                    format: FORMAT_BGRA8888,
                    width: 1280,
                    height: 720,
                },
                false,
                &mut out,
            )
            .unwrap();
        assert!(!is_key);
        assert_eq!(prov.backend().dma_calls.len(), 2);
        assert_eq!(prov.backend().dma_calls[1], (0x10_4000_0000, 1280, 720, 1920 * 4, FORMAT_BGRA8888, false, 0));

        // 3. Forged physical address MUST be rejected with `-EPERM`.
        assert_eq!(
            prov.encode_surface(
                1,
                HwEncSurface {
                    bitrate_kbps: 0,
                    handle: 0x10_5000_0000,
                    stride_bytes: 1920 * 4,
                    format: FORMAT_BGRA8888,
                    width: 1920,
                    height: 1080,
                },
                false,
                &mut out,
            ),
            Err(-EPERM)
        );
        // 4. Zero owner domain rejected with `-EPERM`; odd dimensions or oversized crop rejected with `-EINVAL`.
        assert_eq!(
            prov.encode_surface(
                0,
                HwEncSurface { bitrate_kbps: 0, handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888, width: 640, height: 360 },
                false,
                &mut out,
            ),
            Err(-EPERM)
        );
        assert_eq!(
            prov.encode_surface(
                1,
                HwEncSurface { bitrate_kbps: 0, handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888, width: 641, height: 360 },
                false,
                &mut out,
            ),
            Err(-EINVAL)
        );
        assert_eq!(
            prov.encode_surface(
                1,
                HwEncSurface { bitrate_kbps: 0, handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888, width: 2560, height: 1080 },
                false,
                &mut out,
            ),
            Err(-EINVAL)
        );

        let frame = HwEncSurface { handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888, width: 3840,
            height: 2400, bitrate_kbps: 35_000 };
        *presented.lock().unwrap() = None;
        assert_eq!(prov.encode_surface(1, frame, true, &mut out), Err(-EAGAIN));
        assert!(prov.caps().is_some());
        assert_eq!(prov.backend().dma_calls.len(), 2);
        *presented.lock().unwrap() = Some(PresentedSurface { phys_addr: 0x4000, width: 3840, height: 2400,
            stride_bytes: 15360, frame: 1, present_ns: 8_333_333 });
        for (rate, key) in [(35_000, true), (24_000, false), (24_000, true)] {
            assert_eq!(prov.encode_surface(1, HwEncSurface { bitrate_kbps: rate, ..frame }, key, &mut out), Ok(key));
            assert_eq!(prov.backend().dma_calls.last(), Some(&(0x4000, 3840, 2400, 15360, FORMAT_BGRA8888, key, rate)));
        }

        // 5. Fallback `encode_rgbx` works cleanly.
        out.clear();
        let rgbx = vec![0x00ff_0000u32; 64 * 64];
        assert_eq!(prov.encode_rgbx(&rgbx, 64, 64, true, &mut out), Ok(true));
        assert_eq!(prov.backend().rgbx_calls, [(4096, 64, 64, true)]);

        // 6. Unhealthy backend reports `None` caps and `-ENODEV`.
        prov.backend_mut().healthy = false;
        assert_eq!(prov.caps(), None);
        assert_eq!(prov.encode_rgbx(&rgbx, 64, 64, true, &mut out), Err(-ENODEV));
    }

    #[test]
    fn apple_video_handoff_roundtrip_crc_and_c_abi_backend_work() {
        extern "C" fn test_healthy(ctx: u64) -> u32 {
            u32::from(ctx == 0xdead_beef)
        }
        extern "C" fn test_encode_dma(
            ctx: u64,
            phys_addr: u64,
            width: u32,
            height: u32,
            stride_bytes: u32,
            format: u32,
            frame_options: u32,
            out_ptr: *mut u8,
            out_cap: usize,
            out_is_key: *mut u32,
        ) -> i64 {
            let hevc = (width, height) == (3840, 2400);
            let options = if hevc { (24_000 << 1) | 1 } else { 1 };
            if ctx != 0xdead_beef || phys_addr != 0x101_0980_0000 || (!hevc && (width, height) != (1920, 1080))
                || stride_bytes != width * 4 || format != FORMAT_BGRA8888 || out_cap < 8 || frame_options != options
            {
                return -i64::from(EINVAL);
            }
            let nalu = [0x00u8, 0x00, 0x00, 0x01, if hevc { 0x28 } else { 0x65 }, 0xb8];
            #[allow(unsafe_code)]
            unsafe {
                core::ptr::copy_nonoverlapping(nalu.as_ptr(), out_ptr, nalu.len());
                out_is_key.write(frame_options & 1);
            }
            nalu.len() as i64
        }
        extern "C" fn test_encode_rgbx(
            _ctx: u64,
            _rgbx: *const u32,
            _w: u32,
            _h: u32,
            _force_idr: u32,
            out_ptr: *mut u8,
            out_cap: usize,
            out_is_key: *mut u32,
        ) -> i64 {
            if out_cap < 6 {
                return -i64::from(EINVAL);
            }
            let nalu = [0x00u8, 0x00, 0x00, 0x01, 0x67, 0x64];
            #[allow(unsafe_code)]
            unsafe {
                core::ptr::copy_nonoverlapping(nalu.as_ptr(), out_ptr, nalu.len());
                out_is_key.write(1);
            }
            nalu.len() as i64
        }

        let h = AppleVideoHandoff {
            chip_id: 0x8132,
            max_width: 1920,
            max_height: 1080,
            nominal_kbps: 12_000,
            flags: 1,
            ctx: 0xdead_beef,
            is_healthy_fn: test_healthy as *const () as usize as u64,
            encode_dma_surface_fn: test_encode_dma as *const () as usize as u64,
            encode_rgbx_fn: test_encode_rgbx as *const () as usize as u64,
        };
        let mut raw = h.encode(BOOT);
        assert_eq!(AppleVideoHandoff::decode(&raw, BOOT), Ok(h));
        assert!(AppleVideoHandoff::decode(&raw, BOOT ^ 1).is_err(), "another boot's entry points");
        raw[15] ^= 0xff;
        assert!(AppleVideoHandoff::decode(&raw, BOOT).is_err(), "corrupted byte must fail CRC-32");

        let mut prov = AppleAveHwEncProvider::new(HandoffAppleVideoBackend::new(h), || {
            Some((PresentedSurface {
                phys_addr: 0x101_0980_0000,
                width: 1920,
                height: 1080,
                stride_bytes: 7680,
                frame: 1,
                present_ns: 8_333_333,
            }, ()))
        });
        let caps = prov.caps().expect("healthy handoff provider");
        assert_eq!(caps.kind, KIND_APPLE_AVE);
        assert_eq!(caps.nominal_kbps, 12_000);
        assert!(caps.zero_copy_surface);
        assert!(!caps.is_hevc);
        assert_eq!(caps.name, "Apple Silicon AVE H.264");

        // Verify `APPLE_VIDEO_FLAG_HEVC` propagates H.265 capability cleanly through `MKPVID01`.
        let mut h_hevc = h;
        h_hevc.flags = APPLE_VIDEO_FLAG_ZERO_COPY | APPLE_VIDEO_FLAG_HEVC
            | makepad_os_apple_core::video_handoff::APPLE_VIDEO_FLAG_FRAME_BITRATE;
        h_hevc.max_width = 3840;
        h_hevc.max_height = 2400;
        let raw_hevc = h_hevc.encode(BOOT);
        assert_eq!(AppleVideoHandoff::decode(&raw_hevc, BOOT), Ok(h_hevc));
        let mut prov_hevc = AppleAveHwEncProvider::new(HandoffAppleVideoBackend::new(h_hevc), || {
            Some((PresentedSurface { phys_addr: 0x101_0980_0000, width: 3840, height: 2400,
                stride_bytes: 3840 * 4, frame: 1, present_ns: 8_333_333 }, ()))
        });
        let caps_hevc = prov_hevc.caps().expect("healthy HEVC handoff provider");
        assert!(caps_hevc.is_hevc);
        assert_eq!(caps_hevc.fixed_size, Some([3840, 2400]));
        assert_eq!(caps_hevc.name, "Apple Silicon AVE H.265");

        let mut out = Vec::new();
        let frame = HwEncSurface { handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888,
            width: 3840, height: 2400, bitrate_kbps: 24_000 };
        assert_eq!(prov_hevc.encode_surface(1, frame, true, &mut out), Ok(true));
        assert_eq!(out, [0, 0, 0, 1, 0x28, 0xb8]);
        let key = prov
            .encode_surface(
                1,
                HwEncSurface {
                    bitrate_kbps: 24_000,
                    handle: 0,
                    stride_bytes: 7680,
                    format: FORMAT_BGRA8888,
                    width: 1920,
                    height: 1080,
                },
                true,
                &mut out,
            )
            .unwrap();
        assert!(key);
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0xb8]);
    }

    #[test]
    fn whole_scanout_encoder_follows_the_presented_size() {
        extern "C" fn healthy(_ctx: u64) -> u32 {
            1
        }
        // Each call needs room for its own picture, not for the size the session opened at.
        extern "C" fn encode_dma(_ctx: u64, _phys_addr: u64, width: u32, height: u32, _stride_bytes: u32,
            _format: u32, _frame_options: u32, _out_ptr: *mut u8, out_cap: usize, _out_is_key: *mut u32) -> i64 {
            if out_cap < width as usize * height as usize * 3 / 2 { -i64::from(EINVAL) } else { 0 }
        }
        extern "C" fn encode_rgbx(_ctx: u64, _rgbx: *const u32, width: u32, height: u32, _force_idr: u32,
            _out_ptr: *mut u8, out_cap: usize, _out_is_key: *mut u32) -> i64 {
            if out_cap < width as usize * height as usize * 3 / 2 { -i64::from(EINVAL) } else { 0 }
        }
        let h = AppleVideoHandoff {
            chip_id: 0x8132,
            max_width: 640,
            max_height: 360,
            nominal_kbps: 12_000,
            flags: APPLE_VIDEO_FLAG_ZERO_COPY | APPLE_VIDEO_FLAG_HEVC,
            ctx: 1,
            is_healthy_fn: healthy as *const () as usize as u64,
            encode_dma_surface_fn: encode_dma as *const () as usize as u64,
            encode_rgbx_fn: encode_rgbx as *const () as usize as u64,
        };
        let presented = Arc::new(Mutex::new(None));
        let p_clone = presented.clone();
        let mut prov = AppleAveHwEncProvider::new(HandoffAppleVideoBackend::new(h), move || {
            p_clone.lock().unwrap().map(|s| (s, ()))
        });
        assert_eq!(prov.caps().unwrap().fixed_size, Some([640, 360]), "session size before any present");
        let scanout = PresentedSurface { phys_addr: 0x4000, width: 1920, height: 1200, stride_bytes: 7680,
            frame: 1, present_ns: 8_333_333 };
        *presented.lock().unwrap() = Some(PresentedSurface { phys_addr: 0, ..scanout });
        assert_eq!(prov.caps().unwrap().fixed_size, Some([640, 360]), "no scanout behind a zero address");
        *presented.lock().unwrap() = Some(scanout);
        assert_eq!(prov.caps().unwrap().fixed_size, Some([1920, 1200]));
        *presented.lock().unwrap() = None;
        assert_eq!(prov.caps().unwrap().fixed_size, Some([1920, 1200]), "kept while a present holds it");

        *presented.lock().unwrap() = Some(scanout);
        let frame = HwEncSurface { handle: 0, stride_bytes: 0, format: FORMAT_BGRA8888, width: 1920,
            height: 1200, bitrate_kbps: 0 };
        let mut out = Vec::new();
        assert_eq!(prov.encode_surface(1, frame, true, &mut out), Ok(false));
        assert_eq!(prov.encode_rgbx(&vec![0u32; 1920 * 1200], 1920, 1200, true, &mut out), Ok(false));
        assert!(out.capacity() >= 1920 * 1200 * 3 / 2);
        *presented.lock().unwrap() = Some(PresentedSurface { width: 3840, height: 2400, stride_bytes: 15360, ..scanout });
        assert_eq!(prov.encode_surface(1, frame, false, &mut out), Err(-EAGAIN), "no crop of a resized scanout");
    }
}
