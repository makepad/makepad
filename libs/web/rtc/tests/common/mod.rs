//! Helpers the WebRTC integration tests share.

/// Whether this platform encodes the Constrained Baseline H.264 a peer sends. Only its own hardware
/// or OS encoder does: where it has none, no picture leaves and the audio goes on alone.
pub fn sends_h264() -> bool {
    #[cfg(feature = "video-codec")]
    {
        use makepad_web_rtc::video::{StreamVideoCodec, VideoStreamEncoder, VideoStreamEncoderOptions};
        VideoStreamEncoder::encodes(VideoStreamEncoderOptions {
            codec: StreamVideoCodec::H264, width: 64, height: 48, constrained_baseline: true, low_latency: true,
            ..Default::default()
        })
    }
    #[cfg(not(feature = "video-codec"))]
    { false }
}
