//! Apple media engine handoff records shared by the kernel and JIT host.

use makepad_os_core::crc32::crc32_ieee;

/// Store key under which the kernel publishes the live Apple Silicon `SCALER0 + AVE` encoder
/// handoff descriptor (`MKPVID01`, CRC-32 checked) before starting `makepad-jit`.
pub const APPLE_VIDEO_HANDOFF_KEY: &str = "/sys/apple-video-handoff";
pub const APPLE_VIDEO_HANDOFF_MAGIC: [u8; 8] = *b"MKPVID01";
/// Version 2 names the boot that wrote the record; version 1 records name none and are refused.
pub const APPLE_VIDEO_HANDOFF_VERSION: u32 = 2;
pub const APPLE_VIDEO_HANDOFF_BYTES: usize = 72;
/// `AppleVideoHandoff::flags`: bit 0 = zero-copy DMA surface encode supported.
pub const APPLE_VIDEO_FLAG_ZERO_COPY: u32 = 1 << 0;
/// `AppleVideoHandoff::flags`: bit 1 = active `AVE` session emits Annex-B H.265/HEVC (`codec = 2`).
pub const APPLE_VIDEO_FLAG_HEVC: u32 = 1 << 1;

/// DMA frame options carry the target kbit/s above bit 0 (force IDR). With an older
/// handoff the caller passes only 0 or 1 and the session retains its boot bitrate.
pub const APPLE_VIDEO_FLAG_FRAME_BITRATE: u32 = 1 << 2;

pub fn dma_frame_options(flags: u32, force_idr: bool, kbps: u32) -> u32 {
    let bitrate = if flags & APPLE_VIDEO_FLAG_FRAME_BITRATE == 0 { 0 } else { kbps.min(u32::MAX / 1000) };
    (bitrate << 1) | u32::from(force_idr)
}

/// Kernel-to-`makepad-jit` handoff record stored at [`APPLE_VIDEO_HANDOFF_KEY`] (`MKPVID01`,
/// 72 bytes, IEEE CRC-32 verified). Carries the opaque kernel `AppleVideoPipeline` pointer and
/// its three C-ABI entry points so `jit_host` drives bare-metal `SCALER0 + AVE` directly with
/// zero pixel copies and zero duplicate DART/PMGR state.
///
/// The store persists across boots, so the encoded record also carries the `AppleHandoff::crc`
/// of the boot that wrote it: entry points another boot left belong to that boot's kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleVideoHandoff {
    pub chip_id: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub nominal_kbps: u32,
    pub flags: u32,
    pub ctx: u64,
    pub is_healthy_fn: u64,
    pub encode_dma_surface_fn: u64,
    pub encode_rgbx_fn: u64,
}

impl AppleVideoHandoff {
    /// The record of the boot whose `AppleHandoff::crc` is `handoff_crc`.
    pub fn encode(&self, handoff_crc: u32) -> [u8; APPLE_VIDEO_HANDOFF_BYTES] {
        let mut out = [0u8; APPLE_VIDEO_HANDOFF_BYTES];
        out[0..8].copy_from_slice(&APPLE_VIDEO_HANDOFF_MAGIC);
        out[8..12].copy_from_slice(&APPLE_VIDEO_HANDOFF_VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&self.chip_id.to_le_bytes());
        out[16..20].copy_from_slice(&self.max_width.to_le_bytes());
        out[20..24].copy_from_slice(&self.max_height.to_le_bytes());
        out[24..28].copy_from_slice(&self.nominal_kbps.to_le_bytes());
        out[28..32].copy_from_slice(&self.flags.to_le_bytes());
        out[32..40].copy_from_slice(&self.ctx.to_le_bytes());
        out[40..48].copy_from_slice(&self.is_healthy_fn.to_le_bytes());
        out[48..56].copy_from_slice(&self.encode_dma_surface_fn.to_le_bytes());
        out[56..64].copy_from_slice(&self.encode_rgbx_fn.to_le_bytes());
        out[64..68].copy_from_slice(&handoff_crc.to_le_bytes());
        let crc = crc32_ieee(&out[0..68]);
        out[68..72].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// The record, if `raw` is one the boot whose `AppleHandoff::crc` is `handoff_crc` wrote.
    pub fn decode(raw: &[u8], handoff_crc: u32) -> Result<Self, &'static str> {
        if raw.len() != APPLE_VIDEO_HANDOFF_BYTES {
            return Err("invalid apple-video-handoff length");
        }
        if raw[0..8] != APPLE_VIDEO_HANDOFF_MAGIC {
            return Err("invalid apple-video-handoff magic");
        }
        let ver = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if ver != APPLE_VIDEO_HANDOFF_VERSION {
            return Err("unsupported apple-video-handoff version");
        }
        let expected_crc = u32::from_le_bytes([raw[68], raw[69], raw[70], raw[71]]);
        if crc32_ieee(&raw[0..68]) != expected_crc {
            return Err("corrupt apple-video-handoff crc32");
        }
        if raw[64..68] != handoff_crc.to_le_bytes() {
            return Err("apple-video-handoff belongs to another boot");
        }
        let r32 = |o: usize| u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
        let r64 = |o: usize| {
            u64::from_le_bytes([
                raw[o], raw[o + 1], raw[o + 2], raw[o + 3], raw[o + 4], raw[o + 5], raw[o + 6],
                raw[o + 7],
            ])
        };
        let handoff = Self {
            chip_id: r32(12),
            max_width: r32(16),
            max_height: r32(20),
            nominal_kbps: r32(24),
            flags: r32(28),
            ctx: r64(32),
            is_healthy_fn: r64(40),
            encode_dma_surface_fn: r64(48),
            encode_rgbx_fn: r64(56),
        };
        if handoff.ctx == 0
            || handoff.is_healthy_fn == 0
            || handoff.encode_dma_surface_fn == 0
            || handoff.encode_rgbx_fn == 0
        {
            return Err("incomplete apple-video-handoff vtable");
        }
        Ok(handoff)
    }
}

/// Store key under which the bare-metal M4 kernel publishes the `AVD v4` handoff (`MKPAVD01`).
pub const APPLE_AVD_HANDOFF_KEY: &str = "/sys/apple-avd-handoff";
pub const APPLE_AVD_HANDOFF_MAGIC: [u8; 8] = *b"MKPAVD01";
/// Version 2 names the boot that wrote the record; version 1 records name none and are refused.
pub const APPLE_AVD_HANDOFF_VERSION: u32 = 2;
pub const APPLE_AVD_HANDOFF_BYTES: usize = 96;

/// Kernel-to-`makepad-jit` handoff record stored at [`APPLE_AVD_HANDOFF_KEY`] (`MKPAVD01`,
/// 96 bytes, IEEE CRC-32 verified), bound to its boot like [`AppleVideoHandoff`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleAvdHandoff {
    pub chip_id: u32,
    pub avd_version: u32,
    pub avd_caps: u32,
    pub codec_mask: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub flags: u32,
    pub ctx: u64,
    pub is_healthy_fn: u64,
    pub open_fn: u64,
    pub decode_fn: u64,
    pub flush_fn: u64,
    pub close_fn: u64,
}

impl AppleAvdHandoff {
    /// The record of the boot whose `AppleHandoff::crc` is `handoff_crc`.
    pub fn encode(&self, handoff_crc: u32) -> [u8; APPLE_AVD_HANDOFF_BYTES] {
        let mut out = [0u8; APPLE_AVD_HANDOFF_BYTES];
        out[0..8].copy_from_slice(&APPLE_AVD_HANDOFF_MAGIC);
        out[8..12].copy_from_slice(&APPLE_AVD_HANDOFF_VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&self.chip_id.to_le_bytes());
        out[16..20].copy_from_slice(&self.avd_version.to_le_bytes());
        out[20..24].copy_from_slice(&self.avd_caps.to_le_bytes());
        out[24..28].copy_from_slice(&self.codec_mask.to_le_bytes());
        out[28..32].copy_from_slice(&self.max_width.to_le_bytes());
        out[32..36].copy_from_slice(&self.max_height.to_le_bytes());
        out[36..40].copy_from_slice(&self.flags.to_le_bytes());
        out[40..48].copy_from_slice(&self.ctx.to_le_bytes());
        out[48..56].copy_from_slice(&self.is_healthy_fn.to_le_bytes());
        out[56..64].copy_from_slice(&self.open_fn.to_le_bytes());
        out[64..72].copy_from_slice(&self.decode_fn.to_le_bytes());
        out[72..80].copy_from_slice(&self.flush_fn.to_le_bytes());
        out[80..88].copy_from_slice(&self.close_fn.to_le_bytes());
        out[88..92].copy_from_slice(&handoff_crc.to_le_bytes());
        let crc = crc32_ieee(&out[0..92]);
        out[92..96].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// The record, if `raw` is one the boot whose `AppleHandoff::crc` is `handoff_crc` wrote.
    pub fn decode(raw: &[u8], handoff_crc: u32) -> Result<Self, &'static str> {
        if raw.len() != APPLE_AVD_HANDOFF_BYTES {
            return Err("invalid apple-avd-handoff length");
        }
        if raw[0..8] != APPLE_AVD_HANDOFF_MAGIC {
            return Err("invalid apple-avd-handoff magic");
        }
        let ver = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if ver != APPLE_AVD_HANDOFF_VERSION {
            return Err("unsupported apple-avd-handoff version");
        }
        let expected_crc = u32::from_le_bytes([raw[92], raw[93], raw[94], raw[95]]);
        if crc32_ieee(&raw[0..92]) != expected_crc {
            return Err("corrupt apple-avd-handoff crc32");
        }
        if raw[88..92] != handoff_crc.to_le_bytes() {
            return Err("apple-avd-handoff belongs to another boot");
        }
        let r32 = |o: usize| u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
        let r64 = |o: usize| {
            u64::from_le_bytes([
                raw[o], raw[o + 1], raw[o + 2], raw[o + 3], raw[o + 4], raw[o + 5], raw[o + 6],
                raw[o + 7],
            ])
        };
        let handoff = Self {
            chip_id: r32(12),
            avd_version: r32(16),
            avd_caps: r32(20),
            codec_mask: r32(24),
            max_width: r32(28),
            max_height: r32(32),
            flags: r32(36),
            ctx: r64(40),
            is_healthy_fn: r64(48),
            open_fn: r64(56),
            decode_fn: r64(64),
            flush_fn: r64(72),
            close_fn: r64(80),
        };
        if handoff.ctx == 0
            || handoff.is_healthy_fn == 0
            || handoff.open_fn == 0
            || handoff.decode_fn == 0
            || handoff.flush_fn == 0
            || handoff.close_fn == 0
        {
            return Err("incomplete apple-avd-handoff vtable");
        }
        Ok(handoff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT: u32 = 0x5eed_b007;

    fn video() -> AppleVideoHandoff {
        AppleVideoHandoff { chip_id: 0x8132, max_width: 1920, max_height: 1080,
            nominal_kbps: 1800, flags: 3, ctx: 1, is_healthy_fn: 2, encode_dma_surface_fn: 3, encode_rgbx_fn: 4 }
    }

    fn avd() -> AppleAvdHandoff {
        AppleAvdHandoff { chip_id: 0x8132, avd_version: 4, avd_caps: 3, codec_mask: 1,
            max_width: 1920, max_height: 1080, flags: 1, ctx: 1, is_healthy_fn: 2, open_fn: 3,
            decode_fn: 4, flush_fn: 5, close_fn: 6 }
    }

    #[test]
    fn handoffs_keep_their_wire_layout() {
        let mut bytes = video().encode(BOOT);
        assert_eq!(bytes[8..12], 2u32.to_le_bytes());
        assert_eq!(bytes[64..68], BOOT.to_le_bytes());
        assert_eq!(bytes[68..], 0x827be2f8u32.to_le_bytes());
        assert_eq!(AppleVideoHandoff::decode(&bytes, BOOT), Ok(video()));
        bytes[32] ^= 1;
        assert!(AppleVideoHandoff::decode(&bytes, BOOT).is_err());

        let mut bytes = avd().encode(BOOT);
        assert_eq!(bytes[8..12], 2u32.to_le_bytes());
        assert_eq!(bytes[88..92], BOOT.to_le_bytes());
        assert_eq!(bytes[92..], 0xc90dc863u32.to_le_bytes());
        assert_eq!(AppleAvdHandoff::decode(&bytes, BOOT), Ok(avd()));
        bytes[40] ^= 1;
        assert!(AppleAvdHandoff::decode(&bytes, BOOT).is_err());
    }

    /// The store keeps a record until a boot replaces or deletes it. One an earlier kernel left
    /// is CRC-valid, but its entry points name that kernel's code: calling them runs whatever
    /// the running kernel has at those addresses.
    #[test]
    fn records_another_boot_left_are_refused() {
        assert_eq!(AppleVideoHandoff::decode(&video().encode(BOOT ^ 1), BOOT), Err("apple-video-handoff belongs to another boot"));
        assert_eq!(AppleAvdHandoff::decode(&avd().encode(BOOT ^ 1), BOOT), Err("apple-avd-handoff belongs to another boot"));

        // Version 1 named no boot: that word was zero.
        let mut video_v1 = video().encode(0);
        video_v1[8..12].copy_from_slice(&1u32.to_le_bytes());
        let crc = crc32_ieee(&video_v1[..68]);
        video_v1[68..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(AppleVideoHandoff::decode(&video_v1, BOOT), Err("unsupported apple-video-handoff version"));
        let mut avd_v1 = avd().encode(0);
        avd_v1[8..12].copy_from_slice(&1u32.to_le_bytes());
        let crc = crc32_ieee(&avd_v1[..92]);
        avd_v1[92..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(AppleAvdHandoff::decode(&avd_v1, BOOT), Err("unsupported apple-avd-handoff version"));
    }
}
