#![forbid(unsafe_code)]

//! Pure-Rust `#![forbid(unsafe_code)]`, zero-dependency video decode/encode and
//! hardware-acceleration seams for bare-metal MakepadOS (x86_64 + ARM64) and host CI.

pub mod bitstream;
pub mod h264;
pub mod h264_enc;
pub mod hw_accel;
pub mod rk3399_vpu;
pub mod vp9_av1;

use std::fmt;

pub use h264::H264Decoder;
pub use h264_enc::{EncodedAu, H264BaselineEncoder, H264EncodeConfig};
pub use hw_accel::{
    HwAccelCaps, HwBackendKind, HwDecodeJob, HwDecodeParams, HwDecodedPicture, HwSurfaceLayout,
    HwVideoAccel,
};
pub use vp9_av1::{Av1Decoder, SwVideoDecoder, Vp9Decoder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodecId {
    H264,
    Vp9,
    Av1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameColorInfo {
    pub matrix: ColorMatrix,
    pub full_range: bool,
    pub bit_depth: u8, // 8 or 10
}

impl Default for FrameColorInfo {
    fn default() -> Self {
        Self {
            matrix: ColorMatrix::Bt709,
            full_range: false,
            bit_depth: 8,
        }
    }
}

/// Tightly packed 8-bit NV12 frame: Y plane (`w * h`) followed by interleaved UV plane (`w * (h / 2)`).
/// `stride == width`, even dimensions enforced.
#[derive(Clone, Debug)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    pub color: FrameColorInfo,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    TruncatedBitstream,
    InvalidSyntax(&'static str),
    UnsupportedFeature(&'static str),
    MissingParameterSet(&'static str),
    DimensionOutOfBounds { width: u32, height: u32 },
    InvalidInputSize { expected: usize, actual: usize },
    HardwareError(&'static str),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::TruncatedBitstream => write!(f, "truncated bitstream"),
            CodecError::InvalidSyntax(msg) => write!(f, "invalid bitstream syntax: {msg}"),
            CodecError::UnsupportedFeature(msg) => write!(f, "unsupported codec feature: {msg}"),
            CodecError::MissingParameterSet(msg) => write!(f, "missing parameter set: {msg}"),
            CodecError::DimensionOutOfBounds { width, height } => {
                write!(f, "dimensions {width}x{height} out of bounds")
            }
            CodecError::InvalidInputSize { expected, actual } => {
                write!(f, "invalid input buffer size: expected {expected}, got {actual}")
            }
            CodecError::HardwareError(msg) => write!(f, "hardware codec error: {msg}"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Hard safety cap on software decode dimensions to bound untrusted streams (4096x2160 = 4K UHD).
pub const MAX_SW_WIDTH: u32 = 4096;
pub const MAX_SW_HEIGHT: u32 = 2160;
pub const MAX_DPB_FRAMES: usize = 16;
/// Hard per-frame allocation cap (32 MiB) so malformed streams cannot trigger OOM.
pub const MAX_FRAME_ALLOC_BYTES: usize = 32 * 1024 * 1024;

/// Validates even software frame dimensions and checks total NV12 allocation bounds.
pub fn validate_sw_dims(width: u32, height: u32) -> Result<usize, CodecError> {
    if width < 2
        || height < 2
        || width > MAX_SW_WIDTH
        || height > MAX_SW_HEIGHT
        || (width & 1) != 0
        || (height & 1) != 0
    {
        return Err(CodecError::DimensionOutOfBounds { width, height });
    }
    let y_bytes = (width as usize)
        .checked_mul(height as usize)
        .ok_or(CodecError::DimensionOutOfBounds { width, height })?;
    let uv_bytes = (width as usize)
        .checked_mul((height / 2) as usize)
        .ok_or(CodecError::DimensionOutOfBounds { width, height })?;
    let total = y_bytes
        .checked_add(uv_bytes)
        .ok_or(CodecError::DimensionOutOfBounds { width, height })?;
    if total > MAX_FRAME_ALLOC_BYTES {
        return Err(CodecError::DimensionOutOfBounds { width, height });
    }
    Ok(total)
}

/// Validates coded macroblock/superblock buffer dimensions (allowing odd display crops up to 4K).
pub(crate) fn validate_coded_dims(width: u32, height: u32) -> Result<(usize, usize), CodecError> {
    if width == 0
        || height == 0
        || width > MAX_SW_WIDTH
        || height > MAX_SW_HEIGHT
        || (width & 1) != 0
        || (height & 1) != 0
    {
        return Err(CodecError::DimensionOutOfBounds { width, height });
    }
    let y_bytes = (width as usize)
        .checked_mul(height as usize)
        .ok_or(CodecError::DimensionOutOfBounds { width, height })?;
    let uv_bytes = (width as usize)
        .checked_mul((height / 2) as usize)
        .ok_or(CodecError::DimensionOutOfBounds { width, height })?;
    if y_bytes.saturating_add(uv_bytes) > MAX_FRAME_ALLOC_BYTES {
        return Err(CodecError::DimensionOutOfBounds { width, height });
    }
    Ok((y_bytes, uv_bytes))
}
