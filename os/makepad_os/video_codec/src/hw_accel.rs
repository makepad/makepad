#![forbid(unsafe_code)]

//! Vendor-neutral hardware video acceleration trait (`HwVideoAccel`) shared between
//! `platform/video`, NVIDIA NVDEC/NVENC (`os/makepad_os/nv`), and Rockchip RK3399 VPU.

use crate::{CodecError, FrameColorInfo, VideoCodecId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwBackendKind {
    NvidiaNvdec,
    NvidiaNvenc,
    Rk3399Rkvdec,
    Rk3399Vdpu,
    Rk3399Rga,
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

pub trait HwVideoAccel: Send + Sync {
    fn caps(&self) -> HwAccelCaps;

    fn submit_decode(&mut self, job: &HwDecodeJob<'_>) -> Result<Option<HwDecodedPicture>, CodecError>;

    /// Wait for GPU/VOP read fence before reusing a DPB surface slot.
    fn release_dpb_slot(&mut self, slot_token: u64, gpu_read_fence: u64);

    /// CPU fallback readback to tightly-packed NV12 when `prefer_cpu_video` is set.
    fn readback_nv12(&mut self, pic: &HwDecodedPicture, dst: &mut Vec<u8>) -> Result<(), CodecError>;

    /// Optional HW H.264 encode path (backed by `os/makepad_os/nv/src/nvenc.rs` or RK3399 VEPU).
    fn encode_h264_nv12(
        &mut self,
        _nv12: &[u8],
        _width: u32,
        _height: u32,
        _pts_100ns: i64,
        _force_idr: bool,
    ) -> Result<Option<crate::h264_enc::EncodedAu>, CodecError> {
        Ok(None)
    }
}
