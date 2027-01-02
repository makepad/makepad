//! `MKPGFX1`: a draw shader as its two SM120 stage programs, with everything a pipeline needs
//! to bind them, in one small fail-closed container. The graphics sibling of `MKPSASS1`: a
//! caller that never saw the compiler (a JIT domain loading a blob from `/store`) uploads the
//! stage images, lays out its vertex streams and packs constant bank 0 from this alone.
//!
//! ```text
//! 0   magic "MKPGFX1\0"            8  version u16, arch u16    12  CRC-32 (IEEE) of bytes[16..]
//! 16  total length u32           20  vertex code bytes u32    24  fragment code bytes u32
//! 28  constant bank 0 bytes u32  32  uniforms u16, textures u16
//! 36  vertex words u16, instance words u16
//! 40  vertex registers u8, fragment registers u8             42  vertex fields u16
//! 44  instance fields u16                                    46..64 zero
//! 64  vertex program header (128 bytes), fragment program header (128 bytes),
//!     vertex fields, instance fields (name u64, word offset u16, words u16, 0 u32),
//!     uniforms (name u64, offset u32, words u32, block u16, 0 u16, source offset u32),
//!     textures (name u64, offset u32, size offset u32 or !0, filter u8, address u8, compare u16),
//!     vertex code, fragment code
//! ```
//! Everything little-endian; a name is its `LiveId`. Each uniform says where its words come
//! from: the block of a frame's uniforms ([`block`]) and the byte offset in it, so a backend
//! fills constant bank 0 with a few copies a draw ([`NvDrawBinary::bank_copies`]) and never
//! needs the shader's names. Version 3 adds where a texture's size goes, for the programs that
//! read it (`tex.size()`): two f32 words, width and height. `decode` refuses a wrong magic, version
//! or architecture, a bad CRC, a truncated or overlong file, nonzero reserved bytes, and
//! everything `validate` refuses: a program header that is not its stage's, code that does not
//! decode, an instruction of the other stage, an attribute an instruction touches that its
//! header does not declare, a fragment input the vertex stage does not write, a record field
//! outside its record, a uniform from a block there is none of, and a constant bank whose
//! fields overlap or leave it. What it returns
//! can be drawn with as is.

use crate::eng3d::{VertexAttr, NVCE97_CONSTANT_BUFFER_MAX_SIZE, NVCE97_VERTEX_ATTRIBUTES};
use crate::gsp_boot::crc32;
use crate::tic::{Tsc, TscAddress, TscFilter};
use crate::NvError;
use makepad_os_nv_sass::gfx::{compile_draw, CompiledDraw, CompiledStage, DrawIo, Stage};
use makepad_os_nv_sass::isa::{disasm, Opc, SassWord, ATTR_GENERIC, ATTR_GENERIC_END, ATTR_POSITION};
use makepad_os_nv_sass::sph::{Sph, SPH_BYTES, SPH_TARGETS};
use makepad_os_nv_sass::{CompileOptions, SassArch};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir::IrModule;
use makepad_shader::shader_ir_draw::{build_sass_entries, SassDrawInfo};
use makepad_shader::shader_output::{SamplerAddress, SamplerCoord, SamplerFilter, ShaderIoKind, ShaderOutput, TextureType};
use makepad_shader::shader_types::ShaderTypes;
use makepad_shader::uniform_packing::UniformPacking;

pub const MKPGFX_MAGIC: [u8; 8] = *b"MKPGFX1\0";
pub const MKPGFX_VERSION: u16 = 3;
pub const MKPGFX_ARCH_SM120: u16 = 120;
pub const MKPGFX_HEADER_LEN: usize = 64;
pub const MKPGFX_MAX_CODE_BYTES: usize = 4 << 20;
pub const MKPGFX_MAX_UNIFORMS: usize = 256;
pub const MKPGFX_MAX_TEXTURES: usize = 64;
pub const MKPGFX_MAX_FIELDS: usize = 128;

/// One stage program: its header, its code and the registers it uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GfxStage {
    pub reg_count: u8,
    pub sph: Sph,
    pub code_bytes: Vec<u8>,
}

impl GfxStage {
    fn of(stage: &CompiledStage) -> GfxStage {
        GfxStage { reg_count: stage.reg_count, sph: stage.sph.clone(), code_bytes: stage.words.iter().flat_map(|w| w.to_bytes()).collect() }
    }

    /// The program as it sits in VRAM: the header, then the code.
    pub fn image(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SPH_BYTES + self.code_bytes.len());
        out.extend_from_slice(&self.sph.to_bytes());
        out.extend_from_slice(&self.code_bytes);
        out
    }
}

/// A field of the vertex or of the instance record: `words` f32 from word `offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GfxField {
    pub name: LiveId,
    pub offset: u16,
    pub words: u16,
}

/// The blocks of uniforms a frame gives a draw, as the HAL names them. A draw shader's
/// uniforms come from them the way the app framework's draw-shader mapping lays them out:
/// the three buffers every draw shader may read, by their type's name; the shader's own
/// `uniform`s and its scope uniforms, each kind placed in declaration order with the std140
/// rule (a field of one word on a word, of two on two, of more on four); and every other
/// uniform buffer the shader declares, in declaration order.
pub mod block {
    /// `Pass::uniforms`: the pass's block (`DrawPassUniforms`).
    pub const PASS: u16 = 0;
    /// `Draw::uniforms[0]`: the draw call's block (`DrawCallUniforms`).
    pub const DRAW_CALL: u16 = 1;
    /// `Draw::uniforms[1]`: the draw list's block (`DrawListUniforms`).
    pub const DRAW_LIST: u16 = 2;
    /// `Draw::uniforms[2]`: the shader's own uniforms.
    pub const DYN: u16 = 3;
    /// `Draw::uniforms[3]`: the scope uniforms.
    pub const SCOPE: u16 = 4;
    /// `Draw::ubufs[0]`; the next three follow.
    pub const UBUF0: u16 = 5;
    pub const UBUFS: u16 = 4;
    pub const COUNT: usize = 9;
}

/// A uniform: `words` tight 32-bit words at byte `offset` of constant bank 0, copied there
/// from byte `src_offset` of block `block` of the frame's uniforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GfxUniform {
    pub name: LiveId,
    pub offset: u32,
    pub words: u32,
    pub block: u16,
    pub src_offset: u32,
}

/// One copy of a draw's constant bank 0: `bytes` bytes from byte `src` of block `block` to
/// byte `dst` of the bank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BankCopy {
    pub block: u16,
    pub src: u32,
    pub dst: u32,
    pub bytes: u32,
}

/// One texture and sampler pair. Consecutive entries with the same name share a texture
/// header but have distinct sampler handles. Only the first can carry its size offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GfxTexture {
    pub name: LiveId,
    pub offset: u32,
    pub size_offset: Option<u32>,
    pub filter: TscFilter,
    pub address: TscAddress,
    /// Software depth view. Physical channels reject this until their ZF32 header is supported.
    pub compare: bool,
}

impl GfxTexture {
    pub fn tsc(&self) -> Tsc {
        Tsc::new(self.filter, self.address)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvDrawBinary {
    pub arch: SassArch,
    pub vertex: GfxStage,
    pub fragment: GfxStage,
    /// Words of one vertex (stream 0) and of one instance record (stream 1).
    pub geometry_words: u16,
    pub instance_words: u16,
    /// The fields of a vertex and of an instance record.
    pub geometry: Vec<GfxField>,
    pub instance: Vec<GfxField>,
    pub cbuf0_bytes: u32,
    pub uniforms: Vec<GfxUniform>,
    pub textures: Vec<GfxTexture>,
}

fn bad(why: &'static str) -> NvError {
    NvError::InvalidArg(why)
}

/// A bounds-checked little-endian reader.
struct Rd<'b> {
    b: &'b [u8],
    at: usize,
}

impl<'b> Rd<'b> {
    fn take(&mut self, n: usize) -> Result<&'b [u8], NvError> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.b.len()).ok_or(bad("a truncated MKPGFX1 container"))?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, NvError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, NvError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, NvError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, NvError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

fn pack_record(fields: &[GfxField], words: u16, values: &[(LiveId, &[f32])]) -> Result<Vec<u8>, NvError> {
    let mut record = vec![0u8; 4 * usize::from(words)];
    for &(name, lanes) in values {
        let f = fields.iter().find(|f| f.name == name).ok_or(bad("a vertex or instance field the shader does not have"))?;
        if lanes.len() != usize::from(f.words) {
            return Err(bad("a field value of another length than the shader's"));
        }
        for (k, v) in lanes.iter().enumerate() {
            record[4 * (usize::from(f.offset) + k)..][..4].copy_from_slice(&v.to_le_bytes());
        }
    }
    Ok(record)
}

/// A stage's code against its header: every word decodes, none belongs to the other stage or
/// to a compute kernel, no operand names a register past the program's count, each attribute
/// it touches is one the header declares, and no path runs off its end (the last instruction
/// before the pad `compile_ir` writes, a branch to itself and `NOP`s, is an `EXIT` no
/// predicate guards, at `final_exit`). Every branch, guarded or not, lands on an instruction
/// at or before `final_exit`, or is a pad branch to itself after it; a `BSSY`'s reconvergence
/// target is held to the same rule (`Bra` and `Bssy` are the only opcodes that carry a
/// target). A fragment program's colour targets are 0..n without a gap, each lane in a
/// register the count covers.
/// A `BRA`'s target from its word, in i64: its displacement is 56 bits of 4 bytes, and the
/// decoder's u32 target drops what one past 4 GiB carries.
fn bra_target(w: SassWord, pc: u32) -> i64 {
    let d4 = ((w.lo >> 16) & 0xff) | ((w.lo >> 34) & 0x3fff_ffff) << 8 | (w.hi & 0x3ffff) << 38;
    i64::from(pc) + 16 + ((((d4 << 8) as i64) >> 8) << 2)
}

fn check_stage(stage: Stage, s: &GfxStage) -> Result<(), NvError> {
    let n = s.code_bytes.len();
    if n == 0 || n % 16 != 0 || n > MKPGFX_MAX_CODE_BYTES {
        return Err(bad("MKPGFX1 code empty, not whole instructions or too large"));
    }
    if s.reg_count == 0 {
        return Err(bad("an MKPGFX1 program declaring no registers"));
    }
    if s.sph.validate(stage).is_err() {
        return Err(bad("an MKPGFX1 program header that is not its stage's"));
    }
    let mut kills = false;
    // The last instruction that is not the pad: its pc, opcode and whether a predicate guards it.
    let mut last = None;
    // Every branch and reconvergence target, checked once `final_exit` is known.
    let mut targets = Vec::new();
    for (k, w) in s.code_bytes.chunks_exact(16).enumerate() {
        let pc = 16 * k as u32;
        let inst = disasm::decode(SassWord::from_bytes(w), pc).map_err(|_| bad("MKPGFX1 code that does not decode"))?.inst;
        if inst.reg_end() > u16::from(s.reg_count) {
            return Err(bad("an MKPGFX1 program that names a register past its count"));
        }
        let opc = inst.opc;
        let pad = inst.guard.is_none() && (opc == Opc::Nop || opc == Opc::Bra { target: pc });
        if !pad {
            last = Some((pc, opc, inst.guard.is_some()));
        }
        match opc {
            Opc::Bra { .. } => targets.push((pc, bra_target(SassWord::from_bytes(w), pc), false)),
            Opc::Bssy { target, .. } => targets.push((pc, i64::from(target), true)),
            _ => {}
        }
        let lanes = |offset: u16, comps: u8| (0..u16::from(comps)).map(move |c| offset + 4 * c);
        let declared = match (stage, opc) {
            (Stage::Vertex, Opc::Ald { offset, comps }) => lanes(offset, comps).all(|a| s.sph.vertex_input(a)),
            (Stage::Vertex, Opc::Ast { offset, comps }) => lanes(offset, comps).all(|a| s.sph.vertex_output(a)),
            (Stage::Fragment, Opc::Ipa { offset, .. }) => s.sph.pixel_input(offset).is_some() || s.sph.pixel_reads_position(offset),
            (Stage::Fragment, Opc::Kill) => {
                kills = true;
                true
            }
            (Stage::Fragment, Opc::FSwzAdd { .. } | Opc::Shfl { .. }) | (_, Opc::Tex { .. } | Opc::Txd { .. }) => true,
            (_, o) if o.is_stage_only() => return Err(bad("an MKPGFX1 program with an instruction of the other stage")),
            (_, o) if o.is_compute_only() => return Err(bad("an MKPGFX1 program with a compute-only instruction")),
            _ => true,
        };
        if !declared {
            return Err(bad("an MKPGFX1 program that touches an attribute its header does not declare"));
        }
    }
    if kills && !s.sph.kills() {
        return Err(bad("an MKPGFX1 fragment program that kills under a header that says it does not"));
    }
    let final_exit = match last {
        Some((pc, Opc::Exit, false)) => pc,
        _ => return Err(bad("an MKPGFX1 program that does not end at an unguarded EXIT")),
    };
    for (pc, target, bssy) in targets {
        let pad_self = !bssy && target == i64::from(pc) && pc > final_exit;
        if !pad_self && (target < 0 || target % 16 != 0 || target > i64::from(final_exit)) {
            return Err(bad(if bssy {
                "an MKPGFX1 program with a BSSY reconverging past its final EXIT"
            } else {
                "an MKPGFX1 program with a BRA past its final EXIT or into its pad"
            }));
        }
    }
    if stage == Stage::Fragment {
        if !s.sph.targets_dense() {
            return Err(bad("an MKPGFX1 fragment program writing colour targets with a gap between them"));
        }
        let past = |k: u8| (0..4u8).any(|c| s.sph.target_mask(k) >> c & 1 != 0 && 4 * k + c >= s.reg_count);
        if (0..SPH_TARGETS).any(past) {
            return Err(bad("an MKPGFX1 fragment program writing a target from a register past its count"));
        }
    }
    Ok(())
}

/// Rows, indices and vertices a draw may address, from the sizes of its buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawBounds {
    /// Instance records in the instance buffer; None when the pipeline has no instance stream.
    pub inst_rows: Option<u64>,
    /// Indices in the index buffer; None for a draw without one.
    pub indices: Option<u64>,
    /// Vertices in the vertex buffer (unbounded for a pipeline that reads no vertex words).
    pub vertices: u64,
}

/// Which of its buffers a draw would read past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawBoundsCause {
    InstanceRows,
    Indices,
    Vertices,
}

impl DrawBounds {
    /// From the buffers' byte sizes and the pipeline's strides: `ib` is the index buffer's
    /// bytes and the bytes of one index, `inst` the instance buffer's bytes and the instance
    /// stride.
    pub fn of(vb_bytes: u64, geometry_stride: u32, ib: Option<(u64, u32)>, inst: Option<(u64, u32)>) -> DrawBounds {
        let count = |bytes: u64, stride: u32| bytes.checked_div(u64::from(stride)).unwrap_or(u64::MAX);
        DrawBounds { inst_rows: inst.map(|(b, s)| count(b, s)), indices: ib.map(|(b, s)| count(b, s)), vertices: count(vb_bytes, geometry_stride) }
    }
}

/// Whether a draw's runs stay inside its buffers: every run of instance rows (`[start, rows]`
/// from `inst_off`; without runs, the one run `[0, inst_count]`) inside the instance buffer,
/// and the vertex range `index` (first, count) inside the index buffer, or the vertex buffer
/// for a draw without one. Sums in u64 from u32 inputs: nothing wraps.
pub fn checked_runs(inst_off: u32, inst_count: u32, ranges: &[[u32; 2]], index: [u32; 2], b: &DrawBounds) -> Result<(), DrawBoundsCause> {
    if let Some(rows) = b.inst_rows {
        let whole = [[0, inst_count]];
        let runs = if ranges.is_empty() { &whole[..] } else { ranges };
        if runs.iter().any(|&[start, n]| u64::from(inst_off) + u64::from(start) + u64::from(n) > rows) {
            return Err(DrawBoundsCause::InstanceRows);
        }
    }
    let end = u64::from(index[0]) + u64::from(index[1]);
    match b.indices {
        Some(indices) if end > indices => Err(DrawBoundsCause::Indices),
        None if end > b.vertices => Err(DrawBoundsCause::Vertices),
        _ => Ok(()),
    }
}

/// The bytes of a `w x h` rectangle at `(x, y)` of a `tex_w x tex_h` texture, `bpp` bytes a
/// texel, when it is not empty, lies inside the texture and `data_len` bytes hold it: the
/// rectangle is checked before any size is computed from it, and the size is a checked
/// product. None otherwise.
pub fn texture_rect_bytes(x: u32, y: u32, w: u32, h: u32, tex_w: u32, tex_h: u32, bpp: u32, data_len: usize) -> Option<usize> {
    if w == 0 || h == 0 || x.checked_add(w)? > tex_w || y.checked_add(h)? > tex_h {
        return None;
    }
    let need = usize::try_from(u64::from(w).checked_mul(u64::from(bpp))?.checked_mul(u64::from(h))?).ok()?;
    (data_len >= need).then_some(need)
}

impl NvDrawBinary {
    /// Entry point for the platform's registered SASS draw dialect.
    pub fn compile_dialect(output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
        struct Types<'a>(&'a dyn ShaderTypes);
        impl ShaderTypes for Types<'_> {
            fn type_data(&self, ty: makepad_shader::shader_ids::ShaderTypeId) -> &makepad_shader::shader_schema::ShaderTypeData {
                self.0.type_data(ty)
            }
        }
        // Graphics stages may use every allocatable SM120 register. Compute keeps its
        // lower occupancy-oriented default.
        let opts = CompileOptions { max_regs: 255, ..CompileOptions::default() };
        Self::compile(output, ir, &Types(types), opts)
            .and_then(|binary| binary.encode())
            .map_err(|error| error.to_string())
    }

    /// A draw shader's output through the stage compiler into its container: `ir` is the
    /// output's module (it gains the two SASS entries), `types` the types its ios name.
    pub fn compile(output: &ShaderOutput, ir: &mut IrModule, types: &impl ShaderTypes, opts: CompileOptions) -> Result<NvDrawBinary, NvError> {
        let info = build_sass_entries(output, ir, types).map_err(NvError::SassCompile)?;
        let io = DrawIo::from_info(&info).map_err(NvError::SassCompile)?;
        let draw = compile_draw(ir, info.vertex, info.fragment, &io, opts).map_err(NvError::SassCompile)?;
        Self::from_compiled(&draw, &info, output, types)
    }

    /// The container of a compiled draw shader: `info` is what `build_sass_entries` returned
    /// for it, `output` the shader output it was built from (the names and the samplers) and
    /// `types` the types its ios name (where each uniform's words come from, [`block`]).
    pub fn from_compiled(draw: &CompiledDraw, info: &SassDrawInfo, output: &ShaderOutput, types: &impl ShaderTypes) -> Result<Self, NvError> {
        let name = |io: usize| output.io.get(io).map(|i| i.name).ok_or(bad("a draw shader field its output does not list"));
        // Every uniform of the output takes its place in its block, read by the programs or
        // not: the frame's blocks are laid out from the shader's declarations alone.
        let (mut dyn_slots, mut scope_slots, mut ubufs) = (0usize, 0usize, 0u16);
        let mut sources = vec![None; output.io.len()];
        for (i, io) in output.io.iter().enumerate() {
            let ty = types.type_data(io.ty);
            let bytes = |slot: usize| u32::try_from(4 * slot).map_err(|_| bad("a uniform block past 4 GiB"));
            sources[i] = match io.kind {
                ShaderIoKind::Uniform => Some((block::DYN, bytes(UniformPacking::Std140.place(&mut dyn_slots, ty.ty.slots()))?, 4 * ty.ty.slots())),
                ShaderIoKind::ScopeUniform => Some((block::SCOPE, bytes(UniformPacking::Std140.place(&mut scope_slots, ty.ty.slots()))?, 4 * ty.ty.slots())),
                ShaderIoKind::UniformBuffer => {
                    let named = |n: &str| ty.name == Some(LiveId::from_str(n));
                    let from = if named("DrawPassUniforms") {
                        block::PASS
                    } else if named("DrawCallUniforms") {
                        block::DRAW_CALL
                    } else if named("DrawListUniforms") {
                        block::DRAW_LIST
                    } else {
                        ubufs += 1;
                        if ubufs > block::UBUFS {
                            return Err(bad("a draw shader with more uniform buffers of its own than a draw binds"));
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
            let (from, src_offset, host_bytes) = sources.get(u.io).copied().flatten().ok_or(bad("a draw shader uniform its output does not list as one"))?;
            // The programs read a uniform as its components one word after the other; a host
            // layout with holes in it (a struct's padding) would need more than a copy.
            if host_bytes != 4 * u.words as usize {
                return Err(bad("a uniform whose value in its block is not its components as tight words: not in an MKPGFX1 container"));
            }
            uniforms.push(GfxUniform { name: name(u.io)?, offset: u.offset, words: u.words, block: from, src_offset });
        }
        let mut textures = Vec::with_capacity(info.textures.len());
        for (k, t) in info.textures.iter().enumerate() {
            let size_offset = info.tex_sizes.iter().find(|s| s.0 as usize == k).map(|s| s.1);
            let (filter, address, compare) = match t.sampler {
                // A size-only query needs no filtering but still binds the declared view.
                None => {
                    let depth = matches!(output.io.get(t.io).map(|io| &io.kind), Some(ShaderIoKind::Texture(TextureType::TextureDepth)));
                    (TscFilter::Point, TscAddress::ClampToEdge, depth)
                }
                Some(s) => {
                    let s = output.samplers.get(s as usize).ok_or(bad("a texture read through a sampler its output does not list"))?;
                    if s.is_video || s.anisotropy > 1 || s.coord != SamplerCoord::Normalized {
                        return Err(bad("a video, anisotropic or pixel-coordinate sampler: not in an MKPGFX1 container"));
                    }
                    let filter = match s.filter {
                        SamplerFilter::Nearest => TscFilter::Point,
                        SamplerFilter::Linear => TscFilter::Linear,
                    };
                    let address = match s.address {
                        SamplerAddress::Repeat => TscAddress::Wrap,
                        SamplerAddress::ClampToEdge => TscAddress::ClampToEdge,
                        SamplerAddress::ClampToZero => TscAddress::Border,
                        SamplerAddress::MirroredRepeat => TscAddress::Mirror,
                    };
                    (filter, address, s.compare)
                }
            };
            textures.push(GfxTexture { name: name(t.io)?, offset: t.offset, size_offset, filter, address, compare });
        }
        let words = |n: usize| u16::try_from(n).map_err(|_| bad("a vertex or instance record past 65535 words"));
        let record = |fields: &[makepad_shader::shader_ir_draw::SassField]| fields.iter().map(|f| Ok(GfxField { name: name(f.io)?, offset: words(f.offset)?, words: words(f.words)? })).collect::<Result<Vec<_>, NvError>>();
        let bin = NvDrawBinary {
            arch: SassArch::Sm120,
            vertex: GfxStage::of(&draw.vertex),
            fragment: GfxStage::of(&draw.fragment),
            geometry_words: words(info.geometry_words)?,
            instance_words: words(info.instance_words)?,
            geometry: record(&info.geometry)?,
            instance: record(&info.instance)?,
            cbuf0_bytes: info.cbuf0_bytes,
            uniforms,
            textures,
        };
        bin.validate()?;
        Ok(bin)
    }

    /// Every invariant a draw relies on; a container that fails one is never drawn with.
    pub fn validate(&self) -> Result<(), NvError> {
        if self.arch != SassArch::Sm120 {
            return Err(bad("MKPGFX1 code for another architecture"));
        }
        check_stage(Stage::Vertex, &self.vertex)?;
        check_stage(Stage::Fragment, &self.fragment)?;
        if !(0..4).all(|c| self.vertex.sph.vertex_output(ATTR_POSITION + 4 * c)) {
            return Err(bad("an MKPGFX1 vertex program that does not write its position"));
        }
        if (ATTR_GENERIC..ATTR_GENERIC_END).step_by(4).any(|a| self.fragment.sph.pixel_input(a).is_some() && !self.vertex.sph.vertex_output(a)) {
            return Err(bad("an MKPGFX1 fragment program that reads what its vertex program does not write"));
        }
        let attrs = u32::from(self.geometry_words).div_ceil(4) + u32::from(self.instance_words).div_ceil(4);
        if attrs > NVCE97_VERTEX_ATTRIBUTES {
            return Err(bad("an MKPGFX1 shader with more than 32 vertex attributes"));
        }
        if self.cbuf0_bytes % 4 != 0 || self.cbuf0_bytes > NVCE97_CONSTANT_BUFFER_MAX_SIZE {
            return Err(bad("an MKPGFX1 constant bank not whole words or past the class's size"));
        }
        if self.uniforms.len() > MKPGFX_MAX_UNIFORMS || self.textures.len() > MKPGFX_MAX_TEXTURES || self.geometry.len() > MKPGFX_MAX_FIELDS || self.instance.len() > MKPGFX_MAX_FIELDS {
            return Err(bad("more MKPGFX1 fields, uniforms or textures than the container holds"));
        }
        // Each record field inside its record, and no name twice in the shader.
        for (fields, record) in [(&self.geometry, self.geometry_words), (&self.instance, self.instance_words)] {
            if fields.iter().any(|f| f.words == 0 || u32::from(f.offset) + u32::from(f.words) > u32::from(record)) {
                return Err(bad("an MKPGFX1 vertex or instance field outside its record"));
            }
        }
        let names: Vec<LiveId> = self.geometry.iter().chain(&self.instance).map(|f| f.name).chain(self.uniforms.iter().map(|u| u.name)).chain(self.texture_groups().map(|g| g[0].name)).collect();
        if names.iter().enumerate().any(|(k, n)| names[..k].contains(n)) {
            return Err(bad("an MKPGFX1 field, uniform or texture name repeated"));
        }
        for group in self.texture_groups() {
            for (i, t) in group.iter().enumerate().skip(1) {
                if t.compare != group[0].compare {
                    return Err(bad("an MKPGFX1 texture used as both colour and depth"));
                }
                if t.size_offset.is_some() || group[..i].iter().any(|s| s.filter == t.filter && s.address == t.address) {
                    return Err(bad("an MKPGFX1 texture with a repeated sampler or size"));
                }
            }
        }
        // Each uniform, handle and size inside the bank, on a word, and no two sharing a byte.
        let sizes = self.textures.iter().filter_map(|t| Some((t.size_offset?, 2)));
        let mut fields: Vec<(u32, u32)> = self.uniforms.iter().map(|u| (u.offset, u.words)).chain(self.textures.iter().map(|t| (t.offset, 1))).chain(sizes).collect();
        fields.sort_by_key(|f| f.0);
        let mut end = 0u64;
        for (offset, words) in fields {
            let last = u64::from(offset) + 4 * u64::from(words);
            if words == 0 || offset % 4 != 0 || u64::from(offset) < end || last > u64::from(self.cbuf0_bytes) {
                return Err(bad("an MKPGFX1 uniform, texture handle or size outside constant bank 0, off its words or over another"));
            }
            end = last;
        }
        // Each uniform's words from a block there is, on a word, inside 4 GiB.
        if self.uniforms.iter().any(|u| usize::from(u.block) >= block::COUNT || u.src_offset % 4 != 0 || u.src_offset.checked_add(4 * u.words).is_none()) {
            return Err(bad("an MKPGFX1 uniform from a block there is none of, or off its words"));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, NvError> {
        self.validate()?;
        let mut b = vec![0u8; MKPGFX_HEADER_LEN];
        b.extend_from_slice(&self.vertex.sph.to_bytes());
        b.extend_from_slice(&self.fragment.sph.to_bytes());
        for f in self.geometry.iter().chain(&self.instance) {
            b.extend_from_slice(&f.name.0.to_le_bytes());
            b.extend_from_slice(&f.offset.to_le_bytes());
            b.extend_from_slice(&f.words.to_le_bytes());
            b.extend_from_slice(&[0; 4]);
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
            b.extend_from_slice(&t.offset.to_le_bytes());
            b.extend_from_slice(&t.size_offset.unwrap_or(u32::MAX).to_le_bytes());
            b.extend_from_slice(&[t.filter as u8, t.address as u8, u8::from(t.compare), 0]);
        }
        b.extend_from_slice(&self.vertex.code_bytes);
        b.extend_from_slice(&self.fragment.code_bytes);
        let total = u32::try_from(b.len()).map_err(|_| bad("an MKPGFX1 container past 4 GiB"))?;
        b[0..8].copy_from_slice(&MKPGFX_MAGIC);
        b[8..10].copy_from_slice(&MKPGFX_VERSION.to_le_bytes());
        b[10..12].copy_from_slice(&MKPGFX_ARCH_SM120.to_le_bytes());
        b[16..20].copy_from_slice(&total.to_le_bytes());
        b[20..24].copy_from_slice(&(self.vertex.code_bytes.len() as u32).to_le_bytes());
        b[24..28].copy_from_slice(&(self.fragment.code_bytes.len() as u32).to_le_bytes());
        b[28..32].copy_from_slice(&self.cbuf0_bytes.to_le_bytes());
        b[32..34].copy_from_slice(&(self.uniforms.len() as u16).to_le_bytes());
        b[34..36].copy_from_slice(&(self.textures.len() as u16).to_le_bytes());
        b[36..38].copy_from_slice(&self.geometry_words.to_le_bytes());
        b[38..40].copy_from_slice(&self.instance_words.to_le_bytes());
        b[40] = self.vertex.reg_count;
        b[41] = self.fragment.reg_count;
        b[42..44].copy_from_slice(&(self.geometry.len() as u16).to_le_bytes());
        b[44..46].copy_from_slice(&(self.instance.len() as u16).to_le_bytes());
        let crc = crc32(&b[16..]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(b)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, NvError> {
        Self::decode_for_target(bytes, false)
    }

    /// The software model can interpret the shadow instruction as a comparison against ZF32.
    #[cfg(any(test, feature = "mock-hw"))]
    pub fn decode_software(bytes: &[u8]) -> Result<Self, NvError> {
        Self::decode_for_target(bytes, true)
    }

    fn decode_for_target(bytes: &[u8], software: bool) -> Result<Self, NvError> {
        if bytes.len() < MKPGFX_HEADER_LEN {
            return Err(bad("a truncated MKPGFX1 container"));
        }
        let mut h = Rd { b: &bytes[..MKPGFX_HEADER_LEN], at: 0 };
        if h.take(8)? != MKPGFX_MAGIC {
            return Err(bad("not an MKPGFX1 container"));
        }
        if h.u16()? != MKPGFX_VERSION {
            return Err(bad("an MKPGFX1 version this driver does not read"));
        }
        if h.u16()? != MKPGFX_ARCH_SM120 {
            return Err(bad("MKPGFX1 code for another architecture"));
        }
        let crc = h.u32()?;
        if h.u32()? as usize != bytes.len() {
            return Err(bad("an MKPGFX1 container truncated or with trailing bytes"));
        }
        if crc != crc32(&bytes[16..]) {
            return Err(bad("an MKPGFX1 container that fails its CRC-32"));
        }
        let (vs_len, fs_len) = (h.u32()? as usize, h.u32()? as usize);
        let cbuf0_bytes = h.u32()?;
        let (uniform_count, texture_count) = (h.u16()? as usize, h.u16()? as usize);
        let (geometry_words, instance_words) = (h.u16()?, h.u16()?);
        let (vs_regs, fs_regs) = (h.u8()?, h.u8()?);
        let (geometry_count, instance_count) = (h.u16()? as usize, h.u16()? as usize);
        if h.take(18)?.iter().any(|&b| b != 0) {
            return Err(bad("nonzero reserved MKPGFX1 header bytes"));
        }
        if vs_len > MKPGFX_MAX_CODE_BYTES || fs_len > MKPGFX_MAX_CODE_BYTES || uniform_count > MKPGFX_MAX_UNIFORMS || texture_count > MKPGFX_MAX_TEXTURES || geometry_count > MKPGFX_MAX_FIELDS || instance_count > MKPGFX_MAX_FIELDS {
            return Err(bad("an MKPGFX1 container past its limits"));
        }
        let mut r = Rd { b: bytes, at: MKPGFX_HEADER_LEN };
        let mut sph = || -> Result<Sph, NvError> { Ok(Sph::from_bytes(r.take(SPH_BYTES)?.try_into().unwrap())) };
        let (vs_sph, fs_sph) = (sph()?, sph()?);
        let mut record = |count: usize| -> Result<Vec<GfxField>, NvError> {
            let mut fields = Vec::with_capacity(count);
            for _ in 0..count {
                fields.push(GfxField { name: LiveId(r.u64()?), offset: r.u16()?, words: r.u16()? });
                if r.u32()? != 0 {
                    return Err(bad("nonzero reserved MKPGFX1 field bytes"));
                }
            }
            Ok(fields)
        };
        let (geometry, instance) = (record(geometry_count)?, record(instance_count)?);
        let mut uniforms = Vec::with_capacity(uniform_count);
        for _ in 0..uniform_count {
            let (name, offset, words, from) = (LiveId(r.u64()?), r.u32()?, r.u32()?, r.u16()?);
            if r.u16()? != 0 {
                return Err(bad("nonzero reserved MKPGFX1 uniform bytes"));
            }
            uniforms.push(GfxUniform { name, offset, words, block: from, src_offset: r.u32()? });
        }
        let mut textures = Vec::with_capacity(texture_count);
        for _ in 0..texture_count {
            let (name, offset) = (LiveId(r.u64()?), r.u32()?);
            let size_offset = Some(r.u32()?).filter(|&o| o != u32::MAX);
            let filter = match r.u8()? {
                1 => TscFilter::Point,
                2 => TscFilter::Linear,
                _ => return Err(bad("an unknown MKPGFX1 sampler filter")),
            };
            let address = match r.u8()? {
                0 => TscAddress::Wrap,
                1 => TscAddress::Mirror,
                2 => TscAddress::ClampToEdge,
                3 => TscAddress::Border,
                _ => return Err(bad("an unknown MKPGFX1 sampler address mode")),
            };
            let compare = match r.u16()? {
                0 => false,
                1 if software => true,
                1 => return Err(bad("depth comparison requires the software channel")),
                _ => return Err(bad("nonzero reserved MKPGFX1 texture bytes")),
            };
            textures.push(GfxTexture { name, offset, size_offset, filter, address, compare });
        }
        let vertex = GfxStage { reg_count: vs_regs, sph: vs_sph, code_bytes: r.take(vs_len)?.to_vec() };
        let fragment = GfxStage { reg_count: fs_regs, sph: fs_sph, code_bytes: r.take(fs_len)?.to_vec() };
        if r.at != bytes.len() {
            return Err(bad("an MKPGFX1 container truncated or with trailing bytes"));
        }
        let bin = NvDrawBinary { arch: SassArch::Sm120, vertex, fragment, geometry_words, instance_words, geometry, instance, cbuf0_bytes, uniforms, textures };
        bin.validate()?;
        Ok(bin)
    }

    pub fn uniform(&self, name: LiveId) -> Option<&GfxUniform> {
        self.uniforms.iter().find(|u| u.name == name)
    }

    pub fn texture(&self, name: LiveId) -> Option<&GfxTexture> {
        self.textures.iter().find(|t| t.name == name)
    }

    /// One group per texture in the draw, one handle per sampler in the group.
    pub fn texture_groups(&self) -> impl Iterator<Item = &[GfxTexture]> {
        self.textures.chunk_by(|a, b| a.name == b.name)
    }

    /// Append the samplers for one named texture to a draw's private pool and collect
    /// the corresponding handles for `pack_cbuf0`.
    pub fn bind_texture(&self, name: LiveId, header: u32, pool: &mut Vec<u8>, handles: &mut Vec<(LiveId, u32)>) -> Result<(), NvError> {
        let group = self.texture_groups().find(|g| g[0].name == name).ok_or(bad("a texture the shader does not have"))?;
        for t in group {
            handles.push((name, crate::tic::handle(header, handles.len() as u32)));
            pool.extend_from_slice(&crate::tic::entry_bytes(&t.tsc().encode()));
        }
        Ok(())
    }

    /// The copies that fill a draw's constant bank 0 from the frame's uniform blocks: by
    /// block and source offset, uniforms that follow one another in both their block and the
    /// bank as one copy. What a backend keeps per pipeline and runs per draw.
    pub fn bank_copies(&self) -> Vec<BankCopy> {
        let mut order: Vec<&GfxUniform> = self.uniforms.iter().collect();
        order.sort_by_key(|u| (u.block, u.src_offset));
        let mut copies: Vec<BankCopy> = Vec::with_capacity(order.len());
        for u in order {
            match copies.last_mut() {
                Some(c) if c.block == u.block && c.src + c.bytes == u.src_offset && c.dst + c.bytes == u.offset => c.bytes += 4 * u.words,
                _ => copies.push(BankCopy { block: u.block, src: u.src_offset, dst: u.offset, bytes: 4 * u.words }),
            }
        }
        copies
    }

    /// A draw's constant bank 0: `copies` (`bank_copies`) run from the frame's `blocks`, then
    /// the textures' handles and sizes (width, height), one per entry in `textures`
    /// (a texture past `handles` keeps handle 0, one past `sizes` size 0). O(the bank's bytes).
    /// A block shorter than the shader reads from it is refused: such a draw is not drawn.
    pub fn pack_bank(&self, copies: &[BankCopy], blocks: &[&[u8]; block::COUNT], handles: &[u32], sizes: &[[f32; 2]]) -> Result<Vec<u8>, NvError> {
        let mut bank = Vec::new();
        self.pack_bank_into(copies, blocks, handles, sizes, &mut bank)?;
        Ok(bank)
    }

    /// [`Self::pack_bank`] into `bank`, whose storage a caller keeps from draw to draw.
    pub fn pack_bank_into(&self, copies: &[BankCopy], blocks: &[&[u8]; block::COUNT], handles: &[u32], sizes: &[[f32; 2]], bank: &mut Vec<u8>) -> Result<(), NvError> {
        bank.clear();
        bank.resize(self.cbuf0_bytes as usize, 0);
        for c in copies {
            let src = blocks.get(usize::from(c.block)).and_then(|b| b.get(c.src as usize..)?.get(..c.bytes as usize));
            let dst = bank.get_mut(c.dst as usize..).and_then(|b| b.get_mut(..c.bytes as usize));
            match (src, dst) {
                (Some(src), Some(dst)) => dst.copy_from_slice(src),
                _ => return Err(bad("a uniform block shorter than its shader reads, or a copy outside constant bank 0")),
            }
        }
        for (t, handle) in self.textures.iter().zip(handles) {
            bank[t.offset as usize..][..4].copy_from_slice(&handle.to_le_bytes());
        }
        for (t, size) in self.textures.iter().zip(sizes) {
            if let Some(at) = t.size_offset {
                bank[at as usize..][..4].copy_from_slice(&size[0].to_le_bytes());
                bank[at as usize + 4..][..4].copy_from_slice(&size[1].to_le_bytes());
            }
        }
        Ok(())
    }

    /// Bytes from one vertex to the next in stream 0, and from one instance to the next in
    /// stream 1.
    pub fn geometry_stride(&self) -> u32 {
        4 * u32::from(self.geometry_words)
    }

    pub fn instance_stride(&self) -> u32 {
        4 * u32::from(self.instance_words)
    }

    /// The vertex attributes the programs read, for `Push3d::set_streams`: four words of the
    /// vertex each from stream 0, then four words of the instance record each from stream 1.
    pub fn vertex_attrs(&self) -> Vec<VertexAttr> {
        let of = |stream: u8, words: u16| (0..words.div_ceil(4)).map(move |a| VertexAttr { stream, offset: 16 * a, lanes: (words - 4 * a).min(4) as u8 });
        of(0, self.geometry_words).chain(of(1, self.instance_words)).collect()
    }

    /// One vertex from its named fields, each as many f32 as the field has. Fields left out
    /// stay zero; an unknown name or a wrong length is refused.
    pub fn pack_vertex(&self, values: &[(LiveId, &[f32])]) -> Result<Vec<u8>, NvError> {
        pack_record(&self.geometry, self.geometry_words, values)
    }

    /// One instance record from its named fields.
    pub fn pack_instance(&self, values: &[(LiveId, &[f32])]) -> Result<Vec<u8>, NvError> {
        pack_record(&self.instance, self.instance_words, values)
    }

    /// Constant bank 0 from named values: a uniform's words (as many as it has) and a
    /// texture's handles in sampler order. Unnamed fields stay zero.
    pub fn pack_cbuf0(&self, uniforms: &[(LiveId, &[u32])], textures: &[(LiveId, u32)]) -> Result<Vec<u8>, NvError> {
        let mut bank = vec![0u8; self.cbuf0_bytes as usize];
        let mut put = |offset: u32, words: &[u32]| {
            for (k, w) in words.iter().enumerate() {
                bank[offset as usize + 4 * k..][..4].copy_from_slice(&w.to_le_bytes());
            }
        };
        for &(name, words) in uniforms {
            let u = self.uniform(name).ok_or(bad("a uniform the shader does not have"))?;
            if words.len() != u.words as usize {
                return Err(bad("a uniform value of another length than the shader's"));
            }
            put(u.offset, words);
        }
        for handles in textures.chunk_by(|a, b| a.0 == b.0) {
            let group = self.texture_groups().find(|g| g[0].name == handles[0].0).ok_or(bad("a texture the shader does not have"))?;
            if group.len() != handles.len() {
                return Err(bad("the texture needs one handle per sampler"));
            }
            for (t, &(_, handle)) in group.iter().zip(handles) {
                put(t.offset, &[handle]);
            }
        }
        Ok(bank)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_os_nv_sass::isa::{isa_for, AtomOp, Inst, MemWidth, PhysInst, ShflMode, SpecialReg, Src, SHFL_QUAD_CLAMP};
    use makepad_script::shader_backend::ShaderBackend;
    use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
    use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

    /// A Splash draw shader (an object with `vertex` and `fragment`) through the whole
    /// compiler, into its container.
    pub(crate) fn splash_draw_binary(src: &str) -> Result<NvDrawBinary, String> {
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
        let value = vm.eval(ScriptMod::new("", "", "draw.splash", 0, 0, &code, &[]));
        let errors = vm.take_errors();
        if !errors.is_empty() {
            return Err(format!("splash: {errors:?}"));
        }
        let obj = value.as_object().ok_or("the document must evaluate to a draw shader object")?;
        let output = compile_draw_shader_ir_with(&mut vm, obj, &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false));
        if output.has_errors {
            return Err(output.errors.join("\n"));
        }
        let mut ir = output.ir.clone();
        NvDrawBinary::compile(&output, &mut ir, &vm, CompileOptions::default()).map_err(|e| e.to_string())
    }

    /// A unit quad placed by an instance rectangle, with a varying, an instance colour the
    /// fragment stage reads, two uniforms, a derivative and a discard.
    pub(crate) const QUADS: &str = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        rect: shader.instance(vec4f)
        tint: shader.instance(vec4f)
        gain: shader.uniform(f32)
        cut: shader.uniform(f32)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            let p = self.rect.xy + self.geom * self.rect.zw
            // y up: clip y = +1 is the top row, so the rectangle is placed in top-left pixels
            self.vertex_pos = vec4f(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0)
        }
        fragment: fn() {
            let uv = self.uv
            if uv.y > self.cut { discard() }
            self.pixel = self.tint * vec4f(uv.x, uv.y, dFdx(uv.x) * self.gain, 1.0)
        }
    }"#;

    pub(crate) fn refix(mut b: Vec<u8>) -> Vec<u8> {
        let crc = crc32(&b[16..]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub(crate) fn inst(opc: Opc, d: Option<u8>, a: Option<u8>, b: Src<u8>) -> PhysInst {
        let mut i = Inst::new(opc);
        (i.d, i.a, i.b) = (d, a, b);
        i
    }

    fn word(i: &PhysInst, k: usize) -> [u8; 16] {
        isa_for(SassArch::Sm120).unwrap().encode_inst(i, 16 * k as u32, &[]).unwrap().to_bytes()
    }

    fn insts(s: &GfxStage) -> Vec<PhysInst> {
        s.code_bytes.chunks_exact(16).enumerate().map(|(k, w)| disasm::decode(SassWord::from_bytes(w), 16 * k as u32).unwrap().inst).collect()
    }

    /// `bin` with instruction `k` of one of its programs replaced.
    pub(crate) fn patched(bin: &NvDrawBinary, stage: Stage, k: usize, i: &PhysInst) -> NvDrawBinary {
        let mut b = bin.clone();
        let s = if stage == Stage::Vertex { &mut b.vertex } else { &mut b.fragment };
        s.code_bytes[16 * k..][..16].copy_from_slice(&word(i, k));
        b
    }

    /// What `validate` says of `b`, and that the file with a matching CRC is refused the same
    /// way (a valid one decodes back to `b`).
    fn verdict(b: &NvDrawBinary) -> Result<(), &'static str> {
        let said = match b.validate() {
            Ok(()) => Ok(()),
            Err(NvError::InvalidArg(why)) => Err(why),
            Err(e) => panic!("validate: {e}"),
        };
        let file = NvDrawBinary::decode(&file_of(&splash_draw_binary(QUADS).unwrap(), b));
        assert_eq!(file.is_ok(), said.is_ok(), "the file and the structure agree: {said:?}");
        said
    }

    /// The file of `b`'s programs (headers, register counts and code), whether they pass or
    /// not, under a CRC that matches. `encode` validates first, so the file is laid out from
    /// `good` (the same shader as compiled, its code of the same lengths) and the programs
    /// are put in their place afterwards.
    pub(crate) fn file_of(good: &NvDrawBinary, b: &NvDrawBinary) -> Vec<u8> {
        assert_eq!((good.vertex.code_bytes.len(), good.fragment.code_bytes.len()), (b.vertex.code_bytes.len(), b.fragment.code_bytes.len()));
        let mut raw = good.encode().unwrap();
        let code = raw.len() - b.vertex.code_bytes.len() - b.fragment.code_bytes.len();
        raw[code..][..b.vertex.code_bytes.len()].copy_from_slice(&b.vertex.code_bytes);
        raw[code + b.vertex.code_bytes.len()..].copy_from_slice(&b.fragment.code_bytes);
        (raw[40], raw[41]) = (b.vertex.reg_count, b.fragment.reg_count);
        raw[MKPGFX_HEADER_LEN..][..SPH_BYTES].copy_from_slice(&b.vertex.sph.to_bytes());
        raw[MKPGFX_HEADER_LEN + SPH_BYTES..][..SPH_BYTES].copy_from_slice(&b.fragment.sph.to_bytes());
        refix(raw)
    }

    #[test]
    fn mkpgfx_loader_refuses_compute_only_opcodes() {
        let bin = splash_draw_binary(QUADS).unwrap();
        assert_eq!(verdict(&bin), Ok(()));
        let b32 = MemWidth::B32;
        // What a compute kernel reaches memory, its neighbours and the launch with. None is a
        // draw stage's; the registers are ones both programs have.
        let cases = [
            inst(Opc::Ldg { width: b32, offset: 0 }, Some(2), Some(0), Src::Zero),
            inst(Opc::Stg { width: b32, offset: 0 }, None, Some(0), Src::Reg(2)),
            inst(Opc::Lds { width: b32, offset: 0 }, Some(2), Some(0), Src::Zero),
            inst(Opc::Sts { width: b32, offset: 0 }, None, Some(0), Src::Reg(2)),
            inst(Opc::Atomg { op: AtomOp::Add, signed: false, offset: 0 }, Some(2), Some(0), Src::Reg(3)),
            inst(Opc::S2R(SpecialReg::TidX), Some(2), None, Src::Zero),
            inst(Opc::BarSync, None, None, Src::Zero),
        ];
        for stage in [Stage::Vertex, Stage::Fragment] {
            for i in &cases {
                assert!(i.opc.is_compute_only() && !i.opc.is_stage_only());
                assert_eq!(verdict(&patched(&bin, stage, 0, i)), Err("an MKPGFX1 program with a compute-only instruction"), "{:?} in the {stage:?} program", i.opc);
            }
        }
        // A shuffle inside the pixel quad is how a fragment program takes a derivative; a
        // vertex program has no quad.
        let shfl = inst(Opc::Shfl { mode: ShflMode::Bfly, lane: Some(1), clamp: SHFL_QUAD_CLAMP }, Some(2), Some(0), Src::Zero);
        assert_eq!(verdict(&patched(&bin, Stage::Fragment, 0, &shfl)), Ok(()));
        assert_eq!(verdict(&patched(&bin, Stage::Vertex, 0, &shfl)), Err("an MKPGFX1 program with a compute-only instruction"));
        // The compiler refuses by the same list (`Opc::is_compute_only`), so the two cannot
        // drift: nothing either stage of the shader holds is on it but the fragment's SHFL.
        assert!(insts(&bin.vertex).iter().all(|i| !i.opc.is_compute_only()));
        assert!(insts(&bin.fragment).iter().all(|i| !i.opc.is_compute_only() || matches!(i.opc, Opc::Shfl { .. })));
    }

    #[test]
    fn mkpgfx_loader_refuses_register_past_count() {
        let bin = splash_draw_binary(QUADS).unwrap();
        const PAST: &str = "an MKPGFX1 program that names a register past its count";
        for stage in [Stage::Vertex, Stage::Fragment] {
            let of = |b: &NvDrawBinary| if stage == Stage::Vertex { b.vertex.clone() } else { b.fragment.clone() };
            let s = of(&bin);
            let need = insts(&s).iter().map(|i| i.reg_end()).max().unwrap();
            assert!(need >= 4 && need <= u16::from(s.reg_count), "{stage:?}: the compiler's count covers its code ({need} of {})", s.reg_count);
            // The count the code needs passes; one register fewer does not.
            let with_count = |n: u8| {
                let mut b = bin.clone();
                if stage == Stage::Vertex { b.vertex.reg_count = n } else { b.fragment.reg_count = n }
                b
            };
            assert_eq!(verdict(&with_count(need as u8)), Ok(()), "{stage:?}: exactly the registers its code names");
            assert_eq!(verdict(&with_count(need as u8 - 1)), Err(PAST), "{stage:?}: one register short");
            // A destination, a source, and an operand whose first register is inside the file
            // while its width runs past the end (a 4-word load into the last two registers).
            let n = s.reg_count;
            let mov = |d: u8, b: u8| inst(Opc::Mov, Some(d), None, Src::Reg(b));
            assert_eq!(verdict(&patched(&bin, stage, 0, &mov(n - 1, 0))), Ok(()), "{stage:?}: the last register");
            assert_eq!(verdict(&patched(&bin, stage, 0, &mov(n, 0))), Err(PAST), "{stage:?}: a destination past the count");
            assert_eq!(verdict(&patched(&bin, stage, 0, &mov(0, n))), Err(PAST), "{stage:?}: a source past the count");
            assert_eq!(verdict(&patched(&bin, stage, 0, &mov(0, 254))), Err(PAST), "{stage:?}: R254");
            let wide = inst(Opc::Ldc { offset: 0, wide: true }, Some(n - 1), None, Src::Zero);
            assert_eq!(wide.reg_end(), u16::from(n) + 1);
            assert_eq!(verdict(&patched(&bin, stage, 0, &wide)), Err(PAST), "{stage:?}: a two-register load into the last register");
        }
        // A fragment program's outputs are read from R(4k + lane) when it exits: a header
        // that writes a lane whose register the count does not cover is refused too.
        let mut b = bin.clone();
        b.fragment.sph.mark_target(1, 0).unwrap();
        b.fragment.reg_count = 4;
        let short = verdict(&b);
        assert!(short == Err(PAST) || short == Err("an MKPGFX1 fragment program writing a target from a register past its count"), "{short:?}");
        // A gap in the targets a header writes (A5's rule, in the loader as in the compiler).
        let mut b = bin.clone();
        b.fragment.sph.mark_target(2, 0).unwrap();
        b.fragment.reg_count = b.fragment.reg_count.max(12);
        assert_eq!(verdict(&b), Err("an MKPGFX1 fragment program writing colour targets with a gap between them"));
    }

    #[test]
    fn mkpgfx_loader_requires_final_exit() {
        let bin = splash_draw_binary(QUADS).unwrap();
        const OPEN: &str = "an MKPGFX1 program that does not end at an unguarded EXIT";
        for stage in [Stage::Vertex, Stage::Fragment] {
            let s = if stage == Stage::Vertex { &bin.vertex } else { &bin.fragment };
            let code = insts(s);
            // As compiled: the body ends at an EXIT nothing guards, and what follows is the pad
            // (a branch to itself, then NOPs to a multiple of eight instructions).
            let exit = code.iter().rposition(|i| i.opc == Opc::Exit).unwrap();
            assert!(code[exit].guard.is_none() && exit + 1 < code.len() && code.len() % 8 == 0);
            assert_eq!(code[exit + 1].opc, Opc::Bra { target: 16 * (exit as u32 + 1) }, "{stage:?}: the pad starts with a branch to itself");
            assert!(code[exit + 2..].iter().all(|i| i.opc == Opc::Nop && i.guard.is_none()));
            // No EXIT at the end: the last instruction falls into the pad.
            assert_eq!(verdict(&patched(&bin, stage, exit, &Inst::new(Opc::Nop))), Err(OPEN), "{stage:?}: the EXIT replaced by a NOP");
            // An EXIT a predicate guards is one a thread can run past.
            let mut guarded: PhysInst = Inst::new(Opc::Exit);
            guarded.guard = Some((0, false));
            assert_eq!(verdict(&patched(&bin, stage, exit, &guarded)), Err(OPEN), "{stage:?}: a guarded EXIT last");
            // An instruction after the EXIT that is not the pad: code a branch could reach,
            // with nothing ending it.
            let mov = inst(Opc::Mov, Some(0), None, Src::Reg(1));
            assert_eq!(verdict(&patched(&bin, stage, code.len() - 1, &mov)), Err(OPEN), "{stage:?}: code after the EXIT");
            // A branch elsewhere is not the pad either.
            let back: PhysInst = Inst::new(Opc::Bra { target: 0 });
            let k = exit + 1;
            let mut b = bin.clone();
            let t = if stage == Stage::Vertex { &mut b.vertex } else { &mut b.fragment };
            t.code_bytes[16 * k..][..16].copy_from_slice(&isa_for(SassArch::Sm120).unwrap().encode_inst(&back, 16 * k as u32, &[0]).unwrap().to_bytes());
            assert_eq!(insts(t)[k].opc, Opc::Bra { target: 0 });
            assert_eq!(verdict(&b), Err(OPEN), "{stage:?}: a branch back to the start after the EXIT");
        }
        // The pad is not required: a program cut right after its EXIT is whole.
        let mut b = bin.clone();
        let exit = insts(&b.vertex).iter().rposition(|i| i.opc == Opc::Exit).unwrap();
        b.vertex.code_bytes.truncate(16 * (exit + 1));
        b.validate().unwrap();
        assert_eq!(NvDrawBinary::decode(&b.encode().unwrap()).unwrap(), b);
        // And one cut before it is not.
        b.vertex.code_bytes.truncate(16 * exit);
        assert!(matches!(b.validate(), Err(NvError::InvalidArg(OPEN))));
    }

    #[test]
    fn check_stage_refuses_branch_past_exit_and_into_pad() {
        let bin = splash_draw_binary(QUADS).unwrap();
        const BRA: &str = "an MKPGFX1 program with a BRA past its final EXIT or into its pad";
        let isa = isa_for(SassArch::Sm120).unwrap();
        // `bin` with instruction `k` a branch whose word was encoded at `at` to byte `target`:
        // a branch is pc-relative, so a word made for another place lands elsewhere.
        let branch = |stage: Stage, k: usize, at: usize, target: u32, guarded: bool| {
            let mut i: PhysInst = Inst::new(Opc::Bra { target: 0 });
            if guarded {
                i.guard = Some((0, false));
            }
            let mut b = bin.clone();
            let s = if stage == Stage::Vertex { &mut b.vertex } else { &mut b.fragment };
            s.code_bytes[16 * k..][..16].copy_from_slice(&isa.encode_inst(&i, 16 * at as u32, &[target]).unwrap().to_bytes());
            b
        };
        for stage in [Stage::Vertex, Stage::Fragment] {
            let s = if stage == Stage::Vertex { &bin.vertex } else { &bin.fragment };
            let code = insts(s);
            let exit = code.iter().rposition(|i| i.opc == Opc::Exit).unwrap();
            let end = 16 * code.len() as u32;
            // The first instruction of the body becomes the branch, guarded or not.
            for guarded in [false, true] {
                let past = branch(stage, 0, 0, end + 16, guarded);
                assert_eq!(verdict(&past), Err(BRA), "{stage:?} (guarded {guarded}): a branch past the code");
                let pad = (exit + 2).min(code.len() - 1);
                let into_pad = branch(stage, 0, 0, 16 * pad as u32, guarded);
                assert_eq!(insts(if stage == Stage::Vertex { &into_pad.vertex } else { &into_pad.fragment })[0].opc, Opc::Bra { target: 16 * pad as u32 });
                assert_eq!(verdict(&into_pad), Err(BRA), "{stage:?} (guarded {guarded}): a branch into the pad after the EXIT");
                // A word that branches back 16 * (k + 1) bytes from instruction k, put at 0:
                // a negative target, which wraps to a huge one.
                let k = exit.min(8);
                let wrapped = branch(stage, 0, k, 0, guarded);
                let t = match insts(if stage == Stage::Vertex { &wrapped.vertex } else { &wrapped.fragment })[0].opc {
                    Opc::Bra { target } => target,
                    o => panic!("{o:?}"),
                };
                assert!(t > end, "{stage:?}: the wrapped target {t:#x}");
                assert_eq!(verdict(&wrapped), Err(BRA), "{stage:?} (guarded {guarded}): a wrapped negative target");
                // A target off an instruction's start.
                assert_eq!(verdict(&branch(stage, 0, 0, 8, guarded)), Err(BRA), "{stage:?} (guarded {guarded}): a target inside an instruction");
                // A displacement 4 GiB further than the target the decoder reports (bit 30
                // of the displacement's words is bit 56 of the low half).
                let mut far = branch(stage, 0, 0, 16, guarded);
                let t = if stage == Stage::Vertex { &mut far.vertex } else { &mut far.fragment };
                let mut w = SassWord::from_bytes(&t.code_bytes[..16]);
                w.lo |= 1 << 56;
                t.code_bytes[..16].copy_from_slice(&w.to_bytes());
                assert_eq!(insts(t)[0].opc, Opc::Bra { target: 16 }, "the decoder's u32 target hides the far one");
                assert_eq!(verdict(&far), Err(BRA), "{stage:?} (guarded {guarded}): a branch 4 GiB past its decoded target");
                // A loop back to the start before the EXIT still loads, and a branch to the EXIT.
                assert_eq!(verdict(&branch(stage, exit - 1, exit - 1, 0, guarded)), Ok(()), "{stage:?} (guarded {guarded}): a loop back before the EXIT");
                assert_eq!(verdict(&branch(stage, 0, 0, 16 * exit as u32, guarded)), Ok(()), "{stage:?} (guarded {guarded}): a branch to the EXIT");
            }
        }
    }

    #[test]
    fn frame_skips_draw_with_rows_past_instance_buffer() {
        // 100 vertices of 16 bytes, 60 indices of 2 bytes, 10 instance records of 32 bytes.
        let b = DrawBounds::of(1600, 16, Some((120, 2)), Some((320, 32)));
        assert_eq!(b, DrawBounds { inst_rows: Some(10), indices: Some(60), vertices: 100 });
        let plain = DrawBounds { indices: None, ..b };
        assert_eq!(checked_runs(0, 10, &[], [0, 60], &b), Ok(()), "the whole buffers");
        assert_eq!(checked_runs(4, 6, &[], [54, 6], &b), Ok(()));
        assert_eq!(checked_runs(2, 0, &[[0, 3], [5, 3]], [0, 100], &plain), Ok(()), "runs from the offset, and every vertex");
        // The three draws hal_nv skips, each with its cause, whatever the sums would wrap to.
        assert_eq!(checked_runs(0, u32::MAX, &[], [0, 3], &b), Err(DrawBoundsCause::InstanceRows), "inst.count = u32::MAX");
        assert_eq!(checked_runs(u32::MAX, 1, &[], [0, 3], &b), Err(DrawBoundsCause::InstanceRows), "an offset that wraps in u32");
        assert_eq!(checked_runs(2, 0, &[[0, 3], [7, 2]], [0, 3], &b), Err(DrawBoundsCause::InstanceRows), "a range past the buffer");
        assert_eq!(checked_runs(0, 1, &[[u32::MAX, 2]], [0, 3], &b), Err(DrawBoundsCause::InstanceRows), "a range start that wraps");
        assert_eq!(checked_runs(0, 1, &[], [58, 3], &b), Err(DrawBoundsCause::Indices), "index past the index buffer");
        assert_eq!(checked_runs(0, 1, &[], [u32::MAX, 2], &b), Err(DrawBoundsCause::Indices), "a first index that wraps");
        assert_eq!(checked_runs(0, 1, &[], [99, 2], &plain), Err(DrawBoundsCause::Vertices), "vertices past the vertex buffer");
        // No instance stream: the rows are not read, so not bounded; no vertex words: the same.
        let no_inst = DrawBounds::of(0, 0, None, None);
        assert_eq!(checked_runs(0, u32::MAX, &[], [0, 3], &no_inst), Ok(()));
    }

    #[test]
    fn texture_update_rejects_rect_before_sizing() {
        // The rectangle is checked before its bytes are computed: no overflow, no panic.
        assert_eq!(texture_rect_bytes(1, 0, u32::MAX, u32::MAX, 64, 64, 4, usize::MAX), None, "w = h = u32::MAX at x = 1");
        assert_eq!(texture_rect_bytes(0, 1, 64, u32::MAX, 64, 64, 16, usize::MAX), None, "y + h wraps");
        assert_eq!(texture_rect_bytes(0, 0, 0, 4, 64, 64, 4, 1024), None, "an empty rectangle");
        assert_eq!(texture_rect_bytes(60, 0, 8, 1, 64, 64, 4, 1024), None, "past the right edge");
        assert_eq!(texture_rect_bytes(0, 0, 64, 64, 64, 64, 4, 64 * 64 * 4 - 1), None, "a byte short");
        assert_eq!(texture_rect_bytes(0, 0, 64, 64, 64, 64, 4, 64 * 64 * 4), Some(64 * 64 * 4));
        assert_eq!(texture_rect_bytes(3, 5, 2, 1, 7, 6, 16, 32), Some(32), "a float texel is 16 bytes");
    }

    /// A shader that reads every block of uniforms a frame gives a draw. A struct written in
    /// a script is named by the field that declares it, so the three buffers every draw
    /// shader may read are declared under the names the app framework's own types have.
    const BLOCKS: &str = r#"
    let DrawPassUniforms = struct{c0: vec4f, c1: vec4f, c2: vec4f, c3: vec4f, time: f32, dpi: f32, pad0: f32, pad1: f32}
    let DrawCallUniforms = struct{zbias: f32, premultiplied: f32, pad2: f32, pad3: f32}
    let DrawListUniforms = struct{view_clip: vec4f, view_shift: vec2f, on: f32, pad2: f32}
    let Mine = struct{k: vec4f}
    let Other = struct{m: vec4f, n: vec4f}
    {
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        DrawPassUniforms: shader.uniform_buffer(DrawPassUniforms)
        mine: shader.uniform_buffer(Mine)
        DrawCallUniforms: shader.uniform_buffer(DrawCallUniforms)
        other: shader.uniform_buffer(Other)
        DrawListUniforms: shader.uniform_buffer(DrawListUniforms)
        a: shader.uniform(f32)
        b: shader.uniform(vec2f)
        c: shader.uniform(vec3f)
        d: shader.uniform(f32)
        e: shader.uniform(f32)
        vertex: fn() {
            let p = self.geom + self.DrawListUniforms.view_shift
            self.vertex_pos = vec4f(p.x * self.DrawPassUniforms.dpi, p.y, self.DrawCallUniforms.zbias, 1.0)
        }
        fragment: fn() {
            self.pixel = vec4f(self.a + self.e, self.b.y, self.c.z, self.DrawPassUniforms.time) * self.mine.k + self.other.n * self.d
        }
    }"#;

    /// `b` with a texture whose handle is a new word at the end of a bank grown by `grow`
    /// bytes, its size at `size_offset`.
    fn sized_texture(b: &mut NvDrawBinary, grow: u32, size_offset: Option<u32>) {
        b.textures.push(GfxTexture { name: LiveId::from_str("t"), offset: b.cbuf0_bytes, size_offset, filter: TscFilter::Point, address: TscAddress::Wrap, compare: false });
        b.cbuf0_bytes += grow;
    }

    #[test]
    fn mkpgfx2_uniform_blocks_roundtrip() {
        let bin = splash_draw_binary(BLOCKS).unwrap();
        // Where each uniform's words come from: the three buffers every draw shader may read
        // by their type, the shader's own buffers in declaration order, and its uniforms
        // placed one after the other with the std140 rule (the vec2 on two words, the vec3
        // on four, a scalar wherever the last field ended).
        let from = |name: &str| {
            let u = bin.uniform(LiveId::from_str(name)).unwrap_or_else(|| panic!("no uniform {name}"));
            (u.block, u.src_offset, u.words)
        };
        assert_eq!((from("DrawPassUniforms"), from("DrawCallUniforms"), from("DrawListUniforms")), ((block::PASS, 0, 20), (block::DRAW_CALL, 0, 4), (block::DRAW_LIST, 0, 8)));
        assert_eq!((from("mine"), from("other")), ((block::UBUF0, 0, 4), (block::UBUF0 + 1, 0, 8)));
        assert_eq!([from("a"), from("b"), from("c"), from("d"), from("e")], [(block::DYN, 0, 1), (block::DYN, 8, 2), (block::DYN, 16, 3), (block::DYN, 28, 1), (block::DYN, 32, 1)]);
        assert!(bin.uniforms.iter().all(|u| u.block != block::SCOPE), "no scope uniform in this shader");

        // Version 3 on disk, 24 bytes a uniform and 20 a texture, and back the same, byte for byte.
        let bytes = bin.encode().unwrap();
        assert_eq!((&bytes[..8], u16::from_le_bytes([bytes[8], bytes[9]])), (&b"MKPGFX1\0"[..], 3));
        let tables = 16 * (bin.geometry.len() + bin.instance.len()) + 24 * bin.uniforms.len() + 20 * bin.textures.len();
        assert_eq!(bytes.len(), MKPGFX_HEADER_LEN + 2 * SPH_BYTES + tables + bin.vertex.code_bytes.len() + bin.fragment.code_bytes.len());
        let back = NvDrawBinary::decode(&bytes).unwrap();
        assert_eq!(back, bin);
        assert_eq!(back.encode().unwrap(), bytes);
        // A texture whose size the programs read: its two words after its handle, on disk
        // and back, and packed from the sizes given.
        let mut sized = bin.clone();
        let handle_at = sized.cbuf0_bytes;
        sized_texture(&mut sized, 12, Some(handle_at + 4));
        let file = sized.encode().unwrap();
        assert_eq!(file.len(), bytes.len() + 20);
        assert_eq!(NvDrawBinary::decode(&file).unwrap(), sized);
        let empty: [&[u8]; block::COUNT] = [&[]; block::COUNT];
        let bank = NvDrawBinary { uniforms: Vec::new(), ..sized.clone() }.pack_bank(&[], &empty, &[0x1234], &[[7.0, 3.0]]).unwrap();
        let at = handle_at as usize;
        assert_eq!(bank[at..at + 12], [0x1234u32.to_le_bytes(), 7f32.to_le_bytes(), 3f32.to_le_bytes()].concat()[..], "the handle, then width and height");
        // A file of the versions before it is not read.
        let mut old = bytes.clone();
        old[8] = 2;
        assert_eq!(NvDrawBinary::decode(&refix(old.clone())).err(), Some(bad("an MKPGFX1 version this driver does not read")));
        old[8] = 1;
        assert_eq!(NvDrawBinary::decode(&refix(old)).err(), Some(bad("an MKPGFX1 version this driver does not read")));

        // The copy list fills the bank from the frame's blocks exactly as packing every
        // uniform by its name does. Each block's words say which block and which word.
        let copies = bin.bank_copies();
        let word = |b: u16, k: u32| 0x0100_0000 * u32::from(b + 1) + k;
        let blocks: Vec<Vec<u8>> = (0..block::COUNT as u16).map(|b| (0..24).flat_map(|k| word(b, k).to_le_bytes()).collect()).collect();
        let views: [&[u8]; block::COUNT] = core::array::from_fn(|b| blocks[b].as_slice());
        let named: Vec<(LiveId, Vec<u32>)> = bin.uniforms.iter().map(|u| (u.name, (0..u.words).map(|k| word(u.block, u.src_offset / 4 + k)).collect())).collect();
        let by_name = bin.pack_cbuf0(&named.iter().map(|(n, w)| (*n, w.as_slice())).collect::<Vec<_>>(), &[]).unwrap();
        assert_eq!(bin.pack_bank(&copies, &views, &[], &[]).unwrap(), by_name);
        assert_eq!(copies.iter().map(|c| c.bytes).sum::<u32>(), bin.cbuf0_bytes, "every word of the bank is copied once");
        assert!(copies.len() <= bin.uniforms.len() && copies.windows(2).all(|w| (w[0].block, w[0].src) < (w[1].block, w[1].src)), "by block and offset: {copies:?}");
        // Uniforms that follow one another in their block and in the bank are one copy: the
        // vec2, the vec3 and the two scalars behind it. `a` is alone: the vec2 sits two words on.
        let (a, b) = (bin.uniform(LiveId::from_str("a")).unwrap(), bin.uniform(LiveId::from_str("b")).unwrap());
        let own: Vec<BankCopy> = copies.iter().copied().filter(|c| c.block == block::DYN).collect();
        assert_eq!(own, [BankCopy { block: block::DYN, src: 0, dst: a.offset, bytes: 4 }, BankCopy { block: block::DYN, src: 8, dst: b.offset, bytes: 28 }]);
        // A block shorter than the shader reads from it: the draw's bank is refused.
        let mut short = views;
        short[usize::from(block::PASS)] = &blocks[0][..76];
        assert!(bin.pack_bank(&copies, &short, &[], &[]).is_err());
        // A kept bank is packed like a new one, in the storage it has: what a longer draw's
        // bank or a refused one left in it does not show.
        let mut kept = vec![0xee; sized.cbuf0_bytes as usize + 64];
        let storage = (kept.as_ptr(), kept.capacity());
        assert!(bin.pack_bank_into(&copies, &short, &[], &[], &mut kept).is_err());
        for (bin, handles, sizes) in [(&sized, &[0x1234][..], &[[7.0, 3.0]][..]), (&bin, &[], &[]), (&sized, &[], &[])] {
            bin.pack_bank_into(&copies, &views, handles, sizes, &mut kept).unwrap();
            assert_eq!(kept, bin.pack_bank(&copies, &views, handles, sizes).unwrap());
            assert_eq!((kept.as_ptr(), kept.capacity()), storage);
        }
        short[usize::from(block::PASS)] = &blocks[0][..80];
        assert_eq!(bin.pack_bank(&copies, &short, &[], &[]).unwrap(), by_name);

        // What the loader refuses of the block table, in the structure and under a good CRC.
        let at = MKPGFX_HEADER_LEN + 2 * SPH_BYTES + 16 * (bin.geometry.len() + bin.instance.len());
        const NO_BLOCK: &str = "an MKPGFX1 uniform from a block there is none of, or off its words";
        for (what, field, value) in [("a tenth block", 16usize, block::COUNT as u32), ("a source offset off its words", 20, 2), ("a source past 4 GiB", 20, 0xFFFF_FFFC)] {
            let mut raw = bytes.clone();
            let n = if field == 16 { 2 } else { 4 };
            raw[at + field..][..n].copy_from_slice(&value.to_le_bytes()[..n]);
            assert_eq!(NvDrawBinary::decode(&refix(raw)).err(), Some(bad(NO_BLOCK)), "{what}");
        }
        let mut raw = bytes.clone();
        raw[at + 18] = 1;
        assert_eq!(NvDrawBinary::decode(&refix(raw)).err(), Some(bad("nonzero reserved MKPGFX1 uniform bytes")));
        let mut b = bin.clone();
        b.uniforms[0].block = block::COUNT as u16;
        assert_eq!((b.validate().err(), b.encode().err()), (Some(bad(NO_BLOCK)), Some(bad(NO_BLOCK))));

        // A fifth buffer of the shader's own has no slot in a draw; a buffer whose struct has
        // a hole in it (a vec3 behind a scalar starts four words on) is not a copy. Both refused.
        let five = BLOCKS.replace("let Mine", "let B3 = struct{v: vec4f}\n    let B4 = struct{v: vec4f}\n    let B5 = struct{v: vec4f}\n    let Mine").replace("mine: shader", "b3: shader.uniform_buffer(B3)\n        b4: shader.uniform_buffer(B4)\n        b5: shader.uniform_buffer(B5)\n        mine: shader");
        assert!(splash_draw_binary(&five).unwrap_err().contains("more uniform buffers of its own than a draw binds"));
        let holes = BLOCKS.replace("let Mine = struct{k: vec4f}", "let Mine = struct{s: f32, k: vec3f}").replace("* self.mine.k +", "* self.mine.s +");
        assert!(splash_draw_binary(&holes).unwrap_err().contains("not its components as tight words"), "{:?}", splash_draw_binary(&holes).err());
    }

    #[test]
    fn gfx_container_rejects_corrupt_crc_and_bad_sph() {
        let bin = splash_draw_binary(QUADS).unwrap();
        // What the container says of the shader: its streams, its bank and its programs.
        assert_eq!((bin.geometry_words, bin.instance_words, bin.geometry_stride(), bin.instance_stride()), (2, 8, 8, 32));
        let (geom, rect, tint) = (LiveId::from_str("geom"), LiveId::from_str("rect"), LiveId::from_str("tint"));
        assert_eq!(bin.geometry, [GfxField { name: geom, offset: 0, words: 2 }]);
        assert_eq!(bin.instance.len(), 2, "the rectangle and the colour");
        let record = bin.pack_instance(&[(tint, &[5.0, 6.0, 7.0, 8.0]), (rect, &[1.0, 2.0, 3.0, 4.0])]).unwrap();
        let at = |name| usize::from(bin.instance.iter().find(|f| f.name == name).unwrap().offset);
        let lanes: Vec<f32> = record.chunks(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
        assert_eq!((&lanes[at(rect)..][..4], &lanes[at(tint)..][..4]), (&[1.0, 2.0, 3.0, 4.0][..], &[5.0, 6.0, 7.0, 8.0][..]), "each field's lanes at its own offset");
        assert_eq!(bin.pack_vertex(&[(geom, &[0.5, 0.25])]).unwrap(), [0.5f32.to_le_bytes(), 0.25f32.to_le_bytes()].concat());
        assert!(bin.pack_vertex(&[(rect, &[0.0; 4])]).is_err() && bin.pack_vertex(&[(geom, &[0.0; 3])]).is_err(), "an unknown field and a wrong length are refused");
        assert_eq!(
            bin.vertex_attrs(),
            [VertexAttr { stream: 0, offset: 0, lanes: 2 }, VertexAttr { stream: 1, offset: 0, lanes: 4 }, VertexAttr { stream: 1, offset: 16, lanes: 4 }],
            "the vertex's two words, then the instance record's eight"
        );
        let (gain, cut) = (LiveId::from_str("gain"), LiveId::from_str("cut"));
        assert_eq!((bin.uniforms.len(), bin.textures.len(), bin.cbuf0_bytes), (2, 0, 8));
        let bank = bin.pack_cbuf0(&[(cut, &[0.875f32.to_bits()]), (gain, &[8f32.to_bits()])], &[]).unwrap();
        let word = |name| f32::from_le_bytes(bank[bin.uniform(name).unwrap().offset as usize..][..4].try_into().unwrap());
        assert_eq!((word(gain), word(cut)), (8.0, 0.875), "each uniform's word at its own offset");
        assert!(bin.pack_cbuf0(&[(LiveId::from_str("none"), &[0])], &[]).is_err(), "an unknown uniform is refused");
        assert!(bin.pack_cbuf0(&[(gain, &[0, 0])], &[]).is_err(), "a value of another length is refused");
        assert!(bin.fragment.sph.kills() && !bin.vertex.sph.kills(), "the discard is in the fragment header");
        assert_eq!(bin.vertex.image().len(), SPH_BYTES + bin.vertex.code_bytes.len());
        assert_eq!(bin.vertex.image()[..SPH_BYTES], bin.vertex.sph.to_bytes());

        // It round-trips byte for byte.
        let bytes = bin.encode().unwrap();
        assert_eq!(&bytes[..8], b"MKPGFX1\0");
        let back = NvDrawBinary::decode(&bytes).unwrap();
        assert_eq!(back, bin);
        assert_eq!(back.encode().unwrap(), bytes, "re-encoding is byte-identical");

        // Any flipped bit, in the header, a program header, a table or the code, is caught.
        let (vs_sph, fs_sph, tables) = (MKPGFX_HEADER_LEN, MKPGFX_HEADER_LEN + SPH_BYTES, MKPGFX_HEADER_LEN + 2 * SPH_BYTES);
        for at in [0usize, 9, 11, 13, 17, 21, 29, 33, 37, 40, 42, 44, 50, vs_sph, vs_sph + 24, fs_sph + 1, tables, tables + 9, bytes.len() / 2, bytes.len() - 1] {
            let mut flipped = bytes.clone();
            flipped[at] ^= 0x04;
            assert!(NvDrawBinary::decode(&flipped).is_err(), "a flipped bit at {at} decoded");
        }
        // Under a CRC that matches again, the same checks still hold: the magic, the version,
        // the architecture, a reserved byte, a trailing byte and a truncation.
        for (at, v) in [(6usize, b'2'), (8, 1), (10, 100), (50, 1)] {
            let mut b = bytes.clone();
            b[at] = v;
            assert!(NvDrawBinary::decode(&refix(b)).is_err(), "header byte {at} = {v} decoded");
        }
        let mut long = bytes.clone();
        long.push(0);
        let n = long.len() as u32;
        long[16..20].copy_from_slice(&n.to_le_bytes());
        assert!(NvDrawBinary::decode(&refix(long)).is_err(), "a trailing byte under a matching length and CRC");
        assert!(NvDrawBinary::decode(&bytes[..bytes.len() - 16]).is_err(), "a truncation");

        // A program header that does not fit its program is refused with a good CRC too, in
        // the file and in the structure. Each case changes the header alone.
        let sph_cases: Vec<(&str, Box<dyn Fn(&mut NvDrawBinary)>)> = vec![
            ("the fragment's header on the vertex program", Box::new(|b| b.vertex.sph = b.fragment.sph.clone())),
            ("the vertex's header on the fragment program", Box::new(|b| b.fragment.sph = b.vertex.sph.clone())),
            ("a header version of 3", Box::new(|b| b.vertex.sph.words[0] ^= 7 << 5)),
            ("an input the vertex code loads, not declared", Box::new(|b| b.vertex.sph.words[6] &= !1)),
            ("the position the vertex code stores, not declared", Box::new(|b| b.vertex.sph.words[13] &= !(1 << 12))),
            ("a varying the fragment code reads, not declared", Box::new(|b| b.fragment.sph.words[6] &= !3)),
            ("a discard under a header that kills nothing", Box::new(|b| b.fragment.sph.words[0] &= !(1 << 15))),
            ("a varying the vertex code does not write", Box::new(|b| b.fragment.sph.words[7] |= 2 << 30)),
            ("a depth output", Box::new(|b| b.fragment.sph.words[19] |= 2)),
        ];
        for (what, f) in sph_cases {
            let mut b = bin.clone();
            f(&mut b);
            assert!(b.validate().is_err() && b.encode().is_err(), "{what}: passed validation");
            // The same header in a file whose CRC is right.
            let mut raw = bytes.clone();
            raw[vs_sph..fs_sph].copy_from_slice(&b.vertex.sph.to_bytes());
            raw[fs_sph..tables].copy_from_slice(&b.fragment.sph.to_bytes());
            assert!(NvDrawBinary::decode(&refix(raw)).is_err(), "{what}: decoded");
        }

        // What else validate refuses.
        let mutated: Vec<(&str, Box<dyn Fn(&mut NvDrawBinary)>)> = vec![
            ("no registers", Box::new(|b| b.fragment.reg_count = 0)),
            ("half an instruction", Box::new(|b| b.vertex.code_bytes.truncate(b.vertex.code_bytes.len() - 8))),
            ("no code", Box::new(|b| b.fragment.code_bytes.clear())),
            ("a word that is no instruction", Box::new(|b| b.vertex.code_bytes[..16].fill(0xFF))),
            ("a pixel instruction in the vertex program", Box::new(|b| b.vertex.code_bytes = b.fragment.code_bytes.clone())),
            ("a bank smaller than its uniforms", Box::new(|b| b.cbuf0_bytes = 4)),
            ("a bank off its words", Box::new(|b| b.cbuf0_bytes = 10)),
            ("two uniforms on one word", Box::new(|b| b.uniforms[1].offset = b.uniforms[0].offset)),
            ("a uniform off its words", Box::new(|b| b.uniforms[0].offset += 2)),
            ("a uniform of no words", Box::new(|b| b.uniforms[0].words = 0)),
            ("a repeated name", Box::new(|b| b.uniforms[1].name = b.uniforms[0].name)),
            ("a texture handle over a uniform", Box::new(|b| b.textures.push(GfxTexture { name: LiveId::from_str("t"), offset: 0, size_offset: None, filter: TscFilter::Point, address: TscAddress::Wrap, compare: false }))),
            ("a texture size over a uniform", Box::new(|b| sized_texture(b, 12, Some(0)))),
            ("a texture size past the bank", Box::new(|b| sized_texture(b, 8, Some(b.cbuf0_bytes + 4)))),
            ("a texture size off its words", Box::new(|b| sized_texture(b, 12, Some(b.cbuf0_bytes + 6)))),
            ("33 vertex attributes", Box::new(|b| b.instance_words = 4 * 32)),
            ("a field past its record", Box::new(|b| b.instance[1].offset = b.instance_words - 1)),
            ("a field of no words", Box::new(|b| b.geometry[0].words = 0)),
            ("a field named as a uniform is", Box::new(|b| b.geometry[0].name = b.uniforms[0].name)),
            ("another architecture", Box::new(|b| b.arch = SassArch::Sm90)),
        ];
        for (what, f) in mutated {
            let mut b = bin.clone();
            f(&mut b);
            assert!(b.validate().is_err() && b.encode().is_err(), "{what}: passed validation");
        }
    }

    #[test]
    fn baremetal_boot_shaders_compile_nv_sass_sm120() {
        use makepad_script::{id, NoTrap};

        const SRC: &str = include_str!("../../../../../tools/run/boot/resources/baremetal_boot.splash");
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        makepad_script::glyph_coverage::script_mod(&mut vm);
        let value = vm.eval(ScriptMod::new("", "baremetal_boot", "baremetal_boot.splash", 0, 0, SRC, &[]));
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "baremetal_boot.splash eval errors: {errors:?}");
        let root = value.as_object().expect("baremetal_boot.splash root object");

        for (name, key, expected_inst_words) in [
            ("boot_backdrop", id!(boot_backdrop), 0u16),
            ("boot_stars", id!(boot_stars), 8u16),
            ("boot_ring", id!(boot_ring), 12u16),
            ("boot_glyph", id!(boot_glyph), 14u16),
        ] {
            let shader = vm
                .heap()
                .value(root, key.into(), NoTrap)
                .as_object()
                .unwrap_or_else(|| panic!("missing shader `{name}` in baremetal_boot.splash"));
            let output = compile_draw_shader_ir_with(
                &mut vm,
                shader,
                &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
            );
            assert!(
                !output.has_errors,
                "{name} ShaderIR errors: {:?}",
                output.errors
            );
            let mut ir = output.ir.clone();
            let raw = NvDrawBinary::compile_dialect(&output, &mut ir, &vm)
                .unwrap_or_else(|e| panic!("{name} SM120 SASS compile failed: {e}"));
            let bin = NvDrawBinary::decode(&raw)
                .unwrap_or_else(|e| panic!("{name} MKPGFX1 decode failed: {e}"));
            assert_eq!(bin.encode().unwrap(), raw, "{name} MKPGFX1 roundtrip mismatch");
            assert_eq!(
                bin.instance_words, expected_inst_words,
                "{name} instance_words mismatch"
            );
            eprintln!(
                "[sm120] {name}: {} B | VS {} B, regs={} | FS {} B, regs={}",
                raw.len(),
                bin.vertex.code_bytes.len(),
                bin.vertex.reg_count,
                bin.fragment.code_bytes.len(),
                bin.fragment.reg_count,
            );
            assert!(
                bin.vertex.reg_count <= 48,
                "{name} VS reg_count={} exceeded <= 48 budget",
                bin.vertex.reg_count
            );
            assert!(
                bin.fragment.reg_count <= 48,
                "{name} FS reg_count={} exceeded <= 48 budget",
                bin.fragment.reg_count
            );
        }
    }
}
