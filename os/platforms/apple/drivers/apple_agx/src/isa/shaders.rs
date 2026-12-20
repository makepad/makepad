//! Verified AGX2/AGX3B milestone shaders for G1a (Compute Fill), G1b (3D `bg` Clear + `eot`
//! `imgwblk` Store), and G2 (Textured Quad VS + FS).
#![forbid(unsafe_code)]

use super::{
    AgxDataFormat, AgxOp, AgxProgram, AluDst, AluReg, AluSrc, BitopOp, BlockImageStoreOp,
    ChannelMask, DeviceMemOp, HalfReg, IaddOp, IfIcmp, ImadOp, IntegerCond, IterInterpolation,
    IterOp, JmpExec, JmpExecCondition, MemBase, MemIndex, PopExec, Reg, ShiftBitfieldOp,
    SpecialReg, StVaryOp, TextureSampleOp, TileMemOp, UniformReg,
};
use crate::desc::{PixelFormat, TextureDimension};

/// Maps a [`PixelFormat`] to the hardware tilebuffer / `st_tile` / `imgwblk` [`AgxDataFormat`].
pub const fn tile_data_format(format: PixelFormat) -> AgxDataFormat {
    match format {
        PixelFormat::B8G8R8A8Unorm
        | PixelFormat::X8R8G8B8Unorm
        | PixelFormat::R8G8B8A8Unorm
        | PixelFormat::R8Unorm
        | PixelFormat::R8G8Unorm => AgxDataFormat::U8Norm,
        PixelFormat::B8G8R8A8Srgb | PixelFormat::R8G8B8A8Srgb => AgxDataFormat::Srgba8,
        PixelFormat::X2R10G10B10Unorm | PixelFormat::R10G10B10A2Unorm => AgxDataFormat::Rgb10A2,
        PixelFormat::R32G32B32A32Float | PixelFormat::R32Float => AgxDataFormat::I32,
        PixelFormat::R16G16B16A16Float => AgxDataFormat::F16,
        PixelFormat::R32Uint => AgxDataFormat::I32,
    }
}

/// G1a Compute Fill shader (`AgxProgram`).
///
/// Uniform ABI:
/// - `u0_u1` (`du0`): 64-bit linear framebuffer GPU VA
/// - `u2`: `width` (`u32`)
/// - `u3`: `height` (`u32`)
/// - `u4`: `stride_pixels` (`stride_bytes / 4`, `u32`)
/// - `u5`: packed solid 32-bit pixel (used when `xy_gradient == false`)
pub fn build_compute_fill_shader(xy_gradient: bool) -> Result<AgxProgram, super::IsaError> {
    let mut p = AgxProgram::new();
    // Initialize hardware nesting counter r0l = 0.
    p.emit(AgxOp::MovImm16 { dst: HalfReg { index: 0, high: false }, imm: 0 })?;
    // r1 = x, r2 = y
    p.emit(AgxOp::GetSr { dst: AluReg::Gpr32(Reg(1)), sr: SpecialReg::ThreadPositionInGridX })?;
    p.emit(AgxOp::GetSr { dst: AluReg::Gpr32(Reg(2)), sr: SpecialReg::ThreadPositionInGridY })?;

    // Guard x < u2 (width), y < u3 (height).
    p.emit(AgxOp::IfIcmp(IfIcmp {
        cond: IntegerCond::Ult,
        nest: 1,
        cache: false,
        src1: AluSrc::gpr32(1),
        src2: AluSrc::Uniform32(2),
    }))?;
    p.emit(AgxOp::IfIcmp(IfIcmp {
        cond: IntegerCond::Ult,
        nest: 1,
        cache: false,
        src1: AluSrc::gpr32(2),
        src2: AluSrc::Uniform32(3),
    }))?;

    // Compute body length to allow a fast subgroup skip via jmp_none.
    let mut body = AgxProgram::new();
    // r3 = y * stride_pixels + x (in 32-bit pixel elements; device_store I32 scales index by 4).
    body.emit(AgxOp::Imad(ImadOp::new(
        AluDst::gpr32(3),
        AluSrc::gpr32(2),
        AluSrc::Uniform32(4),
        AluSrc::gpr32(1),
    )))?;

    if xy_gradient {
        // Pack BGRA8888 / RGBA8888 XY gradient into r4:
        // byte0 = x & 0xff, byte1 = y & 0xff, byte2 = (x ^ y) & 0xff, byte3 = 0xff.
        body.emit(AgxOp::Bitop(BitopOp::and(AluDst::gpr32(4), AluSrc::gpr32(1), AluSrc::Imm(0xff))))?;
        body.emit(AgxOp::Bitop(BitopOp::and(AluDst::gpr32(5), AluSrc::gpr32(2), AluSrc::Imm(0xff))))?;
        body.emit(AgxOp::ShiftBitfield(ShiftBitfieldOp::shl(
            AluDst::gpr32(5),
            AluSrc::gpr32(5),
            AluSrc::Imm(8),
        )))?;
        body.emit(AgxOp::Bitop(BitopOp::or(AluDst::gpr32(4), AluSrc::gpr32(4), AluSrc::gpr32(5))))?;
        body.emit(AgxOp::Bitop(BitopOp::xor(AluDst::gpr32(5), AluSrc::gpr32(1), AluSrc::gpr32(2))))?;
        body.emit(AgxOp::Bitop(BitopOp::and(AluDst::gpr32(5), AluSrc::gpr32(5), AluSrc::Imm(0xff))))?;
        body.emit(AgxOp::ShiftBitfield(ShiftBitfieldOp::shl(
            AluDst::gpr32(5),
            AluSrc::gpr32(5),
            AluSrc::Imm(16),
        )))?;
        body.emit(AgxOp::Bitop(BitopOp::or(AluDst::gpr32(4), AluSrc::gpr32(4), AluSrc::gpr32(5))))?;
        body.emit(AgxOp::MovImm32 { dst: Reg(5), imm: 0xff00_0000 })?;
        body.emit(AgxOp::Bitop(BitopOp::or(AluDst::gpr32(4), AluSrc::gpr32(4), AluSrc::gpr32(5))))?;
    } else {
        body.emit(AgxOp::Bitop(BitopOp::mov(AluDst::gpr32(4), AluSrc::Uniform32(5))))?;
    }

    body.emit(AgxOp::DeviceMem(DeviceMemOp {
        is_store: true,
        reg: AluReg::Gpr32(Reg(4)),
        base: MemBase::Uniform64(UniformReg(0)),
        index: MemIndex::Gpr32(Reg(3)),
        format: AgxDataFormat::I32,
        mask: ChannelMask::X,
        shift: 0,
        coherent: false,
        scoreboard: 0,
    }))?;
    body.emit(AgxOp::Wait(0))?;

    // Skip body if all threads in subgroup are out of bounds (`jmp_none` offset = 6 + body.len()).
    p.emit(AgxOp::JmpExec(JmpExec {
        condition: JmpExecCondition::None,
        byte_offset: 6 + body.len() as i32,
    }))?;
    p.emit_raw_bytes(body.as_bytes())?;
    p.emit(AgxOp::PopExec(PopExec { nest: 2, cache: false }))?;
    p.emit(AgxOp::Stop)?;
    Ok(p)
}

/// G1b `bg` tilebuffer clear shader: loads 4×f32 RGBA from uniforms `u2..u5` (half-uniform offset `4..12`,
/// matching `agx_bg_eot.c`) into `r0..r3` and stores into tilebuffer offset `0` via `st_tile`.
pub fn build_bg_clear_shader(format: PixelFormat) -> Result<AgxProgram, super::IsaError> {
    let mut p = AgxProgram::new();
    for i in 0u8..4 {
        p.emit(AgxOp::Bitop(BitopOp::mov(AluDst::gpr32(i), AluSrc::Uniform32(2 + i))))?;
    }
    p.emit(AgxOp::TileMem(TileMemOp::store_rgba(Reg(0), tile_data_format(format))))?;
    p.emit(AgxOp::Stop)?;
    Ok(p)
}

/// G1b/G2 `eot` (End-Of-Tile) store shader: emits `mov_imm r0, 0` + `imgwblk r0, ts0, r0l, 0, 2d, <fmt>`
/// to flush tilebuffer 0 through the `PBE` descriptor bound at `ts0`.
pub fn build_eot_store_shader(format: PixelFormat) -> Result<AgxProgram, super::IsaError> {
    let mut p = AgxProgram::new();
    p.emit(AgxOp::MovImm32 { dst: Reg(0), imm: 0 })?;
    p.emit(AgxOp::BlockImageStore(BlockImageStoreOp {
        offset_reg: Reg(0),
        tex_slot: 0,
        format: tile_data_format(format),
        dim: TextureDimension::Dim2d,
        coord_reg: AluReg::Gpr16(HalfReg { index: 0, high: false }),
        explicit_coords: false,
    }))?;
    p.emit(AgxOp::Stop)?;
    Ok(p)
}

/// Solid-color fragment shader writing constant `vec4(r, g, b, a)` to tilebuffer 0.
pub fn build_solid_color_fs(r: f32, g: f32, b: f32, a: f32, format: PixelFormat) -> Result<AgxProgram, super::IsaError> {
    let mut p = AgxProgram::new();
    for (reg, value) in (0u8..).zip([r, g, b, a]) {
        p.mov_imm_f32(Reg(reg), value)?;
    }
    p.emit(AgxOp::WaitPix(0xC))?;
    p.emit(AgxOp::TileMem(TileMemOp::store_rgba(Reg(0), tile_data_format(format))))?;
    p.emit(AgxOp::Stop)?;
    Ok(p)
}

/// G2 Vertex Shader for a textured quad.
///
/// ABI:
/// - Preloaded `r5`: `vertex_id` (`AGX_ABI_VIN_VERTEX_ID`, `u32`).
/// - Uniform `u0_u1` (`du0`): vertex buffer GPU VA, each vertex = `[pos.x, pos.y, pos.z, pos.w, uv.x, uv.y]`
///   (`6 × f32 = 24` bytes, i.e. 6 `i32`s per vertex).
/// - Writes `UVS[0..4]` = `gl_Position`, `UVS[4..6]` = `uv` via `st_var`, finishing with `last` on `UVS[5]`.
pub fn build_textured_quad_vs() -> Result<AgxProgram, super::IsaError> {
    let mut p = AgxProgram::new();
    // r7 = vertex_id (r5) * 6 (element offset in u32s; device_load I32 scales index by 4 bytes).
    p.emit(AgxOp::Imad(ImadOp::new(
        AluDst::gpr32(7),
        AluSrc::gpr32(5),
        AluSrc::Imm(6),
        AluSrc::Imm(0),
    )))?;
    // Load pos.xyzw into r0..r3 at byte offset r7 * 4.
    p.emit(AgxOp::DeviceMem(DeviceMemOp {
        is_store: false,
        reg: AluReg::Gpr32(Reg(0)),
        base: MemBase::Uniform64(UniformReg(0)),
        index: MemIndex::Gpr32(Reg(7)),
        format: AgxDataFormat::I32,
        mask: ChannelMask::Xyzw,
        shift: 0,
        coherent: false,
        scoreboard: 0,
    }))?;
    // r7 = r7 + 4 (u32 offset of uv.xy), then load uv.xy into r4..r5 after r5 was consumed by imad.
    p.emit(AgxOp::Iadd(IaddOp::add(AluDst::gpr32(7), AluSrc::gpr32(7), AluSrc::Imm(4))))?;
    p.emit(AgxOp::DeviceMem(DeviceMemOp {
        is_store: false,
        reg: AluReg::Gpr32(Reg(4)),
        base: MemBase::Uniform64(UniformReg(0)),
        index: MemIndex::Gpr32(Reg(7)),
        format: AgxDataFormat::I32,
        mask: ChannelMask::Xy,
        shift: 0,
        coherent: false,
        scoreboard: 0,
    }))?;
    p.emit(AgxOp::Wait(0))?;
    // Emit UVS[0..4] = pos, UVS[4..6] = uv.
    for slot in 0u8..5 {
        p.emit(AgxOp::StVary(StVaryOp { value: Reg(slot), uvs_index: slot, last: false }))?;
    }
    p.emit(AgxOp::StVary(StVaryOp { value: Reg(5), uvs_index: 5, last: true }))?;
    p.emit(AgxOp::Stop)?;
    Ok(p)
}

/// G2 Fragment Shader: `iterproj` perspective UV from `cf1` (with `1/W` at `cf0`), `smpf` 2D
/// texture sample from `(tex_slot, samp_slot)`, `wait a`, `wait_pix 0xC`, `st_tile` RGBA to tilebuffer `0`, `stop`.
pub fn build_textured_quad_fs(
    tex_slot: u8,
    samp_slot: u8,
    format: PixelFormat,
) -> Result<AgxProgram, super::IsaError> {
    let mut p = AgxProgram::new();
    p.emit(AgxOp::Iter(IterOp {
        dst: AluReg::Gpr32(Reg(0)),
        components: 2,
        cf_slot: 1,
        perspective_w_cf: Some(0),
        interpolation: IterInterpolation::Center,
        sample_reg: None,
    }))?;
    p.emit(AgxOp::TextureSample(TextureSampleOp::sample_2d(Reg(0), Reg(0), tex_slot, samp_slot)))?;
    p.emit(AgxOp::Wait(0))?;
    p.emit(AgxOp::WaitPix(0xC))?;
    p.emit(AgxOp::TileMem(TileMemOp::store_rgba(Reg(0), tile_data_format(format))))?;
    p.emit(AgxOp::Stop)?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_milestone_shaders_assemble_cleanly() {
        let cs_solid = build_compute_fill_shader(false).unwrap().finish_aligned_128();
        let cs_grad = build_compute_fill_shader(true).unwrap().finish_aligned_128();
        assert_eq!(cs_solid.len(), 128);
        assert_eq!(cs_grad.len(), 128);

        let bg = build_bg_clear_shader(PixelFormat::B8G8R8A8Unorm).unwrap().finish();
        assert_eq!(bg.len(), 4 * 6 + 8 + 2);

        let eot = build_eot_store_shader(PixelFormat::B8G8R8A8Unorm).unwrap().finish();
        assert_eq!(eot, [0x62, 0x01, 0x00, 0x00, 0x00, 0x00, 0xb1, 0x80, 0x00, 0x80, 0x00, 0x4a, 0x00, 0x00, 0x0a, 0x00, 0x88, 0x00]);

        let vs = build_textured_quad_vs().unwrap().finish();
        assert_eq!(vs.len(), 8 + 8 + 8 + 8 + 2 + 6 * 4 + 2);

        let fs = build_textured_quad_fs(0, 0, PixelFormat::B8G8R8A8Unorm).unwrap().finish();
        assert_eq!(fs.len(), 8 + 8 + 2 + 4 + 8 + 2);
    }
}
