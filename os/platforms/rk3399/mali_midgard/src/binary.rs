//! `MKPMAL1`: fail-closed ARM Mali-T860 (Midgard v5) compiled draw shader container,
//! analogous to `NvDrawBinary` (`MKPGFX1`).
//!
//! Layout (all little-endian):
//! ```text
//! 0   magic "MKPMAL1\0"            8  version u16 (1), arch u16 (0x0860)
//! 12  CRC-32 (IEEE) of bytes[16..]
//! 16  total length u32             20 vertex code bytes u32       24 fragment code bytes u32
//! 28  cbuf0_bytes u32              32 uniforms u16, textures u16
//! 36  geometry_words u16, instance_words u16
//! 40  vs_first_tag u8, vs_work_regs u8, vs_uniform_regs u8, vs_ubo_count u8
//! 44  fs_first_tag u8, fs_work_regs u8, fs_uniform_regs u8, fs_ubo_count u8
//! 48  fs_flags u8 (bit0=discard, bit1=fragcoord), 0 u8, varyings u16
//! 52  geometry_fields u16, instance_fields u16, packed_attributes u16, reserved [u8; 6]
//! 64  geometry fields (16 B each), instance fields (16 B each),
//!     packed attributes (4 B each: word u16, stream u8, format u8),
//!     varyings (8 B each: slot u16, lanes u8, interp u8, byte_offset u32),
//!     uniforms (24 B each: name u64, offset u32, words u32, block u16, 0 u16, src_offset u32),
//!     textures (20 B each: name u64, slot u32, size_offset u32 or !0, filter u8, wrap u8, 0 u16),
//!     vertex code, fragment code
//! ```

use makepad_os_core::abi::crc32_ieee;
use makepad_os_mali::desc::{FilterMode, WrapMode};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir::IrModule;
use makepad_shader::shader_ir_draw::{build_sass_entries, SassDrawInfo};
use makepad_shader::shader_output::{
    SamplerAddress, SamplerCoord, SamplerFilter, ShaderIoKind, ShaderOutput,
};
use makepad_shader::shader_types::ShaderTypes;
use makepad_shader::uniform_packing::UniformPacking;

use crate::isa::{decode_stream, reg, BundleTag, VaryInterp};
use crate::lower::{compile_draw, has_vertex_pos, CompiledMidgardDraw};
use crate::pack::{PackedAttribute, PackedFormat, PackedStage};

pub const MKPMAL_MAGIC: [u8; 8] = *b"MKPMAL1\0";
pub const MKPMAL_VERSION: u16 = 1;
/// Shader cache ABI. Version 24 accounts for load traffic when trading registers for fewer bundles.
pub const COMPILER_ABI_VERSION: u32 = 24;
pub const MKPMAL_ARCH_T860: u16 = 0x0860;
pub const MKPMAL_HEADER_LEN: usize = 64;
pub const MKPMAL_MAX_CODE_BYTES: usize = 1 << 20;
pub const MKPMAL_MAX_FIELDS: usize = 128;
pub const MKPMAL_MAX_UNIFORMS: usize = 256;
pub const MKPMAL_MAX_TEXTURES: usize = 64;
pub const MKPMAL_MAX_VARYINGS: usize = 64;
pub const MKPMAL_MAX_PACKED_ATTRIBUTES: usize = 64;
/// Reserved prefix at `cbuf0[0..32]` holding `[vp_scale.xyzw, vp_offset.xyzw]` (`r23` & `r22`)
/// for Midgard's vertex-stage NDC -> window-space transform.
pub const VIEWPORT_PREFIX_BYTES: u32 = 32;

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

/// One compiled Midgard shader stage ready to upload into GPU memory and bind in an `RSD`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaliStageBinary {
    pub first_tag: BundleTag,
    pub work_reg_count: u8,
    pub uniform_reg_count: u8,
    pub ubo_count: u8,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub code_bytes: Vec<u8>,
}

impl MaliStageBinary {
    fn of(s: &PackedStage) -> Self {
        Self {
            first_tag: s.first_tag,
            work_reg_count: s.work_reg_count,
            uniform_reg_count: s.uniform_reg_count,
            ubo_count: s.ubo_count,
            uses_discard: s.uses_discard,
            reads_fragcoord: s.reads_fragcoord,
            code_bytes: s.code_bytes.clone(),
        }
    }
}

/// A field in the vertex (stream 0) or instance (stream 1) record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaliField {
    pub name: LiveId,
    pub offset: u16,
    pub words: u16,
}

/// One generic varying slot passed from vertex `ST_VARY_32`/`ST_VARY_16` to fragment `LD_VARY_32`/`LD_VARY_16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaliVarying {
    /// Varying slot (`1..`; slot 0 is `gl_Position`).
    pub slot: u16,
    /// Number of components (`1..=4`).
    pub lanes: u8,
    pub interp: VaryInterp,
    /// `true` for 16-bit half-float varying (`MaliFormat::f16_lanes`, `2 B/lane`).
    pub is_f16: bool,
    /// Byte offset inside the generic varying buffer.
    pub byte_offset: u32,
}

/// One uniform entry packed into `cbuf0` (push uniforms `0..128` + UBO 0 for `>= 128`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaliUniform {
    pub name: LiveId,
    pub offset: u32,
    pub words: u32,
    pub block: u16,
    pub src_offset: u32,
}

/// Coalesced copy from a frame uniform block into `cbuf0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BankCopy {
    pub block: u16,
    pub src: u32,
    pub dst: u32,
    pub bytes: u32,
}

/// One texture slot bound to the Midgard texture/sampler tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaliTexture {
    pub name: LiveId,
    /// Image ordinal in the draw call, shared by every sampler of the same image.
    pub slot: u32,
    /// Optional byte offset in `cbuf0` receiving `[width as f32, height as f32]`.
    pub size_offset: Option<u32>,
    pub filter: FilterMode,
    pub wrap: WrapMode,
}

/// Complete compiled ARM Mali-T860 (Midgard v5) draw shader binary and reflection metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaliDrawBinary {
    pub vertex: MaliStageBinary,
    pub fragment: MaliStageBinary,
    pub geometry_words: u16,
    pub instance_words: u16,
    pub geometry: Vec<MaliField>,
    pub instance: Vec<MaliField>,
    /// Attributes following the `f32` vec4s of both records, in order.
    pub packed_attributes: Vec<PackedAttribute>,
    pub varyings: Vec<MaliVarying>,
    pub cbuf0_bytes: u32,
    pub uniforms: Vec<MaliUniform>,
    pub textures: Vec<MaliTexture>,
}

impl MaliDrawBinary {
    /// Entry point matching Makepad's shader dialect compiler signature.
    pub fn compile_dialect(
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
        Self::compile(output, ir, &DynTypes(types))?.encode()
    }

    /// Compile a Makepad `ShaderOutput` + `IrModule` into a validated [`MaliDrawBinary`].
    pub fn compile(
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &impl ShaderTypes,
    ) -> Result<Self, String> {
        let info = build_sass_entries(output, ir, types)?;
        if !has_vertex_pos(&info) {
            return Err("draw shader does not write vertex_pos".into());
        }
        let draw = compile_draw(ir, &info)?;
        Self::from_compiled(&draw, &info, output, types)
    }

    pub fn from_compiled(
        draw: &CompiledMidgardDraw,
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
                    4 * ty.ty.slots(),
                )),
                ShaderIoKind::ScopeUniform => Some((
                    block::SCOPE,
                    bytes(UniformPacking::Std140.place(&mut scope_slots, ty.ty.slots()))?,
                    4 * ty.ty.slots(),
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
                    Some((from, 0, ty.ty.size_of()))
                }
                _ => None,
            };
        }

        let mut uniforms = Vec::with_capacity(info.uniforms.len());
        for u in &info.uniforms {
            let (from, src_offset, _host_bytes) = sources
                .get(u.io)
                .copied()
                .flatten()
                .ok_or_else(|| format!("uniform io {} missing from output", u.io))?;
            uniforms.push(MaliUniform {
                name: name(u.io)?,
                offset: u.offset + VIEWPORT_PREFIX_BYTES,
                words: u.words,
                block: from,
                src_offset,
            });
        }

        let mut textures = Vec::with_capacity(info.textures.len());
        for (k, t) in info.textures.iter().enumerate() {
            let size_offset = info
                .tex_sizes
                .iter()
                .find(|s| s.0 as usize == k)
                .map(|s| s.1 + VIEWPORT_PREFIX_BYTES);
            let (filter, wrap) = match t.sampler {
                None => (FilterMode::Nearest, WrapMode::ClampToEdge),
                Some(s_idx) => {
                    let s = output
                        .samplers
                        .get(s_idx as usize)
                        .ok_or_else(|| format!("sampler {s_idx} out of range"))?;
                    if s.is_video || s.coord != SamplerCoord::Normalized {
                        return Err("video or pixel-coord samplers unsupported on Midgard".into());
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
            textures.push(MaliTexture {
                name: name(t.io)?,
                slot: output.io.iter().take(t.io).filter(|io| matches!(io.kind, ShaderIoKind::Texture(_))).count() as u32,
                size_offset,
                filter,
                wrap,
            });
        }

        let words_u16 = |n: usize| -> Result<u16, String> {
            u16::try_from(n).map_err(|_| "record word count exceeds u16".into())
        };
        let to_fields = |list: &[makepad_shader::shader_ir_draw::SassField]| -> Result<Vec<MaliField>, String> {
            list.iter()
                .map(|f| {
                    Ok(MaliField {
                        name: name(f.io)?,
                        offset: words_u16(f.offset)?,
                        words: words_u16(f.words)?,
                    })
                })
                .collect()
        };

        // Lay out 4-byte-aligned `f32` varyings first, then 2-byte-aligned `f16` varyings,
        // while keeping `varyings` in hardware slot order (`slot 1, 2, ...`).
        let mut varyings: Vec<MaliVarying> = draw
            .varyings
            .iter()
            .map(|&(slot, lanes, interp, is_f16)| MaliVarying {
                slot,
                lanes,
                interp,
                is_f16,
                byte_offset: 0,
            })
            .collect();
        let mut vary_byte = 0u32;
        for v in &mut varyings {
            if !v.is_f16 {
                v.byte_offset = vary_byte;
                vary_byte += u32::from(v.lanes) * 4;
            }
        }
        for v in &mut varyings {
            if v.is_f16 {
                v.byte_offset = vary_byte;
                vary_byte += u32::from(v.lanes) * 2;
            }
        }

        let bin = Self {
            vertex: MaliStageBinary::of(&draw.vertex),
            fragment: MaliStageBinary::of(&draw.fragment),
            geometry_words: words_u16(info.geometry_words)?,
            instance_words: words_u16(info.instance_words)?,
            geometry: to_fields(&info.geometry)?,
            instance: to_fields(&info.instance)?,
            packed_attributes: draw.packed_attributes.clone(),
            varyings,
            cbuf0_bytes: info.cbuf0_bytes + VIEWPORT_PREFIX_BYTES,
            uniforms,
            textures,
        };
        bin.validate()?;
        Ok(bin)
    }

    /// Total generic varying stride per vertex in bytes (rounded up to 4-byte alignment so
    /// every vertex's `f32` varyings stay 4-byte aligned).
    pub fn varying_stride_bytes(&self) -> u32 {
        let max_end = self
            .varyings
            .iter()
            .map(|v| v.byte_offset + u32::from(v.lanes) * if v.is_f16 { 2 } else { 4 })
            .max()
            .unwrap_or(0);
        max_end.next_multiple_of(4)
    }

    /// Validate all structural, ISA, and bounds invariants before encoding or executing.
    pub fn validate(&self) -> Result<(), String> {
        for (label, s) in [("vertex", &self.vertex), ("fragment", &self.fragment)] {
            if s.code_bytes.is_empty()
                || s.code_bytes.len() % 16 != 0
                || s.code_bytes.len() > MKPMAL_MAX_CODE_BYTES
            {
                return Err(format!("{label}: invalid code size {}", s.code_bytes.len()));
            }
            if s.work_reg_count == 0 || s.work_reg_count > reg::WORK_MAX {
                return Err(format!("{label}: work_reg_count {} out of 1..=16", s.work_reg_count));
            }
            if s.uniform_reg_count > reg::UNIFORM_MAX_REGS {
                return Err(format!(
                    "{label}: uniform_reg_count {} out of 0..=8",
                    s.uniform_reg_count
                ));
            }
            decode_stream(s.first_tag, &s.code_bytes)
                .map_err(|e| format!("{label}: Midgard stream validation failed: {e}"))?;
        }
        if self.geometry.len() > MKPMAL_MAX_FIELDS
            || self.instance.len() > MKPMAL_MAX_FIELDS
            || self.uniforms.len() > MKPMAL_MAX_UNIFORMS
            || self.textures.len() > MKPMAL_MAX_TEXTURES
            || self.varyings.len() > MKPMAL_MAX_VARYINGS
            || self.packed_attributes.len() > MKPMAL_MAX_PACKED_ATTRIBUTES
        {
            return Err("MKPMAL1 table exceeds container limits".into());
        }
        if self.cbuf0_bytes % 4 != 0 {
            return Err("MKPMAL1 cbuf0_bytes must be 4-byte aligned".into());
        }
        for (fields, total) in [(&self.geometry, self.geometry_words), (&self.instance, self.instance_words)] {
            for f in fields {
                if f.words == 0 || u32::from(f.offset) + u32::from(f.words) > u32::from(total) {
                    return Err("MKPMAL1 field outside its record".into());
                }
            }
        }
        for a in &self.packed_attributes {
            let total = match a.stream {
                0 => self.geometry_words,
                1 => self.instance_words,
                _ => return Err("MKPMAL1 packed attribute of an unknown record".into()),
            };
            if a.word >= total {
                return Err("MKPMAL1 packed attribute outside its record".into());
            }
        }
        for v in &self.varyings {
            if !(1..=4).contains(&v.lanes) {
                return Err(format!("MKPMAL1 varying slot {} has invalid lanes {}", v.slot, v.lanes));
            }
            let align = if v.is_f16 { 2 } else { 4 };
            if v.byte_offset % align != 0 {
                return Err(format!(
                    "MKPMAL1 varying slot {} byte_offset {} not {align}-byte aligned",
                    v.slot, v.byte_offset
                ));
            }
        }
        for u in &self.uniforms {
            if usize::from(u.block) >= block::COUNT
                || u.offset % 4 != 0
                || u.src_offset % 4 != 0
                || u.words == 0
                || u64::from(u.offset) + 4 * u64::from(u.words) > u64::from(self.cbuf0_bytes)
            {
                return Err("MKPMAL1 uniform out of cbuf0 bounds".into());
            }
        }
        Ok(())
    }

    /// Coalesced copies filling `cbuf0` from the frame's uniform blocks.
    pub fn bank_copies(&self) -> Vec<BankCopy> {
        let mut order: Vec<&MaliUniform> = self.uniforms.iter().collect();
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

    /// Pack `cbuf0` from the frame's uniform blocks and texture dimensions (`[width, height]`).
    pub fn pack_bank(
        &self,
        copies: &[BankCopy],
        blocks: &[&[u8]; block::COUNT],
        tex_sizes: &[[f32; 2]],
    ) -> Result<Vec<u8>, String> {
        let mut bank = vec![0; self.cbuf0_bytes as usize];
        self.pack_bank_into(copies, blocks, tex_sizes, &mut bank)?;
        Ok(bank)
    }

    /// Fill the cbuf0 prefix of caller-owned storage, including zeroed padding.
    pub fn pack_bank_into(
        &self,
        copies: &[BankCopy],
        blocks: &[&[u8]],
        tex_sizes: &[[f32; 2]],
        dst: &mut [u8],
    ) -> Result<usize, String> {
        let bank = dst.get_mut(..self.cbuf0_bytes as usize).ok_or("short cbuf0 destination")?;
        bank.fill(0);
        for c in copies {
            let src = blocks
                .get(usize::from(c.block))
                .and_then(|b| b.get(c.src as usize..)?.get(..c.bytes as usize))
                .ok_or("uniform block shorter than shader requires")?;
            let dst = bank
                .get_mut(c.dst as usize..)
                .and_then(|b| b.get_mut(..c.bytes as usize))
                .ok_or("uniform copy exceeds cbuf0")?;
            dst.copy_from_slice(src);
        }
        for (t, sz) in self.textures.iter().zip(tex_sizes) {
            if let Some(off) = t.size_offset {
                let o = off as usize;
                if o + 8 <= bank.len() {
                    bank[o..o + 4].copy_from_slice(&sz[0].to_le_bytes());
                    bank[o + 4..o + 8].copy_from_slice(&sz[1].to_le_bytes());
                }
            }
        }
        Ok(bank.len())
    }

    /// Encode this container into its CRC-32-protected `MKPMAL1\0` byte stream.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut b = vec![0u8; MKPMAL_HEADER_LEN];
        for f in self.geometry.iter().chain(&self.instance) {
            b.extend_from_slice(&f.name.0.to_le_bytes());
            b.extend_from_slice(&f.offset.to_le_bytes());
            b.extend_from_slice(&f.words.to_le_bytes());
            b.extend_from_slice(&[0; 4]);
        }
        for a in &self.packed_attributes {
            b.extend_from_slice(&a.word.to_le_bytes());
            b.extend_from_slice(&[a.stream, a.format as u8]);
        }
        for v in &self.varyings {
            b.extend_from_slice(&v.slot.to_le_bytes());
            b.push(v.lanes);
            b.push((v.interp as u8) | (u8::from(v.is_f16) << 7));
            b.extend_from_slice(&v.byte_offset.to_le_bytes());
        }
        for u in &self.uniforms {
            b.extend_from_slice(&u.name.0.to_le_bytes());
            b.extend_from_slice(&u.offset.to_le_bytes());
            b.extend_from_slice(&u.words.to_le_bytes());
            b.extend_from_slice(&u.block.to_le_bytes());
            b.extend_from_slice(&[0; 2]);
            b.extend_from_slice(&u.src_offset.to_le_bytes());
        }
        for t in &self.textures {
            b.extend_from_slice(&t.name.0.to_le_bytes());
            b.extend_from_slice(&t.slot.to_le_bytes());
            b.extend_from_slice(&t.size_offset.unwrap_or(u32::MAX).to_le_bytes());
            let f_byte = match t.filter {
                FilterMode::Nearest => 0u8,
                FilterMode::Linear => 1u8,
            };
            b.extend_from_slice(&[f_byte, t.wrap as u8, 0, 0]);
        }
        b.extend_from_slice(&self.vertex.code_bytes);
        b.extend_from_slice(&self.fragment.code_bytes);

        let total = u32::try_from(b.len()).map_err(|_| "MKPMAL1 container exceeds 4 GiB")?;
        b[0..8].copy_from_slice(&MKPMAL_MAGIC);
        b[8..10].copy_from_slice(&MKPMAL_VERSION.to_le_bytes());
        b[10..12].copy_from_slice(&MKPMAL_ARCH_T860.to_le_bytes());
        b[16..20].copy_from_slice(&total.to_le_bytes());
        b[20..24].copy_from_slice(&(self.vertex.code_bytes.len() as u32).to_le_bytes());
        b[24..28].copy_from_slice(&(self.fragment.code_bytes.len() as u32).to_le_bytes());
        b[28..32].copy_from_slice(&self.cbuf0_bytes.to_le_bytes());
        b[32..34].copy_from_slice(&(self.uniforms.len() as u16).to_le_bytes());
        b[34..36].copy_from_slice(&(self.textures.len() as u16).to_le_bytes());
        b[36..38].copy_from_slice(&self.geometry_words.to_le_bytes());
        b[38..40].copy_from_slice(&self.instance_words.to_le_bytes());
        b[40] = self.vertex.first_tag as u8;
        b[41] = self.vertex.work_reg_count;
        b[42] = self.vertex.uniform_reg_count;
        b[43] = self.vertex.ubo_count;
        b[44] = self.fragment.first_tag as u8;
        b[45] = self.fragment.work_reg_count;
        b[46] = self.fragment.uniform_reg_count;
        b[47] = self.fragment.ubo_count;
        b[48] = u8::from(self.fragment.uses_discard) | (u8::from(self.fragment.reads_fragcoord) << 1);
        b[49] = 0;
        b[50..52].copy_from_slice(&(self.varyings.len() as u16).to_le_bytes());
        b[52..54].copy_from_slice(&(self.geometry.len() as u16).to_le_bytes());
        b[54..56].copy_from_slice(&(self.instance.len() as u16).to_le_bytes());
        b[56..58].copy_from_slice(&(self.packed_attributes.len() as u16).to_le_bytes());
        let crc = crc32_ieee(&b[16..]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(b)
    }

    /// Decode and validate a `MKPMAL1\0` container.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < MKPMAL_HEADER_LEN {
            return Err("truncated MKPMAL1 header".into());
        }
        if bytes[0..8] != MKPMAL_MAGIC {
            return Err("not an MKPMAL1 container".into());
        }
        let ver = u16::from_le_bytes([bytes[8], bytes[9]]);
        let arch = u16::from_le_bytes([bytes[10], bytes[11]]);
        if ver != MKPMAL_VERSION || arch != MKPMAL_ARCH_T860 {
            return Err(format!("unsupported MKPMAL1 version={ver} arch={arch:#x}"));
        }
        let crc = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let total = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        if total != bytes.len() {
            return Err("MKPMAL1 total length mismatch".into());
        }
        if crc != crc32_ieee(&bytes[16..]) {
            return Err("MKPMAL1 CRC-32 mismatch".into());
        }
        if bytes[58..64].iter().any(|&x| x != 0) || bytes[49] != 0 {
            return Err("nonzero reserved MKPMAL1 header bytes".into());
        }

        let vs_len = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        let fs_len = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        let cbuf0_bytes = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let uniform_count = u16::from_le_bytes([bytes[32], bytes[33]]) as usize;
        let texture_count = u16::from_le_bytes([bytes[34], bytes[35]]) as usize;
        let geometry_words = u16::from_le_bytes([bytes[36], bytes[37]]);
        let instance_words = u16::from_le_bytes([bytes[38], bytes[39]]);
        let vs_first_tag = BundleTag::from_u8(bytes[40]).ok_or("invalid vs first_tag")?;
        let (vs_work_regs, vs_uni_regs, vs_ubos) = (bytes[41], bytes[42], bytes[43]);
        let fs_first_tag = BundleTag::from_u8(bytes[44]).ok_or("invalid fs first_tag")?;
        let (fs_work_regs, fs_uni_regs, fs_ubos) = (bytes[45], bytes[46], bytes[47]);
        let fs_flags = bytes[48];
        let varying_count = u16::from_le_bytes([bytes[50], bytes[51]]) as usize;
        let geom_count = u16::from_le_bytes([bytes[52], bytes[53]]) as usize;
        let inst_count = u16::from_le_bytes([bytes[54], bytes[55]]) as usize;
        let packed_count = u16::from_le_bytes([bytes[56], bytes[57]]) as usize;

        if vs_len > MKPMAL_MAX_CODE_BYTES
            || fs_len > MKPMAL_MAX_CODE_BYTES
            || uniform_count > MKPMAL_MAX_UNIFORMS
            || texture_count > MKPMAL_MAX_TEXTURES
            || varying_count > MKPMAL_MAX_VARYINGS
            || geom_count > MKPMAL_MAX_FIELDS
            || inst_count > MKPMAL_MAX_FIELDS
            || packed_count > MKPMAL_MAX_PACKED_ATTRIBUTES
        {
            return Err("MKPMAL1 table count exceeds limits".into());
        }

        let mut at = MKPMAL_HEADER_LEN;
        let take = |at: &mut usize, n: usize| -> Result<&[u8], String> {
            let end = at.checked_add(n).filter(|&e| e <= bytes.len()).ok_or("truncated MKPMAL1")?;
            let s = &bytes[*at..end];
            *at = end;
            Ok(s)
        };

        let read_fields = |count: usize, at: &mut usize| -> Result<Vec<MaliField>, String> {
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                let s = take(at, 16)?;
                if s[12..16] != [0; 4] {
                    return Err("nonzero reserved field bytes".into());
                }
                v.push(MaliField {
                    name: LiveId(u64::from_le_bytes(s[0..8].try_into().unwrap())),
                    offset: u16::from_le_bytes([s[8], s[9]]),
                    words: u16::from_le_bytes([s[10], s[11]]),
                });
            }
            Ok(v)
        };

        let geometry = read_fields(geom_count, &mut at)?;
        let instance = read_fields(inst_count, &mut at)?;

        let mut packed_attributes = Vec::with_capacity(packed_count);
        for _ in 0..packed_count {
            let s = take(&mut at, 4)?;
            let format = match s[3] {
                0 => PackedFormat::Rg16F,
                1 => PackedFormat::Rgba8Unorm,
                _ => return Err("unknown MKPMAL1 packed attribute format".into()),
            };
            packed_attributes.push(PackedAttribute { stream: s[2], word: u16::from_le_bytes([s[0], s[1]]), format });
        }

        let mut varyings = Vec::with_capacity(varying_count);
        for _ in 0..varying_count {
            let s = take(&mut at, 8)?;
            if (s[3] & !0x83) != 0 {
                return Err(format!("invalid MKPMAL1 varying flags {:#04x}", s[3]));
            }
            let raw_interp = s[3] & 0x03;
            if raw_interp > 2 {
                return Err(format!("invalid MKPMAL1 varying interp {raw_interp}"));
            }
            let lanes = s[2];
            if !(1..=4).contains(&lanes) {
                return Err(format!("invalid MKPMAL1 varying lanes {lanes}"));
            }
            varyings.push(MaliVarying {
                slot: u16::from_le_bytes([s[0], s[1]]),
                lanes,
                interp: VaryInterp::from_u8(raw_interp),
                is_f16: (s[3] & 0x80) != 0,
                byte_offset: u32::from_le_bytes(s[4..8].try_into().unwrap()),
            });
        }

        let mut uniforms = Vec::with_capacity(uniform_count);
        for _ in 0..uniform_count {
            let s = take(&mut at, 24)?;
            if s[18..20] != [0; 2] {
                return Err("nonzero reserved uniform bytes".into());
            }
            uniforms.push(MaliUniform {
                name: LiveId(u64::from_le_bytes(s[0..8].try_into().unwrap())),
                offset: u32::from_le_bytes(s[8..12].try_into().unwrap()),
                words: u32::from_le_bytes(s[12..16].try_into().unwrap()),
                block: u16::from_le_bytes([s[16], s[17]]),
                src_offset: u32::from_le_bytes(s[20..24].try_into().unwrap()),
            });
        }

        let mut textures = Vec::with_capacity(texture_count);
        for _ in 0..texture_count {
            let s = take(&mut at, 20)?;
            if s[18..20] != [0; 2] {
                return Err("nonzero reserved texture bytes".into());
            }
            let size_raw = u32::from_le_bytes(s[12..16].try_into().unwrap());
            let filter = match s[16] {
                0 => FilterMode::Nearest,
                1 => FilterMode::Linear,
                _ => return Err("unknown MKPMAL1 filter".into()),
            };
            let wrap = match s[17] {
                0x8 => WrapMode::Repeat,
                0x9 => WrapMode::ClampToEdge,
                0xB => WrapMode::ClampToBorder,
                0xC => WrapMode::MirroredRepeat,
                _ => return Err("unknown MKPMAL1 wrap mode".into()),
            };
            textures.push(MaliTexture {
                name: LiveId(u64::from_le_bytes(s[0..8].try_into().unwrap())),
                slot: u32::from_le_bytes(s[8..12].try_into().unwrap()),
                size_offset: (size_raw != u32::MAX).then_some(size_raw),
                filter,
                wrap,
            });
        }

        let vs_code = take(&mut at, vs_len)?.to_vec();
        let fs_code = take(&mut at, fs_len)?.to_vec();
        if at != bytes.len() {
            return Err("trailing bytes in MKPMAL1 container".into());
        }

        let bin = Self {
            vertex: MaliStageBinary {
                first_tag: vs_first_tag,
                work_reg_count: vs_work_regs,
                uniform_reg_count: vs_uni_regs,
                ubo_count: vs_ubos,
                uses_discard: false,
                reads_fragcoord: false,
                code_bytes: vs_code,
            },
            fragment: MaliStageBinary {
                first_tag: fs_first_tag,
                work_reg_count: fs_work_regs,
                uniform_reg_count: fs_uni_regs,
                ubo_count: fs_ubos,
                uses_discard: fs_flags & 1 != 0,
                reads_fragcoord: fs_flags & 2 != 0,
                code_bytes: fs_code,
            },
            geometry_words,
            instance_words,
            geometry,
            instance,
            packed_attributes,
            varyings,
            cbuf0_bytes,
            uniforms,
            textures,
        };
        bin.validate()?;
        Ok(bin)
    }
}
