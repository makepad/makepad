//! What an H.264 receiver takes: the limits of its level (H.264 Table A-1), or what `max-fs`,
//! `max-mbps` and `max-br` say in their place (RFC 6184 section 8.1).

use crate::{sdp::fmtp_param, yuv::scaled_size};
use makepad_webrtc::{rtp::VideoCodec, sdp_jsep::CodecInfo};

/// `level_idc`, macroblocks in a picture, macroblocks in a second, kbit/s. 9 is level 1b.
const LEVELS: [(u8, u32, u32, u32); 20] = [
    (9, 99, 1_485, 128), (10, 99, 1_485, 64), (11, 396, 3_000, 192), (12, 396, 6_000, 384), (13, 396, 11_880, 768),
    (20, 396, 11_880, 2_000), (21, 792, 19_800, 4_000), (22, 1_620, 20_250, 4_000),
    (30, 1_620, 40_500, 10_000), (31, 3_600, 108_000, 14_000), (32, 5_120, 216_000, 20_000),
    (40, 8_192, 245_760, 20_000), (41, 8_192, 245_760, 50_000), (42, 8_704, 522_240, 50_000),
    (50, 22_080, 589_824, 135_000), (51, 36_864, 983_040, 240_000), (52, 36_864, 2_073_600, 240_000),
    (60, 139_264, 4_177_920, 240_000), (61, 139_264, 8_355_840, 480_000), (62, 139_264, 16_711_680, 800_000),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VideoLimits {
    pub codec: VideoCodec,
    fps: u32,
    /// The highest `level_idc` the stream may name.
    pub level: u8,
    blocks: u32,
    blocks_per_second: u32,
    pub kbps: u32,
}

impl Default for VideoLimits {
    fn default() -> Self { Self { codec: VideoCodec::H264, fps: u32::MAX, level: u8::MAX, blocks: u32::MAX, blocks_per_second: u32::MAX, kbps: u32::MAX } }
}

fn blocks((width, height): (u32, u32)) -> f64 { f64::from(width.div_ceil(16)) * f64::from(height.div_ceil(16)) }

impl VideoLimits {
    /// Those of a peer that takes `codec`.
    pub fn of(codec: &CodecInfo) -> Self {
        let said = |key| fmtp_param(codec.fmtp.as_deref(), key).and_then(|v| v.parse().ok()).filter(|n| *n > 0);
        if codec.name.eq_ignore_ascii_case("vp8") {
            return Self {
                codec: VideoCodec::Vp8, blocks: said("max-fs").unwrap_or(u32::MAX),
                fps: said("max-fr").unwrap_or(u32::MAX), ..Self::default()
            };
        }
        if !codec.name.eq_ignore_ascii_case("h264") { return Self::default(); }
        let id = crate::sdp::profile_level_id(codec.fmtp.as_deref());
        // Below the High profile, level 1b is level 1.1 with constraint_set3_flag.
        let level = if id < 0x64_0000 && id & 0x10ff == 0x100b { 9 } else { id as u8 };
        let (_, blocks, blocks_per_second, kbps) = LEVELS.into_iter().rev().find(|(idc, ..)| *idc <= level).unwrap_or(LEVELS[0]);
        Self {
            codec: VideoCodec::H264, fps: u32::MAX,
            level: id as u8, blocks: said("max-fs").unwrap_or(blocks),
            blocks_per_second: said("max-mbps").unwrap_or(blocks_per_second), kbps: said("max-br").unwrap_or(kbps),
        }
    }

    /// The size a picture is sent at: scaled down by `scale`, and by more if it does not fit.
    pub fn fit(&self, (width, height): (u32, u32), scale: f64) -> (u32, u32) {
        let (most, mut scale) = (f64::from(self.blocks), scale.max(1.0));
        loop {
            let size = scaled_size(width, height, scale);
            // A side has the square root of eight times the blocks at most.
            let (side, longest) = (f64::from(size.0.max(size.1)) / 16.0, (8.0 * most).sqrt());
            if blocks(size) <= most && side.ceil() <= longest { return size; }
            let area = f64::from(size.0) * f64::from(size.1) / 256.0;
            scale *= (area / most).sqrt().max(side / longest).max(1.01);
        }
    }

    /// How many pictures of `size` a second may have.
    pub fn rate(&self, size: (u32, u32)) -> f64 { f64::from(self.fps).min(f64::from(self.blocks_per_second) / blocks(size).max(1.0)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(fmtp: &str) -> VideoLimits {
        VideoLimits::of(&CodecInfo { pt: 0, name: "H264".into(), clock_rate: 90_000, channels: None, fmtp: Some(fmtp.into()), rtx_pt: None })
    }

    #[test]
    fn a_picture_fits_the_level_of_its_receiver() {
        let sizes = |fmtp| [(1920, 1080), (640, 480)].map(|size| limits(fmtp).fit(size, 1.0));
        assert_eq!(sizes("profile-level-id=42e01f"), [(1280, 720), (640, 480)]);
        assert_eq!(sizes("profile-level-id=42e028"), [(1920, 1080), (640, 480)]);
        assert_eq!(limits("profile-level-id=42e01f").rate((1280, 720)), 30.0);
        for (idc, most, per_second, _) in LEVELS {
            let l = limits(&format!("profile-level-id=6400{idc:02x}"));
            for size in [(1920, 1080), (7680, 4320), (9000, 16), (16, 16), (2, 2)] {
                let to = l.fit(size, 1.0);
                assert!(blocks(to) <= f64::from(most) && blocks(to) * l.rate(to) <= f64::from(per_second) + 0.1, "level {idc}: {size:?} as {to:?}");
                assert!(to.0.max(to.1).div_ceil(16).pow(2) <= 8 * most);
            }
        }
    }

    #[test]
    fn the_peer_can_say_more_or_less_than_its_level() {
        assert_eq!(limits("profile-level-id=42e014;max-fs=3600;max-mbps=108000").fit((1280, 720), 1.0), (1280, 720));
        assert_eq!(limits("profile-level-id=42e01f;max-fs=396;max-mbps=11880;max-br=500"), VideoLimits { level: 31, kbps: 500, ..limits("profile-level-id=42e014") });
        assert_eq!(limits("profile-level-id=42e01f;max-fs=0;max-mbps=x"), limits("profile-level-id=42e01f"));
        assert_eq!(limits("packetization-mode=1"), limits("profile-level-id=42000a"));
        let b = limits("profile-level-id=42f00b");
        assert_eq!((b.level, b.blocks, b.kbps), (11, 99, 128));
        assert_eq!(limits("profile-level-id=42e01f").fit((1280, 720), 4.0), (320, 180), "what the app asks for comes first");
        assert_eq!(VideoLimits::default().fit((7680, 4320), 1.0), (7680, 4320));
    }
}
