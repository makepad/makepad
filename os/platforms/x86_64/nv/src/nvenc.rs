//! Clean-room NVIDIA hardware NVENC engine driver seam (`#![forbid(unsafe_code)]`).
//!
//! GB202 advertises CFB7. The simulated engine uses a different command ABI.
//! Its path covers GSP-RM object allocation on channel 0
//! (`H_NVENC`), pushbuffer command submission (`SUBCH_NVENC = 5`) referencing
//! GPU-resident NV12 surfaces directly in VRAM (zero CPU pixel readback on the GPU
//! path), DPB reference ping-pong in VRAM, and Annex-B H.264 bitstream ring readback
//! through coherent pinned DMA.
#![forbid(unsafe_code)]

use crate::pushbuf::{PushBuf, SUBCH_NVENC};
use crate::regs::{
    NVENC_CLASSES, NV_C4B7_VIDEO_ENCODER, NV_C7B7_VIDEO_ENCODER, NV_C9B7_VIDEO_ENCODER,
    NV_CBB7_VIDEO_ENCODER, NV_CFB7_VIDEO_ENCODER, NVENC_ENGINE_TYPES, FirmwareAbiKind,
};
use crate::{GpuPtr, NvDevice, NvError, NvTransport, PinnedInfo, H_CHANNEL, H_CLIENT, H_NVENC};

/// Minimum / maximum picture bounds enforced by the NVENC seam (up to 4K).
pub const NVENC_MIN_DIM: u32 = 16;
pub const NVENC_MAX_DIM: u32 = 4096;
/// Row pitch alignment in VRAM for hardware NV12 surfaces (bytes).
pub const NVENC_PITCH_ALIGN: u32 = 256;
/// Minimum coherent DMA bitstream ring size (bytes).
pub const NVENC_MIN_BITSTREAM_BYTES: usize = 256 << 10;

/// Application IDs for `NVENC_SET_APPLICATION_ID`.
pub const NVENC_APP_ID_H264: u32 = 1;

/// Simulated engine methods on subchannel `SUBCH_NVENC`. Never submit these to CFB7.
pub const NVENC_SET_APPLICATION_ID: u32 = 0x0200;
pub const NVENC_EXECUTE: u32 = 0x0300;
pub const NVENC_SET_CONTROL_PARAMS: u32 = 0x0400;
pub const NVENC_SET_PICTURE_INDEX: u32 = 0x0404;
pub const NVENC_SET_IN_PIC_SIZE: u32 = 0x0410;
pub const NVENC_SET_IN_PIC_PITCH: u32 = 0x0414;
pub const NVENC_SET_IN_LUMA_OFFSET_HI: u32 = 0x0420;
pub const NVENC_SET_IN_LUMA_OFFSET_LO: u32 = 0x0424;
pub const NVENC_SET_IN_CHROMA_OFFSET_HI: u32 = 0x0428;
pub const NVENC_SET_IN_CHROMA_OFFSET_LO: u32 = 0x042C;
pub const NVENC_SET_IN_REF_PIC0_HI: u32 = 0x0430;
pub const NVENC_SET_IN_REF_PIC0_LO: u32 = 0x0434;
pub const NVENC_SET_IN_REF_PIC1_HI: u32 = 0x0438;
pub const NVENC_SET_IN_REF_PIC1_LO: u32 = 0x043C;
pub const NVENC_SET_BITSTREAM_OFFSET_HI: u32 = 0x0440;
pub const NVENC_SET_BITSTREAM_OFFSET_LO: u32 = 0x0444;
pub const NVENC_SET_BITSTREAM_SIZE: u32 = 0x0448;
pub const NVENC_SET_STATUS_OFFSET_HI: u32 = 0x0450;
pub const NVENC_SET_STATUS_OFFSET_LO: u32 = 0x0454;

/// Bit fields of `NVENC_SET_CONTROL_PARAMS`.
pub const NVENC_CTRL_IDR: u32 = 1 << 0;
pub const NVENC_CTRL_PROFILE_MAIN: u32 = 1 << 1;
pub const NVENC_CTRL_QP_SHIFT: u32 = 8;
pub const NVENC_CTRL_LEVEL_SHIFT: u32 = 16;

/// `NVENC_EXECUTE` trigger word.
pub const NVENC_EXEC_TRIGGER: u32 = 1;

/// Completion status words written by the engine into the 16-byte status buffer.
pub const NVENC_STATUS_OK: u32 = 0;
pub const NVENC_STATUS_OVERFLOW: u32 = 1;
pub const NVENC_STATUS_BAD_CONFIG: u32 = 2;
pub const NVENC_STATUS_BYTES: usize = 16;

/// Hardware NVENC generation corresponding to each RM class ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvencGeneration {
    Turing,
    Ampere,
    Ada,
    Blackwell,
}

/// Maps an NVENC RM class ID to its hardware generation.
pub const fn nvenc_generation(class: u32) -> Option<NvencGeneration> {
    match class {
        NV_C4B7_VIDEO_ENCODER => Some(NvencGeneration::Turing),
        NV_C7B7_VIDEO_ENCODER => Some(NvencGeneration::Ampere),
        NV_C9B7_VIDEO_ENCODER => Some(NvencGeneration::Ada),
        NV_CBB7_VIDEO_ENCODER | NV_CFB7_VIDEO_ENCODER => Some(NvencGeneration::Blackwell),
        _ => None,
    }
}

/// Picks the newest recognized NVENC class from a GPU's reported RM class list.
pub fn pick_nvenc_class(listed: &[u32]) -> Option<u32> {
    NVENC_CLASSES.iter().copied().find(|c| listed.contains(c))
}

/// RM reports engine types. An encoder allocation takes the instance index
/// even if lower-numbered engines are absent from this device.
pub fn nvenc_instance(engine_type: u32) -> Option<u32> {
    NVENC_ENGINE_TYPES.iter().position(|&id| id == engine_type).map(|i| i as u32)
}

fn submission_supported(abi: FirmwareAbiKind, class: u32) -> bool {
    abi == FirmwareAbiKind::MockBlackwell &&
        matches!(class, NV_C4B7_VIDEO_ENCODER | NV_C7B7_VIDEO_ENCODER | NV_C9B7_VIDEO_ENCODER | NV_CBB7_VIDEO_ENCODER)
}

/// H.264 profile requested for an NVENC encode session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvencProfile {
    ConstrainedBaseline,
    Main,
}

/// Configuration of one hardware H.264 NVENC session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub profile: NvencProfile,
    pub gop_len: u32,
    pub kbps: u32,
    pub qp: u8,
}

impl NvencConfig {
    pub fn h264_default(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            fps: 60,
            profile: NvencProfile::ConstrainedBaseline,
            gop_len: 120,
            kbps: 12_000,
            qp: 22,
        }
    }

    pub fn validate(&self) -> Result<(), NvError> {
        self.level_idc().map(|_| ())
    }

    /// H.264 Table A-1, MaxFS and MaxMBPS for one Desk Link stream through level 5.2.
    pub fn level_idc(&self) -> Result<u8, NvError> {
        if self.width < NVENC_MIN_DIM
            || self.height < NVENC_MIN_DIM
            || self.width > NVENC_MAX_DIM
            || self.height > NVENC_MAX_DIM
            || self.width % 4 != 0
            || self.height % 2 != 0
        {
            return Err(NvError::InvalidArg("NVENC picture dimensions out of supported H.264 bounds"));
        }
        if self.fps == 0 {
            return Err(NvError::InvalidArg("NVENC frame rate must be positive"));
        }
        let mbs = self.width.div_ceil(16) * self.height.div_ceil(16);
        for (level, max_frame, max_rate) in [
            (31, 3_600, 108_000), (32, 5_120, 216_000), (40, 8_192, 245_760),
            (42, 8_704, 522_240), (50, 22_080, 589_824), (51, 36_864, 983_040),
            (52, 36_864, 2_073_600),
        ] {
            if mbs <= max_frame && self.fps <= max_rate / mbs {
                return Ok(level);
            }
        }
        Err(NvError::InvalidArg("NVENC picture size or rate exceeds H.264 level 5.2"))
    }
}

/// A GPU-resident NV12 surface in VRAM (256-byte row-aligned luma + interleaved chroma planes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12VramSurface {
    pub y_va: GpuPtr,
    pub uv_va: GpuPtr,
    pub width: u32,
    pub height: u32,
    pub y_pitch: u32,
    pub uv_pitch: u32,
}

impl Nv12VramSurface {
    /// Returns `(pitch, y_plane_bytes, total_nv12_bytes)` for a `width x height` NV12 surface.
    pub fn layout_bytes(width: u32, height: u32) -> (u32, u64, u64) {
        let pitch = width.next_multiple_of(NVENC_PITCH_ALIGN);
        let y_bytes = u64::from(pitch) * u64::from(height);
        let uv_bytes = u64::from(pitch) * u64::from(height / 2);
        (pitch, y_bytes, (y_bytes + uv_bytes).next_multiple_of(4096))
    }

    /// Constructs a contiguous NV12 descriptor rooted at `base` in VRAM.
    pub fn from_vram_base(base: GpuPtr, width: u32, height: u32) -> Self {
        let (pitch, y_bytes, _) = Self::layout_bytes(width, height);
        Self {
            y_va: base,
            uv_va: GpuPtr(base.0 + y_bytes),
            width,
            height,
            y_pitch: pitch,
            uv_pitch: pitch,
        }
    }
}

/// Converts a packed `0x00RRGGBB` RGBX image into a 256-byte-pitched NV12 buffer
/// using BT.709 limited-range coefficients (matching `desklink::h264_ipcm`).
pub fn rgbx_to_nv12(
    rgbx: &[u32],
    width: u32,
    height: u32,
    pitch: u32,
    out_nv12: &mut [u8],
) -> Result<(), NvError> {
    let w = width as usize;
    let h = height as usize;
    let p = pitch as usize;
    if w == 0 || h == 0 || w % 4 != 0 || h % 2 != 0 || p < w {
        return Err(NvError::InvalidArg("invalid NV12 conversion geometry"));
    }
    let y_bytes = p * h;
    let total = y_bytes + p * (h / 2);
    if rgbx.len() < w * h || out_nv12.len() < total {
        return Err(NvError::InvalidArg("RGBX or NV12 buffer too small"));
    }
    for by in (0..h).step_by(2) {
        let uv_row = y_bytes + (by / 2) * p;
        for bx in (0..w).step_by(2) {
            let (mut u_sum, mut v_sum) = (0i32, 0i32);
            for dy in 0..2 {
                let src_row = (by + dy) * w;
                let dst_y = (by + dy) * p;
                for dx in 0..2 {
                    let px = rgbx[src_row + bx + dx];
                    let r = ((px >> 16) & 255) as i32;
                    let g = ((px >> 8) & 255) as i32;
                    let b = (px & 255) as i32;
                    let y = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
                    out_nv12[dst_y + bx + dx] = y;
                    u_sum += -26 * r - 87 * g + 112 * b;
                    v_sum += 112 * r - 102 * g - 10 * b;
                }
            }
            out_nv12[uv_row + bx] = (((u_sum + 512) >> 10) + 128).clamp(16, 240) as u8;
            out_nv12[uv_row + bx + 1] = (((v_sum + 512) >> 10) + 128).clamp(16, 240) as u8;
        }
    }
    Ok(())
}

/// Parameters for one NVENC hardware picture encode submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencEncodeDesc {
    pub is_idr: bool,
    pub profile: NvencProfile,
    pub level_idc: u8,
    pub qp: u8,
    pub pic_index: u32,
    pub input: Nv12VramSurface,
    /// Previous reconstructed reference in VRAM (input reference for P-frames).
    pub ref_in_va: GpuPtr,
    /// Target reconstructed reference in VRAM (written by the encoder).
    pub ref_out_va: GpuPtr,
    /// Coherent DMA Annex-B bitstream output buffer GPU VA + size.
    pub bitstream_va: GpuPtr,
    pub bitstream_size: u32,
    /// Coherent DMA 16-byte status buffer GPU VA.
    pub status_va: GpuPtr,
}

/// Result of one completed NVENC picture encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencFrameResult {
    pub is_idr: bool,
    pub pic_index: u32,
    pub bytes_written: usize,
    pub status: u32,
}

/// Pushbuffer method builder for subchannel `SUBCH_NVENC`.
pub struct PushNvenc<'a> {
    pb: &'a mut PushBuf,
}

impl<'a> PushNvenc<'a> {
    pub fn new(pb: &'a mut PushBuf) -> Self {
        Self { pb }
    }

    /// Binds `class` on `SUBCH_NVENC` and selects H.264 application mode.
    pub fn bind_h264(&mut self, class: u32) -> &mut Self {
        self.pb.set_object(SUBCH_NVENC, class);
        self.pb.inc(SUBCH_NVENC, NVENC_SET_APPLICATION_ID, &[NVENC_APP_ID_H264]);
        self
    }

    /// Emits all per-picture NVENC methods and `NVENC_EXECUTE`.
    pub fn encode_picture(&mut self, d: &NvencEncodeDesc) -> &mut Self {
        let mut ctrl = u32::from(d.qp) << NVENC_CTRL_QP_SHIFT
            | u32::from(d.level_idc) << NVENC_CTRL_LEVEL_SHIFT;
        if d.is_idr {
            ctrl |= NVENC_CTRL_IDR;
        }
        if d.profile == NvencProfile::Main {
            ctrl |= NVENC_CTRL_PROFILE_MAIN;
        }
        let hi_lo = |va: u64| [(va >> 32) as u32, va as u32];
        self.pb.inc(SUBCH_NVENC, NVENC_SET_CONTROL_PARAMS, &[ctrl, d.pic_index]);
        self.pb.inc(
            SUBCH_NVENC,
            NVENC_SET_IN_PIC_SIZE,
            &[
                (d.input.width & 0xFFFF) | ((d.input.height & 0xFFFF) << 16),
                (d.input.y_pitch & 0xFFFF) | ((d.input.uv_pitch & 0xFFFF) << 16),
            ],
        );
        let [ly_hi, ly_lo] = hi_lo(d.input.y_va.0);
        let [uv_hi, uv_lo] = hi_lo(d.input.uv_va.0);
        self.pb.inc(SUBCH_NVENC, NVENC_SET_IN_LUMA_OFFSET_HI, &[ly_hi, ly_lo, uv_hi, uv_lo]);
        let [r0_hi, r0_lo] = hi_lo(d.ref_in_va.0);
        let [r1_hi, r1_lo] = hi_lo(d.ref_out_va.0);
        self.pb.inc(SUBCH_NVENC, NVENC_SET_IN_REF_PIC0_HI, &[r0_hi, r0_lo, r1_hi, r1_lo]);
        let [bs_hi, bs_lo] = hi_lo(d.bitstream_va.0);
        self.pb.inc(SUBCH_NVENC, NVENC_SET_BITSTREAM_OFFSET_HI, &[bs_hi, bs_lo, d.bitstream_size]);
        let [st_hi, st_lo] = hi_lo(d.status_va.0);
        self.pb.inc(SUBCH_NVENC, NVENC_SET_STATUS_OFFSET_HI, &[st_hi, st_lo]);
        self.pb.inc(SUBCH_NVENC, NVENC_EXECUTE, &[NVENC_EXEC_TRIGGER]);
        self
    }
}

/// Channel 0's bound NVENC engine object state (allocated lazily on first `ensure_nvenc`).
pub(crate) struct ChanNvenc {
    pub class: u32,
    pub bound: bool,
}

/// Live hardware NVENC session owning its VRAM surfaces, DPB ping-pong references,
/// and coherent DMA Annex-B bitstream + status buffers.
pub struct NvencSession {
    pub config: NvencConfig,
    pub input_vram: GpuPtr,
    pub input_pitch: u32,
    pub input_y_bytes: u64,
    pub ref_vram: [GpuPtr; 2],
    pub ref_size: u64,
    pub bitstream: PinnedInfo,
    pub status: PinnedInfo,
    pub frame_index: u32,
    pub has_ref: bool,
    pub scratch_nv12: Vec<u8>,
}

impl NvencSession {
    /// Returns the session's built-in VRAM NV12 input surface descriptor.
    pub fn input_surface(&self) -> Nv12VramSurface {
        Nv12VramSurface {
            y_va: self.input_vram,
            uv_va: GpuPtr(self.input_vram.0 + self.input_y_bytes),
            width: self.config.width,
            height: self.config.height,
            y_pitch: self.input_pitch,
            uv_pitch: self.input_pitch,
        }
    }
}

pub use crate::gb202_runtime::NvencTicket;

impl<'a, T: NvTransport> NvDevice<'a, T> {
    /// Returns the GPU's best NVENC class ID, or `Err` if none is advertised.
    pub fn nvenc_class(&self) -> Result<u32, NvError> {
        self.info
            .nvenc_class
            .ok_or(NvError::InvalidArg("the GPU lists no NVENC class this driver knows"))
    }

    /// Discovery alone does not establish a usable command or picture layout.
    pub fn can_submit_nvenc(&self) -> bool {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.can_submit_nvenc(),
            crate::DeviceBackend::Mock(_) => self.info.nvenc_class.is_some_and(|class| submission_supported(self.abi.kind, class)),
        }
    }

    /// True if channel 0 has a bound NVENC engine object.
    pub fn has_nvenc(&self) -> bool {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.can_submit_nvenc(),
            crate::DeviceBackend::Mock(m) => m.nvenc.as_ref().is_some_and(|n| n.bound),
        }
    }

    /// Returns the class ID of channel 0's bound NVENC engine, if any.
    pub fn nvenc_bound_class(&self) -> Option<u32> {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.can_submit_nvenc().then_some(NV_CFB7_VIDEO_ENCODER),
            crate::DeviceBackend::Mock(m) => m.nvenc.as_ref().filter(|n| n.bound).map(|n| n.class),
        }
    }

    /// Translate a domain's render fence into its copy-engine dependency.
    /// GR work is already ordered on the conversion channel.
    pub fn nvenc_wait_ce_seq(&self, id: crate::DomainChannelId, fence: u64) -> Option<u64> {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.nvenc_wait_ce_seq(id, fence),
            crate::DeviceBackend::Mock(_) => None,
        }
    }

    /// Queue the scanout conversion, tiling and H.264 encode. A full ring
    /// or two outstanding pictures return None without submitting any work, and so does a
    /// switch of the output. A picture of another size or at another refresh rate than the
    /// last one's starts a stream of its own with an IDR.
    /// Use zero for an already retired scanout copy.
    pub fn nvenc_submit_bgra_vram(
        &mut self, bgra_va: GpuPtr, bgra_pitch: u32, width: u32, height: u32,
        force_idr: bool, bitrate_kbps: u32, wait_ce_seq: u64,
    ) -> Result<Option<NvencTicket<'a, T>>, NvError> {
        if !self.output_settled() {
            return Ok(None);
        }
        let fps = self.output_fps();
        match &mut self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.nvenc_submit_bgra_vram(bgra_va, bgra_pitch, [width, height, fps], force_idr, bitrate_kbps, wait_ce_seq),
            crate::DeviceBackend::Mock(_) => Err(NvError::InvalidArg("NVENC scanout is GB202-only")),
        }
    }

    /// A picture given to `nvenc_submit_bgra_vram` may still be read.
    pub(crate) fn nvenc_reading(&self) -> bool {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.nvenc_reading(),
            crate::DeviceBackend::Mock(_) => false,
        }
    }

    /// Discard a failed picture and its dependent references without reusing live DMA.
    pub fn nvenc_abort(&mut self, ticket: NvencTicket<'a, T>) {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend { rt.nvenc_abort(ticket); }
    }

    /// Release any video performance request when the stream goes idle.
    pub fn nvenc_idle(&mut self) {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend { rt.nvenc_idle(); }
    }

    /// Retire in submission order after the ticket reports a complete packet.
    pub fn nvenc_finish(&mut self, ticket: NvencTicket<'a, T>) -> Result<bool, NvError> {
        match &mut self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.nvenc_finish(ticket),
            crate::DeviceBackend::Mock(_) => Err(NvError::InvalidArg("NVENC scanout is GB202-only")),
        }
    }

    /// Allocates `H_NVENC` under channel 0 via GSP-RM and binds it on `SUBCH_NVENC`.
    /// Idempotent; `NvDevice::shutdown` frees `H_NVENC` child-first with zero leaks.
    pub fn ensure_nvenc(&mut self) -> Result<u32, NvError> {
        let class = self.nvenc_class()?;
        if !self.can_submit_nvenc() {
            return Err(NvError::FirmwareAbiMismatch {
                detected: format!("NVENC {class:#06x} on {:?}", self.abi.kind),
                detail: "unverified encoder command and picture layout",
            });
        }
        if matches!(self.backend, crate::DeviceBackend::Gb202(_)) {
            return Ok(class);
        }
        if self.mock()?.nvenc.is_none() {
            let m = self.mock_mut()?;
            m.rpc.rm_alloc(H_CLIENT, H_CHANNEL, H_NVENC, class, &[])?;
            m.objects.push((H_CHANNEL, H_NVENC));
            m.nvenc = Some(ChanNvenc { class, bound: false });
        }
        if self.mock()?.nvenc.as_ref().is_some_and(|n| n.bound) {
            return Ok(class);
        }
        let mut pb = PushBuf::new();
        PushNvenc::new(&mut pb).bind_h264(class);
        let fence = self.submit(pb)?;
        self.wait_fence(fence, self.cfg.rpc_timeout_ms)?;
        if let Some(n) = self.mock_mut()?.nvenc.as_mut() {
            n.bound = true;
        }
        Ok(class)
    }

    /// Allocates a hardware NVENC session (VRAM NV12 staging surface + 2 VRAM DPB
    /// references + coherent DMA bitstream ring and status buffer).
    pub fn create_nvenc_session(&mut self, config: NvencConfig) -> Result<NvencSession, NvError> {
        config.validate()?;
        self.ensure_nvenc()?;
        let (pitch, y_bytes, nv12_bytes) = Nv12VramSurface::layout_bytes(config.width, config.height);
        let bs_bytes = ((nv12_bytes as usize).saturating_mul(2))
            .max(NVENC_MIN_BITSTREAM_BYTES)
            .next_multiple_of(4096);

        let input_vram = self.alloc_vram(nv12_bytes, 4096)?;
        let ref0 = match self.alloc_vram(nv12_bytes, 4096) {
            Ok(p) => p,
            Err(e) => {
                let _ = self.free_vram(input_vram);
                return Err(e);
            }
        };
        let ref1 = match self.alloc_vram(nv12_bytes, 4096) {
            Ok(p) => p,
            Err(e) => {
                let _ = self.free_vram(ref0);
                let _ = self.free_vram(input_vram);
                return Err(e);
            }
        };
        let bitstream = match self.alloc_pinned(bs_bytes, 0) {
            Ok(p) => p,
            Err(e) => {
                let _ = self.free_vram(ref1);
                let _ = self.free_vram(ref0);
                let _ = self.free_vram(input_vram);
                return Err(e);
            }
        };
        let status = match self.alloc_pinned(4096, 0) {
            Ok(p) => p,
            Err(e) => {
                let _ = self.free_pinned(bitstream.id);
                let _ = self.free_vram(ref1);
                let _ = self.free_vram(ref0);
                let _ = self.free_vram(input_vram);
                return Err(e);
            }
        };

        Ok(NvencSession {
            config,
            input_vram,
            input_pitch: pitch,
            input_y_bytes: y_bytes,
            ref_vram: [ref0, ref1],
            ref_size: nv12_bytes,
            bitstream,
            status,
            frame_index: 0,
            has_ref: false,
            scratch_nv12: vec![0u8; nv12_bytes as usize],
        })
    }

    /// Encodes a GPU-resident VRAM NV12 surface directly through NVENC (zero CPU pixel
    /// readback on the GPU path) and copies the resulting Annex-B H.264 access unit out
    /// of the coherent DMA bitstream ring into `out`.
    pub fn nvenc_encode_vram_nv12(
        &mut self,
        sess: &mut NvencSession,
        surface: Nv12VramSurface,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<NvencFrameResult, NvError> {
        if !self.has_nvenc() {
            return Err(NvError::InvalidArg("NVENC object is not bound on channel 0"));
        }
        if surface.width != sess.config.width || surface.height != sess.config.height {
            return Err(NvError::InvalidArg("NV12 surface dimensions do not match NVENC session"));
        }
        let gop_idr = sess.config.gop_len > 0 && sess.frame_index % sess.config.gop_len == 0;
        let is_idr = force_idr || !sess.has_ref || gop_idr;
        let slot = (sess.frame_index & 1) as usize;
        let ref_in_va = sess.ref_vram[slot ^ 1];
        let ref_out_va = sess.ref_vram[slot];

        // Clear status header prior to submission.
        self.pinned_write(sess.status.id, 0, &[0u8; NVENC_STATUS_BYTES])?;

        let desc = NvencEncodeDesc {
            is_idr,
            profile: sess.config.profile,
            level_idc: sess.config.level_idc()?,
            qp: sess.config.qp,
            pic_index: sess.frame_index,
            input: surface,
            ref_in_va,
            ref_out_va,
            bitstream_va: sess.bitstream.gpu_va,
            bitstream_size: sess.bitstream.len as u32,
            status_va: sess.status.gpu_va,
        };
        let mut pb = PushBuf::new();
        PushNvenc::new(&mut pb).encode_picture(&desc);
        let fence = self.submit(pb)?;
        self.wait_fence(fence, self.cfg.rpc_timeout_ms)?;

        let mut st_raw = [0u8; NVENC_STATUS_BYTES];
        self.pinned_read(sess.status.id, 0, &mut st_raw)?;
        let status = u32::from_le_bytes(st_raw[0..4].try_into().unwrap());
        let bytes_written = u32::from_le_bytes(st_raw[4..8].try_into().unwrap()) as usize;
        let pic_index = u32::from_le_bytes(st_raw[8..12].try_into().unwrap());
        if status != NVENC_STATUS_OK {
            return Err(NvError::FirmwareBad(if status == NVENC_STATUS_OVERFLOW {
                "NVENC bitstream ring overflow"
            } else {
                "NVENC reported encode error"
            }));
        }
        if bytes_written == 0 || bytes_written > sess.bitstream.len {
            return Err(NvError::FirmwareBad("NVENC reported invalid bitstream length"));
        }

        out.resize(bytes_written, 0);
        self.pinned_read(sess.bitstream.id, 0, out)?;

        sess.frame_index = sess.frame_index.wrapping_add(1);
        sess.has_ref = true;
        Ok(NvencFrameResult { is_idr, pic_index, bytes_written, status })
    }

    /// Converts an RGBX frame (`0x00RRGGBB`) to pitched NV12, uploads it into the
    /// session's VRAM surface via the Copy Engine, and invokes `nvenc_encode_vram_nv12`.
    pub fn nvenc_encode_rgbx(
        &mut self,
        sess: &mut NvencSession,
        rgbx: &[u32],
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<NvencFrameResult, NvError> {
        rgbx_to_nv12(
            rgbx,
            sess.config.width,
            sess.config.height,
            sess.input_pitch,
            &mut sess.scratch_nv12,
        )?;
        self.dma_h2d(sess.input_vram, &sess.scratch_nv12)?;
        let surf = sess.input_surface();
        self.nvenc_encode_vram_nv12(sess, surf, force_idr, out)
    }

    /// Drains channel 0 and frees all VRAM and pinned DMA resources owned by `sess`.
    pub fn destroy_nvenc_session(&mut self, sess: NvencSession) -> Result<(), NvError> {
        let mut first: Option<NvError> = None;
        let mut keep = |r: Result<(), NvError>| {
            if let Err(e) = r {
                first.get_or_insert(e);
            }
        };
        keep(self.drain());
        keep(self.free_pinned(sess.status.id));
        keep(self.free_pinned(sess.bitstream.id));
        keep(self.free_vram(sess.ref_vram[1]));
        keep(self.free_vram(sess.ref_vram[0]));
        keep(self.free_vram(sess.input_vram));
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

// =================================================================================================
// Mock-Blackwell NVENC Engine (safe Rust, translates through real 4-level GMMU page tables)
// =================================================================================================

#[cfg(any(test, feature = "mock-hw"))]
pub(crate) trait MockNvencMem {
    fn read(&mut self, va: u64, dst: &mut [u8]) -> Result<(), u64>;
    fn write(&mut self, va: u64, src: &[u8]) -> Result<(), u64>;
}

#[cfg(any(test, feature = "mock-hw"))]
#[derive(Default)]
struct H264Bits {
    bytes: Vec<u8>,
    used: u8,
}

#[cfg(any(test, feature = "mock-hw"))]
impl H264Bits {
    fn bit(&mut self, one: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if one {
            if let Some(last) = self.bytes.last_mut() {
                *last |= 0x80 >> self.used;
            }
        }
        self.used = (self.used + 1) & 7;
    }

    fn uint(&mut self, width: u32, value: u32) {
        for shift in (0..width).rev() {
            self.bit(value & (1 << shift) != 0);
        }
    }

    fn ue(&mut self, value: u32) {
        let width = 32 - (value + 1).leading_zeros();
        self.uint(width - 1, 0);
        self.uint(width, value + 1);
    }

    fn end_nal(mut self, header: u8, out: &mut Vec<u8>) {
        self.bit(true);
        out.extend_from_slice(&[0, 0, 0, 1, header]);
        let mut zeros = 0u8;
        for b in self.bytes {
            if zeros == 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
    }
}

#[cfg(any(test, feature = "mock-hw"))]
pub(crate) struct MockNvenc {
    app_id: u32,
    control: u32,
    pic_index: u32,
    width: u32,
    height: u32,
    y_pitch: u32,
    uv_pitch: u32,
    luma_va: u64,
    chroma_va: u64,
    ref0_va: u64,
    ref1_va: u64,
    bitstream_va: u64,
    bitstream_size: u32,
    status_va: u64,
    has_ref: bool,
    idr_pic_id: u32,
    frame_num: u32,
    pub frames_encoded: u32,
}

#[cfg(any(test, feature = "mock-hw"))]
impl MockNvenc {
    pub fn new(_class: u32) -> Self {
        Self {
            app_id: 0,
            control: 0,
            pic_index: 0,
            width: 0,
            height: 0,
            y_pitch: 0,
            uv_pitch: 0,
            luma_va: 0,
            chroma_va: 0,
            ref0_va: 0,
            ref1_va: 0,
            bitstream_va: 0,
            bitstream_size: 0,
            status_va: 0,
            has_ref: false,
            idr_pic_id: 0,
            frame_num: 0,
            frames_encoded: 0,
        }
    }

    /// Processes one NVENC method write; returns `Ok(true)` when `NVENC_EXECUTE` encoded a frame.
    pub fn method(
        &mut self,
        method: u32,
        data: u32,
        mem: &mut dyn MockNvencMem,
    ) -> Result<bool, crate::mock_3d::Fault3d> {
        match method {
            NVENC_SET_APPLICATION_ID => self.app_id = data,
            NVENC_SET_CONTROL_PARAMS => self.control = data,
            NVENC_SET_PICTURE_INDEX => self.pic_index = data,
            NVENC_SET_IN_PIC_SIZE => {
                self.width = data & 0xFFFF;
                self.height = (data >> 16) & 0xFFFF;
            }
            NVENC_SET_IN_PIC_PITCH => {
                self.y_pitch = data & 0xFFFF;
                self.uv_pitch = (data >> 16) & 0xFFFF;
            }
            NVENC_SET_IN_LUMA_OFFSET_HI => {
                self.luma_va = (self.luma_va & 0xFFFF_FFFF) | (u64::from(data) << 32);
            }
            NVENC_SET_IN_LUMA_OFFSET_LO => {
                self.luma_va = (self.luma_va & !0xFFFF_FFFF) | u64::from(data);
            }
            NVENC_SET_IN_CHROMA_OFFSET_HI => {
                self.chroma_va = (self.chroma_va & 0xFFFF_FFFF) | (u64::from(data) << 32);
            }
            NVENC_SET_IN_CHROMA_OFFSET_LO => {
                self.chroma_va = (self.chroma_va & !0xFFFF_FFFF) | u64::from(data);
            }
            NVENC_SET_IN_REF_PIC0_HI => {
                self.ref0_va = (self.ref0_va & 0xFFFF_FFFF) | (u64::from(data) << 32);
            }
            NVENC_SET_IN_REF_PIC0_LO => {
                self.ref0_va = (self.ref0_va & !0xFFFF_FFFF) | u64::from(data);
            }
            NVENC_SET_IN_REF_PIC1_HI => {
                self.ref1_va = (self.ref1_va & 0xFFFF_FFFF) | (u64::from(data) << 32);
            }
            NVENC_SET_IN_REF_PIC1_LO => {
                self.ref1_va = (self.ref1_va & !0xFFFF_FFFF) | u64::from(data);
            }
            NVENC_SET_BITSTREAM_OFFSET_HI => {
                self.bitstream_va = (self.bitstream_va & 0xFFFF_FFFF) | (u64::from(data) << 32);
            }
            NVENC_SET_BITSTREAM_OFFSET_LO => {
                self.bitstream_va = (self.bitstream_va & !0xFFFF_FFFF) | u64::from(data);
            }
            NVENC_SET_BITSTREAM_SIZE => self.bitstream_size = data,
            NVENC_SET_STATUS_OFFSET_HI => {
                self.status_va = (self.status_va & 0xFFFF_FFFF) | (u64::from(data) << 32);
            }
            NVENC_SET_STATUS_OFFSET_LO => {
                self.status_va = (self.status_va & !0xFFFF_FFFF) | u64::from(data);
            }
            NVENC_EXECUTE if data == NVENC_EXEC_TRIGGER => {
                self.execute(mem)?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    fn execute(&mut self, mem: &mut dyn MockNvencMem) -> Result<(), crate::mock_3d::Fault3d> {
        use crate::mock_3d::Fault3d;
        let write_status = |mem: &mut dyn MockNvencMem, status_va: u64, st: u32, len: u32, idx: u32, flags: u32| -> Result<(), Fault3d> {
            let mut buf = [0u8; NVENC_STATUS_BYTES];
            buf[0..4].copy_from_slice(&st.to_le_bytes());
            buf[4..8].copy_from_slice(&len.to_le_bytes());
            buf[8..12].copy_from_slice(&idx.to_le_bytes());
            buf[12..16].copy_from_slice(&flags.to_le_bytes());
            mem.write(status_va, &buf).map_err(Fault3d::Mmu)
        };

        if self.app_id != NVENC_APP_ID_H264
            || self.width < NVENC_MIN_DIM
            || self.height < NVENC_MIN_DIM
            || self.width % 4 != 0
            || self.height % 2 != 0
            || self.y_pitch < self.width
            || self.uv_pitch < self.width
            || self.luma_va == 0
            || self.chroma_va == 0
            || self.bitstream_va == 0
            || self.status_va == 0
        {
            if self.status_va != 0 {
                write_status(mem, self.status_va, NVENC_STATUS_BAD_CONFIG, 0, self.pic_index, 0)?;
            }
            return Ok(());
        }

        let w = self.width as usize;
        let h = self.height as usize;
        let yp = self.y_pitch as usize;
        let uvp = self.uv_pitch as usize;
        let y_bytes = yp * h;
        let uv_bytes = uvp * (h / 2);

        // Read NV12 input planes directly from GPU VRAM through the channel's 4-level GMMU.
        let mut cur_y = vec![0u8; y_bytes];
        let mut cur_uv = vec![0u8; uv_bytes];
        mem.read(self.luma_va, &mut cur_y).map_err(Fault3d::Mmu)?;
        mem.read(self.chroma_va, &mut cur_uv).map_err(Fault3d::Mmu)?;

        let is_idr = (self.control & NVENC_CTRL_IDR) != 0 || !self.has_ref;
        let mut ref_y = Vec::new();
        let mut ref_uv = Vec::new();
        if !is_idr && self.ref0_va != 0 {
            ref_y.resize(y_bytes, 0);
            ref_uv.resize(uv_bytes, 0);
            mem.read(self.ref0_va, &mut ref_y).map_err(Fault3d::Mmu)?;
            mem.read(self.ref0_va + y_bytes as u64, &mut ref_uv).map_err(Fault3d::Mmu)?;
        }

        let mut au = Vec::new();
        let mb_w = w.div_ceil(16);
        let mb_h = h.div_ceil(16);
        if is_idr {
            self.emit_sps_pps(mb_w, mb_h, &mut au);
            self.frame_num = 0;
        } else {
            self.frame_num = (self.frame_num + 1) & 15;
        }

        let mut slice = H264Bits::default();
        slice.ue(0); // first_mb_in_slice
        slice.ue(if is_idr { 7 } else { 5 }); // I or P slice
        slice.ue(0); // pic_parameter_set_id
        if is_idr {
            slice.uint(4, 0);
            slice.ue(self.idr_pic_id);
            self.idr_pic_id ^= 1;
            slice.uint(2, 0);
        } else {
            slice.uint(4, self.frame_num);
            slice.uint(3, 0);
        }
        slice.ue(0); // slice_qp_delta
        slice.ue(1); // disable_deblocking_filter_idc

        let mut skip = 0u32;
        for row in 0..mb_h {
            for col in 0..mb_w {
                let (x, y) = (col * 16, row * 16);
                let unchanged = !is_idr && !ref_y.is_empty() && {
                    let mw = (w - x).min(16);
                    let y_same = (y..(y + 16).min(h)).all(|ry| {
                        let at = ry * yp + x;
                        cur_y[at..at + mw] == ref_y[at..at + mw]
                    });
                    let uv_same = y_same
                        && ((y / 2)..((y + 16).min(h) / 2)).all(|ry| {
                            let at = ry * uvp + x;
                            cur_uv[at..at + mw] == ref_uv[at..at + mw]
                        });
                    uv_same
                };
                if unchanged {
                    skip += 1;
                    continue;
                }
                if !is_idr {
                    slice.ue(skip);
                    skip = 0;
                }
                slice.ue(if is_idr { 25 } else { 30 }); // I_PCM
                let mut block = [0u8; 384];
                for dy in 0..16 {
                    let sy = (y + dy).min(h - 1);
                    for dx in 0..16 {
                        let sx = (x + dx).min(w - 1);
                        block[dy * 16 + dx] = cur_y[sy * yp + sx];
                    }
                }
                for dy in 0..8 {
                    let sy = ((y / 2) + dy).min(h / 2 - 1);
                    for dx in 0..8 {
                        let sx = ((x / 2) + dx).min(w / 2 - 1);
                        block[256 + dy * 8 + dx] = cur_uv[sy * uvp + sx * 2];
                        block[320 + dy * 8 + dx] = cur_uv[sy * uvp + sx * 2 + 1];
                    }
                }
                slice.used = 0;
                slice.bytes.extend_from_slice(&block);
            }
        }
        if skip != 0 {
            slice.ue(skip);
        }
        slice.end_nal(if is_idr { 0x65 } else { 0x41 }, &mut au);

        // Update reconstructed DPB reference picture in VRAM.
        if self.ref1_va != 0 {
            mem.write(self.ref1_va, &cur_y).map_err(Fault3d::Mmu)?;
            mem.write(self.ref1_va + y_bytes as u64, &cur_uv).map_err(Fault3d::Mmu)?;
        }

        if au.len() > self.bitstream_size as usize {
            write_status(mem, self.status_va, NVENC_STATUS_OVERFLOW, au.len() as u32, self.pic_index, 0)?;
            return Ok(());
        }

        mem.write(self.bitstream_va, &au).map_err(Fault3d::Mmu)?;
        write_status(
            mem,
            self.status_va,
            NVENC_STATUS_OK,
            au.len() as u32,
            self.pic_index,
            u32::from(is_idr),
        )?;
        self.has_ref = true;
        self.frames_encoded += 1;
        Ok(())
    }

    fn emit_sps_pps(&self, mb_w: usize, mb_h: usize, out: &mut Vec<u8>) {
        let mut s = H264Bits::default();
        let profile_idc = if (self.control & NVENC_CTRL_PROFILE_MAIN) != 0 { 77 } else { 66 };
        let constraint = if profile_idc == 66 { 0xC0 } else { 0x00 };
        let level = ((self.control >> NVENC_CTRL_LEVEL_SHIFT) & 0xFF).max(31);
        s.uint(8, profile_idc);
        s.uint(8, constraint);
        s.uint(8, level);
        s.ue(0);
        s.ue(0);
        s.ue(2);
        s.ue(1);
        s.bit(false);
        s.ue(mb_w as u32 - 1);
        s.ue(mb_h as u32 - 1);
        s.bit(true);
        s.bit(true);
        let crop = self.width % 16 != 0 || self.height % 16 != 0;
        s.bit(crop);
        if crop {
            s.ue(0);
            s.ue((mb_w as u32 * 16 - self.width) / 2);
            s.ue(0);
            s.ue((mb_h as u32 * 16 - self.height) / 2);
        }
        s.bit(true);
        s.bit(false);
        s.bit(false);
        s.bit(true);
        s.uint(3, 5);
        s.bit(false);
        s.bit(true);
        s.uint(24, 0x010101);
        s.uint(5, 0);
        s.bit(true);
        s.bit(true);
        for f in [0, 0, 0, 0, 0, 1] {
            s.ue(f);
        }
        s.end_nal(0x67, out);

        let mut p = H264Bits::default();
        p.ue(0);
        p.ue(0);
        p.uint(2, 0);
        for _ in 0..3 {
            p.ue(0);
        }
        p.uint(3, 0);
        for _ in 0..3 {
            p.ue(0);
        }
        p.uint(3, 4);
        p.end_nal(0x68, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hw::MockConfig;
    use crate::pushbuf::{decode_methods, NV_SET_OBJECT};
    use crate::transport::SimNvTransport;
    use crate::NvConfig;

    fn split_nal_headers(au: &[u8]) -> Vec<u8> {
        au.windows(5)
            .filter(|w| w[0..4] == [0, 0, 0, 1])
            .map(|w| w[4])
            .collect()
    }

    #[test]
    fn gb202_engine_discovery_does_not_authorize_mock_commands() {
        assert_eq!(nvenc_instance(0x1b), Some(0));
        assert_eq!(nvenc_instance(0x1d), Some(2));
        assert_eq!(nvenc_instance(0x1e), None);
        assert_eq!(nvenc_instance(0x3f), Some(3));
        assert_eq!(nvenc_instance(0x11), None);
        let class = pick_nvenc_class(&[0xCBB7, 0xCFB7]).unwrap();
        assert_eq!(class, 0xCFB7);
        assert_eq!(nvenc_generation(class), Some(NvencGeneration::Blackwell));
        let release = FirmwareAbiKind::SignedRelease { major: 570, minor: 144, patch: 0 };
        assert!(!submission_supported(release, class));
        assert!(!submission_supported(release, NV_CBB7_VIDEO_ENCODER));
        assert!(!submission_supported(FirmwareAbiKind::MockBlackwell, class));
    }

    #[test]
    fn nvenc_h264_level_covers_both_picture_and_macroblock_rate() {
        let mut cfg = NvencConfig::h264_default(3440, 1440);
        assert_eq!(cfg.level_idc(), Ok(52));
        for (fps, level) in [(30, 50), (31, 51), (50, 51), (51, 52), (107, 52)] {
            cfg.fps = fps;
            assert_eq!(cfg.level_idc(), Ok(level));
        }
        for fps in [0, 108, u32::MAX] {
            cfg.fps = fps;
            assert!(cfg.validate().is_err());
        }
        assert_eq!(NvencConfig::h264_default(1280, 720).level_idc(), Ok(32));
        assert_eq!(NvencConfig::h264_default(1920, 1080).level_idc(), Ok(42));
        assert_eq!(NvencConfig::h264_default(3840, 2160).level_idc(), Ok(52));
        assert!(NvencConfig::h264_default(4096, 4096).validate().is_err());
    }

    #[test]
    fn nvenc_class_discovery_across_generations() {
        assert_eq!(nvenc_generation(NV_C4B7_VIDEO_ENCODER), Some(NvencGeneration::Turing));
        assert_eq!(nvenc_generation(NV_C7B7_VIDEO_ENCODER), Some(NvencGeneration::Ampere));
        assert_eq!(nvenc_generation(NV_C9B7_VIDEO_ENCODER), Some(NvencGeneration::Ada));
        assert_eq!(nvenc_generation(NV_CBB7_VIDEO_ENCODER), Some(NvencGeneration::Blackwell));
        assert_eq!(nvenc_generation(0x1234), None);

        assert_eq!(pick_nvenc_class(&[0xC4B7]), Some(NV_C4B7_VIDEO_ENCODER));
        assert_eq!(pick_nvenc_class(&[0xC4B7, 0xC7B7]), Some(NV_C7B7_VIDEO_ENCODER));
        assert_eq!(pick_nvenc_class(&[0xC4B7, 0xC9B7, 0xC7B7]), Some(NV_C9B7_VIDEO_ENCODER));
        assert_eq!(pick_nvenc_class(&[0xC4B7, 0xCBB7, 0xC9B7]), Some(NV_CBB7_VIDEO_ENCODER));
        assert_eq!(pick_nvenc_class(&[0xCDC0, 0xC9B5]), None);
    }

    #[test]
    fn nvenc_pushbuf_method_encoding_exact() {
        let mut pb = PushBuf::new();
        let desc = NvencEncodeDesc {
            is_idr: true,
            profile: NvencProfile::ConstrainedBaseline,
            level_idc: 31,
            qp: 24,
            pic_index: 7,
            input: Nv12VramSurface {
                y_va: GpuPtr(0x80_0001_0000),
                uv_va: GpuPtr(0x80_0002_0000),
                width: 640,
                height: 480,
                y_pitch: 768,
                uv_pitch: 768,
            },
            ref_in_va: GpuPtr(0x80_0003_0000),
            ref_out_va: GpuPtr(0x80_0004_0000),
            bitstream_va: GpuPtr(0x1_0010_0000),
            bitstream_size: 262_144,
            status_va: GpuPtr(0x1_0020_0000),
        };
        PushNvenc::new(&mut pb)
            .bind_h264(NV_CBB7_VIDEO_ENCODER)
            .encode_picture(&desc);
        let decoded = decode_methods(&pb.words).unwrap();
        assert_eq!(decoded[0], (SUBCH_NVENC, NV_SET_OBJECT, NV_CBB7_VIDEO_ENCODER));
        assert_eq!(decoded[1], (SUBCH_NVENC, NVENC_SET_APPLICATION_ID, NVENC_APP_ID_H264));
        assert!(decoded.contains(&(SUBCH_NVENC, NVENC_SET_PICTURE_INDEX, 7)));
        assert!(decoded.contains(&(SUBCH_NVENC, NVENC_SET_IN_PIC_SIZE, 640 | (480 << 16))));
        assert!(decoded.contains(&(SUBCH_NVENC, NVENC_SET_IN_LUMA_OFFSET_HI, 0x80)));
        assert!(decoded.contains(&(SUBCH_NVENC, NVENC_SET_IN_LUMA_OFFSET_LO, 0x0001_0000)));
        assert!(decoded.contains(&(SUBCH_NVENC, NVENC_SET_BITSTREAM_SIZE, 262_144)));
        assert_eq!(*decoded.last().unwrap(), (SUBCH_NVENC, NVENC_EXECUTE, NVENC_EXEC_TRIGGER));
    }

    #[test]
    fn nvenc_rgbx_to_nv12_bt709_exact() {
        let (w, h) = (32, 16);
        let (pitch, y_bytes, total) = Nv12VramSurface::layout_bytes(w, h);
        assert_eq!(pitch, 256);
        let mut nv12 = vec![0u8; total as usize];
        // Pure white -> Y=235, U=127 (BT.709 integer coefficients matching h264_ipcm), V=128.
        let white = vec![0x00FF_FFFFu32; (w * h) as usize];
        rgbx_to_nv12(&white, w, h, pitch, &mut nv12).unwrap();
        assert_eq!(nv12[0], 235);
        assert_eq!(nv12[y_bytes as usize], 127);
        assert_eq!(nv12[y_bytes as usize + 1], 128);
        // Pure black -> Y=16, U=128, V=128.
        let black = vec![0x0000_0000u32; (w * h) as usize];
        rgbx_to_nv12(&black, w, h, pitch, &mut nv12).unwrap();
        assert_eq!(nv12[0], 16);
        assert_eq!(nv12[y_bytes as usize], 128);
        assert_eq!(nv12[y_bytes as usize + 1], 128);
    }

    #[test]
    fn mock_blackwell_nvenc_vram_idr_pframe_and_zero_leak() {
        let tx = SimNvTransport::new(MockConfig::default());
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        assert_eq!(dev.info().nvenc_class, Some(NV_CBB7_VIDEO_ENCODER));
        assert!(!dev.has_nvenc());

        let class = dev.ensure_nvenc().unwrap();
        assert_eq!(class, NV_CBB7_VIDEO_ENCODER);
        assert!(dev.has_nvenc());
        assert_eq!(dev.nvenc_bound_class(), Some(NV_CBB7_VIDEO_ENCODER));
        assert_eq!(tx.with_hw(|hw, _| hw.nvenc_object_count()), 1);

        let cfg = NvencConfig::h264_default(64, 32);
        let mut sess = dev.create_nvenc_session(cfg).unwrap();
        let mut au0 = Vec::new();
        let mut au1 = Vec::new();
        let mut au2 = Vec::new();

        // Frame 0: VRAM-resident NV12 IDR encode (zero CPU pixel readback).
        let mut frame = vec![0x0022_CC88u32; 64 * 32];
        let r0 = dev.nvenc_encode_rgbx(&mut sess, &frame, false, &mut au0).unwrap();
        assert!(r0.is_idr && r0.pic_index == 0 && r0.status == NVENC_STATUS_OK);
        assert_eq!(split_nal_headers(&au0), vec![0x67, 0x68, 0x65]);
        assert_eq!(r0.bytes_written, au0.len());

        // Frame 1: Identical desktop -> P-frame with all P_SKIP macroblocks (tiny bitstream!).
        let r1 = dev.nvenc_encode_rgbx(&mut sess, &frame, false, &mut au1).unwrap();
        assert!(!r1.is_idr && r1.pic_index == 1 && r1.status == NVENC_STATUS_OK);
        assert_eq!(split_nal_headers(&au1), vec![0x41]);
        assert!(au1.len() < 32, "static P-frame should P_SKIP all macroblocks, got {} bytes", au1.len());

        // Frame 2: Change top-left 16x16 macroblock -> P-frame encoding only changed MB.
        for y in 0..16 {
            for x in 0..16 {
                frame[y * 64 + x] = 0x00E0_5522;
            }
        }
        let r2 = dev.nvenc_encode_rgbx(&mut sess, &frame, false, &mut au2).unwrap();
        assert!(!r2.is_idr && r2.pic_index == 2 && r2.status == NVENC_STATUS_OK);
        assert_eq!(split_nal_headers(&au2), vec![0x41]);
        assert!(au2.len() > au1.len() && au2.len() < au0.len());
        assert_eq!(tx.with_hw(|hw, _| hw.stats.nvenc_frames), 3);

        // Clean teardown: zero VRAM leaks, zero DMA leaks, zero RM object leaks.
        dev.destroy_nvenc_session(sess).unwrap();
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.with_hw(|hw, _| hw.nvenc_object_count()), 0);
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0);
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn mock_blackwell_nvenc_unmapped_surface_triggers_mmu_fault() {
        let tx = SimNvTransport::new(MockConfig::default());
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let cfg = NvencConfig::h264_default(32, 32);
        let mut sess = dev.create_nvenc_session(cfg).unwrap();
        let bad_surface = Nv12VramSurface {
            y_va: GpuPtr(0x0000_00F0_DEAD_0000),
            uv_va: GpuPtr(0x0000_00F0_DEAD_4000),
            width: 32,
            height: 32,
            y_pitch: 256,
            uv_pitch: 256,
        };
        let mut out = Vec::new();
        let err = dev.nvenc_encode_vram_nv12(&mut sess, bad_surface, true, &mut out).unwrap_err();
        assert!(matches!(err, NvError::Mmu(_)), "expected MMU fault on unmapped surface, got {err:?}");
        assert_eq!(tx.with_hw(|hw, _| hw.stats.mmu_faults), 1);
        let _ = dev.destroy_nvenc_session(sess);
        let _ = dev.shutdown();
    }
}
