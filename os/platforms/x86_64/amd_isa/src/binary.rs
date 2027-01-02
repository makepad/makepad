//! `MKPAMD1`: fail-closed AMD GCN5 / RDNA2 / RDNA3 compiled draw shader and compute kernel
//! container, matching `MaliDrawBinary` (`MKPMAL1`) and `NvDrawBinary` (`MKPGFX1`).
//!
//! Header layout (64 bytes, all little-endian):
//! ```text
//! 0   magic "MKPAMD1\0"            8  version u16 (2), arch u16 (0x0900 / 0x1030 / 0x1100)
//! 12  CRC-32 (IEEE) of bytes[16..]
//! 16  total length u32             20 kind u8 (0=Draw, 1=Compute), flags u8, reserved u16
//! 24  stage0 code bytes u32        28 stage1 code bytes u32 (0 for compute)
//! 32  cbuf0/push bytes u32         36 uniforms/slots u16, textures u16
//! 40  geometry_words u16, instance_words u16
//! 44  varyings u16, geometry_fields u16, instance_fields u16, entry_name_len u16
//! 52  workgroup [u32; 3] (0 for draw; 12 bytes -> ends at 64)
//! ```

use makepad_os_amd::eng3d::{draw_desc, FilterMode, WrapMode};
use makepad_os_core::abi::crc32_ieee;
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir::{FuncId, IrModule};
use makepad_shader::shader_ir_compute::ComputeSlotKind;
use makepad_shader::shader_ir_draw::{build_sass_entries, SassDrawInfo};
use makepad_shader::shader_output::{
    SamplerAddress, SamplerCoord, SamplerFilter, ShaderIoKind, ShaderOutput,
};
use makepad_shader::shader_types::ShaderTypes;
use makepad_shader::uniform_packing::UniformPacking;

use crate::emit::CompiledStage;
use crate::isa::{decode_stream, AmdArch};
use crate::lower::{
    collect_varyings, compile_compute, compile_draw, has_vertex_pos, CompiledAmdDraw, InterpMode,
};

pub const MKPAMD_MAGIC: [u8; 8] = *b"MKPAMD1\0";
/// Shader ABI with grouped draw descriptors and the compute grid in user SGPRs.
pub const MKPAMD_VERSION: u16 = 2;
pub const MKPAMD_HEADER_LEN: usize = 64;
pub const MKPAMD_KIND_DRAW: u8 = 0;
pub const MKPAMD_KIND_COMPUTE: u8 = 1;
pub const MKPAMD_MAX_CODE_BYTES: usize = 4 << 20;
pub const MKPAMD_MAX_FIELDS: usize = 128;
pub const MKPAMD_MAX_UNIFORMS: usize = 256;
pub const MKPAMD_MAX_TEXTURES: usize = draw_desc::MAX_TEXTURES;
pub const MKPAMD_MAX_VARYINGS: usize = 64;

/// Uniform block indices matching Makepad HAL's draw uniform table (`NvDrawBinary::block`).
pub mod block {
    pub const PASS: u16 = 0;
    pub const DRAW_CALL: u16 = 1;
    pub const DRAW_LIST: u16 = 2;
    pub const DYN: u16 = 3;
    pub const SCOPE: u16 = 4;
    pub const UBUF0: u16 = 5;
    pub const UBUFS: u16 = 4;
    pub const COUNT: usize = 9;
}

/// One compiled AMD shader stage ready to upload to GPU memory and bind in PM4 SH registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmdStageBinary {
    pub vgpr_count: u16,
    pub sgpr_count: u16,
    pub lds_blocks: u16,
    pub rsrc1: u32,
    pub rsrc2: u32,
    pub ps_input_ena: u32,
    pub ps_input_addr: u32,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub code_bytes: Vec<u8>,
}

impl AmdStageBinary {
    const META_BYTES: usize = 24;

    pub fn of(s: &CompiledStage) -> Self {
        Self {
            vgpr_count: s.vgpr_count,
            sgpr_count: s.sgpr_count,
            lds_blocks: s.lds_blocks,
            rsrc1: s.rsrc1,
            rsrc2: s.rsrc2,
            ps_input_ena: s.ps_input_ena,
            ps_input_addr: s.ps_input_addr,
            uses_discard: s.uses_discard,
            reads_fragcoord: s.reads_fragcoord,
            code_bytes: s.code_bytes(),
        }
    }

    fn write_meta(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.vgpr_count.to_le_bytes());
        out.extend_from_slice(&self.sgpr_count.to_le_bytes());
        out.extend_from_slice(&self.lds_blocks.to_le_bytes());
        let flags = u8::from(self.uses_discard) | (u8::from(self.reads_fragcoord) << 1);
        out.push(flags);
        out.push(0);
        out.extend_from_slice(&self.rsrc1.to_le_bytes());
        out.extend_from_slice(&self.rsrc2.to_le_bytes());
        out.extend_from_slice(&self.ps_input_ena.to_le_bytes());
        out.extend_from_slice(&self.ps_input_addr.to_le_bytes());
    }

    fn read_meta(rd: &mut Rd<'_>) -> Result<Self, String> {
        let vgpr_count = rd.u16()?;
        let sgpr_count = rd.u16()?;
        let lds_blocks = rd.u16()?;
        let flags = rd.u8()?;
        let _pad = rd.u8()?;
        let rsrc1 = rd.u32()?;
        let rsrc2 = rd.u32()?;
        let ps_input_ena = rd.u32()?;
        let ps_input_addr = rd.u32()?;
        Ok(Self {
            vgpr_count,
            sgpr_count,
            lds_blocks,
            rsrc1,
            rsrc2,
            ps_input_ena,
            ps_input_addr,
            uses_discard: (flags & 1) != 0,
            reads_fragcoord: (flags & 2) != 0,
            code_bytes: Vec::new(),
        })
    }

    pub fn code_words(&self) -> Vec<u32> {
        self.code_bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdField {
    pub name: LiveId,
    pub offset: u16,
    pub words: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdVarying {
    pub param_idx: u8,
    pub lanes: u8,
    pub interp: InterpMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdUniform {
    pub name: LiveId,
    pub offset: u32,
    pub words: u32,
    pub block: u16,
    pub src_offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BankCopy {
    pub block: u16,
    pub src: u32,
    pub dst: u32,
    pub bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdTexture {
    pub name: LiveId,
    pub slot: u32,
    pub size_offset: Option<u32>,
    pub filter: FilterMode,
    pub wrap: WrapMode,
}

/// Complete compiled AMD GCN5 / RDNA2 / RDNA3 draw shader container (`MKPAMD1`, kind = Draw).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmdDrawBinary {
    pub arch: AmdArch,
    pub vertex: AmdStageBinary,
    pub fragment: AmdStageBinary,
    pub geometry_words: u16,
    pub instance_words: u16,
    pub geometry: Vec<AmdField>,
    pub instance: Vec<AmdField>,
    pub varyings: Vec<AmdVarying>,
    pub cbuf0_bytes: u32,
    pub uniforms: Vec<AmdUniform>,
    pub textures: Vec<AmdTexture>,
}

/// Default target arch when `AmdDrawBinary::compile_dialect` is called without an explicit arch
/// (can be specialized per hardware device via `compile_dialect_for_arch`).
pub const DEFAULT_DIALECT_ARCH: AmdArch = AmdArch::Gfx11Rdna3;

impl AmdDrawBinary {
    /// Entry point matching Makepad's shader dialect compiler signature (`DEFAULT_DIALECT_ARCH`).
    pub fn compile_dialect(
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &dyn ShaderTypes,
    ) -> Result<Vec<u8>, String> {
        Self::compile_dialect_for_arch(DEFAULT_DIALECT_ARCH, output, ir, types)
    }

    /// Dialect compiler entry point pinned to GCN5 / Vega (`GFX9`).
    pub fn compile_dialect_gfx9(
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &dyn ShaderTypes,
    ) -> Result<Vec<u8>, String> {
        Self::compile_dialect_for_arch(AmdArch::Gfx9Vega, output, ir, types)
    }

    /// Dialect compiler entry point pinned to RDNA2 (`GFX10.3`).
    pub fn compile_dialect_gfx10_3(
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &dyn ShaderTypes,
    ) -> Result<Vec<u8>, String> {
        Self::compile_dialect_for_arch(AmdArch::Gfx10_3Rdna2, output, ir, types)
    }

    /// Dialect compiler entry point pinned to RDNA3 / RDNA3.5 (`GFX11`).
    pub fn compile_dialect_gfx11(
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &dyn ShaderTypes,
    ) -> Result<Vec<u8>, String> {
        Self::compile_dialect_for_arch(AmdArch::Gfx11Rdna3, output, ir, types)
    }

    /// Dialect compiler entry point targeting a specific [`AmdArch`] (`Gfx9Vega` / `Gfx10_3Rdna2` / `Gfx11Rdna3`).
    pub fn compile_dialect_for_arch(
        arch: AmdArch,
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &dyn ShaderTypes,
    ) -> Result<Vec<u8>, String> {
        struct DynTypes<'a>(&'a dyn ShaderTypes);
        impl ShaderTypes for DynTypes<'_> {
            fn type_data(
                &self,
                ty: makepad_shader::shader_ids::ShaderTypeId,
            ) -> &makepad_shader::shader_schema::ShaderTypeData {
                self.0.type_data(ty)
            }
        }
        Self::compile_for_arch(arch, output, ir, &DynTypes(types))?.encode()
    }

    /// Compile a Makepad `ShaderOutput` + `IrModule` into a validated [`AmdDrawBinary`].
    pub fn compile_for_arch(
        arch: AmdArch,
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &impl ShaderTypes,
    ) -> Result<Self, String> {
        let info = build_sass_entries(output, ir, types)?;
        if !has_vertex_pos(&info) {
            return Err("draw shader does not write vertex_pos".into());
        }
        let draw = compile_draw(arch, ir, &info)?;
        Self::from_compiled(arch, &draw, &info, output, types)
    }

    pub fn from_compiled(
        arch: AmdArch,
        draw: &CompiledAmdDraw,
        info: &SassDrawInfo,
        output: &ShaderOutput,
        types: &impl ShaderTypes,
    ) -> Result<Self, String> {
        let name = |io: usize| -> Result<LiveId, String> {
            output
                .io
                .get(io)
                .map(|i| i.name)
                .ok_or_else(|| format!("draw shader io index {io} out of range"))
        };

        let (mut dyn_slots, mut scope_slots, mut ubufs) = (0usize, 0usize, 0u16);
        let mut sources = vec![None; output.io.len()];
        for (i, io) in output.io.iter().enumerate() {
            let ty = types.type_data(io.ty);
            let bytes = |slot: usize| -> Result<u32, String> {
                u32::try_from(4 * slot).map_err(|_| "uniform block past 4 GiB".into())
            };
            sources[i] = match io.kind {
                ShaderIoKind::Uniform => Some((
                    block::DYN,
                    bytes(UniformPacking::Std140.place(&mut dyn_slots, ty.ty.slots()))?,
                )),
                ShaderIoKind::ScopeUniform => Some((
                    block::SCOPE,
                    bytes(UniformPacking::Std140.place(&mut scope_slots, ty.ty.slots()))?,
                )),
                ShaderIoKind::UniformBuffer => {
                    let is_kind = |type_name: &str, field_name: &str| {
                        ty.name == Some(LiveId::from_str(type_name))
                            || io.name == LiveId::from_str(field_name)
                    };
                    let from = if is_kind("DrawPassUniforms", "draw_pass") {
                        block::PASS
                    } else if is_kind("DrawCallUniforms", "draw_call") {
                        block::DRAW_CALL
                    } else if is_kind("DrawListUniforms", "draw_list") {
                        block::DRAW_LIST
                    } else {
                        ubufs += 1;
                        if ubufs > block::UBUFS {
                            return Err("shader declares more than 4 custom uniform buffers".into());
                        }
                        block::UBUF0 + ubufs - 1
                    };
                    Some((from, 0))
                }
                _ => None,
            };
        }

        let mut uniforms = Vec::with_capacity(info.uniforms.len());
        for u in &info.uniforms {
            let (from, src_offset) = sources
                .get(u.io)
                .copied()
                .flatten()
                .ok_or_else(|| format!("uniform io {} missing from output", u.io))?;
            uniforms.push(AmdUniform {
                name: name(u.io)?,
                offset: u.offset,
                words: u.words,
                block: from,
                src_offset,
            });
        }

        let mut textures = Vec::with_capacity(info.textures.len());
        for (k, t) in info.textures.iter().enumerate() {
            let size_offset = info.tex_sizes.iter().find(|s| s.0 as usize == k).map(|s| s.1);
            let (filter, wrap) = match t.sampler {
                None => (FilterMode::Nearest, WrapMode::ClampToEdge),
                Some(s_idx) => {
                    let s = output
                        .samplers
                        .get(s_idx as usize)
                        .ok_or_else(|| format!("sampler {s_idx} out of range"))?;
                    if s.is_video || s.coord != SamplerCoord::Normalized {
                        return Err("video or pixel-coord samplers unsupported on AMD ISA".into());
                    }
                    let filter = match s.filter {
                        SamplerFilter::Nearest => FilterMode::Nearest,
                        SamplerFilter::Linear => FilterMode::Linear,
                    };
                    let wrap = match s.address {
                        SamplerAddress::Repeat => WrapMode::Repeat,
                        SamplerAddress::ClampToEdge => WrapMode::ClampToEdge,
                        SamplerAddress::ClampToZero => WrapMode::ClampToBorder,
                        SamplerAddress::MirroredRepeat => WrapMode::MirroredRepeat,
                    };
                    (filter, wrap)
                }
            };
            textures.push(AmdTexture {
                name: name(t.io)?,
                slot: k as u32,
                size_offset,
                filter,
                wrap,
            });
        }

        let words_u16 = |n: usize| -> Result<u16, String> {
            u16::try_from(n).map_err(|_| "record word count exceeds u16".into())
        };
        let to_fields = |list: &[makepad_shader::shader_ir_draw::SassField]| -> Result<Vec<AmdField>, String> {
            list.iter()
                .map(|f| {
                    Ok(AmdField {
                        name: name(f.io)?,
                        offset: words_u16(f.offset)?,
                        words: words_u16(f.words)?,
                    })
                })
                .collect()
        };

        let varyings = collect_varyings(info)
            .into_iter()
            .map(|(param_idx, lanes, interp)| AmdVarying { param_idx, lanes, interp })
            .collect();

        let bin = Self {
            arch,
            vertex: AmdStageBinary::of(&draw.vertex),
            fragment: AmdStageBinary::of(&draw.fragment),
            geometry_words: words_u16(info.geometry_words)?,
            instance_words: words_u16(info.instance_words)?,
            geometry: to_fields(&info.geometry)?,
            instance: to_fields(&info.instance)?,
            varyings,
            cbuf0_bytes: info.cbuf0_bytes,
            uniforms,
            textures,
        };
        bin.validate()?;
        Ok(bin)
    }

    pub fn varying_flat_mask(&self) -> u32 {
        let mut mask = 0u32;
        for v in &self.varyings {
            if v.interp == InterpMode::Flat && v.param_idx < 32 {
                mask |= 1u32 << v.param_idx;
            }
        }
        mask
    }

    pub fn validate(&self) -> Result<(), String> {
        for (label, s) in [("vertex", &self.vertex), ("fragment", &self.fragment)] {
            if s.code_bytes.is_empty()
                || s.code_bytes.len() % 4 != 0
                || s.code_bytes.len() > MKPAMD_MAX_CODE_BYTES
            {
                return Err(format!("{label}: invalid code size {}", s.code_bytes.len()));
            }
            if s.vgpr_count == 0 || s.vgpr_count > 256 || s.sgpr_count == 0 || s.sgpr_count > 106 {
                return Err(format!("{label}: invalid register counts ({}, {})", s.vgpr_count, s.sgpr_count));
            }
            decode_stream(self.arch, &s.code_words())
                .map_err(|e| format!("{label}: AMD ISA validation failed: {e}"))?;
        }
        if self.geometry.len() > MKPAMD_MAX_FIELDS
            || self.instance.len() > MKPAMD_MAX_FIELDS
            || self.uniforms.len() > MKPAMD_MAX_UNIFORMS
            || self.textures.len() > MKPAMD_MAX_TEXTURES
            || self.varyings.len() > MKPAMD_MAX_VARYINGS
        {
            return Err("MKPAMD1 table exceeds limits".into());
        }
        if self.cbuf0_bytes % 4 != 0 {
            return Err("MKPAMD1 cbuf0_bytes must be 4-byte aligned".into());
        }
        for u in &self.uniforms {
            if usize::from(u.block) >= block::COUNT
                || u.offset % 4 != 0
                || u.src_offset % 4 != 0
                || u.words == 0
                || u64::from(u.offset) + 4 * u64::from(u.words) > u64::from(self.cbuf0_bytes)
            {
                return Err("MKPAMD1 uniform out of cbuf0 bounds".into());
            }
        }
        Ok(())
    }

    pub fn bank_copies(&self) -> Vec<BankCopy> {
        let mut order: Vec<&AmdUniform> = self.uniforms.iter().collect();
        order.sort_by_key(|u| (u.block, u.src_offset));
        let mut copies: Vec<BankCopy> = Vec::with_capacity(order.len());
        for u in order {
            match copies.last_mut() {
                Some(c)
                    if c.block == u.block
                        && c.src + c.bytes == u.src_offset
                        && c.dst + c.bytes == u.offset =>
                {
                    c.bytes += 4 * u.words;
                }
                _ => copies.push(BankCopy {
                    block: u.block,
                    src: u.src_offset,
                    dst: u.offset,
                    bytes: 4 * u.words,
                }),
            }
        }
        copies
    }

    /// Packs `cbuf0` into `out`, whose storage a caller keeps from draw to draw.
    pub fn pack_bank_into(
        &self,
        copies: &[BankCopy],
        blocks: &[&[u8]; block::COUNT],
        tex_sizes: &[[f32; 2]],
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        out.clear();
        out.resize(self.cbuf0_bytes as usize, 0);
        for c in copies {
            let src = blocks[usize::from(c.block)];
            let (s0, d0, n) = (c.src as usize, c.dst as usize, c.bytes as usize);
            if d0 + n > out.len() {
                return Err("MKPAMD1 uniform copy out of cbuf0".into());
            }
            if s0 < src.len() {
                let avail = (src.len() - s0).min(n);
                out[d0..d0 + avail].copy_from_slice(&src[s0..s0 + avail]);
            }
        }
        for (i, t) in self.textures.iter().enumerate() {
            if let Some(off) = t.size_offset {
                let sz = tex_sizes.get(i).copied().unwrap_or([1.0, 1.0]);
                let o = off as usize;
                if o + 8 <= out.len() {
                    out[o..o + 4].copy_from_slice(&sz[0].to_le_bytes());
                    out[o + 4..o + 8].copy_from_slice(&sz[1].to_le_bytes());
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut out = Vec::with_capacity(
            MKPAMD_HEADER_LEN + 2 * AmdStageBinary::META_BYTES + self.vertex.code_bytes.len() + self.fragment.code_bytes.len() + 256,
        );
        out.resize(MKPAMD_HEADER_LEN, 0);

        self.vertex.write_meta(&mut out);
        self.fragment.write_meta(&mut out);
        for f in &self.geometry {
            out.extend_from_slice(&f.name.0.to_le_bytes());
            out.extend_from_slice(&f.offset.to_le_bytes());
            out.extend_from_slice(&f.words.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        for f in &self.instance {
            out.extend_from_slice(&f.name.0.to_le_bytes());
            out.extend_from_slice(&f.offset.to_le_bytes());
            out.extend_from_slice(&f.words.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        for v in &self.varyings {
            out.push(v.param_idx);
            out.push(v.lanes);
            out.push(v.interp as u8);
            out.push(0);
        }
        for u in &self.uniforms {
            out.extend_from_slice(&u.name.0.to_le_bytes());
            out.extend_from_slice(&u.offset.to_le_bytes());
            out.extend_from_slice(&u.words.to_le_bytes());
            out.extend_from_slice(&u.block.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&u.src_offset.to_le_bytes());
        }
        for t in &self.textures {
            out.extend_from_slice(&t.name.0.to_le_bytes());
            out.extend_from_slice(&t.slot.to_le_bytes());
            out.extend_from_slice(&t.size_offset.unwrap_or(u32::MAX).to_le_bytes());
            out.push(t.filter as u8);
            out.push(t.wrap as u8);
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        out.extend_from_slice(&self.vertex.code_bytes);
        out.extend_from_slice(&self.fragment.code_bytes);

        let total = u32::try_from(out.len()).map_err(|_| "MKPAMD1 exceeds u32")?;
        out[0..8].copy_from_slice(&MKPAMD_MAGIC);
        out[8..10].copy_from_slice(&MKPAMD_VERSION.to_le_bytes());
        out[10..12].copy_from_slice(&self.arch.arch_code().to_le_bytes());
        out[16..20].copy_from_slice(&total.to_le_bytes());
        out[20] = MKPAMD_KIND_DRAW;
        out[24..28].copy_from_slice(&(self.vertex.code_bytes.len() as u32).to_le_bytes());
        out[28..32].copy_from_slice(&(self.fragment.code_bytes.len() as u32).to_le_bytes());
        out[32..36].copy_from_slice(&self.cbuf0_bytes.to_le_bytes());
        out[36..38].copy_from_slice(&(self.uniforms.len() as u16).to_le_bytes());
        out[38..40].copy_from_slice(&(self.textures.len() as u16).to_le_bytes());
        out[40..42].copy_from_slice(&self.geometry_words.to_le_bytes());
        out[42..44].copy_from_slice(&self.instance_words.to_le_bytes());
        out[44..46].copy_from_slice(&(self.varyings.len() as u16).to_le_bytes());
        out[46..48].copy_from_slice(&(self.geometry.len() as u16).to_le_bytes());
        out[48..50].copy_from_slice(&(self.instance.len() as u16).to_le_bytes());

        let crc = crc32_ieee(&out[16..]);
        out[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < MKPAMD_HEADER_LEN {
            return Err("MKPAMD1 truncated header".into());
        }
        if bytes[0..8] != MKPAMD_MAGIC {
            return Err("MKPAMD1 bad magic".into());
        }
        let version = u16::from_le_bytes([bytes[8], bytes[9]]);
        let arch_code = u16::from_le_bytes([bytes[10], bytes[11]]);
        let arch = AmdArch::from_arch_code(arch_code)
            .ok_or_else(|| format!("MKPAMD1 unknown arch {arch_code:#06x}"))?;
        let expected_crc = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let total = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        if total != bytes.len() {
            return Err("MKPAMD1 total length mismatch".into());
        }
        if crc32_ieee(&bytes[16..]) != expected_crc {
            return Err("MKPAMD1 CRC-32 mismatch".into());
        }
        if bytes[20] != MKPAMD_KIND_DRAW {
            return Err("MKPAMD1 expected draw container".into());
        }

        let mut rd = Rd { b: bytes, at: 24 };
        let vs_len = rd.u32()? as usize;
        let fs_len = rd.u32()? as usize;
        let cbuf0_bytes = rd.u32()?;
        let n_uniforms = usize::from(rd.u16()?);
        let n_textures = usize::from(rd.u16()?);
        // Only the first descriptor group is compatible with version 1.
        if version != MKPAMD_VERSION && !(version == 1 && n_textures <= draw_desc::SLOTS_PER_GROUP) {
            return Err(format!("MKPAMD1 unsupported draw version {version} for {n_textures} textures"));
        }
        let geometry_words = rd.u16()?;
        let instance_words = rd.u16()?;
        let n_varyings = usize::from(rd.u16()?);
        let n_geom = usize::from(rd.u16()?);
        let n_inst = usize::from(rd.u16()?);
        rd.at = MKPAMD_HEADER_LEN;

        let mut vertex = AmdStageBinary::read_meta(&mut rd)?;
        let mut fragment = AmdStageBinary::read_meta(&mut rd)?;

        let mut geometry = Vec::with_capacity(n_geom);
        for _ in 0..n_geom {
            let name = LiveId(rd.u64()?);
            let offset = rd.u16()?;
            let words = rd.u16()?;
            let _pad = rd.u32()?;
            geometry.push(AmdField { name, offset, words });
        }
        let mut instance = Vec::with_capacity(n_inst);
        for _ in 0..n_inst {
            let name = LiveId(rd.u64()?);
            let offset = rd.u16()?;
            let words = rd.u16()?;
            let _pad = rd.u32()?;
            instance.push(AmdField { name, offset, words });
        }
        let mut varyings = Vec::with_capacity(n_varyings);
        for _ in 0..n_varyings {
            let param_idx = rd.u8()?;
            let lanes = rd.u8()?;
            let interp = match rd.u8()? {
                0 => InterpMode::Perspective,
                1 => InterpMode::ScreenLinear,
                2 => InterpMode::Flat,
                v => return Err(format!("invalid interp mode {v}")),
            };
            let _pad = rd.u8()?;
            varyings.push(AmdVarying { param_idx, lanes, interp });
        }
        let mut uniforms = Vec::with_capacity(n_uniforms);
        for _ in 0..n_uniforms {
            let name = LiveId(rd.u64()?);
            let offset = rd.u32()?;
            let words = rd.u32()?;
            let block = rd.u16()?;
            let _pad = rd.u16()?;
            let src_offset = rd.u32()?;
            uniforms.push(AmdUniform { name, offset, words, block, src_offset });
        }
        let mut textures = Vec::with_capacity(n_textures);
        for _ in 0..n_textures {
            let name = LiveId(rd.u64()?);
            let slot = rd.u32()?;
            let sz_raw = rd.u32()?;
            let filter = match rd.u8()? {
                0 => FilterMode::Nearest,
                1 => FilterMode::Linear,
                v => return Err(format!("invalid filter {v}")),
            };
            let wrap = match rd.u8()? {
                0 => WrapMode::Repeat,
                1 => WrapMode::ClampToEdge,
                2 => WrapMode::ClampToBorder,
                3 => WrapMode::MirroredRepeat,
                v => return Err(format!("invalid wrap {v}")),
            };
            let _pad = rd.u16()?;
            textures.push(AmdTexture {
                name,
                slot,
                size_offset: (sz_raw != u32::MAX).then_some(sz_raw),
                filter,
                wrap,
            });
        }
        vertex.code_bytes = rd.take(vs_len)?.to_vec();
        fragment.code_bytes = rd.take(fs_len)?.to_vec();
        if rd.at != bytes.len() {
            return Err("MKPAMD1 trailing bytes".into());
        }

        let bin = Self {
            arch,
            vertex,
            fragment,
            geometry_words,
            instance_words,
            geometry,
            instance,
            varyings,
            cbuf0_bytes,
            uniforms,
            textures,
        };
        bin.validate()?;
        Ok(bin)
    }
}

// -------------------------------------------------------------------------------------------------
// Compute kernel container (`MKPAMD1`, kind = Compute)
// -------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmdComputeSlotKind {
    BufferRo = 0,
    BufferRw = 1,
    ParamScalar = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmdComputeSlot {
    pub name: LiveId,
    pub offset: u32,
    pub size: u32,
    pub kind: AmdComputeSlotKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmdComputeBinary {
    pub arch: AmdArch,
    pub entry_name: String,
    pub stage: AmdStageBinary,
    pub workgroup: [u32; 3],
    pub shared_bytes: u32,
    pub push_size: u32,
    pub slots: Vec<AmdComputeSlot>,
}

impl AmdComputeBinary {
    /// Compile an `IrModule` compute entry into a validated [`AmdComputeBinary`].
    pub fn compile_for_arch(
        arch: AmdArch,
        ir: &IrModule,
        entry: FuncId,
    ) -> Result<Self, String> {
        let entry_name = ir
            .functions
            .get(entry as usize)
            .map(|f| f.name.clone())
            .ok_or("invalid compute entry index")?;
        let (compiled, layout) = compile_compute(arch, ir, entry)?;
        let slots = layout
            .slots
            .iter()
            .map(|s| AmdComputeSlot {
                name: s.name,
                offset: s.offset,
                size: s.size,
                kind: match s.kind {
                    ComputeSlotKind::Buffer { writable: true } => AmdComputeSlotKind::BufferRw,
                    ComputeSlotKind::Buffer { writable: false } => AmdComputeSlotKind::BufferRo,
                    ComputeSlotKind::Param { .. } => AmdComputeSlotKind::ParamScalar,
                },
            })
            .collect();
        let bin = Self {
            arch,
            entry_name,
            stage: AmdStageBinary::of(&compiled),
            workgroup: layout.workgroup,
            shared_bytes: layout.shared_bytes,
            push_size: layout.push_size,
            slots,
        };
        bin.validate()?;
        Ok(bin)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.stage.code_bytes.is_empty()
            || self.stage.code_bytes.len() % 4 != 0
            || self.stage.code_bytes.len() > MKPAMD_MAX_CODE_BYTES
        {
            return Err("invalid compute code size".into());
        }
        decode_stream(self.arch, &self.stage.code_words())
            .map_err(|e| format!("compute AMD ISA validation failed: {e}"))?;
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let name_bytes = self.entry_name.as_bytes();
        let mut out = Vec::with_capacity(
            MKPAMD_HEADER_LEN + AmdStageBinary::META_BYTES + name_bytes.len() + self.slots.len() * 20 + self.stage.code_bytes.len(),
        );
        out.resize(MKPAMD_HEADER_LEN, 0);
        self.stage.write_meta(&mut out);
        out.extend_from_slice(name_bytes);
        for s in &self.slots {
            out.extend_from_slice(&s.name.0.to_le_bytes());
            out.extend_from_slice(&s.offset.to_le_bytes());
            out.extend_from_slice(&s.size.to_le_bytes());
            out.push(s.kind as u8);
            out.extend_from_slice(&[0u8; 3]);
        }
        out.extend_from_slice(&self.stage.code_bytes);

        let total = u32::try_from(out.len()).map_err(|_| "MKPAMD1 compute exceeds u32")?;
        out[0..8].copy_from_slice(&MKPAMD_MAGIC);
        out[8..10].copy_from_slice(&MKPAMD_VERSION.to_le_bytes());
        out[10..12].copy_from_slice(&self.arch.arch_code().to_le_bytes());
        out[16..20].copy_from_slice(&total.to_le_bytes());
        out[20] = MKPAMD_KIND_COMPUTE;
        out[24..28].copy_from_slice(&(self.stage.code_bytes.len() as u32).to_le_bytes());
        out[28..32].copy_from_slice(&self.shared_bytes.to_le_bytes());
        out[32..36].copy_from_slice(&self.push_size.to_le_bytes());
        out[36..38].copy_from_slice(&(self.slots.len() as u16).to_le_bytes());
        out[50..52].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out[52..56].copy_from_slice(&self.workgroup[0].to_le_bytes());
        out[56..60].copy_from_slice(&self.workgroup[1].to_le_bytes());
        out[60..64].copy_from_slice(&self.workgroup[2].to_le_bytes());

        let crc = crc32_ieee(&out[16..]);
        out[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < MKPAMD_HEADER_LEN || bytes[0..8] != MKPAMD_MAGIC {
            return Err("MKPAMD1 bad header/magic".into());
        }
        let version = u16::from_le_bytes([bytes[8], bytes[9]]);
        if version != MKPAMD_VERSION {
            return Err(format!("MKPAMD1 unsupported compute version {version}"));
        }
        let arch = AmdArch::from_arch_code(u16::from_le_bytes([bytes[10], bytes[11]]))
            .ok_or("MKPAMD1 unknown arch")?;
        let crc = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let total = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        if total != bytes.len() || crc32_ieee(&bytes[16..]) != crc {
            return Err("MKPAMD1 length or CRC mismatch".into());
        }
        if bytes[20] != MKPAMD_KIND_COMPUTE {
            return Err("MKPAMD1 expected compute container".into());
        }

        let code_len = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        let shared_bytes = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let push_size = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
        let n_slots = usize::from(u16::from_le_bytes([bytes[36], bytes[37]]));
        let name_len = usize::from(u16::from_le_bytes([bytes[50], bytes[51]]));
        let workgroup = [
            u32::from_le_bytes(bytes[52..56].try_into().unwrap()),
            u32::from_le_bytes(bytes[56..60].try_into().unwrap()),
            u32::from_le_bytes(bytes[60..64].try_into().unwrap()),
        ];

        let mut rd = Rd { b: bytes, at: MKPAMD_HEADER_LEN };
        let mut stage = AmdStageBinary::read_meta(&mut rd)?;
        let entry_name = core::str::from_utf8(rd.take(name_len)?)
            .map_err(|_| "MKPAMD1 entry name not UTF-8")?
            .to_string();
        let mut slots = Vec::with_capacity(n_slots);
        for _ in 0..n_slots {
            let name = LiveId(rd.u64()?);
            let offset = rd.u32()?;
            let size = rd.u32()?;
            let kind = match rd.u8()? {
                0 => AmdComputeSlotKind::BufferRo,
                1 => AmdComputeSlotKind::BufferRw,
                2 => AmdComputeSlotKind::ParamScalar,
                v => return Err(format!("invalid compute slot kind {v}")),
            };
            let _ = rd.take(3)?;
            slots.push(AmdComputeSlot { name, offset, size, kind });
        }
        stage.code_bytes = rd.take(code_len)?.to_vec();
        if rd.at != bytes.len() {
            return Err("MKPAMD1 compute trailing bytes".into());
        }

        let bin = Self { arch, entry_name, stage, workgroup, shared_bytes, push_size, slots };
        bin.validate()?;
        Ok(bin)
    }
}

struct Rd<'b> {
    b: &'b [u8],
    at: usize,
}

impl<'b> Rd<'b> {
    fn take(&mut self, n: usize) -> Result<&'b [u8], String> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.b.len()).ok_or("truncated MKPAMD1")?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}
