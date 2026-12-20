//! Video encoder seam for Desk Link: a common trait shared by the universal
//! software `H264IpcmEncoder` (GOP/KVM fallback) and `HwH264Encoder`, which drives whichever
//! hardware H.264 encoder the machine has (NVIDIA NVENC, RK3399 VEPU) through one
//! `HwH264SubmitBackend`.

use crate::h264_ipcm::H264IpcmEncoder;
use crate::wire;

/// One Desk Link viewer session's video encoder.
pub trait VideoEncoder: Send {
    /// Human-readable encoder name advertised in `ServerMsg::Rate.why`.
    fn name(&self) -> &str;
    /// Wire codec tag (`wire::pref::H264`, etc.).
    fn codec(&self) -> u8;
    /// Nominal bitrate hint in kbps (0 for lossless / unconstrained I_PCM).
    fn kbps(&self) -> u32;
    /// True if `rgbx` differs from the encoder's current reference picture or no
    /// reference has been emitted yet.
    fn is_dirty(&self, rgbx: &[u32]) -> bool;
    /// Encodes `rgbx` (`0x00RRGGBB`, `width * height` pixels) into `out` as an
    /// Annex-B H.264 access unit. Returns `(is_keyframe, encoded_units)`.
    fn encode_frame(&mut self, rgbx: &[u32], force_key: bool, out: &mut Vec<u8>) -> (bool, usize);
    /// Whether `encode_input` takes a `ZeroCopySurface` now.
    fn supports_zero_copy_surface(&self) -> bool {
        false
    }
    /// `is_dirty` for either kind of input. A surface is never read to compare it: it is
    /// dirty when `frame_seq`, the compositor frame whose pixels it holds, moved past the
    /// reference picture's.
    fn is_input_dirty(&self, input: EncodeInput<'_>, _frame_seq: u64) -> bool {
        match input {
            EncodeInput::CpuRgbx(rgbx) => self.is_dirty(rgbx),
            EncodeInput::ZeroCopySurface { .. } => true,
        }
    }
    /// `encode_frame` for either kind of input; `frame_seq` is the compositor's count of the
    /// frame whose pixels `input` holds. None: the surface was not encoded and `out` holds
    /// nothing to send (the encoder reads no surfaces, or its hardware just failed), so the
    /// caller encodes the same frame's pixels with `encode_frame`.
    fn encode_input(&mut self, input: EncodeInput<'_>, _frame_seq: u64, force_key: bool, out: &mut Vec<u8>) -> Option<(bool, usize)> {
        match input {
            EncodeInput::CpuRgbx(rgbx) => Some(self.encode_frame(rgbx, force_key, out)),
            EncodeInput::ZeroCopySurface { .. } => None,
        }
    }
}

/// Pixel layout of a surface a hardware encoder reads in place. The same formats and codes as
/// `makepad_os_video_codec::HwPixelFormat`: the store builds this file with std and the host
/// API alone, so it cannot name that crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwPixelFormat {
    /// 32-bit `0x00RRGGBB` words.
    Rgbx8888,
    /// 32-bit `0xAARRGGBB` words whose bytes in memory are B, G, R, A.
    Bgra8888,
    /// A luma plane, then one interleaved half-resolution CbCr plane.
    Nv12,
}

impl HwPixelFormat {
    /// The number this format has in the host C-ABI (`mkp_hwenc_encode_surface`'s `format`).
    pub const fn code(self) -> u32 {
        match self {
            Self::Rgbx8888 => 1,
            Self::Bgra8888 => 2,
            Self::Nv12 => 3,
        }
    }
}

/// One frame as a hardware encoder takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeInput<'a> {
    /// Zero-copy GPU/DMA surface (NVIDIA VRAM buffer handle or RK3399 DMA32 physical address).
    ZeroCopySurface { handle: u64, stride_bytes: u32, format: HwPixelFormat },
    /// CPU RGBX framebuffer (`0x00RRGGBB`, `width * height` pixels).
    CpuRgbx(&'a [u32]),
}

impl VideoEncoder for H264IpcmEncoder {
    fn name(&self) -> &str {
        "H.264 I_PCM"
    }

    fn codec(&self) -> u8 {
        wire::pref::H264
    }

    fn kbps(&self) -> u32 {
        0
    }

    fn is_dirty(&self, rgbx: &[u32]) -> bool {
        H264IpcmEncoder::is_dirty(self, rgbx)
    }

    fn encode_frame(&mut self, rgbx: &[u32], force_key: bool, out: &mut Vec<u8>) -> (bool, usize) {
        H264IpcmEncoder::encode_frame(self, rgbx, force_key, out)
    }
}

/// One machine's hardware H.264 / H.265 encoder (the host's `mkp_hwenc_*` functions inside MakepadOS,
/// or a mock in host unit tests). Encoders behind it take no B-frames and answer each frame
/// before the next is submitted.
pub trait HwH264SubmitBackend: Send {
    fn name(&self) -> &str;
    fn codec(&self) -> u8 {
        wire::pref::H264
    }
    fn kbps(&self) -> u32;
    fn supports_zero_copy_surface(&self) -> bool {
        false
    }
    /// Encodes `input` into `out` as an Annex-B H.264 access unit. Returns
    /// `(is_keyframe, encoded_bytes)`.
    fn encode_frame(
        &mut self,
        input: EncodeInput<'_>,
        width: u32,
        height: u32,
        force_key: bool,
        out: &mut Vec<u8>,
    ) -> Result<(bool, usize), String>;
}

/// The most frames the I_PCM fallback sends before the hardware is tried again. After the
/// k-th failure in a row it sends 2^(k-1) frames (the failed one first), so a single hiccup
/// costs one I_PCM frame; the hardware is tried again for as long as the session lasts.
const HW_RETRY_MAX_FRAMES: u32 = 256;

/// Hardware H.264 encoder that falls back to `H264IpcmEncoder` while the hardware fails. A
/// failed frame leaves as an I_PCM key frame; the hardware is tried again after a backoff, and
/// its first picture then is an IDR, so the stream returns to the hardware codec.
pub struct HwH264Encoder<B: HwH264SubmitBackend> {
    width: u32,
    height: u32,
    backend: B,
    fallback: H264IpcmEncoder,
    /// The reference picture's pixels when it came from `CpuRgbx`; empty after a surface.
    prev_rgbx: Vec<u32>,
    /// The reference picture's `frame_seq` when it came from a surface.
    ref_seq: Option<u64>,
    /// The hardware's last picture is the viewer's reference (false after a failure: its next
    /// picture is an IDR).
    has_ref: bool,
    /// The viewer's reference picture came from the fallback.
    on_fallback: bool,
    /// Fallback frames still to send before the hardware is tried again.
    fallback_left: u32,
    /// Hardware failures in a row.
    failures: u32,
}

impl<B: HwH264SubmitBackend> HwH264Encoder<B> {
    pub fn new(width: u32, height: u32, backend: B) -> Result<Self, &'static str> {
        let fallback = H264IpcmEncoder::new(width, height)?;
        Ok(Self {
            width,
            height,
            backend,
            fallback,
            prev_rgbx: Vec::new(),
            ref_seq: None,
            has_ref: false,
            on_fallback: false,
            fallback_left: 0,
            failures: 0,
        })
    }

    /// The viewer's pictures come from the I_PCM fallback: the hardware failed and has not
    /// sent a picture since.
    pub fn is_degraded(&self) -> bool {
        self.on_fallback
    }

    /// None after the hardware failed or returned nothing: the fallback sends frames until the
    /// next try (`HW_RETRY_MAX_FRAMES`), the first of them a key frame.
    fn submit(&mut self, input: EncodeInput<'_>, force_key: bool, out: &mut Vec<u8>) -> Option<(bool, usize)> {
        out.clear();
        let why = match self.backend.encode_frame(input, self.width, self.height, force_key || !self.has_ref, out) {
            Ok(done) if !out.is_empty() => {
                if self.failures != 0 {
                    eprintln!("desklink: {} is back after {} failure{}", self.backend.name(), self.failures, if self.failures == 1 { "" } else { "s" });
                }
                self.has_ref = true;
                self.on_fallback = false;
                self.failures = 0;
                return Some(done);
            }
            Ok(_) => "returned an empty bitstream".to_string(),
            Err(why) => format!("failed ({why})"),
        };
        out.clear();
        self.failures = self.failures.saturating_add(1);
        self.fallback_left = HW_RETRY_MAX_FRAMES.min(1 << (self.failures - 1).min(31));
        if !self.on_fallback {
            // The viewer holds the hardware's picture, not the fallback's last one.
            self.fallback.forget_reference();
            self.on_fallback = true;
        }
        self.has_ref = false;
        let frames = self.fallback_left;
        eprintln!("desklink: {} {why}; H.264 I_PCM, the hardware again after {frames} frame{}", self.backend.name(), if frames == 1 { "" } else { "s" });
        None
    }
}

impl<B: HwH264SubmitBackend> VideoEncoder for HwH264Encoder<B> {
    fn name(&self) -> &str {
        if self.on_fallback {
            self.fallback.name()
        } else {
            self.backend.name()
        }
    }

    fn codec(&self) -> u8 {
        if self.on_fallback {
            self.fallback.codec()
        } else {
            self.backend.codec()
        }
    }

    fn kbps(&self) -> u32 {
        if self.on_fallback {
            self.fallback.kbps()
        } else {
            self.backend.kbps()
        }
    }

    fn is_dirty(&self, rgbx: &[u32]) -> bool {
        if self.on_fallback {
            self.fallback.is_dirty(rgbx)
        } else {
            !self.has_ref || self.prev_rgbx != rgbx
        }
    }

    fn encode_frame(&mut self, rgbx: &[u32], force_key: bool, out: &mut Vec<u8>) -> (bool, usize) {
        if self.fallback_left == 0 {
            if let Some(done) = self.submit(EncodeInput::CpuRgbx(rgbx), force_key, out) {
                self.prev_rgbx.clear();
                self.prev_rgbx.extend_from_slice(rgbx);
                self.ref_seq = None;
                return done;
            }
        }
        self.fallback_left -= 1;
        self.fallback.encode_frame(rgbx, force_key, out)
    }

    fn supports_zero_copy_surface(&self) -> bool {
        self.fallback_left == 0 && self.backend.supports_zero_copy_surface()
    }

    fn is_input_dirty(&self, input: EncodeInput<'_>, frame_seq: u64) -> bool {
        match input {
            EncodeInput::CpuRgbx(rgbx) => self.is_dirty(rgbx),
            EncodeInput::ZeroCopySurface { .. } => !self.has_ref || self.ref_seq != Some(frame_seq),
        }
    }

    fn encode_input(&mut self, input: EncodeInput<'_>, frame_seq: u64, force_key: bool, out: &mut Vec<u8>) -> Option<(bool, usize)> {
        let EncodeInput::CpuRgbx(rgbx) = input else {
            if !self.supports_zero_copy_surface() {
                return None;
            }
            let done = self.submit(input, force_key, out)?;
            self.prev_rgbx.clear();
            self.ref_seq = Some(frame_seq);
            return Some(done);
        };
        Some(self.encode_frame(rgbx, force_key, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDR: [u8; 5] = [0, 0, 0, 1, 0x67];
    const P_SLICE: [u8; 5] = [0, 0, 0, 1, 0x41];

    /// A hardware encoder whose submissions fail where `fails(index)` says, and which counts the
    /// pixels it was handed through the CPU.
    struct MockBackend {
        name: &'static str,
        kbps: u32,
        zero_copy: bool,
        frames: usize,
        submitted: usize,
        fails: fn(usize) -> bool,
        cpu_pixels: usize,
        surfaces: Vec<(u64, u32, HwPixelFormat)>,
    }

    impl MockBackend {
        fn nvenc(fails: fn(usize) -> bool) -> Self {
            Self { name: "NVIDIA NVENC H.264", kbps: 12_000, zero_copy: false, frames: 0, submitted: 0, fails, cpu_pixels: 0, surfaces: Vec::new() }
        }

        fn vepu(fails: fn(usize) -> bool) -> Self {
            Self { name: "RK3399 VEPU H.264", kbps: 8_000, zero_copy: true, frames: 0, submitted: 0, fails, cpu_pixels: 0, surfaces: Vec::new() }
        }
    }

    impl HwH264SubmitBackend for MockBackend {
        fn name(&self) -> &str {
            self.name
        }

        fn kbps(&self) -> u32 {
            self.kbps
        }

        fn supports_zero_copy_surface(&self) -> bool {
            self.zero_copy
        }

        fn encode_frame(
            &mut self,
            input: EncodeInput<'_>,
            width: u32,
            height: u32,
            force_key: bool,
            out: &mut Vec<u8>,
        ) -> Result<(bool, usize), String> {
            match input {
                EncodeInput::CpuRgbx(rgbx) => {
                    assert_eq!(rgbx.len(), width as usize * height as usize);
                    self.cpu_pixels += rgbx.len();
                }
                EncodeInput::ZeroCopySurface { handle, stride_bytes, format } => {
                    assert!(self.zero_copy && stride_bytes >= width * 4);
                    self.surfaces.push((handle, stride_bytes, format));
                }
            }
            self.submitted += 1;
            if (self.fails)(self.submitted - 1) {
                return Err("simulated hardware fault".into());
            }
            self.frames += 1;
            let key = force_key || self.frames == 1;
            out.clear();
            if key {
                out.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1F]);
                out.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80]);
                out.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x02, 0x03]);
            }
            Ok((key, out.len()))
        }
    }

    #[test]
    fn h264_ipcm_via_video_encoder_trait() {
        let mut enc: Box<dyn VideoEncoder> = Box::new(H264IpcmEncoder::new(32, 32).unwrap());
        assert_eq!(enc.name(), "H.264 I_PCM");
        assert_eq!(enc.codec(), wire::pref::H264);
        assert_eq!(enc.kbps(), 0);
        let px = vec![0x0011_2233; 32 * 32];
        assert!(enc.is_dirty(&px));
        let mut au = Vec::new();
        let (key, changed) = enc.encode_frame(&px, false, &mut au);
        assert!(key && changed == 4 && au.starts_with(&IDR));
        assert!(!enc.is_dirty(&px));

        // A software encoder reads no surfaces, and takes pixels through `encode_input` too.
        let surface = EncodeInput::ZeroCopySurface { handle: 0x1000, stride_bytes: 128, format: HwPixelFormat::Rgbx8888 };
        assert!(!enc.supports_zero_copy_surface());
        assert_eq!(enc.encode_input(surface, 1, false, &mut au), None);
        assert!(!enc.is_input_dirty(EncodeInput::CpuRgbx(&px), 1));
        let (key, _) = enc.encode_input(EncodeInput::CpuRgbx(&px), 1, true, &mut au).unwrap();
        assert!(key && au.starts_with(&IDR));
    }

    #[test]
    fn nvenc_encoder_roundtrip_and_fallback_to_ipcm() {
        let mut enc = HwH264Encoder::new(32, 32, MockBackend::nvenc(|n| n >= 2)).unwrap();
        assert_eq!(enc.name(), "NVIDIA NVENC H.264");
        assert_eq!(enc.kbps(), 12_000);
        assert!(!enc.is_degraded() && !enc.supports_zero_copy_surface());

        let mut px = vec![0x0022_CC88; 32 * 32];
        let mut au = Vec::new();
        assert!(enc.is_dirty(&px));
        let (key0, _) = enc.encode_frame(&px, false, &mut au);
        assert!(key0 && au.starts_with(&IDR));
        assert!(!enc.is_dirty(&px));

        px[0] = 0x00FF_0000;
        assert!(enc.is_dirty(&px));
        let (key1, _) = enc.encode_frame(&px, false, &mut au);
        assert!(!key1 && au.starts_with(&P_SLICE));

        // Third frame hits simulated hardware fault -> automatic clean IDR fallback to H.264 I_PCM.
        px[1] = 0x0000_FF00;
        let (key2, _) = enc.encode_frame(&px, false, &mut au);
        assert!(enc.is_degraded());
        assert_eq!(enc.name(), "H.264 I_PCM");
        assert_eq!(enc.kbps(), 0);
        assert!(key2 && au.starts_with(&IDR));
        assert!(!enc.is_dirty(&px));
    }

    #[test]
    fn hardware_failures_fall_back_then_return_with_an_idr_backing_off() {
        fn next(enc: &mut HwH264Encoder<MockBackend>, px: &mut [u32], force: bool, au: &mut Vec<u8>) -> bool {
            px[0] = px[0].wrapping_add(1);
            enc.encode_frame(px, force, au).0
        }
        let hw_idr = |au: &[u8]| au.len() == 24 && au.starts_with(&IDR);
        // The third submission fails, then the eleven from the fifth on.
        let mut enc = HwH264Encoder::new(32, 32, MockBackend::nvenc(|n| n == 2 || (4..15).contains(&n))).unwrap();
        let mut px = vec![0x0022_CC88; 32 * 32];
        let mut au = Vec::new();
        assert!(next(&mut enc, &mut px, false, &mut au) && hw_idr(&au));
        assert!(!next(&mut enc, &mut px, false, &mut au) && au.starts_with(&P_SLICE));

        // A transient fault: that frame leaves as an I_PCM key frame...
        assert!(next(&mut enc, &mut px, false, &mut au) && au.starts_with(&IDR) && !hw_idr(&au));
        assert!(enc.is_degraded() && enc.name() == "H.264 I_PCM" && enc.kbps() == 0);
        // ...and the next frame is the hardware's again, an IDR it was told to make.
        assert!(next(&mut enc, &mut px, false, &mut au) && hw_idr(&au));
        assert!(!enc.is_degraded() && enc.name() == "NVIDIA NVENC H.264" && enc.kbps() == 12_000);
        assert_eq!((enc.backend.submitted, enc.backend.frames), (4, 3));

        // A lasting fault: each failed try doubles the I_PCM frames before the next, up to
        // `HW_RETRY_MAX_FRAMES`; I_PCM goes on with its own stream between tries (key frames
        // only when asked), and the hardware is tried until it works.
        assert!(next(&mut enc, &mut px, false, &mut au) && enc.is_degraded());
        let (mut gaps, mut since, mut frames) = (Vec::new(), 0, 0);
        while enc.is_degraded() {
            let submitted = enc.backend.submitted;
            frames += 1;
            let key = next(&mut enc, &mut px, frames == 100, &mut au);
            since += 1;
            if enc.backend.submitted != submitted {
                gaps.push(since);
                since = 0;
            }
            assert_eq!(key, frames == 100 || !enc.is_degraded());
        }
        assert_eq!(gaps, [1, 2, 4, 8, 16, 32, 64, 128, 256, 256, 256]);
        assert!(hw_idr(&au) && enc.name() == "NVIDIA NVENC H.264");
        assert!(!next(&mut enc, &mut px, false, &mut au) && au.starts_with(&P_SLICE));
    }

    #[test]
    fn vepu_zero_copy_surface_dirty_by_frame_seq_and_fallback_to_ipcm() {
        let mut enc = HwH264Encoder::new(32, 32, MockBackend::vepu(|n| n >= 3)).unwrap();
        assert_eq!(enc.name(), "RK3399 VEPU H.264");
        assert_eq!(enc.kbps(), 8_000);
        assert!(enc.supports_zero_copy_surface());

        let surface = EncodeInput::ZeroCopySurface { handle: 0x7C00_0000, stride_bytes: 128, format: HwPixelFormat::Bgra8888 };
        let mut au = Vec::new();
        assert!(enc.is_input_dirty(surface, 7));
        let (key0, _) = enc.encode_input(surface, 7, false, &mut au).unwrap();
        assert!(key0 && au.starts_with(&IDR));
        // The same compositor frame is clean, the next one dirty: no pixel was compared.
        assert!(!enc.is_input_dirty(surface, 7));
        assert!(enc.is_input_dirty(surface, 8));
        let (key1, _) = enc.encode_input(surface, 8, false, &mut au).unwrap();
        assert!(!key1 && au.starts_with(&P_SLICE));
        let (key2, _) = enc.encode_input(surface, 9, true, &mut au).unwrap();
        assert!(key2 && au.starts_with(&IDR));
        assert_eq!(enc.backend.surfaces, [(0x7C00_0000, 128, HwPixelFormat::Bgra8888); 3]);
        assert!(enc.backend.cpu_pixels == 0 && enc.prev_rgbx.is_empty());

        // Pixels after a surface are compared with no stale reference.
        let px = vec![0x0022_CC88; 32 * 32];
        assert!(enc.is_dirty(&px));

        // The fourth submission faults: the surface is handed back unencoded, and the same
        // frame's pixels then leave as a clean I_PCM keyframe.
        assert_eq!(enc.encode_input(surface, 10, false, &mut au), None);
        assert!(au.is_empty() && enc.is_degraded() && !enc.supports_zero_copy_surface());
        assert_eq!(enc.name(), "H.264 I_PCM");
        assert_eq!(enc.encode_input(surface, 11, true, &mut au), None);
        assert!(enc.is_dirty(&px));
        let (key3, _) = enc.encode_frame(&px, false, &mut au);
        assert!(key3 && au.starts_with(&IDR));
        assert!(!enc.is_dirty(&px));
        assert_eq!(enc.backend.surfaces.len(), 4);
    }

    #[test]
    fn empty_bitstream_falls_back_to_ipcm() {
        struct Silent;
        impl HwH264SubmitBackend for Silent {
            fn name(&self) -> &str {
                "silent"
            }
            fn kbps(&self) -> u32 {
                1
            }
            fn encode_frame(&mut self, _: EncodeInput<'_>, _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<(bool, usize), String> {
                Ok((true, 0))
            }
        }
        let mut enc = HwH264Encoder::new(32, 32, Silent).unwrap();
        let px = vec![0x0011_2233; 32 * 32];
        let mut au = Vec::new();
        let (key, _) = enc.encode_frame(&px, false, &mut au);
        assert!(enc.is_degraded() && key && au.starts_with(&IDR));
    }

    #[test]
    fn pixel_format_codes_match_video_codec() {
        use makepad_os_video_codec::HwPixelFormat as Codec;
        for (ours, theirs) in [(HwPixelFormat::Rgbx8888, Codec::Rgbx8888), (HwPixelFormat::Bgra8888, Codec::Bgra8888), (HwPixelFormat::Nv12, Codec::Nv12)] {
            assert_eq!(ours.code(), theirs.code());
        }
    }
}
