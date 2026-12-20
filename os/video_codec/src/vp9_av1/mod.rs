#![forbid(unsafe_code)]

//! Software video decoder dispatch (`SwVideoDecoder`) covering VP9 and AV1.

pub mod av1;
pub mod vp9;

pub use av1::{Av1Decoder, Av1FrameHeader, Av1Obu, Av1SequenceHeader, Av1SymbolDecoder, ObuType};
pub use vp9::{BoolDecoder, BoolEncoder, Vp9Decoder, Vp9UncompressedHeader};

use crate::{CodecError, Nv12Frame, VideoCodecId};

pub enum SwVideoDecoder {
    Vp9(Vp9Decoder),
    Av1(Av1Decoder),
}

impl SwVideoDecoder {
    /// None for H.264: only hardware decodes it.
    pub fn new(codec: VideoCodecId) -> Option<Self> {
        match codec {
            VideoCodecId::H264 => None,
            VideoCodecId::Vp9 => Some(Self::Vp9(Vp9Decoder::new())),
            VideoCodecId::Av1 => Some(Self::Av1(Av1Decoder::new())),
        }
    }

    pub fn codec(&self) -> VideoCodecId {
        match self {
            Self::Vp9(_) => VideoCodecId::Vp9,
            Self::Av1(_) => VideoCodecId::Av1,
        }
    }

    pub fn decode_packet(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        match self {
            Self::Vp9(d) => d.decode_packet(packet, pts_100ns, recycle_buf, out),
            Self::Av1(d) => d.decode_packet(packet, pts_100ns, recycle_buf, out),
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Vp9(d) => d.reset(),
            Self::Av1(d) => d.reset(),
        }
    }
}
