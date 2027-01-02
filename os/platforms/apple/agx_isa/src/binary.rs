//! MKPAGX1 stores a checksummed little-endian draw descriptor followed by
//! 128-byte-aligned vertex and fragment executables. All offsets in the
//! reflection tables are in words. The USC binds 64-bit pointers at du0
//! (geometry), du2 (instances) and du4 (packed uniforms, both stages).
use crate::{apple9_lower::frag_coord_z_coefficient, encode::TileFormat, lower};
use makepad_os_core::abi::crc32_ieee;
use makepad_shader::{
    makepad_live_id::LiveId, shader_ids::ShaderTypeId, shader_backend::ShaderBackend, shader_ir::{ir_uniform_layout, IrGlobalKind, IrIo, IrModule},
    shader_ir_draw::{build_sass_entries, SassDrawInfo, SassField, SassInterp, SASS_ATTR_GENERIC, SASS_ATTR_POSITION},
    shader_output::{SamplerAddress, SamplerCoord, SamplerFilter, ShaderIoKind, ShaderOutput, ShaderSampler},
    shader_schema::{ShaderTypeData, ShaderTypeKind}, shader_types::ShaderTypes, uniform_packing::UniformPacking,
};

/// The uniform blocks of a draw. A SPIR-V program reads any of the HAL's custom buffers, a
/// `ShaderOutput` only the first [`block::UBUFS`].
pub mod block {
    pub use makepad_os_amd_isa::binary::block::{DRAW_CALL, DRAW_LIST, DYN, PASS, SCOPE, UBUF0, UBUFS};
    /// The five blocks of every draw and `pipeline_binding::MAX_CUSTOM_BUFFERS` custom ones.
    pub const COUNT: usize = UBUF0 as usize + 32;
}

/// Word indices of the three 64-bit USC pointers (AGX2).
pub const GEOMETRY_BASE: u8 = 0;
pub const INSTANCE_BASE: u8 = 2;
pub const UNIFORM_BASE: u8 = 4;
/// Apple9 256-byte graphics launch root-table binding indices (`roots[0..1]` are textures/samplers).
pub const APPLE9_GEOMETRY_BINDING: u8 = 2;
pub const APPLE9_INSTANCE_BINDING: u8 = 3;
pub const APPLE9_UNIFORM_BINDING: u8 = 4;
pub const MAGIC: [u8; 8] = *b"MKPAGX1\0";
pub const VERSION: u16 = 1;
pub const VERSION_APPLE9: u16 = 4;
pub const G16G: u16 = 0x8132;
pub const COMPILER_ABI_VERSION: u32 = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AgxArch { Agx2 = 0, #[default] Apple9 = 1 }

/// Blend factor, numbered as the HAL's `RenderStateDesc::blend_params` codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlendFactor {
    Zero, One, Src, OneMinusSrc, SrcAlpha, OneMinusSrcAlpha, Dst, OneMinusDst,
    DstAlpha, OneMinusDstAlpha, SrcAlphaSaturated, Constant, OneMinusConstant,
}

/// Blend operation, numbered as the HAL's `blend_params` codes. `Min` and `Max` ignore the factors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlendOp { Add, Subtract, ReverseSubtract, Min, Max }

/// `op(src * src_factor, dst * dst_factor)` for one channel group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlendEquation { pub src: BlendFactor, pub dst: BlendFactor, pub op: BlendOp }

/// Fixed-function blend state the fragment export emulates through the tilebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blend { pub color: BlendEquation, pub alpha: BlendEquation }

impl Blend {
    pub const PREMULTIPLIED: Self = Self::uniform(BlendFactor::One, BlendFactor::OneMinusSrcAlpha, BlendOp::Add);
    pub const STRAIGHT: Self = Self {
        color: BlendEquation { src: BlendFactor::SrcAlpha, dst: BlendFactor::OneMinusSrcAlpha, op: BlendOp::Add },
        alpha: BlendEquation { src: BlendFactor::One, dst: BlendFactor::OneMinusSrcAlpha, op: BlendOp::Add },
    };
    /// The HAL's `pipeline_blend::ADD`.
    pub const ADD: Self = Self::uniform(BlendFactor::One, BlendFactor::One, BlendOp::Add);
    /// The HAL's `pipeline_blend::MAX`.
    pub const MAX: Self = Self::uniform(BlendFactor::One, BlendFactor::One, BlendOp::Max);

    pub const fn uniform(src: BlendFactor, dst: BlendFactor, op: BlendOp) -> Self {
        let eq = BlendEquation { src, dst, op };
        Self { color: eq, alpha: eq }
    }

    /// From `[src_color, dst_color, op_color, src_alpha, dst_alpha, op_alpha]` HAL codes.
    pub fn from_hal(p: [u8; 6]) -> Result<Self, String> {
        use BlendFactor::*;
        const FACTORS: [BlendFactor; 13] = [Zero, One, Src, OneMinusSrc, SrcAlpha, OneMinusSrcAlpha, Dst, OneMinusDst,
            DstAlpha, OneMinusDstAlpha, SrcAlphaSaturated, Constant, OneMinusConstant];
        const OPS: [BlendOp; 5] = [BlendOp::Add, BlendOp::Subtract, BlendOp::ReverseSubtract, BlendOp::Min, BlendOp::Max];
        let factor = |v: u8| FACTORS.get(usize::from(v)).copied().ok_or_else(|| format!("invalid blend factor {v}"));
        let op = |v: u8| OPS.get(usize::from(v)).copied().ok_or_else(|| format!("invalid blend op {v}"));
        Ok(Self {
            color: BlendEquation { src: factor(p[0])?, dst: factor(p[1])?, op: op(p[2])? },
            alpha: BlendEquation { src: factor(p[3])?, dst: factor(p[4])?, op: op(p[5])? },
        })
    }

    pub fn to_hal(self) -> [u8; 6] {
        let (c, a) = (self.color, self.alpha);
        [c.src as u8, c.dst as u8, c.op as u8, a.src as u8, a.dst as u8, a.op as u8]
    }
}

/// MKPAGX1 blend tag: the common states by name, any other as its six HAL codes.
fn blend_tag(blend: Option<Blend>) -> u8 {
    match blend {
        None => 0,
        Some(Blend::PREMULTIPLIED) => 1,
        Some(Blend::STRAIGHT) => 2,
        Some(_) => 3,
    }
}

/// One colour attachment as a fragment export writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorTarget {
    pub format: TileFormat,
    /// `None` writes the shader output as is.
    pub blend: Option<Blend>,
    /// RGBA channel write mask (bits 0..3).
    pub write_mask: u8,
}

impl ColorTarget {
    /// The export reads its destination back to blend or to keep masked channels.
    pub fn reads_tile(&self) -> bool {
        let mask = self.write_mask & 0xf;
        mask != 0 && (self.blend.is_some() || mask != 0xf)
    }
}

/// Compile-time description of every colour target (export target `i` sits after the words of
/// targets `0..i`). `AgxDrawBinary::fragment_variant` re-links exports for other targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawOptions { pub blend: Option<Blend>, pub format: TileFormat, pub arch: AgxArch }

impl Default for DrawOptions {
    fn default() -> Self { Self { blend: Some(Blend::PREMULTIPLIED), format: TileFormat::default(), arch: AgxArch::default() } }
}

impl DrawOptions {
    pub fn target(&self) -> ColorTarget { ColorTarget { format: self.format, blend: self.blend, write_mask: 0xf } }
}

/// Byte range `at..end` of an Apple9 fragment stage that blends, packs and stores the colour
/// output of `target` (already in `r7..r10`); everything around it is target independent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Export { pub target: u8, pub at: u32, pub end: u32 }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgxStage {
    pub code: Vec<u8>,
    pub registers: u8,
    pub uses_discard: bool,
    pub uses_derivatives: bool,
    pub publication_count: u16,
    pub scratch_bytes: u16,
    /// Apple9 fragment colour exports, in code order.
    pub exports: Vec<Export>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field { pub name: LiveId, pub offset: u32, pub words: u32 }

/// A contiguous run of host words to copy into the packed uniform bank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uniform { pub field: Field, pub block: u16, pub source: u32 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Texture {
    pub name: LiveId,
    /// Texture and sampler USC descriptors are paired at this slot.
    pub slot: u8,
    pub sampler: ShaderSampler,
    pub size_offset: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Interpolation { Flat = 0, Linear = 3, Perspective = 7 }

/// CF0 receives reciprocal W from position.w. Generic slots are absolute
/// vertex st_var indices (the four position words precede user varyings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CFBinding {
    pub uv_slot: u8, pub coefficient: u8, pub count: u8, pub interpolation: Interpolation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UscPointer {
    pub first_half: u8, pub half_count: u8, pub vertex: bool, pub fragment: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgxDrawBinary {
    pub options: DrawOptions,
    pub vertex: AgxStage,
    pub fragment: AgxStage,
    pub geometry_words: u32,
    pub instance_words: u32,
    pub uniform_words: u32,
    pub geometry: Vec<Field>,
    pub instances: Vec<Field>,
    pub uniforms: Vec<Uniform>,
    pub textures: Vec<Texture>,
    pub coefficients: Vec<CFBinding>,
    /// Apple9 CF slot the fragment shader iterates for `FragCoord.z`; the driver binds
    /// `FragCoord.z` there and sets the PPP `reads_z` bit.
    pub frag_coord_z: Option<u8>,
    /// What `textures` read, slot by slot, in a program that came as SPIR-V. Its samplers come
    /// with each draw. `None` for a compiled binary, whose slots are the draw's texture indices.
    pub spirv: Option<Vec<SpirvTexture>>,
}

/// The draw's texture and sampler that one slot of a SPIR-V program reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpirvTexture {
    pub texture: u8,
    /// `None` for a texture whose size or texels alone are read.
    pub sampler: Option<u8>,
}

struct Types<'a>(&'a dyn ShaderTypes);
impl ShaderTypes for Types<'_> {
    fn type_data(&self, ty: ShaderTypeId) -> &ShaderTypeData { self.0.type_data(ty) }
}

#[derive(Clone, Copy)]
pub(crate) enum DrawSource<'a> {
    Hal(&'a ShaderOutput, &'a dyn ShaderTypes),
    Vulkan,
    /// Globals carry their HAL bindings (see [`crate::spirv_draw`]).
    Spirv,
}

impl AgxDrawBinary {
    pub fn compile_dialect(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
        Self::compile(output, ir, types, DrawOptions::default())?.encode()
    }

    pub fn compile(output: &ShaderOutput, ir: &IrModule, types: &dyn ShaderTypes, options: DrawOptions) -> Result<Self, String> {
        if output.has_errors { return Err(output.errors.join("\n")); }
        let mut ir = ir.clone();
        let info = build_sass_entries(output, &mut ir, &Types(types))?;
        Self::compile_entries(&ir, &info, options, DrawSource::Hal(output, types))
    }

    pub(crate) fn compile_entries(ir: &IrModule, info: &SassDrawInfo, options: DrawOptions, source: DrawSource<'_>) -> Result<Self, String> {
        if info.fs_out.is_empty() || info.fs_out.iter().any(|lane| lane.addr >= 16) {
            return Err("G16G draw requires a single color output at target zero".into());
        }
        let fields = |list: &[SassField]| list.iter().map(|f| Field {
            name: match source {
                DrawSource::Hal(output, _) => output.io[f.io].name,
                DrawSource::Vulkan | DrawSource::Spirv => LiveId::from_str_num("_mp_attr", f.io as u64),
            },
            offset: f.offset as u32, words: f.words as u32,
        }).collect();

        let mut apple9_varyings = Vec::<(u8, u8)>::new();
        let mut coefficients = Vec::<CFBinding>::new();
        match options.arch {
            AgxArch::Agx2 => {
                for l in info.varyings.iter().filter(|l| l.addr >= SASS_ATTR_GENERIC) {
                    let lane = u8::try_from((l.addr - SASS_ATTR_GENERIC) / 4).map_err(|_| "AGX varying overflow")?;
                    let interpolation = match l.interp {
                        SassInterp::Perspective => Interpolation::Perspective,
                        SassInterp::Flat => Interpolation::Flat,
                        SassInterp::ScreenLinear => Interpolation::Linear,
                    };
                    if let Some(c) = coefficients.last_mut() {
                        if c.interpolation == interpolation && c.count < 4 && c.coefficient + c.count == lane + 1 {
                            c.count += 1;
                            continue;
                        }
                    }
                    coefficients.push(CFBinding { uv_slot: lane + 4, coefficient: lane + 1, count: 1, interpolation });
                }
            }
            AgxArch::Apple9 => {
                // Apple9 packs user varyings contiguously from UVS 4 in exact PPP+4 group order:
                // group 0 = Perspective (smooth), group 1 = Flat, group 2 = Linear (noperspective).
                let mut lanes: Vec<(u8, u8, Interpolation)> = Vec::new();
                for l in info.varyings.iter().filter(|l| l.addr >= SASS_ATTR_GENERIC) {
                    let lane = u8::try_from((l.addr - SASS_ATTR_GENERIC) / 4).map_err(|_| "AGX varying overflow")?;
                    let (group, interpolation) = match l.interp {
                        SassInterp::Perspective => (0u8, Interpolation::Perspective),
                        SassInterp::Flat => (1u8, Interpolation::Flat),
                        SassInterp::ScreenLinear => (2u8, Interpolation::Linear),
                    };
                    lanes.push((group, lane, interpolation));
                }
                lanes.sort_by_key(|&(group, lane, _)| (group, lane));
                for (idx, &(_, lane, interpolation)) in lanes.iter().enumerate() {
                    let packed = u8::try_from(idx).map_err(|_| "Apple9 varying overflow")?;
                    apple9_varyings.push((lane, packed));
                    if let Some(c) = coefficients.last_mut() {
                        if c.interpolation == interpolation && c.count < 4 && c.coefficient + c.count == packed + 1 {
                            c.count += 1;
                            continue;
                        }
                    }
                    coefficients.push(CFBinding { uv_slot: packed + 4, coefficient: packed + 1, count: 1, interpolation });
                }
            }
        }
        if coefficients.iter().any(|c| c.interpolation == Interpolation::Perspective) {
            coefficients.insert(0, CFBinding { uv_slot: 3, coefficient: 0, count: 1, interpolation: Interpolation::Linear });
        }
        // A declared fragment position may read z; xy-only readers get an unused binding.
        let reads_z = info.varyings.iter().any(|l| l.addr == SASS_ATTR_POSITION + 8
            && matches!(ir.globals[l.global as usize].kind, IrGlobalKind::Io(IrIo::FragmentPosition)));
        let frag_coord_z = if options.arch == AgxArch::Apple9 && reads_z {
            Some(frag_coord_z_coefficient(&apple9_varyings)?)
        } else {
            None
        };

        let mut textures = Vec::new();
        for (i, t) in info.textures.iter().enumerate() {
            let (name, sampler) = match source {
                DrawSource::Hal(output, _) => (output.io[t.io].name, match t.sampler {
                    Some(index) => *output.samplers.get(index as usize).ok_or("missing AGX sampler")?,
                    None => ShaderSampler::default(),
                }),
                // The actual sampler comes when a draw binds it.
                DrawSource::Vulkan | DrawSource::Spirv => (ir.globals[t.global as usize].name, ShaderSampler::default()),
            };
            if sampler.is_video || sampler.compare { return Err("AGX draw requires a color sampler".into()); }
            textures.push(Texture { name, slot: u8::try_from(i).map_err(|_| "too many AGX textures")?,
                size_offset: info.tex_sizes.iter().find(|s| s.0 as usize == i).map(|s| s.1 / 4), sampler });
        }

        let (mut dyn_cursor, mut scope_cursor, mut custom) = (0, 0, block::UBUF0);
        let mut uniforms = Vec::new();
        for u in &info.uniforms {
            let (name, block, offsets) = match source {
                DrawSource::Vulkan => {
                    // VkExec has already packed UBOs and push constants into one tight bank.
                    let offset = u.offset / 4;
                    let field = Field { name: ir.globals[u.global as usize].name, offset, words: u.words };
                    uniforms.push(Uniform { field, block: block::DYN, source: offset });
                    continue;
                }
                DrawSource::Spirv => {
                    let g = &ir.globals[u.global as usize];
                    let block = g.binding.and_then(|b| u16::try_from(b).ok()).ok_or("uniform block without a binding")?;
                    let lanes = ir_uniform_layout(ir, g.ty, ShaderBackend::Wgsl).lanes;
                    (g.name, block, lanes.into_iter().map(|l| l as u32).collect::<Vec<_>>())
                }
                DrawSource::Hal(output, types) => {
                    let io = &output.io[u.io];
                    let ty = types.type_data(io.ty);
                    let (block, source) = match io.kind {
                        ShaderIoKind::Uniform => (block::DYN, UniformPacking::Std140.place(&mut dyn_cursor, ty.ty.slots())),
                        ShaderIoKind::ScopeUniform => (block::SCOPE, UniformPacking::Std140.place(&mut scope_cursor, ty.ty.slots())),
                        ShaderIoKind::UniformBuffer => {
                            let block = [("DrawPassUniforms", "draw_pass"), ("DrawCallUniforms", "draw_call"), ("DrawListUniforms", "draw_list")]
                                .iter().position(|(t,f)| ty.name == Some(LiveId::from_str(t)) || io.name == LiveId::from_str(f));
                            let index = if let Some(i) = block { i as u16 } else {
                                let i = custom;
                                if custom >= block::UBUF0 + block::UBUFS { return Err("draw exceeds the HAL custom uniform block table".into()); }
                                custom += 1;
                                i
                            };
                            (index, 0)
                        }
                        _ => return Err("invalid uniform source".into()),
                    };
                    let mut offsets = Vec::new();
                    host_words(&ty.ty, 4 * source, &mut offsets)?;
                    (io.name, block, offsets)
                }
            };
            if offsets.len() != u.words as usize { return Err(format!("uniform {name} has inconsistent host and IR layouts")); }
            for (i, source) in offsets.into_iter().enumerate() {
                let offset = u.offset / 4 + i as u32;
                if let Some(Uniform { field, block: prev, source: src }) = uniforms.last_mut() {
                    if *prev == block && field.name == name && *src + field.words == source && field.offset + field.words == offset {
                        field.words += 1;
                        continue;
                    }
                }
                uniforms.push(Uniform { field: Field { name, offset, words: 1 }, block, source });
            }
        }
        let vertex = lower::stage(ir, info, true, options, &apple9_varyings)
            .map_err(|e| format!("AGX vertex: {e}"))?;
        let fragment = lower::stage(ir, info, false, options, &apple9_varyings)
            .map_err(|e| format!("AGX fragment: {e}"))?;
        let bin = Self { vertex, fragment, options, geometry_words: info.geometry_words as u32,
            instance_words: info.instance_words as u32, uniform_words: info.cbuf0_bytes / 4,
            geometry: fields(&info.geometry), instances: fields(&info.instance), uniforms, coefficients, textures, frag_coord_z, spirv: None };
        bin.validate()?;
        Ok(bin)
    }

    /// Number of 32-bit words in the vertex output, including clip-space xyzw.
    pub fn vertex_output_words(&self) -> u16 {
        self.coefficients.iter().map(|c| u16::from(c.uv_slot) + u16::from(c.count)).max().unwrap_or(4).max(4)
    }

    /// Register count for the linked fragment coefficient table.
    pub fn coefficient_registers(&self) -> u16 {
        self.coefficients.iter().map(|c| u16::from(c.coefficient) + u16::from(c.count)).max().unwrap_or(0)
    }

    /// Apple9 fragment code re-linked for `targets` (`targets[i]` is export target `i`), or `None`
    /// when every export already matches. A changed export is rewritten in place when it fits and
    /// otherwise jumps to a tail past the body that runs it and jumps back.
    pub fn fragment_variant(&self, targets: &[ColorTarget]) -> Result<Option<Vec<u8>>, String> {
        if self.options.arch != AgxArch::Apple9 { return Err("AGX2 draws have no fragment variants".into()); }
        let compiled = self.options.target();
        let mut words = Vec::with_capacity(targets.len());
        let mut sum = 0u8;
        for t in targets {
            words.push(sum);
            sum = sum.checked_add(t.format.words()).ok_or("too many Apple9 colour targets")?;
        }
        let mut changed = Vec::new();
        for e in &self.fragment.exports {
            let t = usize::from(e.target);
            let (&target, &word) = targets.get(t).zip(words.get(t)).ok_or("draw exports a colour target the pass lacks")?;
            if target != compiled || word != e.target * compiled.format.words() {
                changed.push((e, target, word));
            }
        }
        if changed.is_empty() { return Ok(None); }
        let mut code = apple9_body(&self.fragment.code)?.to_vec();
        let mut tails = Vec::new();
        for (e, target, word) in changed {
            let (at, end) = (e.at as usize, e.end as usize);
            let mut export = Vec::new();
            crate::apple9_lower::emit_color_export(&mut export, &target, word, self.fragment.uses_discard)?;
            if export.len() <= end - at {
                code[at..at + export.len()].copy_from_slice(&export);
                fill_nops(&mut code[at + export.len()..end]);
            } else if end - at < APPLE9_JUMP_BYTES {
                return Err("Apple9 colour export too short to re-link".into());
            } else {
                tails.push((at, end, export));
            }
        }
        if !tails.is_empty() {
            // The body and every branch to its end run on into the HALT past the tails.
            let skip = code.len();
            code.extend([0; APPLE9_JUMP_BYTES]);
            for (at, end, export) in tails {
                let tail = code.len();
                code[at..at + APPLE9_JUMP_BYTES].copy_from_slice(&apple9_jump(at, tail)?);
                fill_nops(&mut code[at + APPLE9_JUMP_BYTES..end]);
                code.extend(export);
                let back = code.len();
                code.extend(apple9_jump(back, end)?);
            }
            let halt = code.len();
            code[skip..skip + APPLE9_JUMP_BYTES].copy_from_slice(&apple9_jump(skip, halt)?);
        }
        code.extend(apple_agx::apple9::isa::encode_halt());
        let padded = (code.len() + apple_agx::apple9::isa::APPLE9_PREFETCH_PAD_BYTES).next_multiple_of(128);
        while code.len() < padded { code.extend(APPLE9_PAD); }
        apple_agx::apple9::isa::validate_apple9_stage(&code).map_err(String::from)?;
        Ok(Some(code))
    }

    pub fn usc_pointers(&self) -> impl Iterator<Item=UscPointer> {
        [(GEOMETRY_BASE, self.geometry_words), (INSTANCE_BASE, self.instance_words), (UNIFORM_BASE, self.uniform_words)].into_iter()
            .filter(|&(_, words)| words != 0).map(|(base, _)| UscPointer {
                first_half: base * 2, half_count: 4, vertex: true, fragment: base == UNIFORM_BASE,
            })
    }

    /// Fill the du4 bank from the HAL's uniform blocks and bound image sizes.
    /// Offsets and block lengths are in 32-bit words. Dimension words are f32.
    pub fn pack_uniforms(&self, blocks: &[&[u32]], sizes: &[[u32; 2]], dst: &mut [u32]) -> Result<(), String> {
        let bank = dst.get_mut(..self.uniform_words as usize).ok_or("short AGX uniform bank")?;
        for u in &self.uniforms {
            check_field(&u.field, self.uniform_words)?;
            let end = u.source.checked_add(u.field.words).ok_or("uniform source overflow")?;
            if blocks.get(usize::from(u.block)).is_none_or(|b| b.len() < end as usize) {
                return Err(format!("short AGX uniform block {}", u.block));
            }
        }
        for t in &self.textures {
            if let Some(o) = t.size_offset {
                if usize::from(t.slot) >= sizes.len() || o.checked_add(2).is_none_or(|n| n > self.uniform_words) {
                    return Err("missing AGX texture dimensions or invalid bank offset".into());
                }
            }
        }
        bank.fill(0);
        for u in &self.uniforms {
            let n = u.field.words as usize;
            let (src, dst) = (u.source as usize, u.field.offset as usize);
            bank[dst..dst+n].copy_from_slice(&blocks[usize::from(u.block)][src..src+n]);
        }
        for t in &self.textures {
            if let Some(o) = t.size_offset {
                bank[o as usize..o as usize+2].copy_from_slice(&sizes[t.slot as usize].map(|v| (v as f32).to_bits()));
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        let max_regs = match self.options.arch {
            AgxArch::Agx2 => 128u8,
            AgxArch::Apple9 => apple_agx::apple9::isa::APPLE9_GPR_COUNT,
        };
        for s in [&self.vertex, &self.fragment] {
            if s.registers == 0 || s.registers > max_regs || s.code.is_empty() || s.code.len() % 128 != 0 {
                return Err("invalid AGX stage size or register count".into());
            }
            match self.options.arch {
                AgxArch::Agx2 => {
                    if s.publication_count != 0 || s.scratch_bytes != 0 {
                        return Err("AGX2 stage cannot carry Apple9 publication or scratch metadata".into());
                    }
                    crate::encode::validate_stage(&s.code)?;
                }
                AgxArch::Apple9 => {
                    if s.publication_count > apple_agx::apple9::isa::APPLE9_PUB_COUNT {
                        return Err("Apple9 stage publication count overflow".into());
                    }
                    if s.scratch_bytes > 32768 || (s.scratch_bytes & 15) != 0 {
                        return Err("Apple9 stage scratch size invalid".into());
                    }
                    apple_agx::apple9::isa::validate_apple9_stage(&s.code).map_err(String::from)?;
                }
            }
        }
        if self.vertex.uses_discard || self.vertex.uses_derivatives || !self.vertex.exports.is_empty() {
            return Err("fragment-only op in AGX vertex stage".into());
        }
        let mut last = 0;
        for e in &self.fragment.exports {
            if self.options.arch != AgxArch::Apple9 || e.target >= 8 || e.at < last || e.end <= e.at
                || e.at % 2 != 0 || e.end % 2 != 0 || e.end as usize > self.fragment.code.len() {
                return Err("invalid Apple9 colour export".into());
            }
            last = e.end;
        }
        for (fields, count) in [(&self.geometry, self.geometry_words), (&self.instances, self.instance_words)] {
            for f in fields { check_field(f, count)?; }
        }
        let mut last = 0;
        for u in &self.uniforms {
            check_field(&u.field, self.uniform_words)?;
            if usize::from(u.block) >= block::COUNT { return Err("invalid HAL uniform block".into()); }
            if u.field.offset < last || u.source.checked_add(u.field.words).is_none() {
                return Err("overlapping or overflowing uniform copy".into());
            }
            last = u.field.offset + u.field.words;
        }
        for (i,t) in self.textures.iter().enumerate() {
            if usize::from(t.slot) != i || t.sampler.is_video || t.sampler.compare ||
                t.size_offset.is_some_and(|o| o.checked_add(2).is_none_or(|end| end > self.uniform_words) || o < last) {
                return Err("invalid AGX texture reflection".into());
            }
        }
        let mut end = 0u16;
        let mut has_w = false;
        for c in &self.coefficients {
            if !(1..=4).contains(&c.count) || u16::from(c.coefficient) < end { return Err("invalid CF range".into()); }
            if c.coefficient == 0 {
                if c.uv_slot != 3 || c.count != 1 || c.interpolation != Interpolation::Linear { return Err("invalid CF0 binding".into()); }
                has_w = true;
            } else if c.coefficient.checked_add(3) != Some(c.uv_slot) || (c.interpolation == Interpolation::Perspective && !has_w) {
                return Err("invalid varying binding".into());
            }
            end = u16::from(c.coefficient) + u16::from(c.count);
            if u16::from(c.uv_slot) + u16::from(c.count) > 256 { return Err("UVS range overflow".into()); }
        }
        if let Some(z) = self.frag_coord_z {
            if self.options.arch != AgxArch::Apple9 || !(1..128).contains(&z) || u16::from(z) < end {
                return Err("invalid FragCoord.z coefficient".into());
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        if self.spirv.is_some() { return Err("MKPAGX1 has no draw-time samplers".into()); }
        let mut b = Vec::new();
        b.extend(MAGIC);
        let version = match self.options.arch {
            AgxArch::Agx2 => VERSION,
            AgxArch::Apple9 => VERSION_APPLE9,
        };
        b.extend(version.to_le_bytes());
        b.extend(G16G.to_le_bytes());
        put(&mut b, 0); // CRC over everything following this word
        let blend = blend_tag(self.options.blend);
        b.extend([blend, self.options.format as u8, self.vertex.registers, self.fragment.registers]);
        if let (3, Some(params)) = (blend, self.options.blend) { b.extend(params.to_hal()); }
        let flags = u32::from(self.fragment.uses_discard) | (u32::from(self.fragment.uses_derivatives) << 1)
            | self.frag_coord_z.map_or(0, |z| 4 | (u32::from(z) << 8));
        put(&mut b, flags);
        if self.options.arch == AgxArch::Apple9 {
            b.extend(self.vertex.publication_count.to_le_bytes());
            b.extend(self.fragment.publication_count.to_le_bytes());
            b.extend(self.vertex.scratch_bytes.to_le_bytes());
            b.extend(self.fragment.scratch_bytes.to_le_bytes());
        }
        for n in [self.geometry_words, self.instance_words, self.uniform_words] { put(&mut b, n); }
        for n in [self.vertex.code.len(), self.fragment.code.len(), self.geometry.len(), self.instances.len(),
            self.uniforms.len(), self.textures.len(), self.coefficients.len()] {
            put(&mut b, u32::try_from(n).map_err(|_| "MKPAGX1 section exceeds u32")?);
        }
        for f in self.geometry.iter().chain(&self.instances) { write_field(&mut b, f); }
        for u in &self.uniforms {
            write_field(&mut b, &u.field);
            b.extend(u.block.to_le_bytes());
            put(&mut b, u.source);
        }
        for t in &self.textures {
            b.extend(t.name.0.to_le_bytes());
            b.extend([t.slot, t.sampler.filter as u8, t.sampler.address as u8, t.sampler.coord as u8, t.sampler.anisotropy]);
            put(&mut b, t.size_offset.unwrap_or(u32::MAX));
        }
        for c in &self.coefficients { b.extend([c.uv_slot, c.coefficient, c.count, c.interpolation as u8]); }
        if self.options.arch == AgxArch::Apple9 {
            put(&mut b, u32::try_from(self.fragment.exports.len()).map_err(|_| "MKPAGX1 section exceeds u32")?);
            for e in &self.fragment.exports {
                b.push(e.target);
                put(&mut b, e.at);
                put(&mut b, e.end);
            }
        }
        b.resize(b.len().next_multiple_of(128), 0);
        b.extend(&self.vertex.code);
        b.extend(&self.fragment.code);
        let crc = crc32_ieee(&b[16..]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(b)
    }

    /// The program in `bytes`: an MKPAGX1 binary, or a SPIR-V payload to compile.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if crate::spirv_draw::is_payload(bytes) { return crate::spirv_draw::compile(bytes); }
        let mut r = Reader(bytes);
        if r.take(8)? != MAGIC { return Err("unknown MKPAGX1 header".into()); }
        let version = r.u16()?;
        let arch = match version {
            VERSION => AgxArch::Agx2,
            VERSION_APPLE9 => AgxArch::Apple9,
            _ => return Err("unknown MKPAGX1 version".into()),
        };
        if r.u16()? != G16G { return Err("unknown MKPAGX1 header".into()); }
        if r.u32()? != crc32_ieee(r.0) { return Err("MKPAGX1 checksum mismatch".into()); }
        let blend = r.byte()?;
        let format = TileFormat::from_tag(r.byte()?).ok_or("invalid tile format")?;
        let (vs_regs, fs_regs) = (r.byte()?, r.byte()?);
        let blend = match blend {
            0 => None,
            1 => Some(Blend::PREMULTIPLIED),
            2 => Some(Blend::STRAIGHT),
            3 => {
                let b = Blend::from_hal(r.take(6)?.try_into().unwrap())?;
                if blend_tag(Some(b)) != 3 { return Err("non-canonical MKPAGX1 blend".into()); }
                Some(b)
            }
            _ => return Err("invalid blend".into()),
        };
        let flags = r.u32()?;
        if flags & !0x7f07 != 0 || (flags & 4 == 0 && flags >> 8 != 0) { return Err("unknown fragment flags".into()); }
        let frag_coord_z = (flags & 4 != 0).then_some((flags >> 8) as u8);
        let (vs_pub, fs_pub, vs_scratch, fs_scratch) = if arch == AgxArch::Apple9 {
            (r.u16()?, r.u16()?, r.u16()?, r.u16()?)
        } else {
            (0, 0, 0, 0)
        };
        let (geometry_words, instance_words, uniform_words) = (r.u32()?, r.u32()?, r.u32()?);
        let (vs, fs) = (r.u32()? as usize, r.u32()? as usize);
        let (ng, ni, nu, nt, nc) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        // Read a complete record before allocating for it, including on corrupt counts.
        let mut fields = |count| -> Result<Vec<_>, String> {
            let mut out = Vec::new();
            for _ in 0..count { out.push(r.field()?); }
            Ok(out)
        };
        let (geometry, instances) = (fields(ng)?, fields(ni)?);
        let mut uniforms = Vec::new();
        for _ in 0..nu { uniforms.push(Uniform { field: r.field()?, block: r.u16()?, source: r.u32()? }); }
        let mut textures = Vec::new();
        for _ in 0..nt {
            let (name, slot) = (LiveId(r.u64()?), r.byte()?);
            let filter = match r.byte()? { 0 => SamplerFilter::Nearest, 1 => SamplerFilter::Linear, _ => return Err("invalid filter".into()) };
            let address = match r.byte()? { 0 => SamplerAddress::Repeat, 1 => SamplerAddress::ClampToEdge,
                2 => SamplerAddress::ClampToZero, 3 => SamplerAddress::MirroredRepeat, _ => return Err("invalid wrap".into()) };
            let coord = match r.byte()? { 0 => SamplerCoord::Normalized, 1 => SamplerCoord::Pixel, _ => return Err("invalid sampler coordinates".into()) };
            let sampler = ShaderSampler { filter, address, coord, anisotropy: r.byte()?, ..ShaderSampler::default() };
            let offset = r.u32()?;
            textures.push(Texture { name, slot, sampler, size_offset: (offset != u32::MAX).then_some(offset) });
        }
        let mut coefficients = Vec::new();
        for _ in 0..nc {
            let (uv_slot, coefficient, count) = (r.byte()?, r.byte()?, r.byte()?);
            let interpolation = match r.byte()? { 0 => Interpolation::Flat, 3 => Interpolation::Linear,
                7 => Interpolation::Perspective, _ => return Err("invalid CF shade model".into()) };
            coefficients.push(CFBinding { uv_slot, coefficient, count, interpolation });
        }
        let mut exports = Vec::new();
        if arch == AgxArch::Apple9 {
            for _ in 0..r.u32()? { exports.push(Export { target: r.byte()?, at: r.u32()?, end: r.u32()? }); }
        }
        let used = bytes.len() - r.0.len();
        if r.take((128 - used % 128) % 128)?.iter().any(|&v| v != 0) { return Err("invalid MKPAGX1 alignment padding".into()); }
        let vertex = AgxStage { registers: vs_regs, uses_discard: false, uses_derivatives: false, publication_count: vs_pub, scratch_bytes: vs_scratch, code: r.take(vs)?.to_vec(), exports: Vec::new() };
        let fragment = AgxStage { registers: fs_regs, uses_discard: flags & 1 != 0, uses_derivatives: flags & 2 != 0, publication_count: fs_pub, scratch_bytes: fs_scratch, code: r.take(fs)?.to_vec(), exports };
        if !r.0.is_empty() { return Err("trailing MKPAGX1 bytes".into()); }
        let bin = Self { options: DrawOptions { blend, format, arch }, vertex, fragment, geometry_words, instance_words,
            uniform_words, geometry, instances, uniforms, textures, coefficients, frag_coord_z, spirv: None };
        bin.validate()?;
        Ok(bin)
    }
}

fn host_words(ty: &ShaderTypeKind, base: usize, out: &mut Vec<u32>) -> Result<(), String> {
    use ShaderTypeKind::*;
    let run = |start: usize, len: usize, out: &mut std::vec::Vec<u32>| -> Result<(), String> {
        if start % 4 != 0 { return Err("unaligned scalar in AGX uniform".into()); }
        for i in 0..len { out.push(u32::try_from(start / 4 + i).map_err(|_| "uniform offset overflow")?); }
        Ok(())
    };
    match ty {
        F32 | I32 | U32 | Bool => run(base, 1, out),
        Vec(v) if v.elem_size() == 4 => run(base, v.dims(), out),
        Mat(m) => {
            let (cols, rows) = m.dims();
            for c in 0..cols { run(base + c * m.size_of() / cols, rows, out)?; }
            Ok(())
        }
        Struct { fields, .. } => {
            let mut cursor = 0usize;
            for field in fields {
                let ty = &field.ty.data.ty;
                cursor = cursor.next_multiple_of(ty.align_of().max(1));
                host_words(ty, base + cursor, out)?;
                cursor += ty.size_of();
            }
            Ok(())
        }
        FixedArray { len, ty: elem, size_of, .. } => {
            for i in 0..*len { host_words(&elem.data.ty, base + i * (size_of / len), out)?; }
            Ok(())
        }
        _ => Err("unsupported host uniform storage type on AGX".into()),
    }
}

fn check_field(f: &Field, words: u32) -> Result<(), String> {
    if f.words == 0 || f.offset.checked_add(f.words).is_none_or(|end| end > words) {
        return Err("MKPAGX1 field outside record".into());
    }
    Ok(())
}
/// An unconditional jump: `JMP_EXEC_ANY` then `JMP_EXEC_NONE` to the same target.
const APPLE9_JUMP_BYTES: usize = 20;

fn apple9_jump(from: usize, to: usize) -> Result<[u8; APPLE9_JUMP_BYTES], String> {
    use apple_agx::apple9::isa::encode_branch;
    let disp = |at: usize| i64::try_from(to).ok().zip(i64::try_from(at).ok()).map(|(t, a)| t - a).ok_or("Apple9 jump overflow");
    let mut out = [0; APPLE9_JUMP_BYTES];
    out[..10].copy_from_slice(&encode_branch(true, disp(from)?, 0).map_err(|e| format!("{e:?}"))?);
    out[10..].copy_from_slice(&encode_branch(false, disp(from + 10)?, 0).map_err(|e| format!("{e:?}"))?);
    Ok(out)
}

/// Code before the HALT of a padded Apple9 stage.
fn apple9_body(code: &[u8]) -> Result<&[u8], String> {
    let mut end = code.len() & !1;
    while end >= 2 && code[end - 2..end] == APPLE9_PAD { end -= 2; }
    match end.checked_sub(4) {
        Some(halt) if code[halt..end] == apple_agx::apple9::isa::encode_halt() => Ok(&code[..halt]),
        _ => Err("Apple9 stage lacks a HALT".into()),
    }
}

/// Trap padding after the HALT.
const APPLE9_PAD: [u8; 2] = [0x06, 0x00];

/// Fill a skipped or dead stretch of the body with slot-1 waits (no-ops once loads have landed).
fn fill_nops(code: &mut [u8]) {
    let wait = apple_agx::apple9::isa::encode_wait(0x01).expect("slot 1 wait");
    for pair in code.chunks_exact_mut(2) { pair.copy_from_slice(&wait); }
}

fn put(b: &mut Vec<u8>, value: u32) { b.extend(value.to_le_bytes()); }
fn write_field(b: &mut Vec<u8>, f: &Field) {
    b.extend(f.name.0.to_le_bytes());
    put(b, f.offset);
    put(b, f.words);
}
struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> { self.0.split_off(..n).ok_or_else(|| "truncated MKPAGX1".into()) }
    fn byte(&mut self) -> Result<u8, String> { Ok(self.take(1)?[0]) }
    fn u16(&mut self) -> Result<u16, String> { Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap())) }
    fn u32(&mut self) -> Result<u32, String> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn u64(&mut self) -> Result<u64, String> { Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap())) }
    fn field(&mut self) -> Result<Field, String> { Ok(Field { name: LiveId(self.u64()?), offset: self.u32()?, words: self.u32()? }) }
}
