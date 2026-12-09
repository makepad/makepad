#![forbid(unsafe_code)]

//! Unified software video decoder dispatch (`SwVideoDecoder`) covering H.264, VP9, and AV1.

pub mod av1;
pub mod vp9;

pub use av1::{Av1Decoder, Av1FrameHeader, Av1Obu, Av1SequenceHeader, Av1SymbolDecoder, ObuType};
pub use vp9::{BoolDecoder, BoolEncoder, Vp9Decoder, Vp9UncompressedHeader};

use crate::h264::H264Decoder;
use crate::{CodecError, Nv12Frame, VideoCodecId};

pub enum SwVideoDecoder {
    H264(H264Decoder),
    Vp9(Vp9Decoder),
    Av1(Av1Decoder),
}

impl SwVideoDecoder {
    pub fn new(codec: VideoCodecId) -> Self {
        match codec {
            VideoCodecId::H264 => Self::H264(H264Decoder::new()),
            VideoCodecId::Vp9 => Self::Vp9(Vp9Decoder::new()),
            VideoCodecId::Av1 => Self::Av1(Av1Decoder::new()),
        }
    }

    pub fn codec(&self) -> VideoCodecId {
        match self {
            Self::H264(_) => VideoCodecId::H264,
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
            Self::H264(d) => d.decode_annex_b(packet, pts_100ns, recycle_buf, out),
            Self::Vp9(d) => d.decode_packet(packet, pts_100ns, recycle_buf, out),
            Self::Av1(d) => d.decode_packet(packet, pts_100ns, recycle_buf, out),
        }
    }

    pub fn flush(&mut self, recycle_buf: &mut dyn FnMut() -> Vec<u8>, out: &mut Vec<Nv12Frame>) {
        if let Self::H264(d) = self {
            d.flush(recycle_buf, out);
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::H264(d) => d.reset(),
            Self::Vp9(d) => d.reset(),
            Self::Av1(d) => d.reset(),
        }
    }
}
