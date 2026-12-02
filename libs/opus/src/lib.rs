#![forbid(unsafe_code)]

pub mod packet;
mod celt;
mod decoder;
mod encoder;
mod range;
mod silk;

pub use decoder::Decoder;
pub use encoder::{Encoder, EncoderConfig};

pub const RATE: u32 = 48_000;
/// Frames per channel in the longest frame the encoder produces (20 ms).
pub const MAX_FRAME: usize = 960;
/// The encoder's delay in frames: decoder output k is encoder input k − LOOKAHEAD.
pub const LOOKAHEAD: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channels {
    Mono = 1,
    Stereo = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Silk,
    Hybrid,
    Celt,
}

/// 4, 6, 8, 12 and 20 kHz of audio. `Medium` is SILK's alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bandwidth {
    Narrow,
    Medium,
    Wide,
    SuperWide,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameSize {
    Ms10 = 480,
    Ms20 = 960,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Packet framing or encoded data is invalid.
    BadPacket,
    /// The complete packet does not fit the supplied output buffer.
    ShortOutput,
}
