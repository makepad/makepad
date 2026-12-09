//! Video encoder seam for Desk Link: a common trait shared by the universal
//! software `H264IpcmEncoder` (GOP/KVM fallback) and hardware NVIDIA NVENC
//! (`NvencH264Encoder`) when an NVIDIA GPU with NVENC is present.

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

/// Hardware NVENC submission bridge (backed by `os/makepad_os/nv/src/nvenc.rs`
/// via `mkp_nvenc_encode_frame` inside MakepadOS, or a mock in host unit tests).
pub trait NvencSubmitBackend: Send {
    fn name(&self) -> &str;
    fn kbps(&self) -> u32;
    fn encode_rgbx(
        &mut self,
        rgbx: &[u32],
        width: u32,
        height: u32,
        force_key: bool,
        out: &mut Vec<u8>,
    ) -> Result<(bool, usize), String>;
}

/// Hardware NVIDIA NVENC H.264 encoder with transparent fallback to `H264IpcmEncoder`
/// if hardware submission ever fails mid-session (forcing a clean IDR keyframe on transition).
pub struct NvencH264Encoder<B: NvencSubmitBackend> {
    width: u32,
    height: u32,
    backend: B,
    fallback: H264IpcmEncoder,
    prev_rgbx: Vec<u32>,
    has_ref: bool,
    degraded: bool,
}

impl<B: NvencSubmitBackend> NvencH264Encoder<B> {
    pub fn new(width: u32, height: u32, backend: B) -> Result<Self, &'static str> {
        let fallback = H264IpcmEncoder::new(width, height)?;
        Ok(Self {
            width,
            height,
            backend,
            fallback,
            prev_rgbx: Vec::new(),
            has_ref: false,
            degraded: false,
        })
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded
    }
}

impl<B: NvencSubmitBackend> VideoEncoder for NvencH264Encoder<B> {
    fn name(&self) -> &str {
        if self.degraded {
            self.fallback.name()
        } else {
            self.backend.name()
        }
    }

    fn codec(&self) -> u8 {
        wire::pref::H264
    }

    fn kbps(&self) -> u32 {
        if self.degraded {
            self.fallback.kbps()
        } else {
            self.backend.kbps()
        }
    }

    fn is_dirty(&self, rgbx: &[u32]) -> bool {
        if self.degraded {
            self.fallback.is_dirty(rgbx)
        } else {
            !self.has_ref || self.prev_rgbx != rgbx
        }
    }

    fn encode_frame(&mut self, rgbx: &[u32], force_key: bool, out: &mut Vec<u8>) -> (bool, usize) {
        if !self.degraded {
            let need_key = force_key || !self.has_ref;
            out.clear();
            match self.backend.encode_rgbx(rgbx, self.width, self.height, need_key, out) {
                Ok((is_key, units)) if !out.is_empty() => {
                    self.prev_rgbx.clear();
                    self.prev_rgbx.extend_from_slice(rgbx);
                    self.has_ref = true;
                    return (is_key, units);
                }
                Ok(_) => {
                    eprintln!("desklink: hardware NVENC returned an empty bitstream; switching to H.264 I_PCM");
                    self.degraded = true;
                }
                Err(why) => {
                    eprintln!("desklink: hardware NVENC failed ({why}); switching to H.264 I_PCM");
                    self.degraded = true;
                }
            }
        }
        self.fallback.encode_frame(rgbx, force_key || !self.fallback.is_dirty(rgbx), out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockNvencBackend {
        frames: usize,
        fail_after: usize,
    }

    impl NvencSubmitBackend for MockNvencBackend {
        fn name(&self) -> &str {
            "NVIDIA NVENC H.264"
        }

        fn kbps(&self) -> u32 {
            12_000
        }

        fn encode_rgbx(
            &mut self,
            rgbx: &[u32],
            width: u32,
            height: u32,
            force_key: bool,
            out: &mut Vec<u8>,
        ) -> Result<(bool, usize), String> {
            assert_eq!(rgbx.len(), width as usize * height as usize);
            if self.frames >= self.fail_after {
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
        assert!(key && changed == 4 && au.starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(!enc.is_dirty(&px));
    }

    #[test]
    fn nvenc_encoder_roundtrip_and_fallback_to_ipcm() {
        let backend = MockNvencBackend { frames: 0, fail_after: 2 };
        let mut enc = NvencH264Encoder::new(32, 32, backend).unwrap();
        assert_eq!(enc.name(), "NVIDIA NVENC H.264");
        assert_eq!(enc.kbps(), 12_000);
        assert!(!enc.is_degraded());

        let mut px = vec![0x0022_CC88; 32 * 32];
        let mut au = Vec::new();
        assert!(enc.is_dirty(&px));
        let (key0, _) = enc.encode_frame(&px, false, &mut au);
        assert!(key0 && au.starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(!enc.is_dirty(&px));

        px[0] = 0x00FF_0000;
        assert!(enc.is_dirty(&px));
        let (key1, _) = enc.encode_frame(&px, false, &mut au);
        assert!(!key1 && au.starts_with(&[0, 0, 0, 1, 0x41]));

        // Third frame hits simulated hardware fault -> automatic clean IDR fallback to H.264 I_PCM.
        px[1] = 0x0000_FF00;
        let (key2, _) = enc.encode_frame(&px, false, &mut au);
        assert!(enc.is_degraded());
        assert_eq!(enc.name(), "H.264 I_PCM");
        assert!(key2 && au.starts_with(&[0, 0, 0, 1, 0x67]));
    }
}
