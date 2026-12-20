#![forbid(unsafe_code)]

//! Vendor-neutral hardware video acceleration trait (`HwVideoAccel`) shared between
//! `platform/video`, NVIDIA NVDEC/NVENC (`os/platforms/x86_64/nv`), and Rockchip RK3399 VPU.

use crate::{CodecError, FrameColorInfo, VideoCodecId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwBackendKind {
    NvidiaNvdec,
    NvidiaNvenc,
    Rk3399Rkvdec,
    Rk3399Vdpu,
    Rk3399Vepu,
    Rk3399Rga,
    AppleAve,
    AppleAvd,
    AppleScaler,
}

impl HwBackendKind {
    /// The number this backend has in a host C-ABI (`mkp_hwenc_caps`'s `out_kind`).
    pub const fn code(self) -> u32 {
        match self {
            Self::NvidiaNvdec => 1,
            Self::NvidiaNvenc => 2,
            Self::Rk3399Rkvdec => 3,
            Self::Rk3399Vdpu => 4,
            Self::Rk3399Vepu => 5,
            Self::Rk3399Rga => 6,
            Self::AppleAve => 7,
            Self::AppleAvd => 8,
            Self::AppleScaler => 9,
        }
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        Some(match code {
            1 => Self::NvidiaNvdec,
            2 => Self::NvidiaNvenc,
            3 => Self::Rk3399Rkvdec,
            4 => Self::Rk3399Vdpu,
            5 => Self::Rk3399Vepu,
            6 => Self::Rk3399Rga,
            7 => Self::AppleAve,
            8 => Self::AppleAvd,
            9 => Self::AppleScaler,
            _ => return None,
        })
    }
}

/// Pixel layout of a surface a hardware encoder reads in place.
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
    /// The number this format has in a host C-ABI (`mkp_hwenc_encode_surface`'s `format`).
    pub const fn code(self) -> u32 {
        match self {
            Self::Rgbx8888 => 1,
            Self::Bgra8888 => 2,
            Self::Nv12 => 3,
        }
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        Some(match code {
            1 => Self::Rgbx8888,
            2 => Self::Bgra8888,
            3 => Self::Nv12,
            _ => return None,
        })
    }
}

/// What one hardware H.264 encoder offers a screen encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwEncodeCaps {
    pub backend: HwBackendKind,
    pub name: &'static str,
    pub max_width: u32,
    pub max_height: u32,
    pub nominal_kbps: u32,
    /// The encoder reads a GPU/DMA surface in place, with no pixel copy through the CPU.
    pub zero_copy_surface: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwSurfaceLayout {
    /// NVIDIA VRAM Block-Linear (matches `NativeSurfaceKind::MakepadOsNvdecBlockLinear`).
    NvBlockLinear { gob_height_log2: u8, ten_bit: bool },
    /// Rockchip contiguous DMA32 pitch-linear NV12 (`NativeSurfaceKind::MakepadOsRk3399Dma32`).
    RkDma32PitchLinear { scanout_capable: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwAccelCaps {
    pub backend: HwBackendKind,
    pub decode_h264: bool,
    pub decode_hevc: bool,
    pub decode_vp9: bool,
    pub decode_av1: bool,
    pub encode_h264: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub ten_bit: bool,
    pub zero_copy_layout: Option<HwSurfaceLayout>,
}

/// Parsed picture parameters handed to a hardware stateless/stateful decoder so the HW driver
/// never re-parses untrusted bitstreams inside privileged/MMIO code.
#[derive(Clone, Debug)]
pub enum HwDecodeParams {
    H264 {
        sps: crate::h264::sps_pps::Sps,
        pps: crate::h264::sps_pps::Pps,
        slice: crate::h264::slice::SliceHeader,
        dpb_slot_idx: u8,
        ref_slots_l0: [u8; 16],
        ref_slots_l1: [u8; 16],
    },
    Vp9 {
        width: u32,
        height: u32,
        is_keyframe: bool,
        profile: u8,
        refresh_mask: u8,
        ref_indices: [u8; 3],
    },
    Av1 {
        width: u32,
        height: u32,
        is_keyframe: bool,
        ten_bit: bool,
        refresh_mask: u8,
        ref_indices: [u8; 7],
    },
}

pub struct HwDecodeJob<'a> {
    pub codec: VideoCodecId,
    pub pts_100ns: i64,
    pub bitstream: &'a [u8],
    pub params: HwDecodeParams,
}

#[derive(Clone, Debug)]
pub struct HwDecodedPicture {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    pub color: FrameColorInfo,
    /// Opaque GPU surface handle (VRAM VA / TIC handle on NV; DMA32 phys addr on RK3399).
    pub surface_handle: u64,
    pub layout: HwSurfaceLayout,
    pub dpb_slot_token: u64,
}

/// One access unit a hardware H.264 encoder made, in Annex-B form.
#[derive(Clone, Debug)]
pub struct EncodedAu {
    pub annex_b: Vec<u8>,
    pub pts_100ns: i64,
    pub is_key: bool,
}

pub trait HwVideoAccel: Send + Sync {
    fn caps(&self) -> HwAccelCaps;

    fn submit_decode(&mut self, job: &HwDecodeJob<'_>) -> Result<Option<HwDecodedPicture>, CodecError>;

    /// Wait for GPU/VOP read fence before reusing a DPB surface slot.
    fn release_dpb_slot(&mut self, slot_token: u64, gpu_read_fence: u64);

    /// CPU fallback readback to tightly-packed NV12 when `prefer_cpu_video` is set.
    fn readback_nv12(&mut self, pic: &HwDecodedPicture, dst: &mut Vec<u8>) -> Result<(), CodecError>;

    /// Optional HW H.264 encode path (backed by `os/platforms/x86_64/nv/src/nvenc.rs` or RK3399 VEPU).
    fn encode_h264_nv12(
        &mut self,
        _nv12: &[u8],
        _width: u32,
        _height: u32,
        _pts_100ns: i64,
        _force_idr: bool,
    ) -> Result<Option<EncodedAu>, CodecError> {
        Ok(None)
    }
}
