//! Apple media engine handoff records shared by the kernel and JIT host.

use makepad_os_core::crc32::crc32_ieee;

/// Store key under which the kernel publishes the live Apple Silicon `SCALER0 + AVE` encoder
/// handoff descriptor (`MKPVID01`, CRC-32 checked) before starting `makepad-relax`.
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

/// Kernel-to-`makepad-relax` handoff record stored at [`APPLE_VIDEO_HANDOFF_KEY`] (`MKPVID01`,
/// 72 bytes, IEEE CRC-32 verified). Carries the opaque kernel `AppleVideoPipeline` pointer and
/// its three C-ABI entry points so `relax_host` drives bare-metal `SCALER0 + AVE` directly with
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
        Self::fields(raw)
    }

    /// The fields versions 2 and 3 lay out alike, in `raw[12..64]`.
    fn fields(raw: &[u8]) -> Result<Self, &'static str> {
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

/// Store key of the version 3 record, beside the version 2 record under
/// [`APPLE_VIDEO_HANDOFF_KEY`]. A kernel publishes both, so a resident from before version 3 finds
/// the record it knows and a newer one finds the two-slot entry points. A resident on a kernel
/// from before version 3 finds only version 2 and encodes one picture per call.
pub const APPLE_VIDEO_HANDOFF_V3_KEY: &str = "/sys/apple-video-handoff-v3";
pub const APPLE_VIDEO_HANDOFF_V3_VERSION: u32 = 3;
pub const APPLE_VIDEO_HANDOFF_V3_BYTES: usize = 92;

/// The version 2 record's encoder with separate submit and finish calls over [`FrameSlots`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppleVideoHandoffV3 {
    pub base: AppleVideoHandoff,
    /// `extern "C" fn(ctx, phys_addr, width, height, stride_bytes, format, frame_options) -> i64`:
    /// a positive ticket once `SCALER0` has read the source, or a negative errno.
    pub submit_fn: u64,
    /// `extern "C" fn(ctx, ticket, out_ptr, out_cap, out_is_key) -> i64`: waits for the oldest
    /// ticket's access unit. A null `out_ptr` discards it. Either way the ticket is spent.
    pub finish_fn: u64,
    /// Pictures that may be in flight at once.
    pub slots: u32,
}

impl AppleVideoHandoffV3 {
    /// The record of the boot whose `AppleHandoff::crc` is `handoff_crc`.
    pub fn encode(&self, handoff_crc: u32) -> [u8; APPLE_VIDEO_HANDOFF_V3_BYTES] {
        let mut out = [0u8; APPLE_VIDEO_HANDOFF_V3_BYTES];
        out[..64].copy_from_slice(&self.base.encode(handoff_crc)[..64]);
        out[8..12].copy_from_slice(&APPLE_VIDEO_HANDOFF_V3_VERSION.to_le_bytes());
        out[64..72].copy_from_slice(&self.submit_fn.to_le_bytes());
        out[72..80].copy_from_slice(&self.finish_fn.to_le_bytes());
        out[80..84].copy_from_slice(&self.slots.to_le_bytes());
        out[84..88].copy_from_slice(&handoff_crc.to_le_bytes());
        let crc = crc32_ieee(&out[..88]);
        out[88..].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// The record, if this boot wrote it and it names the encoder of `base`, the version 2 record
    /// found beside it. A kernel from before version 3 replaces or deletes only the version 2
    /// record, so after a rollback a version 3 record without its twin is a leftover.
    pub fn decode(raw: &[u8], handoff_crc: u32, base: &AppleVideoHandoff) -> Result<Self, &'static str> {
        if raw.len() != APPLE_VIDEO_HANDOFF_V3_BYTES {
            return Err("invalid apple-video-handoff v3 length");
        }
        if raw[0..8] != APPLE_VIDEO_HANDOFF_MAGIC {
            return Err("invalid apple-video-handoff v3 magic");
        }
        if raw[8..12] != APPLE_VIDEO_HANDOFF_V3_VERSION.to_le_bytes() {
            return Err("unsupported apple-video-handoff v3 version");
        }
        if raw[88..] != crc32_ieee(&raw[..88]).to_le_bytes() {
            return Err("corrupt apple-video-handoff v3 crc32");
        }
        if raw[84..88] != handoff_crc.to_le_bytes() {
            return Err("apple-video-handoff v3 belongs to another boot");
        }
        let r64 = |o: usize| u64::from_le_bytes(core::array::from_fn(|i| raw[o + i]));
        let v3 = Self {
            base: AppleVideoHandoff::fields(raw)?,
            submit_fn: r64(64),
            finish_fn: r64(72),
            slots: u32::from_le_bytes([raw[80], raw[81], raw[82], raw[83]]),
        };
        if v3.base != *base {
            return Err("apple-video-handoff v3 names another encoder than v2");
        }
        if v3.submit_fn == 0 || v3.finish_fn == 0 || v3.slots < 2 {
            return Err("incomplete apple-video-handoff v3 vtable");
        }
        Ok(v3)
    }
}

/// NV12 pictures between `SCALER0` and `AVE`: one engine fills one while the other reads the other.
pub const VIDEO_SLOTS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotStage {
    /// `SCALER0` writes the slot's NV12 picture.
    Scaling,
    /// The picture waits for `AVE`.
    Scaled,
    /// `AVE` reads the picture.
    Encoding,
}

#[derive(Clone, Copy, Debug)]
struct FrameSlot<T> {
    ticket: u64,
    stage: SlotStage,
    job: T,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketError {
    /// No picture in flight has this ticket: it is spent, or its session was stopped.
    Unknown,
    /// An older picture has to finish first.
    NotOldest,
}

/// Who owns which NV12 slot. Each engine works on one slot at a time, a slot belongs to one
/// picture from its scale until `AVE` has answered for it, and pictures are encoded in the order
/// they were submitted. Tickets increase from picture to picture.
#[derive(Clone, Debug)]
pub struct FrameSlots<T> {
    slots: [Option<FrameSlot<T>>; VIDEO_SLOTS],
}

impl<T> FrameSlots<T> {
    pub const fn new() -> Self {
        Self { slots: [const { None }; VIDEO_SLOTS] }
    }

    /// No picture is in flight. Only then may the session be reopened or its rail votes go.
    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(Option::is_none)
    }

    fn at(&self, stage: SlotStage) -> Option<usize> {
        self.slots.iter().position(|s| s.as_ref().is_some_and(|s| s.stage == stage))
    }

    fn oldest(&self) -> Option<usize> {
        (0..VIDEO_SLOTS).filter(|&i| self.slots[i].is_some()).min_by_key(|&i| self.slots[i].as_ref().map(|s| s.ticket))
    }

    pub fn scaling(&self) -> Option<usize> {
        self.at(SlotStage::Scaling)
    }

    pub fn encoding(&self) -> Option<usize> {
        self.at(SlotStage::Encoding)
    }

    /// The slot the next picture may be scaled into. `None` while `SCALER0` works or both hold one.
    pub fn free(&self) -> Option<usize> {
        if self.scaling().is_some() { return None; }
        self.slots.iter().position(Option::is_none)
    }

    /// `SCALER0` was started on `slot`, which [`Self::free`] named.
    pub fn scale(&mut self, slot: usize, ticket: u64, job: T) {
        debug_assert_eq!(self.free(), Some(slot));
        self.slots[slot] = Some(FrameSlot { ticket, stage: SlotStage::Scaling, job });
    }

    /// `SCALER0` finished its picture.
    pub fn scaled(&mut self) {
        if let Some(slot) = self.scaling().and_then(|i| self.slots[i].as_mut()) {
            slot.stage = SlotStage::Scaled;
        }
    }

    /// The picture an idle `AVE` takes next.
    pub fn next_encode(&self) -> Option<usize> {
        if self.encoding().is_some() { return None; }
        self.oldest().filter(|&i| self.slots[i].as_ref().is_some_and(|s| s.stage == SlotStage::Scaled))
    }

    /// `AVE` was given `slot`, which [`Self::next_encode`] named.
    pub fn encode(&mut self, slot: usize) {
        debug_assert_eq!(self.next_encode(), Some(slot));
        if let Some(slot) = self.slots[slot].as_mut() {
            slot.stage = SlotStage::Encoding;
        }
    }

    /// `AVE` answered without a picture: `slot` waits for it again, still ahead of the other.
    pub fn encode_again(&mut self, slot: usize) {
        if let Some(slot) = self.slots[slot].as_mut().filter(|s| s.stage == SlotStage::Encoding) {
            slot.stage = SlotStage::Scaled;
        }
    }

    /// `AVE` answered for `slot`, which is free from here on.
    pub fn encoded(&mut self, slot: usize) -> Option<T> {
        self.slots[slot].take_if(|s| s.stage == SlotStage::Encoding).map(|s| s.job)
    }

    /// The slot of the picture `ticket`, which must be the oldest in flight.
    pub fn find(&self, ticket: u64) -> Result<usize, TicketError> {
        let slot = self.slots.iter().position(|s| s.as_ref().is_some_and(|s| s.ticket == ticket)).ok_or(TicketError::Unknown)?;
        if self.oldest() == Some(slot) { Ok(slot) } else { Err(TicketError::NotOldest) }
    }

    /// The oldest picture's ticket.
    pub fn oldest_ticket(&self) -> Option<u64> {
        self.oldest().and_then(|i| self.slots[i].as_ref()).map(|s| s.ticket)
    }

    pub fn job(&self, slot: usize) -> Option<&T> {
        self.slots[slot].as_ref().map(|s| &s.job)
    }

    pub fn job_mut(&mut self, slot: usize) -> Option<&mut T> {
        self.slots[slot].as_mut().map(|s| &mut s.job)
    }

    /// Drops both pictures. The engines must have stopped or answered.
    pub fn clear(&mut self) {
        self.slots = [const { None }; VIDEO_SLOTS];
    }
}

/// Store key under which the bare-metal M4 kernel publishes the `AVD v4` handoff (`MKPAVD01`).
pub const APPLE_AVD_HANDOFF_KEY: &str = "/sys/apple-avd-handoff";
pub const APPLE_AVD_HANDOFF_MAGIC: [u8; 8] = *b"MKPAVD01";
/// Version 2 names the boot that wrote the record; version 1 records name none and are refused.
pub const APPLE_AVD_HANDOFF_VERSION: u32 = 2;
pub const APPLE_AVD_HANDOFF_BYTES: usize = 96;

/// Kernel-to-`makepad-relax` handoff record stored at [`APPLE_AVD_HANDOFF_KEY`] (`MKPAVD01`,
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

    fn video_v3() -> AppleVideoHandoffV3 {
        AppleVideoHandoffV3 { base: video(), submit_fn: 5, finish_fn: 6, slots: 2 }
    }

    /// A new kernel serves both residents, and a new resident tells the versions apart.
    #[test]
    fn both_video_records_round_trip_and_neither_passes_for_the_other() {
        let (v2, v3) = (video().encode(BOOT), video_v3().encode(BOOT));
        assert_ne!(APPLE_VIDEO_HANDOFF_KEY, APPLE_VIDEO_HANDOFF_V3_KEY);
        assert_eq!((v2[8], v3[8]), (2, 3));
        assert_eq!(v2[12..64], v3[12..64]);
        assert_eq!(AppleVideoHandoff::decode(&v2, BOOT), Ok(video()));
        assert_eq!(AppleVideoHandoffV3::decode(&v3, BOOT, &video()), Ok(video_v3()));
        assert_eq!(AppleVideoHandoff::decode(&v3, BOOT), Err("invalid apple-video-handoff length"));
        assert_eq!(AppleVideoHandoff::decode(&v3[..72], BOOT), Err("unsupported apple-video-handoff version"));
        assert_eq!(AppleVideoHandoffV3::decode(&v2, BOOT, &video()), Err("invalid apple-video-handoff v3 length"));
        for version in [1u32, 2, 4] {
            let mut raw = v3;
            raw[8..12].copy_from_slice(&version.to_le_bytes());
            let crc = crc32_ieee(&raw[..88]);
            raw[88..].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(AppleVideoHandoffV3::decode(&raw, BOOT, &video()), Err("unsupported apple-video-handoff v3 version"));
        }
        for at in 12..APPLE_VIDEO_HANDOFF_V3_BYTES {
            let mut raw = v3;
            raw[at] ^= 1;
            assert_eq!(AppleVideoHandoffV3::decode(&raw, BOOT, &video()), Err("corrupt apple-video-handoff v3 crc32"), "byte {at}");
        }
    }

    /// After a rollback the older kernel rewrites its own record and leaves version 3 behind.
    #[test]
    fn a_leftover_v3_record_is_refused_beside_another_kernels_v2() {
        let raw = video_v3().encode(BOOT);
        assert_eq!(AppleVideoHandoffV3::decode(&raw, BOOT ^ 1, &video()), Err("apple-video-handoff v3 belongs to another boot"));
        let older = AppleVideoHandoff { encode_dma_surface_fn: 0x40, ..video() };
        assert_eq!(AppleVideoHandoffV3::decode(&raw, BOOT, &older), Err("apple-video-handoff v3 names another encoder than v2"));
        for broken in [AppleVideoHandoffV3 { submit_fn: 0, ..video_v3() }, AppleVideoHandoffV3 { finish_fn: 0, ..video_v3() },
            AppleVideoHandoffV3 { slots: 1, ..video_v3() }] {
            assert_eq!(AppleVideoHandoffV3::decode(&broken.encode(BOOT), BOOT, &video()), Err("incomplete apple-video-handoff v3 vtable"));
        }
    }

    #[test]
    fn the_scaler_fills_one_slot_while_ave_reads_the_other() {
        let mut slots = FrameSlots::new();
        assert_eq!(slots.free(), Some(0));
        slots.scale(0, 1, 'a');
        assert_eq!((slots.free(), slots.next_encode()), (None, None), "one scale at a time, nothing to encode yet");
        slots.scaled();
        assert_eq!(slots.next_encode(), Some(0));
        slots.encode(0);

        // Picture 2 is scaled while picture 1 is encoded.
        assert_eq!(slots.free(), Some(1));
        slots.scale(1, 2, 'b');
        assert_eq!((slots.encoding(), slots.scaling()), (Some(0), Some(1)));
        slots.scaled();
        assert_eq!((slots.free(), slots.next_encode()), (None, None), "both slots are taken and AVE is busy");
        assert_eq!(slots.find(2), Err(TicketError::NotOldest));
        assert_eq!(slots.find(1), Ok(0));

        // AVE's answer frees its slot and starts the picture that waited.
        assert_eq!(slots.encoded(1), None, "AVE never had slot 1");
        assert_eq!(slots.encoded(0), Some('a'));
        assert_eq!(slots.find(1), Err(TicketError::Unknown), "a ticket is spent once");
        assert_eq!((slots.next_encode(), slots.free()), (Some(1), Some(0)));
        slots.encode(1);

        // A picture AVE left out goes again, ahead of the newer one.
        slots.scale(0, 3, 'c');
        slots.scaled();
        slots.encode_again(1);
        assert_eq!(slots.next_encode(), Some(1));
        slots.encode(1);
        *slots.job_mut(1).unwrap() = 'B';
        assert_eq!((slots.job(1), slots.oldest_ticket()), (Some(&'B'), Some(2)));

        // An abort drops both, and their tickets stay unknown.
        slots.clear();
        assert!(slots.is_empty());
        assert_eq!((slots.find(2), slots.find(3)), (Err(TicketError::Unknown), Err(TicketError::Unknown)));
        assert_eq!(slots.free(), Some(0));
    }

    /// Every order of engine events up to 12 steps, with the kernel's rule for the rail votes:
    /// a submission disarms the idle second, and only an empty pipeline starts it.
    #[test]
    fn no_order_of_events_shares_a_slot_or_releases_votes_under_a_picture() {
        #[derive(Clone)]
        struct State { slots: FrameSlots<u64>, ticket: u64, encoded: u64, idle: bool, scaling: Option<usize>, encoding: Option<usize> }

        fn check(s: &State) {
            assert_eq!((s.slots.scaling(), s.slots.encoding()), (s.scaling, s.encoding), "the engines' own view");
            assert!(s.scaling.is_none() || s.scaling != s.encoding, "both engines on one slot");
            assert_eq!(s.idle, s.slots.is_empty());
            if s.scaling.is_some() || s.encoding.is_some() { assert!(!s.idle, "votes could go under a running engine"); }
        }

        fn walk(s: &State, depth: u32, overlapped: &mut bool) {
            check(s);
            *overlapped |= s.scaling.is_some() && s.encoding.is_some();
            if depth == 0 { return; }
            if let Some(slot) = s.slots.free() {
                assert!(s.encoding != Some(slot) && s.scaling.is_none());
                let mut n = s.clone();
                n.ticket += 1;
                n.slots.scale(slot, n.ticket, n.ticket);
                (n.scaling, n.idle) = (Some(slot), false);
                walk(&n, depth - 1, overlapped);
            }
            if s.scaling.is_some() {
                let mut n = s.clone();
                n.slots.scaled();
                n.scaling = None;
                walk(&n, depth - 1, overlapped);
            }
            if let Some(slot) = s.slots.next_encode() {
                assert!(s.encoding.is_none());
                let mut n = s.clone();
                n.slots.encode(slot);
                n.encoding = Some(slot);
                walk(&n, depth - 1, overlapped);
            }
            if let Some(slot) = s.encoding {
                let mut n = s.clone();
                assert_eq!(n.slots.find(n.encoded + 1), Ok(slot), "AVE holds the oldest picture");
                n.encoded += 1;
                assert_eq!(n.slots.encoded(slot), Some(n.encoded), "in submission order");
                n.encoding = None;
                n.idle = n.slots.is_empty();
                walk(&n, depth - 1, overlapped);
            }
            if !s.slots.is_empty() {
                // A fault: the kernel drains both engines before it drops the slots.
                let mut n = s.clone();
                n.slots.clear();
                (n.scaling, n.encoding, n.idle, n.encoded) = (None, None, true, n.ticket);
                walk(&n, depth - 1, overlapped);
            }
        }

        let mut overlapped = false;
        let start = State { slots: FrameSlots::new(), ticket: 0, encoded: 0, idle: true, scaling: None, encoding: None };
        walk(&start, 12, &mut overlapped);
        assert!(overlapped);
    }
}
