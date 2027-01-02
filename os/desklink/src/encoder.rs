//! Video encoder seam for Desk Link: `HwH264Encoder` drives whichever hardware encoder the
//! machine has (NVIDIA NVENC, RK3399 VEPU) through one `HwH264SubmitBackend`. There is no
//! software encoder: without hardware a session is refused, and a failed picture is an error
//! the session retries or ends on.

use crate::wire;

/// Why a frame has no access unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The encoder could not take this frame now (a resize in flight, its surface in use).
    /// Nothing is wrong, and the viewer's reference picture stands.
    Skipped,
    /// The hardware failed. The viewer keeps its last picture, and the next one is an IDR.
    Failed(String),
}

/// One Desk Link viewer session's video encoder.
pub trait VideoEncoder: Send {
    /// Human-readable encoder name advertised in `ServerMsg::Rate.why`.
    fn name(&self) -> &str;
    /// Wire codec tag (`wire::pref::H264`, etc.).
    fn codec(&self) -> u8;
    /// Nominal bitrate hint in kbps.
    fn kbps(&self) -> u32;
    /// Whether `encode` takes a `ZeroCopySurface`.
    fn supports_zero_copy_surface(&self) -> bool {
        false
    }
    /// True if `input` differs from the encoder's current reference picture or no reference has
    /// been emitted yet. A surface is never read to compare it: it is dirty when `frame_seq`,
    /// the compositor frame whose pixels it holds, moved past the reference picture's.
    fn is_dirty(&self, input: EncodeInput<'_>, frame_seq: u64) -> bool;
    /// Encodes `input` into `out` as one Annex-B access unit; true for a key frame. `frame_seq`
    /// is the compositor's count of the frame whose pixels `input` holds. After an error `out`
    /// holds nothing to send.
    fn encode(&mut self, input: EncodeInput<'_>, frame_seq: u64, force_key: bool, out: &mut Vec<u8>) -> Result<bool, EncodeError>;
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
    ) -> Result<(bool, usize), EncodeError>;
}

/// A session's view of the machine's hardware encoder: the reference picture its viewer holds.
pub struct HwH264Encoder<B: HwH264SubmitBackend> {
    width: u32,
    height: u32,
    backend: B,
    /// The reference picture's pixels when it came from `CpuRgbx`; empty after a surface.
    prev_rgbx: Vec<u32>,
    /// The reference picture's `frame_seq` when it came from a surface.
    ref_seq: Option<u64>,
    /// The hardware's last picture is the viewer's reference (false after a failure: its next
    /// picture is an IDR).
    has_ref: bool,
}

impl<B: HwH264SubmitBackend> HwH264Encoder<B> {
    pub fn new(width: u32, height: u32, backend: B) -> Result<Self, &'static str> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err("H.264 needs an even picture size");
        }
        Ok(Self { width, height, backend, prev_rgbx: Vec::new(), ref_seq: None, has_ref: false })
    }
}

impl<B: HwH264SubmitBackend> VideoEncoder for HwH264Encoder<B> {
    fn name(&self) -> &str {
        self.backend.name()
    }

    fn codec(&self) -> u8 {
        self.backend.codec()
    }

    fn kbps(&self) -> u32 {
        self.backend.kbps()
    }

    fn supports_zero_copy_surface(&self) -> bool {
        self.backend.supports_zero_copy_surface()
    }

    fn is_dirty(&self, input: EncodeInput<'_>, frame_seq: u64) -> bool {
        !self.has_ref || match input {
            EncodeInput::CpuRgbx(rgbx) => self.prev_rgbx != rgbx,
            EncodeInput::ZeroCopySurface { .. } => self.ref_seq != Some(frame_seq),
        }
    }

    fn encode(&mut self, input: EncodeInput<'_>, frame_seq: u64, force_key: bool, out: &mut Vec<u8>) -> Result<bool, EncodeError> {
        out.clear();
        let done = match self.backend.encode_frame(input, self.width, self.height, force_key || !self.has_ref, out) {
            Ok(_) if out.is_empty() => Err(EncodeError::Failed("an empty bitstream".into())),
            Ok((key, _)) => Ok(key),
            Err(e) => Err(e),
        };
        match &done {
            Ok(_) => {
                self.has_ref = true;
                self.prev_rgbx.clear();
                self.ref_seq = None;
                match input {
                    EncodeInput::CpuRgbx(rgbx) => self.prev_rgbx.extend_from_slice(rgbx),
                    EncodeInput::ZeroCopySurface { .. } => self.ref_seq = Some(frame_seq),
                }
            }
            Err(e) => {
                out.clear();
                self.has_ref &= *e == EncodeError::Skipped;
            }
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDR: [u8; 5] = [0, 0, 0, 1, 0x67];
    const P_SLICE: [u8; 5] = [0, 0, 0, 1, 0x41];

    /// A hardware encoder whose submissions answer what `error(index)` says, and which counts
    /// the pixels it was handed through the CPU.
    struct MockBackend {
        name: &'static str,
        kbps: u32,
        zero_copy: bool,
        submitted: usize,
        error: fn(usize) -> Option<EncodeError>,
        cpu_pixels: usize,
        surfaces: Vec<(u64, u32, HwPixelFormat)>,
    }

    fn fault() -> Option<EncodeError> {
        Some(EncodeError::Failed("simulated hardware fault".into()))
    }

    impl MockBackend {
        fn nvenc(error: fn(usize) -> Option<EncodeError>) -> Self {
            Self { name: "NVIDIA NVENC H.264", kbps: 12_000, zero_copy: false, submitted: 0, error, cpu_pixels: 0, surfaces: Vec::new() }
        }

        fn vepu(error: fn(usize) -> Option<EncodeError>) -> Self {
            Self { name: "RK3399 VEPU H.264", kbps: 8_000, zero_copy: true, submitted: 0, error, cpu_pixels: 0, surfaces: Vec::new() }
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
        ) -> Result<(bool, usize), EncodeError> {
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
            if let Some(e) = (self.error)(self.submitted - 1) {
                // Partial output is not to reach the viewer.
                out.push(0xFF);
                return Err(e);
            }
            let key = force_key;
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
    fn pixels_are_dirty_against_the_viewers_reference() {
        let mut enc = HwH264Encoder::new(32, 32, MockBackend::nvenc(|_| None)).unwrap();
        assert_eq!((enc.name(), enc.codec(), enc.kbps()), ("NVIDIA NVENC H.264", wire::pref::H264, 12_000));
        assert!(!enc.supports_zero_copy_surface());
        let mut px = vec![0x0022_CC88; 32 * 32];
        let mut au = Vec::new();
        assert!(enc.is_dirty(EncodeInput::CpuRgbx(&px), 1));
        assert_eq!(enc.encode(EncodeInput::CpuRgbx(&px), 1, false, &mut au), Ok(true));
        assert!(au.starts_with(&IDR) && !enc.is_dirty(EncodeInput::CpuRgbx(&px), 2));
        px[0] = 0x00FF_0000;
        assert!(enc.is_dirty(EncodeInput::CpuRgbx(&px), 2));
        assert_eq!(enc.encode(EncodeInput::CpuRgbx(&px), 2, false, &mut au), Ok(false));
        assert!(au.starts_with(&P_SLICE));
        assert_eq!(enc.backend.cpu_pixels, 2 * 32 * 32);
        for (w, h) in [(0, 32), (32, 0), (31, 32), (32, 33)] {
            assert!(HwH264Encoder::new(w, h, MockBackend::nvenc(|_| None)).is_err());
        }
    }

    #[test]
    fn a_failure_sends_nothing_and_the_next_picture_is_an_idr() {
        let mut enc = HwH264Encoder::new(32, 32, MockBackend::nvenc(|n| (n == 1).then(fault).flatten())).unwrap();
        let px = vec![0x0022_CC88; 32 * 32];
        let input = EncodeInput::CpuRgbx(&px);
        let mut au = Vec::new();
        assert_eq!(enc.encode(input, 1, false, &mut au), Ok(true));
        assert_eq!(enc.encode(input, 2, false, &mut au), Err(fault().unwrap()));
        assert!(au.is_empty() && enc.is_dirty(input, 2), "even the same pixels are still to be sent");
        assert_eq!(enc.name(), "NVIDIA NVENC H.264", "no other encoder steps in");
        assert_eq!(enc.encode(input, 2, false, &mut au), Ok(true));
        assert!(au.starts_with(&IDR));
        assert_eq!(enc.encode(input, 3, false, &mut au), Ok(false));
    }

    #[test]
    fn a_skipped_surface_keeps_the_reference() {
        let mut enc = HwH264Encoder::new(32, 32, MockBackend::vepu(|n| (n == 2).then_some(EncodeError::Skipped))).unwrap();
        assert_eq!((enc.name(), enc.kbps(), enc.supports_zero_copy_surface()), ("RK3399 VEPU H.264", 8_000, true));
        let surface = EncodeInput::ZeroCopySurface { handle: 0x7C00_0000, stride_bytes: 128, format: HwPixelFormat::Bgra8888 };
        let mut au = Vec::new();
        assert!(enc.is_dirty(surface, 7));
        assert_eq!(enc.encode(surface, 7, false, &mut au), Ok(true));
        // The same compositor frame is clean, the next one dirty: no pixel was compared.
        assert!(!enc.is_dirty(surface, 7) && enc.is_dirty(surface, 8));
        assert_eq!(enc.encode(surface, 8, false, &mut au), Ok(false));
        assert_eq!(enc.encode(surface, 9, false, &mut au), Err(EncodeError::Skipped));
        assert!(au.is_empty() && enc.is_dirty(surface, 9));
        assert_eq!(enc.encode(surface, 9, false, &mut au), Ok(false), "a P picture: the viewer still has frame 8");
        assert_eq!(enc.encode(surface, 10, true, &mut au), Ok(true));
        assert_eq!(enc.backend.surfaces, [(0x7C00_0000, 128, HwPixelFormat::Bgra8888); 5]);
        assert!(enc.backend.cpu_pixels == 0 && enc.prev_rgbx.is_empty());
        // Pixels after a surface are compared with no stale reference.
        assert!(enc.is_dirty(EncodeInput::CpuRgbx(&[0; 32 * 32]), 10));
    }

    #[test]
    fn an_empty_bitstream_is_a_failure() {
        struct Silent;
        impl HwH264SubmitBackend for Silent {
            fn name(&self) -> &str {
                "silent"
            }
            fn kbps(&self) -> u32 {
                1
            }
            fn encode_frame(&mut self, _: EncodeInput<'_>, _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<(bool, usize), EncodeError> {
                Ok((true, 0))
            }
        }
        let mut enc = HwH264Encoder::new(32, 32, Silent).unwrap();
        let mut au = Vec::new();
        assert!(matches!(enc.encode(EncodeInput::CpuRgbx(&[0; 32 * 32]), 1, false, &mut au), Err(EncodeError::Failed(_))));
    }

    #[test]
    fn pixel_format_codes_match_video_codec() {
        use makepad_os_video_codec::HwPixelFormat as Codec;
        for (ours, theirs) in [(HwPixelFormat::Rgbx8888, Codec::Rgbx8888), (HwPixelFormat::Bgra8888, Codec::Bgra8888), (HwPixelFormat::Nv12, Codec::Nv12)] {
            assert_eq!(ours.code(), theirs.code());
        }
    }
}
