//! Clean-room NVIDIA hardware NVDEC engine driver seam (`#![forbid(unsafe_code)]`).
//!
//! Covers engine class discovery across Turing (`0xC4B0`), Ampere (`0xC7B0`),
//! Ada (`0xC9B0`), Blackwell GB10x (`0xCBB0`), and Blackwell GB20x (`0xCDB0`),
//! H.264/VP9/AV1 hardware pic-param VRAM descriptor serialization, Falcon pushbuffer
//! method submission on `SUBCH_NVDEC`, Block-Linear VRAM DPB slot allocation with
//! `NativeHwFrameLease`-compatible GPU read fence tracking, and `MockNvdec` host tests.
#![forbid(unsafe_code)]

#[cfg(any(test, feature = "mock-hw"))]
use crate::pushbuf::decode_methods;
use crate::pushbuf::PushBuf;
use crate::regs::{
    NVDEC_CLASSES, NV_C4B0_VIDEO_DECODER, NV_C7B0_VIDEO_DECODER, NV_C9B0_VIDEO_DECODER,
    NV_CBB0_VIDEO_DECODER, NV_CDB0_VIDEO_DECODER, SUBCH_NVDEC,
};
use crate::{GpuPtr, NvError};

pub const NVDEC_MIN_DIM: u32 = 16;
pub const NVDEC_MAX_DIM: u32 = 8192;
pub const NVDEC_MAX_DPB_SLOTS: usize = 16;
pub const NVDEC_GOB_WIDTH_BYTES: u32 = 64;
pub const NVDEC_GOB_HEIGHT_ROWS: u32 = 8;

/// Application IDs for `NVDEC_SET_APPLICATION_ID`.
pub const NVDEC_APP_ID_H264: u32 = 1;
pub const NVDEC_APP_ID_VP9: u32 = 2;
pub const NVDEC_APP_ID_AV1: u32 = 3;

/// Blackwell/Ada NVDEC Falcon command methods (256-byte-shifted GPU VA offsets).
pub const NVDEC_SET_APPLICATION_ID: u32 = 0x0200;
pub const NVDEC_EXECUTE: u32 = 0x0300;
pub const NVDEC_SET_PIC_PARAMS_OFFSET: u32 = 0x0400;
pub const NVDEC_SET_BITSTREAM_OFFSET: u32 = 0x0404;
pub const NVDEC_SET_LUMA_OFFSET: u32 = 0x0410;
pub const NVDEC_SET_CHROMA_OFFSET: u32 = 0x0414;
pub const NVDEC_SET_BITSTREAM_SIZE: u32 = 0x0418;
pub const NVDEC_SET_DPB_SLOT_INDEX: u32 = 0x041C;

/// `NVDEC_EXECUTE` trigger word.
pub const NVDEC_EXEC_TRIGGER: u32 = 1;

/// Magic header tags written into VRAM pic-param buffers so firmware/mock validates codec match.
pub const PIC_PARAM_MAGIC_H264: u32 = 0x4E56_4834; // "NVH4"
pub const PIC_PARAM_MAGIC_VP9: u32 = 0x4E56_5639; // "NVV9"
pub const PIC_PARAM_MAGIC_AV1: u32 = 0x4E56_4131; // "NVA1"

/// Hardware NVDEC generation corresponding to each RM class ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvdecGeneration {
    Turing,
    Ampere,
    Ada,
    BlackwellGb10x,
    BlackwellGb20x,
}

/// Maps an NVDEC RM class ID to its hardware generation.
pub const fn nvdec_generation(class: u32) -> Option<NvdecGeneration> {
    match class {
        NV_C4B0_VIDEO_DECODER => Some(NvdecGeneration::Turing),
        NV_C7B0_VIDEO_DECODER => Some(NvdecGeneration::Ampere),
        NV_C9B0_VIDEO_DECODER => Some(NvdecGeneration::Ada),
        NV_CBB0_VIDEO_DECODER => Some(NvdecGeneration::BlackwellGb10x),
        NV_CDB0_VIDEO_DECODER => Some(NvdecGeneration::BlackwellGb20x),
        _ => None,
    }
}

/// Picks the newest supported NVDEC class from a GPU's reported RM class list.
pub fn pick_nvdec_class(listed: &[u32]) -> Option<u32> {
    NVDEC_CLASSES.iter().copied().find(|c| listed.contains(c))
}

/// Codec family decoded by an `NvdecSession`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvdecCodec {
    H264,
    Vp9,
    Av1,
}

impl NvdecCodec {
    pub const fn app_id(self) -> u32 {
        match self {
            Self::H264 => NVDEC_APP_ID_H264,
            Self::Vp9 => NVDEC_APP_ID_VP9,
            Self::Av1 => NVDEC_APP_ID_AV1,
        }
    }
}

/// Configuration of one hardware NVDEC decode session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvdecConfig {
    pub codec: NvdecCodec,
    pub width: u32,
    pub height: u32,
    pub ten_bit: bool,
    pub dpb_slots: usize,
    pub gob_height_log2: u8,
}

impl NvdecConfig {
    pub fn new(codec: NvdecCodec, width: u32, height: u32) -> Self {
        Self {
            codec,
            width,
            height,
            ten_bit: false,
            dpb_slots: 6,
            gob_height_log2: 4, // 16 GOBs tall (128 rows)
        }
    }

    pub fn validate(&self) -> Result<(), NvError> {
        if self.width < NVDEC_MIN_DIM
            || self.height < NVDEC_MIN_DIM
            || self.width > NVDEC_MAX_DIM
            || self.height > NVDEC_MAX_DIM
            || (self.width & 1) != 0
            || (self.height & 1) != 0
        {
            return Err(NvError::InvalidArg("NVDEC dimensions out of bounds"));
        }
        if self.dpb_slots == 0 || self.dpb_slots > NVDEC_MAX_DPB_SLOTS {
            return Err(NvError::InvalidArg("NVDEC dpb_slots must be 1..=16"));
        }
        if self.gob_height_log2 > 5 {
            return Err(NvError::InvalidArg("NVDEC gob_height_log2 > 5"));
        }
        Ok(())
    }
}

/// Hardware pic-param payload serialized into VRAM for NVDEC Falcon execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NvdecPicParams {
    H264 {
        width_mbs: u16,
        height_mbs: u16,
        frame_num: u32,
        poc: i32,
        slice_qp: i8,
        cabac: bool,
        is_idr: bool,
        dpb_slot_idx: u8,
        ref_slots_l0: [u8; 16],
        ref_slots_l1: [u8; 16],
    },
    Vp9 {
        width: u32,
        height: u32,
        profile: u8,
        is_keyframe: bool,
        base_q_idx: u8,
        refresh_mask: u8,
        ref_slots: [u8; 3],
    },
    Av1 {
        width: u32,
        height: u32,
        ten_bit: bool,
        is_keyframe: bool,
        tile_cols: u16,
        tile_rows: u16,
        refresh_mask: u8,
        ref_slots: [u8; 7],
    },
}

impl NvdecPicParams {
    pub fn codec(&self) -> NvdecCodec {
        match self {
            Self::H264 { .. } => NvdecCodec::H264,
            Self::Vp9 { .. } => NvdecCodec::Vp9,
            Self::Av1 { .. } => NvdecCodec::Av1,
        }
    }

    /// Serialize into a 256-byte-aligned little-endian VRAM pic-param buffer.
    pub fn encode_vram_buffer(&self) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        let mut put_u32 = |off: usize, v: u32| {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };
        match *self {
            Self::H264 {
                width_mbs,
                height_mbs,
                frame_num,
                poc,
                slice_qp,
                cabac,
                is_idr,
                dpb_slot_idx,
                ref_slots_l0,
                ref_slots_l1,
            } => {
                put_u32(0, PIC_PARAM_MAGIC_H264);
                put_u32(4, u32::from(width_mbs) | (u32::from(height_mbs) << 16));
                put_u32(8, frame_num);
                put_u32(12, poc as u32);
                let flags = u32::from(cabac)
                    | (u32::from(is_idr) << 1)
                    | (u32::from(slice_qp.clamp(0, 51) as u8) << 8)
                    | (u32::from(dpb_slot_idx) << 16);
                put_u32(16, flags);
                buf[32..48].copy_from_slice(&ref_slots_l0);
                buf[48..64].copy_from_slice(&ref_slots_l1);
            }
            Self::Vp9 {
                width,
                height,
                profile,
                is_keyframe,
                base_q_idx,
                refresh_mask,
                ref_slots,
            } => {
                put_u32(0, PIC_PARAM_MAGIC_VP9);
                put_u32(4, width);
                put_u32(8, height);
                let flags = u32::from(profile)
                    | (u32::from(is_keyframe) << 4)
                    | (u32::from(base_q_idx) << 8)
                    | (u32::from(refresh_mask) << 16);
                put_u32(12, flags);
                buf[16..19].copy_from_slice(&ref_slots);
            }
            Self::Av1 {
                width,
                height,
                ten_bit,
                is_keyframe,
                tile_cols,
                tile_rows,
                refresh_mask,
                ref_slots,
            } => {
                put_u32(0, PIC_PARAM_MAGIC_AV1);
                put_u32(4, width);
                put_u32(8, height);
                let flags = u32::from(ten_bit)
                    | (u32::from(is_keyframe) << 1)
                    | (u32::from(refresh_mask) << 8);
                put_u32(12, flags);
                put_u32(16, u32::from(tile_cols) | (u32::from(tile_rows) << 16));
                buf[20..27].copy_from_slice(&ref_slots);
            }
        }
        buf
    }
}

/// Block-Linear VRAM DPB surface slot with fence-tracked lease semantics compatible with
/// `makepad_web_media_host::NativeHwFrameLease`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvdecDpbSlot {
    pub slot_idx: u8,
    pub slot_token: u64,
    pub luma_va: GpuPtr,
    pub chroma_va: GpuPtr,
    pub pitch_bytes: u32,
    pub gob_height_log2: u8,
    pub ten_bit: bool,
    pub leased_to_renderer: bool,
    pub last_gpu_read_fence: u64,
}

/// Block-Linear VRAM DPB surface allocator + GPU read fence tracker.
#[derive(Clone, Debug)]
pub struct NvdecDpbPool {
    slots: Vec<NvdecDpbSlot>,
    next_token: u64,
    cursor: usize,
}

impl NvdecDpbPool {
    /// Compute aligned Block-Linear `(pitch_bytes, y_bytes, total_surface_bytes)` per DPB slot.
    pub fn surface_layout(width: u32, height: u32, ten_bit: bool, gob_height_log2: u8) -> (u32, u64, u64) {
        let bpp = if ten_bit { 2u32 } else { 1u32 };
        let pitch = (width * bpp).next_multiple_of(NVDEC_GOB_WIDTH_BYTES);
        let block_rows = NVDEC_GOB_HEIGHT_ROWS << gob_height_log2;
        let y_rows = height.next_multiple_of(block_rows);
        let uv_rows = (height / 2).next_multiple_of(block_rows);
        let y_bytes = u64::from(pitch) * u64::from(y_rows);
        let uv_bytes = u64::from(pitch) * u64::from(uv_rows);
        let total = (y_bytes + uv_bytes).next_multiple_of(65_536);
        (pitch, y_bytes, total)
    }

    /// Create a DPB pool carved out of contiguous VRAM starting at `vram_base` (must be 64 KiB aligned).
    pub fn new(vram_base: GpuPtr, cfg: &NvdecConfig) -> Result<Self, NvError> {
        cfg.validate()?;
        if vram_base.0 == 0 || (vram_base.0 & 0xFFFF) != 0 {
            return Err(NvError::InvalidArg("NVDEC DPB VRAM base must be non-zero 64 KiB aligned"));
        }
        let (pitch, y_bytes, stride_bytes) =
            Self::surface_layout(cfg.width, cfg.height, cfg.ten_bit, cfg.gob_height_log2);
        let mut slots = Vec::with_capacity(cfg.dpb_slots);
        for i in 0..cfg.dpb_slots {
            let base = vram_base.0 + (i as u64) * stride_bytes;
            slots.push(NvdecDpbSlot {
                slot_idx: i as u8,
                slot_token: 0,
                luma_va: GpuPtr(base),
                chroma_va: GpuPtr(base + y_bytes),
                pitch_bytes: pitch,
                gob_height_log2: cfg.gob_height_log2,
                ten_bit: cfg.ten_bit,
                leased_to_renderer: false,
                last_gpu_read_fence: 0,
            });
        }
        Ok(Self {
            slots,
            next_token: 1,
            cursor: 0,
        })
    }

    pub fn slots(&self) -> &[NvdecDpbSlot] {
        &self.slots
    }

    /// Acquire a free DPB slot whose prior GPU read fence has completed (`<= completed_gpu_fence`).
    pub fn acquire_slot(&mut self, completed_gpu_fence: u64) -> Result<NvdecDpbSlot, NvError> {
        let len = self.slots.len();
        for step in 0..len {
            let idx = (self.cursor + step) % len;
            let s = &mut self.slots[idx];
            if !s.leased_to_renderer && s.last_gpu_read_fence <= completed_gpu_fence {
                let token = self.next_token;
                self.next_token = self.next_token.wrapping_add(1).max(1);
                s.slot_token = token;
                s.leased_to_renderer = true;
                self.cursor = (idx + 1) % len;
                return Ok(*s);
            }
        }
        Err(NvError::VramOutOfMemory)
    }

    /// Called by `NativeHwFrameLease::drop`: clears renderer lease and records monotonic GPU read fence.
    pub fn release_slot(&mut self, slot_token: u64, gpu_read_fence: u64) -> bool {
        if let Some(s) = self.slots.iter_mut().find(|s| s.slot_token == slot_token) {
            s.leased_to_renderer = false;
            s.last_gpu_read_fence = s.last_gpu_read_fence.max(gpu_read_fence);
            true
        } else {
            false
        }
    }
}

/// Pushbuffer method builder for NVDEC Falcon submission on `SUBCH_NVDEC`.
pub struct PushNvdec<'a> {
    pb: &'a mut PushBuf,
}

impl<'a> PushNvdec<'a> {
    pub fn new(pb: &'a mut PushBuf) -> Self {
        Self { pb }
    }

    pub fn bind(&mut self, class: u32, codec: NvdecCodec) -> &mut Self {
        self.pb.set_object(SUBCH_NVDEC, class);
        self.pb
            .inc(SUBCH_NVDEC, NVDEC_SET_APPLICATION_ID, &[codec.app_id()]);
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn decode_picture(
        &mut self,
        pic_params_va: GpuPtr,
        bitstream_va: GpuPtr,
        bitstream_len: u32,
        slot: &NvdecDpbSlot,
    ) -> &mut Self {
        // NVDEC Falcon takes 256-byte shifted offsets (40-bit VA >> 8 fits in u32).
        let pic_off = (pic_params_va.0 >> 8) as u32;
        let bs_off = (bitstream_va.0 >> 8) as u32;
        let luma_off = (slot.luma_va.0 >> 8) as u32;
        let chroma_off = (slot.chroma_va.0 >> 8) as u32;
        self.pb
            .inc(SUBCH_NVDEC, NVDEC_SET_PIC_PARAMS_OFFSET, &[pic_off, bs_off]);
        self.pb.inc(
            SUBCH_NVDEC,
            NVDEC_SET_LUMA_OFFSET,
            &[luma_off, chroma_off, bitstream_len, u32::from(slot.slot_idx)],
        );
        self.pb
            .inc(SUBCH_NVDEC, NVDEC_EXECUTE, &[NVDEC_EXEC_TRIGGER]);
        self
    }
}

/// Submitted NVDEC picture descriptor & leased DPB output handle.
#[derive(Clone, Debug)]
pub struct NvdecSubmission {
    pub class_id: u32,
    pub pic_params_bytes: Vec<u8>,
    pub pushbuf_words: Vec<u32>,
    pub output_slot: NvdecDpbSlot,
}

/// Live NVDEC decode session combining class selection, VRAM pic-param builder, and DPB pool.
pub struct NvdecSession {
    pub class_id: u32,
    pub config: NvdecConfig,
    pub dpb: NvdecDpbPool,
    pub pic_params_va: GpuPtr,
    pub bitstream_va: GpuPtr,
    bound: bool,
    frames_submitted: u64,
}

impl NvdecSession {
    pub fn new(
        listed_classes: &[u32],
        config: NvdecConfig,
        dpb_vram_base: GpuPtr,
        pic_params_va: GpuPtr,
        bitstream_va: GpuPtr,
    ) -> Result<Self, NvError> {
        config.validate()?;
        let class_id = pick_nvdec_class(listed_classes)
            .ok_or(NvError::InvalidArg("GPU lists no supported NVDEC class"))?;
        if (pic_params_va.0 & 0xFF) != 0 || (bitstream_va.0 & 0xFF) != 0 {
            return Err(NvError::InvalidArg("NVDEC pic_params/bitstream VA must be 256B aligned"));
        }
        let dpb = NvdecDpbPool::new(dpb_vram_base, &config)?;
        Ok(Self {
            class_id,
            config,
            dpb,
            pic_params_va,
            bitstream_va,
            bound: false,
            frames_submitted: 0,
        })
    }

    pub fn generation(&self) -> Option<NvdecGeneration> {
        nvdec_generation(self.class_id)
    }

    pub fn frames_submitted(&self) -> u64 {
        self.frames_submitted
    }

    /// Build VRAM pic-param buffer and pushbuffer command stream for one picture, leasing a DPB slot.
    pub fn build_decode_submission(
        &mut self,
        params: &NvdecPicParams,
        bitstream_len: u32,
        completed_gpu_fence: u64,
    ) -> Result<NvdecSubmission, NvError> {
        if params.codec() != self.config.codec {
            return Err(NvError::InvalidArg("NVDEC pic params codec mismatch"));
        }
        if bitstream_len == 0 {
            return Err(NvError::InvalidArg("NVDEC empty bitstream"));
        }
        let slot = self.dpb.acquire_slot(completed_gpu_fence)?;
        let pic_params_bytes = params.encode_vram_buffer();

        let mut pb = PushBuf::new();
        let mut pnv = PushNvdec::new(&mut pb);
        if !self.bound {
            pnv.bind(self.class_id, self.config.codec);
            self.bound = true;
        }
        pnv.decode_picture(self.pic_params_va, self.bitstream_va, bitstream_len, &slot);
        self.frames_submitted += 1;

        Ok(NvdecSubmission {
            class_id: self.class_id,
            pic_params_bytes,
            pushbuf_words: pb.words.clone(),
            output_slot: slot,
        })
    }

    /// Release a leased DPB slot once the renderer drops its `NativeHwFrameLease`.
    pub fn release_dpb_slot(&mut self, slot_token: u64, gpu_read_fence: u64) -> bool {
        self.dpb.release_slot(slot_token, gpu_read_fence)
    }
}

/// Host mock NVDEC engine for verifying class binding, pushbuffer methods, pic-param headers,
/// and GPU read fence progression without physical NVIDIA silicon.
#[cfg(any(test, feature = "mock-hw"))]
#[derive(Clone, Debug, Default)]
pub struct MockNvdec {
    pub bound_class: u32,
    pub app_id: u32,
    pub pic_params_off: u32,
    pub bitstream_off: u32,
    pub luma_off: u32,
    pub chroma_off: u32,
    pub bitstream_size: u32,
    pub last_slot_idx: u32,
    pub last_pic_magic: u32,
    pub frames_executed: u64,
    pub completed_gpu_fence: u64,
}

#[cfg(any(test, feature = "mock-hw"))]
impl MockNvdec {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn advance_gpu_fence(&mut self, fence: u64) {
        self.completed_gpu_fence = self.completed_gpu_fence.max(fence);
    }

    pub fn execute_submission(&mut self, sub: &NvdecSubmission) -> Result<(), NvError> {
        if sub.pic_params_bytes.len() < 16 {
            return Err(NvError::FirmwareBad("NVDEC pic_params buffer too short"));
        }
        let magic = u32::from_le_bytes(sub.pic_params_bytes[0..4].try_into().unwrap());
        let methods = decode_methods(&sub.pushbuf_words)
            .map_err(|_| NvError::FirmwareBad("NVDEC invalid pushbuffer encoding"))?;
        let mut executed = false;
        for (subch, method, data) in methods {
            if subch != SUBCH_NVDEC {
                return Err(NvError::InvalidArg("NVDEC method on wrong subchannel"));
            }
            match method {
                0x0000 => {
                    if !NVDEC_CLASSES.contains(&data) {
                        return Err(NvError::InvalidArg("unknown NVDEC class in SET_OBJECT"));
                    }
                    self.bound_class = data;
                }
                NVDEC_SET_APPLICATION_ID => self.app_id = data,
                NVDEC_SET_PIC_PARAMS_OFFSET => self.pic_params_off = data,
                NVDEC_SET_BITSTREAM_OFFSET => self.bitstream_off = data,
                NVDEC_SET_LUMA_OFFSET => self.luma_off = data,
                NVDEC_SET_CHROMA_OFFSET => self.chroma_off = data,
                NVDEC_SET_BITSTREAM_SIZE => self.bitstream_size = data,
                NVDEC_SET_DPB_SLOT_INDEX => self.last_slot_idx = data,
                NVDEC_EXECUTE if data == NVDEC_EXEC_TRIGGER => {
                    let expected_magic = match self.app_id {
                        NVDEC_APP_ID_H264 => PIC_PARAM_MAGIC_H264,
                        NVDEC_APP_ID_VP9 => PIC_PARAM_MAGIC_VP9,
                        NVDEC_APP_ID_AV1 => PIC_PARAM_MAGIC_AV1,
                        _ => return Err(NvError::FirmwareBad("NVDEC unknown app_id")),
                    };
                    if magic != expected_magic {
                        return Err(NvError::FirmwareBad("NVDEC pic_params magic mismatch"));
                    }
                    if self.luma_off == 0 || self.chroma_off == 0 || self.bitstream_size == 0 {
                        return Err(NvError::FirmwareBad("NVDEC incomplete surface/bitstream offsets"));
                    }
                    self.last_pic_magic = magic;
                    self.frames_executed += 1;
                    executed = true;
                }
                _ => {}
            }
        }
        if !executed {
            return Err(NvError::FirmwareBad("NVDEC submission did not trigger EXECUTE"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvdec_blackwell_descriptor_and_mock_dpb_lease() {
        // 1. Verify Blackwell GB20x (0xCDB0) and GB10x (0xCBB0) preference order.
        assert_eq!(
            pick_nvdec_class(&[NV_C4B0_VIDEO_DECODER, NV_CBB0_VIDEO_DECODER, NV_CDB0_VIDEO_DECODER]),
            Some(NV_CDB0_VIDEO_DECODER)
        );
        assert_eq!(
            pick_nvdec_class(&[NV_C7B0_VIDEO_DECODER, NV_CBB0_VIDEO_DECODER]),
            Some(NV_CBB0_VIDEO_DECODER)
        );
        assert_eq!(nvdec_generation(NV_CDB0_VIDEO_DECODER), Some(NvdecGeneration::BlackwellGb20x));
        assert_eq!(nvdec_generation(NV_CBB0_VIDEO_DECODER), Some(NvdecGeneration::BlackwellGb10x));

        // 2. Verify H.264, VP9, and AV1 pic-param buffers + MockNvdec pushbuffer execution.
        let mut mock = MockNvdec::new();
        let dpb_base = GpuPtr(0x0001_0000_0000);
        let pic_va = GpuPtr(0x0001_2000_0000);
        let bs_va = GpuPtr(0x0001_2001_0000);

        // H.264 session with 2 DPB slots to test lease & fence gating!
        let mut h264_cfg = NvdecConfig::new(NvdecCodec::H264, 1920, 1080);
        h264_cfg.dpb_slots = 2;
        let mut sess = NvdecSession::new(
            &[NV_CBB0_VIDEO_DECODER, NV_CDB0_VIDEO_DECODER],
            h264_cfg,
            dpb_base,
            pic_va,
            bs_va,
        )
        .expect("create H.264 NVDEC session");
        assert_eq!(sess.class_id, NV_CDB0_VIDEO_DECODER);

        let h264_params = NvdecPicParams::H264 {
            width_mbs: 120,
            height_mbs: 68,
            frame_num: 0,
            poc: 0,
            slice_qp: 24,
            cabac: true,
            is_idr: true,
            dpb_slot_idx: 0,
            ref_slots_l0: [0; 16],
            ref_slots_l1: [0; 16],
        };
        let sub0 = sess
            .build_decode_submission(&h264_params, 4096, mock.completed_gpu_fence)
            .expect("slot 0");
        mock.execute_submission(&sub0).expect("exec h264 slot 0");
        assert_eq!(mock.bound_class, NV_CDB0_VIDEO_DECODER);
        assert_eq!(mock.last_pic_magic, PIC_PARAM_MAGIC_H264);

        let sub1 = sess
            .build_decode_submission(&h264_params, 2048, mock.completed_gpu_fence)
            .expect("slot 1");
        mock.execute_submission(&sub1).expect("exec h264 slot 1");

        // Both slots leased -> 3rd acquire MUST fail with VramOutOfMemory!
        assert_eq!(
            sess.build_decode_submission(&h264_params, 1024, mock.completed_gpu_fence)
                .err(),
            Some(NvError::VramOutOfMemory)
        );

        // Release slot 0 with GPU read fence = 42 -> STILL blocked while completed_gpu_fence < 42!
        assert!(sess.release_dpb_slot(sub0.output_slot.slot_token, 42));
        assert_eq!(
            sess.build_decode_submission(&h264_params, 1024, mock.completed_gpu_fence)
                .err(),
            Some(NvError::VramOutOfMemory)
        );

        // Advance GPU fence to 42 -> slot 0 is now safe to reuse!
        mock.advance_gpu_fence(42);
        let sub2 = sess
            .build_decode_submission(&h264_params, 1024, mock.completed_gpu_fence)
            .expect("slot 0 reused after fence 42");
        assert_eq!(sub2.output_slot.slot_idx, sub0.output_slot.slot_idx);
        mock.execute_submission(&sub2).expect("exec h264 reused slot");

        // 3. Verify VP9 on class 0xCBB0.
        let mut vp9_mock = MockNvdec::new();
        let mut vp9_sess = NvdecSession::new(
            &[NV_C9B0_VIDEO_DECODER, NV_CBB0_VIDEO_DECODER],
            NvdecConfig::new(NvdecCodec::Vp9, 3840, 2160),
            dpb_base,
            pic_va,
            bs_va,
        )
        .expect("VP9 session");
        assert_eq!(vp9_sess.class_id, NV_CBB0_VIDEO_DECODER);
        let vp9_sub = vp9_sess
            .build_decode_submission(
                &NvdecPicParams::Vp9 {
                    width: 3840,
                    height: 2160,
                    profile: 0,
                    is_keyframe: true,
                    base_q_idx: 32,
                    refresh_mask: 0xFF,
                    ref_slots: [0, 1, 2],
                },
                8192,
                0,
            )
            .expect("VP9 submit");
        vp9_mock.execute_submission(&vp9_sub).expect("VP9 mock exec");
        assert_eq!(vp9_mock.last_pic_magic, PIC_PARAM_MAGIC_VP9);

        // 4. Verify 10-bit AV1 on class 0xCDB0.
        let mut av1_mock = MockNvdec::new();
        let mut av1_cfg = NvdecConfig::new(NvdecCodec::Av1, 3840, 2160);
        av1_cfg.ten_bit = true;
        let mut av1_sess = NvdecSession::new(
            &[NV_CDB0_VIDEO_DECODER],
            av1_cfg,
            dpb_base,
            pic_va,
            bs_va,
        )
        .expect("AV1 session");
        let av1_sub = av1_sess
            .build_decode_submission(
                &NvdecPicParams::Av1 {
                    width: 3840,
                    height: 2160,
                    ten_bit: true,
                    is_keyframe: true,
                    tile_cols: 2,
                    tile_rows: 2,
                    refresh_mask: 0xFF,
                    ref_slots: [0; 7],
                },
                16_384,
                0,
            )
            .expect("AV1 submit");
        av1_mock.execute_submission(&av1_sub).expect("AV1 mock exec");
        assert_eq!(av1_mock.last_pic_magic, PIC_PARAM_MAGIC_AV1);
        assert!(av1_sub.output_slot.ten_bit);
    }
}
