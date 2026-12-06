//! Clean-room Intel Gen12 / Xe-HPG / Xe-LPG / Xe2 3D Pipeline State, `RENDER_SURFACE_STATE`,
//! `SAMPLER_STATE`, Binding Tables, `XY_FAST_COLOR_BLT`, `XY_FAST_COPY_BLT`, `3DSTATE_*`,
//! `3DPRIMITIVE`, and `COMPUTE_WALKER` emitters.
//!
//! References:
//! - `os/makepad_os/docs/hw/intel/command-stream-and-guc.md`
//! - `os/makepad_os/docs/hw/intel/eu-xve-isa.md`

use alloc::vec::Vec;

use crate::cs::CmdBuf;
use crate::pci::IntelGpuGen;

/// Required byte alignment for Intel uniform/surface state buffers (satisfies 64B HW + 256B HAL).
pub const UBO_ALIGN: usize = 256;

/// Intel 3D / BLT / GPGPU command opcodes emitted into [`CmdBuf`].
pub mod cmd {
    /// `PIPELINE_SELECT` (`0x6904_0300` = 3D, `0x6904_0301` = GPGPU/Compute).
    pub const PIPELINE_SELECT_3D: u32 = (3 << 29) | (1 << 27) | (1 << 24) | (0x04 << 16) | (3 << 8);
    pub const PIPELINE_SELECT_GPGPU: u32 = PIPELINE_SELECT_3D | 1;

    /// `STATE_BASE_ADDRESS` (22 dwords on Gen12+: len = 20).
    pub const STATE_BASE_ADDRESS: u32 = (3 << 29) | (0 << 27) | (1 << 24) | (0x01 << 16) | 20;
    /// `3DSTATE_BINDING_TABLE_POOL_ALLOC` (4 dwords: len = 2).
    pub const STATE_BINDING_TABLE_POOL_ALLOC: u32 =
        (3 << 29) | (3 << 27) | (1 << 24) | (0x19 << 16) | 2;

    /// `3DSTATE_*` opcode prefixes (OR'd with `(dwords - 2)`).
    pub const STATE_VERTEX_BUFFERS_OP: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x08 << 16);
    pub const STATE_VERTEX_ELEMENTS_OP: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x09 << 16);
    pub const STATE_INDEX_BUFFER: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x0A << 16) | 3;
    pub const STATE_SCISSOR_STATE_POINTERS: u32 =
        (3 << 29) | (3 << 27) | (0 << 24) | (0x0F << 16) | 0;
    pub const STATE_VS: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x10 << 16) | 7;
    pub const STATE_GS: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x11 << 16) | 8;
    pub const STATE_WM: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x14 << 16) | 0;
    pub const STATE_HS: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x1B << 16) | 7;
    pub const STATE_DS: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x1D << 16) | 9;
    pub const STATE_SBE: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x1F << 16) | 4;
    pub const STATE_PS: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x20 << 16) | 10;
    pub const STATE_VIEWPORT_STATE_POINTERS_SF_CLIP: u32 =
        (3 << 29) | (3 << 27) | (0 << 24) | (0x21 << 16) | 0;
    pub const STATE_BINDING_TABLE_POINTERS_VS: u32 =
        (3 << 29) | (3 << 27) | (0 << 24) | (0x26 << 16) | 0;
    pub const STATE_BINDING_TABLE_POINTERS_PS: u32 =
        (3 << 29) | (3 << 27) | (0 << 24) | (0x2A << 16) | 0;
    pub const STATE_SAMPLER_STATE_POINTERS_PS: u32 =
        (3 << 29) | (3 << 27) | (0 << 24) | (0x2F << 16) | 0;
    pub const STATE_PS_BLEND: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x4D << 16) | 0;
    pub const STATE_WM_DEPTH_STENCIL: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x4E << 16) | 2;
    pub const STATE_PS_EXTRA: u32 = (3 << 29) | (3 << 27) | (0 << 24) | (0x4F << 16) | 0;

    /// `3DPRIMITIVE` (7 dwords: len = 5).
    pub const PRIMITIVE_3D: u32 = (3 << 29) | (3 << 27) | (3 << 24) | (0x00 << 16) | 5;

    /// `XY_FAST_COLOR_BLT` (16 dwords on Gen12+/Xe2: client 2, op 0x44, len = 14).
    pub const XY_FAST_COLOR_BLT: u32 = (2 << 29) | (0x44 << 22) | 14;
    /// `XY_FAST_COPY_BLT` (10 dwords: client 2, op 0x42, len = 8).
    pub const XY_FAST_COPY_BLT: u32 = (2 << 29) | (0x42 << 22) | 8;

    /// `COMPUTE_WALKER` (20 dwords structured payload carrying inline Interface Descriptor Data).
    /// HARDWARE VERIFY: Gen12.5+/Xe2 silicon uses 39/40 dwords for full post-sync + inline data;
    /// MakepadOS encodes the canonical inline IDD header and marks padding length for silicon bring-up.
    pub const COMPUTE_WALKER: u32 = (3 << 29) | (2 << 27) | (2 << 24) | (0x02 << 16) | 18;
}

/// Linear color render-target pixel layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorTargetFormat {
    Bgra8888Linear,
    Rgba8888Linear,
    Xrgb8888Linear,
}

impl ColorTargetFormat {
    /// Pack normalized RGBA floats (`0.0..=1.0`) into one 32-bit pixel word.
    pub fn pack_clear_word(self, rgba: [f32; 4]) -> u32 {
        let q = |v: f32| -> u8 {
            let c = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
            (c * 255.0 + 0.5) as u8
        };
        let (r, g, b, a) = (q(rgba[0]), q(rgba[1]), q(rgba[2]), q(rgba[3]));
        match self {
            Self::Rgba8888Linear => u32::from_le_bytes([r, g, b, a]),
            Self::Bgra8888Linear => u32::from_le_bytes([b, g, r, a]),
            Self::Xrgb8888Linear => u32::from_le_bytes([b, g, r, 0xFF]),
        }
    }

    /// Intel `ISL_FORMAT_*` / `SURFACEFORMAT_*` numeric code for `RENDER_SURFACE_STATE`.
    pub const fn surface_format(self) -> u32 {
        match self {
            Self::Bgra8888Linear => 0x0C0, // B8G8R8A8_UNORM
            Self::Rgba8888Linear => 0x0C7, // R8G8B8A8_UNORM
            Self::Xrgb8888Linear => 0x0C1, // B8G8R8X8_UNORM
        }
    }
}

/// Supported sampled 2D texture formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexFormat {
    Rgba8Unorm,
    Bgra8Unorm,
    R8Unorm,
    Rg8Unorm,
    Rgba32F,
    R32F,
    R32Uint,
}

impl TexFormat {
    pub const fn bpp(self) -> u32 {
        match self {
            Self::R8Unorm => 1,
            Self::Rg8Unorm => 2,
            Self::Rgba8Unorm | Self::Bgra8Unorm | Self::R32F | Self::R32Uint => 4,
            Self::Rgba32F => 16,
        }
    }

    /// Intel `SURFACEFORMAT_*` code for `RENDER_SURFACE_STATE`.
    pub const fn surface_format(self) -> u32 {
        match self {
            Self::Rgba8Unorm => 0x0C7, // R8G8B8A8_UNORM
            Self::Bgra8Unorm => 0x0C0, // B8G8R8A8_UNORM
            Self::R8Unorm => 0x140,    // R8_UNORM
            Self::Rg8Unorm => 0x10B,   // R8G8_UNORM
            Self::Rgba32F => 0x000,    // R32G32B32A32_FLOAT
            Self::R32F => 0x0D8,       // R32_FLOAT
            Self::R32Uint => 0x0D7,    // R32_UINT
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Nearest = 0,
    Linear = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapMode {
    Repeat = 0,
    ClampToEdge = 1,
    ClampToBorder = 2,
    MirroredRepeat = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Opaque,
    PremultipliedAlpha,
    StraightAlpha,
    Additive,
}

impl BlendMode {
    /// Encode `3DSTATE_PS_BLEND` DW1 (`ALPHA_TO_COVERAGE=0`, `COLOR_BUFFER_BLEND_ENABLE`,
    /// src/dst blend factors).
    pub const fn ps_blend_dw1(self) -> u32 {
        // Intel blend factors: ONE=0x01, SRC_ALPHA=0x04, INV_SRC_ALPHA=0x05
        const ENABLE: u32 = 1 << 30;
        const HAS_WRITEABLE_RT: u32 = 1 << 31;
        const fn pack(src: u32, dst: u32) -> u32 {
            HAS_WRITEABLE_RT | ENABLE | ((src & 0x1F) << 24) | ((dst & 0x1F) << 19)
        }
        match self {
            Self::Opaque => HAS_WRITEABLE_RT,
            Self::PremultipliedAlpha => pack(0x01, 0x05),
            Self::StraightAlpha => pack(0x04, 0x05),
            Self::Additive => pack(0x01, 0x01),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexType {
    Uint16,
    Uint32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawMode {
    /// Intel `3DPRIM_POINTLIST = 0x01`
    Points = 0x01,
    /// Intel `3DPRIM_LINELIST = 0x02`
    Lines = 0x02,
    /// Intel `3DPRIM_TRILIST = 0x04`
    Triangles = 0x04,
    /// Intel `3DPRIM_TRISTRIP = 0x05`
    TriangleStrip = 0x05,
}

/// 64-byte (16-DWORD) Intel Gen12 / Xe-HPG / Xe2 `RENDER_SURFACE_STATE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderSurfaceState {
    pub words: [u32; 16],
}

impl RenderSurfaceState {
    pub const BYTE_SIZE: usize = 64;

    /// Build a 2D linear `RENDER_SURFACE_STATE` (used for render targets and sampled 2D textures).
    pub fn linear_2d(
        base_va: u64,
        width: u32,
        height: u32,
        pitch_bytes: u32,
        surface_format: u32,
    ) -> Self {
        let mut w = [0u32; 16];
        // DW0: SurfaceType = SURFTYPE_2D (1 << 29), SurfaceFormat [26:18], TiledMode = LINEAR (0)
        w[0] = (1u32 << 29) | ((surface_format & 0x1FF) << 18);
        // DW1: MOCS index (WB/L3 = 2 << 24)
        w[1] = 2u32 << 24;
        // DW2: Width-1 [13:0], Height-1 [29:16]
        w[2] = (width.saturating_sub(1) & 0x3FFF) | ((height.saturating_sub(1) & 0x3FFF) << 16);
        // DW3: SurfacePitch-1 [17:0]
        w[3] = pitch_bytes.saturating_sub(1) & 0x3_FFFF;
        // DW7: Shader channel select RGBA (4=R, 5=G, 6=B, 7=A)
        w[7] = (4 << 9) | (5 << 6) | (6 << 3) | 7;
        // DW8..DW9: 64-bit Surface Base Address
        w[8] = base_va as u32;
        w[9] = (base_va >> 32) as u32;
        Self { words: w }
    }

    /// Build a typed/raw 1D `SURFTYPE_BUFFER` `RENDER_SURFACE_STATE` (uniform / storage buffers).
    pub fn buffer(base_va: u64, size_bytes: u32) -> Self {
        let mut w = [0u32; 16];
        let count_m1 = size_bytes.saturating_sub(1);
        // DW0: SurfaceType = SURFTYPE_BUFFER (4 << 29), Format = RAW (0x1FF << 18)
        w[0] = (4u32 << 29) | (0x1FF << 18);
        w[1] = 2u32 << 24;
        // Buffer element count encoded across DW2 [22:16] & [13:0]
        w[2] = (count_m1 & 0x7F) | (((count_m1 >> 7) & 0x3FFF) << 16);
        w[3] = ((count_m1 >> 21) & 0x3F) << 21;
        w[7] = (4 << 9) | (5 << 6) | (6 << 3) | 7;
        w[8] = base_va as u32;
        w[9] = (base_va >> 32) as u32;
        Self { words: w }
    }
}

/// 16-byte (4-DWORD) Intel Gen12 / Xe-HPG / Xe2 `SAMPLER_STATE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SamplerState {
    pub words: [u32; 4],
}

impl SamplerState {
    pub const BYTE_SIZE: usize = 16;

    pub fn new(filter: FilterMode, wrap_u: WrapMode, wrap_v: WrapMode) -> Self {
        let f = match filter {
            FilterMode::Nearest => 0u32, // MAPFILTER_NEAREST
            FilterMode::Linear => 1u32,  // MAPFILTER_LINEAR
        };
        let wrap = |m: WrapMode| -> u32 {
            match m {
                WrapMode::Repeat => 0,         // TEXCOORDMODE_WRAP
                WrapMode::MirroredRepeat => 1, // TEXCOORDMODE_MIRROR
                WrapMode::ClampToEdge => 2,    // TEXCOORDMODE_CLAMP
                WrapMode::ClampToBorder => 4,  // TEXCOORDMODE_CLAMP_BORDER
            }
        };
        // DW0: MinMode [16:14], MagMode [19:17]
        let dw0 = (f << 14) | (f << 17);
        let dw1 = 0;
        let dw2 = 0;
        // DW3: TCX [8:6], TCY [5:3], TCZ [2:0]
        let dw3 = (wrap(wrap_u) << 6) | (wrap(wrap_v) << 3) | wrap(wrap_v);
        Self { words: [dw0, dw1, dw2, dw3] }
    }
}

/// Binding table mapping integer binding-table indices (`BTI 0..`) to byte offsets inside the
/// Surface State heap (`STATE_BASE_ADDRESS::SurfaceStateBaseAddress`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindingTable {
    pub surface_offsets: Vec<u32>,
}

impl BindingTable {
    pub fn new() -> Self {
        Self { surface_offsets: Vec::new() }
    }

    pub fn push_offset(&mut self, offset_bytes: u32) -> u32 {
        let bti = self.surface_offsets.len() as u32;
        self.surface_offsets.push(offset_bytes & !0x3F);
        bti
    }
}

/// Vertex / instance buffer binding descriptor for `3DSTATE_VERTEX_BUFFERS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBufferDesc {
    pub gpu_va: u64,
    pub size_bytes: u32,
    pub stride_bytes: u16,
    pub instanced: bool,
}

/// Linear 2D color render target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderTarget {
    pub gpu_va: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: ColorTargetFormat,
}

/// Viewport transform & hardware scissor rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub min_z: f32,
    pub max_z: f32,
    pub scissor_min_x: u16,
    pub scissor_min_y: u16,
    pub scissor_max_x: u16,
    pub scissor_max_y: u16,
}

impl Viewport {
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
            min_z: 0.0,
            max_z: 1.0,
            scissor_min_x: 0,
            scissor_min_y: 0,
            scissor_max_x: width.min(u32::from(u16::MAX)) as u16,
            scissor_max_y: height.min(u32::from(u16::MAX)) as u16,
        }
    }
}

/// Uploaded EU/XVE shader stage program metadata for `3DSTATE_VS` / `3DSTATE_PS` / `COMPUTE_WALKER`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IntelStageCode {
    /// 64-byte-aligned GPU PPGTT VA of executable EU/XVE machine code (`PteFlags::SHADER_RX`).
    pub code_va: u64,
    /// SIMD width compiled into this stage (`8`, `16`, or `32`).
    pub simd_width: u8,
    /// Peak GRFs allocated (`1..=128` on Gen12/Xe-HPG/Xe-LPG, `1..=256` on Xe2).
    pub grf_count: u16,
    /// Dispatch GRF start register (typically `2` or `4`).
    pub dispatch_grf_start: u8,
    /// Workgroup SLM size in bytes (0 for VS/PS).
    pub slm_bytes: u32,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
}

/// Complete single 3D draw submission record for `IntelDevice::submit_frame`.
#[derive(Clone, Copy, Debug)]
pub struct IntelDrawCall<'a> {
    pub vertex_shader: IntelStageCode,
    pub fragment_shader: IntelStageCode,
    pub draw_mode: DrawMode,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub draw_start: u32,
    pub index_buf: Option<(u64, IndexType, u32)>,
    pub vertex_bufs: &'a [VertexBufferDesc],
    pub uniform_buf: Option<RenderSurfaceState>,
    pub textures: &'a [RenderSurfaceState],
    pub samplers: &'a [SamplerState],
    pub varying_count: u8,
    pub varying_flat_mask: u32,
    pub blend: BlendMode,
    pub depth_test: bool,
    pub viewport: Viewport,
}

/// Complete single compute dispatch record for `IntelDevice::submit_compute`.
#[derive(Clone, Copy, Debug)]
pub struct IntelComputeDispatch<'a> {
    pub shader: IntelStageCode,
    pub grid: [u32; 3],
    pub workgroup: [u32; 3],
    pub surfaces: &'a [RenderSurfaceState],
    pub param_va: u64,
}

/// Emit `PIPELINE_SELECT` (`0` = 3D, `1` = GPGPU/Compute).
pub fn emit_pipeline_select(cb: &mut CmdBuf, gpgpu: bool) {
    cb.push(if gpgpu { cmd::PIPELINE_SELECT_GPGPU } else { cmd::PIPELINE_SELECT_3D });
}

/// Emit `STATE_BASE_ADDRESS` pinning Surface, Dynamic, Instruction, and Bindless base addresses.
pub fn emit_state_base_address(
    cb: &mut CmdBuf,
    surface_base: u64,
    dynamic_base: u64,
    instruction_base: u64,
) {
    cb.push(cmd::STATE_BASE_ADDRESS);
    cb.push_u64(1); // General State Base Address (modify=1, base=0)
    cb.push(0); // Stateless Data Port Access MOCS
    cb.push_u64((surface_base & !0xFFF) | 1);
    cb.push_u64((dynamic_base & !0xFFF) | 1);
    cb.push_u64(1); // Indirect Object Base Address (0, modify=1)
    cb.push_u64((instruction_base & !0xFFF) | 1);
    cb.push(0xFFFF_F001); // General State Buffer Size
    cb.push(0xFFFF_F001); // Dynamic State Buffer Size
    cb.push(0xFFFF_F001); // Indirect Object Buffer Size
    cb.push(0xFFFF_F001); // Instruction Buffer Size
    cb.push_u64((surface_base & !0xFFF) | 1); // Bindless Surface State Base
    cb.push(0x000F_FFFF); // Bindless Surface State Size
    cb.push_u64((dynamic_base & !0xFFF) | 1); // Bindless Sampler State Base
    cb.push(0x000F_FFFF); // Bindless Sampler State Size
    cb.push(0); // Reserved DW21
}

/// Emit `XY_FAST_COLOR_BLT` hardware fast clear of `rt` with `clear_rgba`.
pub fn emit_clear_pass(
    cb: &mut CmdBuf,
    _gen: IntelGpuGen,
    rt: RenderTarget,
    clear_rgba: [f32; 4],
) {
    let packed = rt.format.pack_clear_word(clear_rgba);
    cb.push(cmd::XY_FAST_COLOR_BLT);
    // DW1: ColorDepth = 32bpp (2 << 24), DstPitch-1 [15:0]
    cb.push((2u32 << 24) | (rt.stride_bytes.saturating_sub(1) & 0xFFFF));
    // DW2: DstX1=0, DstY1=0
    cb.push(0);
    // DW3: DstX2=width, DstY2=height
    cb.push((rt.width & 0xFFFF) | ((rt.height & 0xFFFF) << 16));
    // DW4..DW5: 64-bit Destination Base Address
    cb.push_u64(rt.gpu_va);
    // DW6: Destination tiling = LINEAR (0)
    cb.push(0);
    // DW7..DW10: 128-bit Clear Color (word 0 holds packed 32bpp pixel)
    cb.push(packed);
    cb.push(packed);
    cb.push(packed);
    cb.push(packed);
    // DW11..DW15: Auxiliary / reserved
    for _ in 0..5 {
        cb.push(0);
    }
}

/// Emit `XY_FAST_COPY_BLT` linear 2D GPU-to-GPU copy (`dst_va <- src_va`).
pub fn emit_blit_copy(
    cb: &mut CmdBuf,
    dst_va: u64,
    dst_pitch: u32,
    src_va: u64,
    src_pitch: u32,
    width_px: u32,
    height_px: u32,
) {
    cb.push(cmd::XY_FAST_COPY_BLT);
    cb.push((2u32 << 24) | (dst_pitch & 0xFFFF)); // 32bpp linear
    cb.push(0); // dst x1, y1
    cb.push((width_px & 0xFFFF) | ((height_px & 0xFFFF) << 16));
    cb.push_u64(dst_va);
    cb.push(0); // src x1, y1
    cb.push(src_pitch & 0xFFFF);
    cb.push_u64(src_va);
}

/// Emit full 3D pipeline state (`3DSTATE_*`) + `3DPRIMITIVE` for one [`IntelDrawCall`].
///
/// `bt_offset`, `sampler_offset`, `vp_offset`, and `scissor_offset` are byte offsets into the
/// Surface / Dynamic state heap bound via `STATE_BASE_ADDRESS`.
pub fn emit_draw(
    cb: &mut CmdBuf,
    _gen: IntelGpuGen,
    draw: &IntelDrawCall<'_>,
    bt_offset: u32,
    sampler_offset: u32,
    vp_offset: u32,
    scissor_offset: u32,
) {
    emit_pipeline_select(cb, false);

    // 1. Viewport & Scissor state pointers.
    cb.push(cmd::STATE_VIEWPORT_STATE_POINTERS_SF_CLIP);
    cb.push(vp_offset & !0x3F);
    cb.push(cmd::STATE_SCISSOR_STATE_POINTERS);
    cb.push(scissor_offset & !0x1F);

    // 2. Disable unused tessellation & geometry stages (`3DSTATE_HS`, `3DSTATE_DS`, `3DSTATE_GS`).
    cb.push(cmd::STATE_HS);
    for _ in 0..8 {
        cb.push(0);
    }
    cb.push(cmd::STATE_DS);
    for _ in 0..10 {
        cb.push(0);
    }
    cb.push(cmd::STATE_GS);
    for _ in 0..9 {
        cb.push(0);
    }

    // 3. Vertex Buffers (`3DSTATE_VERTEX_BUFFERS`) & Vertex Elements (`3DSTATE_VERTEX_ELEMENTS`).
    if !draw.vertex_bufs.is_empty() {
        let n = draw.vertex_bufs.len();
        cb.push(cmd::STATE_VERTEX_BUFFERS_OP | ((4 * n - 1) as u32));
        for (i, vb) in draw.vertex_bufs.iter().enumerate() {
            // DW0: VertexBufferIndex [31:26], AddressModifyEnable [14], BufferPitch [11:0]
            let dw0 = ((i as u32) << 26)
                | (1 << 14)
                | (u32::from(vb.instanced) << 20)
                | (u32::from(vb.stride_bytes) & 0x0FFF);
            cb.push(dw0);
            cb.push_u64(vb.gpu_va);
            cb.push(vb.size_bytes);
        }
        cb.push(cmd::STATE_VERTEX_ELEMENTS_OP | ((2 * n - 1) as u32));
        for i in 0..n {
            // DW0: VertexBufferIndex [31:26], Valid [25], SourceElementFormat = R32G32B32A32_FLOAT
            cb.push(((i as u32) << 26) | (1 << 25));
            // DW1: Component 0..3 Control = STORE_SRC (1)
            cb.push((1 << 28) | (1 << 24) | (1 << 20) | (1 << 16));
        }
    }

    // 4. Optional Index Buffer (`3DSTATE_INDEX_BUFFER`).
    if let Some((idx_va, idx_ty, idx_count)) = draw.index_buf {
        let (fmt, elem_bytes) = match idx_ty {
            IndexType::Uint16 => (1u32, 2u32), // INDEX_WORD
            IndexType::Uint32 => (2u32, 4u32), // INDEX_DWORD
        };
        cb.push(cmd::STATE_INDEX_BUFFER);
        cb.push((fmt << 8) | (2 << 0)); // MOCS=2
        cb.push_u64(idx_va);
        cb.push(idx_count.saturating_mul(elem_bytes));
    }

    // 5. Vertex Shader (`3DSTATE_VS`) & Binding Table pointer.
    let vs = draw.vertex_shader;
    cb.push(cmd::STATE_VS);
    cb.push(vs.code_va as u32);
    cb.push((vs.code_va >> 32) as u32);
    cb.push(u32::from(vs.grf_count) | (u32::from(vs.simd_width) << 16));
    cb.push(0); // scratch
    cb.push(u32::from(vs.dispatch_grf_start) << 20);
    cb.push(0);
    cb.push(1 << 0); // FunctionEnable = 1
    cb.push(0);
    cb.push(cmd::STATE_BINDING_TABLE_POINTERS_VS);
    cb.push(bt_offset & !0x1F);

    // 6. Setup/Back-End (`3DSTATE_SBE`) varying count & flat-shading mask.
    cb.push(cmd::STATE_SBE);
    cb.push(u32::from(draw.varying_count.min(32)) << 22);
    cb.push(draw.varying_flat_mask);
    cb.push(0);
    cb.push(0);
    cb.push(0);

    // 7. Rasterizer, Depth, Blend, Pixel Shader (`3DSTATE_WM`, `3DSTATE_WM_DEPTH_STENCIL`,
    // `3DSTATE_PS_BLEND`, `3DSTATE_PS`, `3DSTATE_PS_EXTRA`, Binding Table & Sampler pointers).
    cb.push(cmd::STATE_WM);
    cb.push(1 << 19); // BarycentricInterpolationMode = PerspectivePixel
    cb.push(cmd::STATE_WM_DEPTH_STENCIL);
    cb.push(if draw.depth_test { (1 << 1) | (1 << 2) | (3 << 27) } else { 0 });
    cb.push(0);
    cb.push(0);
    cb.push(cmd::STATE_PS_BLEND);
    cb.push(draw.blend.ps_blend_dw1());

    let ps = draw.fragment_shader;
    let simd_bits = match ps.simd_width {
        32 => 1 << 2,
        16 => 1 << 1,
        _ => 1 << 0,
    };
    cb.push(cmd::STATE_PS);
    cb.push(ps.code_va as u32);
    cb.push((ps.code_va >> 32) as u32);
    cb.push(u32::from(ps.grf_count) | (u32::from(ps.simd_width) << 16));
    cb.push(0);
    cb.push(0);
    cb.push(0);
    cb.push(simd_bits | (u32::from(ps.dispatch_grf_start) << 16));
    cb.push(0);
    cb.push(0);
    cb.push(0);
    cb.push(0);

    cb.push(cmd::STATE_PS_EXTRA);
    cb.push(
        (1 << 31) // PixelShaderValid
        | (u32::from(ps.uses_discard) << 28) // PixelShaderKillsPixel
        | (u32::from(ps.reads_fragcoord) << 27), // PixelShaderUsesSourceDepth/W
    );

    cb.push(cmd::STATE_BINDING_TABLE_POINTERS_PS);
    cb.push(bt_offset & !0x1F);
    cb.push(cmd::STATE_SAMPLER_STATE_POINTERS_PS);
    cb.push(sampler_offset & !0x1F);

    // 8. `3DPRIMITIVE` draw execution.
    let indexed = draw.index_buf.is_some();
    let vert_or_idx_count = draw.index_buf.map_or(draw.vertex_count, |(_, _, c)| c);
    cb.push(cmd::PRIMITIVE_3D);
    // DW1: VertexAccessType (bit 8: 0=Sequential, 1=Random/Indexed), Topology [5:0]
    cb.push((u32::from(indexed) << 8) | (draw.draw_mode as u32 & 0x3F));
    cb.push(vert_or_idx_count);
    cb.push(draw.draw_start);
    cb.push(draw.instance_count.max(1));
    cb.push(0); // StartInstanceLocation
    cb.push(0); // BaseVertexLocation
}

/// Emit `PIPELINE_SELECT(GPGPU)` + `COMPUTE_WALKER` carrying inline Interface Descriptor Data.
pub fn emit_compute_dispatch(
    cb: &mut CmdBuf,
    _gen: IntelGpuGen,
    dispatch: &IntelComputeDispatch<'_>,
    bt_offset: u32,
) {
    emit_pipeline_select(cb, true);

    let s = dispatch.shader;
    let simd_code = match s.simd_width {
        32 => 2u32,
        16 => 1u32,
        _ => 0u32,
    };
    cb.push(cmd::COMPUTE_WALKER);
    cb.push(0); // DW1: DebugObjectId
    cb.push(simd_code << 30); // DW2: SIMDSize [31:30]
    cb.push(0); // DW3: IndirectDataLength
    cb.push(dispatch.param_va as u32); // DW4: IndirectDataStartAddress lo
    cb.push((dispatch.param_va >> 32) as u32); // DW5: IndirectDataStartAddress hi
    cb.push(dispatch.grid[0].max(1)); // DW6: ThreadGroupIDXDimension
    cb.push(dispatch.grid[1].max(1)); // DW7: ThreadGroupIDYDimension
    cb.push(dispatch.grid[2].max(1)); // DW8: ThreadGroupIDZDimension
    cb.push(dispatch.workgroup[0].max(1)); // DW9: LocalX
    cb.push(dispatch.workgroup[1].max(1)); // DW10: LocalY
    cb.push(dispatch.workgroup[2].max(1)); // DW11: LocalZ
    // DW12..DW19: Inline Interface Descriptor Data (IDD)
    cb.push(s.code_va as u32); // DW12: KernelStartPointer lo
    cb.push((s.code_va >> 32) as u32); // DW13: KernelStartPointer hi
    cb.push(u32::from(s.grf_count) | (u32::from(s.simd_width) << 16)); // DW14: GRF / SIMD metadata
    cb.push(bt_offset & !0x1F); // DW15: BindingTablePointer
    cb.push(s.slm_bytes); // DW16: SharedLocalMemorySize
    cb.push(0); // DW17: BarrierEnable / ThreadsInThreadGroup
    cb.push(0); // DW18
    cb.push(0); // DW19
}
