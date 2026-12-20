#![forbid(unsafe_code)]

//! Backend emitter translating safety-hardened `IrModule`s into target driver
//! artifacts (`MSL`, `SPIR-V`, `HLSL`, `GLSL ES 3.00`) through `makepad-shader`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_shader::shader_ir_compute::{compute_target_layout, kernel_spirv_binding, ComputeLayout, ComputeSampler, ComputeTarget};
use makepad_shader::shader_ir_compute_text::compute_text;
use makepad_shader::shader_ir_spirv::ir_to_spirv;
use makepad_shader::shader_ir_text::{
    callees_first, lid, Dialect, TextCx,
};
use makepad_web_types::{GpuError, GpuTextureFormat};

use crate::{CompiledShaderBlob, ShaderTargetDialect};

/// Packed SPIR-V multi-stage header magic (`"MPVS"`). Single-stage shaders emit
/// raw SPIR-V starting with `0x0723_0203`; two-stage shaders pack `[MAGIC, v_len, f_len, ...v, ...f]`.
pub const SPIRV_PAIR_MAGIC: u32 = 0x5356_504d;
pub const SPIRV_MAGIC: u32 = 0x0723_0203;

/// What `@builtin(sample_mask)` and `@builtin(sample_index)` have for a location among a fragment
/// stage's inputs and outputs: the IR has no such built-ins, and nothing else is ever there.
pub(crate) const SAMPLE_MASK_LOCATION: u32 = u32::MAX;
pub(crate) const SAMPLE_INDEX_LOCATION: u32 = u32::MAX - 1;

/// Interpolation mode lives in the IR. Sampling selects the point where it is evaluated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sampling {
    #[default]
    Center,
    Centroid,
    Sample,
}

/// By location: WebGL has more than WebGPU's [`crate::wgsl_link::MAX_INTER_STAGE_SHADER_VARIABLES`].
pub type VaryingSampling = [Sampling; 32];

/// Stage interface details that the shared shader IR does not carry.
#[derive(Clone, Debug, Default)]
pub struct ShaderInterface {
    pub storage_formats: StorageFormats,
    pub sampling: VaryingSampling,
}

impl ShaderInterface {
    fn sampling(&self, binding: IrIoBinding) -> Sampling {
        let IrIoBinding::Location(loc) = binding else { return Sampling::Center };
        self.sampling.get(loc as usize).copied().unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompiledSpirvStages {
    pub vertex: Option<Vec<u32>>,
    pub fragment: Option<Vec<u32>>,
    pub compute: Option<Vec<u32>>,
}

pub fn emit_module(ir: &IrModule, target: ShaderTargetDialect) -> Result<CompiledShaderBlob, GpuError> {
    emit_program(ir, target, &ShaderInterface::default(), u32::MAX)
}

/// [`emit_module`] of a program with its linked interface, drawn with `sample_mask`
/// (pipeline state but on Metal, whose fragment stage writes it).
pub fn emit_program(ir: &IrModule, target: ShaderTargetDialect, interface: &ShaderInterface, sample_mask: u32) -> Result<CompiledShaderBlob, GpuError> {
    let compute_entry = ir.functions.iter().position(|f| {
        f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Compute)
    });
    if let Some(ci) = compute_entry {
        return emit_compute(ir, ci as FuncId, target, &interface.storage_formats);
    }
    match target {
        ShaderTargetDialect::SpirV => {
            let stages = emit_spirv_stages(ir, interface)?;
            match (stages.vertex, stages.fragment) {
                (Some(v), Some(f)) => {
                    let mut out = Vec::with_capacity(3 + v.len() + f.len());
                    out.push(SPIRV_PAIR_MAGIC);
                    out.push(v.len() as u32);
                    out.push(f.len() as u32);
                    out.extend_from_slice(&v);
                    out.extend_from_slice(&f);
                    Ok(CompiledShaderBlob::SpirV(out))
                }
                (Some(v), None) => Ok(CompiledShaderBlob::SpirV(v)),
                (None, Some(f)) => Ok(CompiledShaderBlob::SpirV(f)),
                (None, None) => Err(GpuError::ShaderCompile("IrModule has no entry point".into())),
            }
        }
        ShaderTargetDialect::Msl => Ok(CompiledShaderBlob::Text(emit_metal_render(ir, interface, sample_mask)?)),
        ShaderTargetDialect::Hlsl => Ok(CompiledShaderBlob::Text(emit_hlsl_render(ir, interface)?)),
        ShaderTargetDialect::GlslEs300 => {
            let (v, f) = emit_glsl_render(ir)?;
            Ok(CompiledShaderBlob::Text(format!("{v}\n// === FRAGMENT ===\n{f}")))
        }
    }
}

/// Vulkan's compute ABI binds a 2D image. For unfiltered volume loads at view level
/// zero, the device packs slices in rows of tiles and supplies (width,height,depth,columns).
/// Clamp in three dimensions before flattening so an out-of-range load stays in its tile.
pub(crate) fn lower_volume_loads(m: &mut IrModule) -> Result<Vec<(GlobalId, GlobalId)>, GpuError> {
    let mut volumes: Vec<_> = m.globals.iter().enumerate().filter_map(|(i, g)|
        (g.kind == IrGlobalKind::Io(IrIo::Texture(TextureType::Texture3d))).then_some(i as GlobalId)).collect();
    if volumes.is_empty() { return Ok(Vec::new()); }
    // A view whose only use is a level count needs no slice copies.
    let mut accessed = HashSet::new();
    for f in &m.functions {
        for expr in &f.exprs {
            let t = match &expr.kind {
                ExprKind::TexLoad(t, ..) | ExprKind::TexSize(t) => *t,
                ExprKind::Sample(s) => s.tex,
                _ => continue,
            };
            if let ExprKind::Global(g) = f.exprs[t as usize].kind { accessed.insert(g); }
        }
    }
    volumes.retain(|g| accessed.contains(g));
    if volumes.is_empty() { return Ok(Vec::new()); }
    let tex = m.ty(IrTy::Texture(TextureType::Texture2d));
    let u2 = m.vec_ty(2, IrScalar::U32);
    let u3 = m.vec_ty(3, IrScalar::U32);
    let u4 = m.vec_ty(4, IrScalar::U32);
    let mut params = Vec::new();
    for g in volumes {
        let p = m.global(IrGlobalKind::Io(IrIo::Uniform), crate::shader_ident_id(&format!("_mp_volume_{g}")), u4);
        params.push((g, p));
        m.globals[g as usize].kind = IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d));
        m.globals[g as usize].ty = tex;
    }
    let helper = m.functions.len() as FuncId;
    for f in &mut m.functions {
        for i in 0..f.exprs.len() {
            let t = match &f.exprs[i].kind {
                ExprKind::Global(g) if params.iter().any(|(id, _)| id == g) => { f.exprs[i].ty = tex; continue; }
                ExprKind::TexLoad(t, ..) | ExprKind::TexSize(t) => *t,
                ExprKind::Sample(s) if s.tex_type == TextureType::Texture3d => {
                    return Err(GpuError::Unsupported("filtered volume sampling in compute".into()));
                }
                _ => continue,
            };
            let ExprKind::Global(g) = f.exprs[t as usize].kind else { continue };
            let Some(&(_, p)) = params.iter().find(|(id, _)| *id == g) else { continue };
            let size = f.expr(ExprKind::Global(p), u4);
            f.exprs[i].kind = match f.exprs[i].kind {
                ExprKind::TexLoad(_, coord, _, lod) => {
                    if lod != NO_EXPR && !matches!(f.exprs[lod as usize].kind, ExprKind::Lit(IrLit::I32(0) | IrLit::U32(0))) {
                        return Err(GpuError::Unsupported("volume textureLoad at nonzero or dynamic lod".into()));
                    }
                    let c = if f.ty_of(coord) == u3 { coord } else { f.expr(ExprKind::Convert(coord), u3) };
                    let at = f.expr(ExprKind::Call(helper, vec![c, size]), u2);
                    ExprKind::TexLoad(t, at, NO_EXPR, lod)
                }
                _ => ExprKind::Swizzle(size, [0, 1, 2, 0], 3),
            };
        }
    }
    let mut f = IrFunction::new("_mp_volume_texel".into(), u2);
    for (name, ty) in [("coord", u3), ("size", u4)] {
        f.params.push(IrParam { name: crate::shader_ident_id(name), shadow: 0, ty, inout: false });
    }
    let coord = f.expr(ExprKind::Param(0), u3);
    let size = f.expr(ExprKind::Param(1), u4);
    let dims = f.expr(ExprKind::Swizzle(size, [0, 1, 2, 0], 3), u3);
    let one = f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
    let ones = f.expr(ExprKind::Construct(vec![one]), u3);
    let hi = f.expr(ExprKind::Binary(BinOp::Sub, dims, ones), u3);
    let at = f.expr(ExprKind::Builtin(Builtin::Min, vec![coord, hi]), u3);
    let z = f.expr(ExprKind::Swizzle(at, [2,0,0,0], 1), TY_U32);
    let cols = f.expr(ExprKind::Swizzle(size, [3,0,0,0], 1), TY_U32);
    let x = f.expr(ExprKind::Binary(BinOp::Rem, z, cols), TY_U32);
    let y = f.expr(ExprKind::Binary(BinOp::Div, z, cols), TY_U32);
    let tile = f.expr(ExprKind::Construct(vec![x, y]), u2);
    let wh = f.expr(ExprKind::Swizzle(size, [0,1,0,0], 2), u2);
    let origin = f.expr(ExprKind::Binary(BinOp::Mul, tile, wh), u2);
    let xy = f.expr(ExprKind::Swizzle(at, [0,1,0,0], 2), u2);
    let result = f.expr(ExprKind::Binary(BinOp::Add, xy, origin), u2);
    f.body.push(Stmt::Return(result));
    m.functions.push(f);
    Ok(params)
}

fn emit_compute(ir: &IrModule, entry: FuncId, target: ShaderTargetDialect, formats: &StorageFormats) -> Result<CompiledShaderBlob, GpuError> {
    match target {
        ShaderTargetDialect::SpirV => Ok(CompiledShaderBlob::SpirV(emit_spirv_kernel(ir, entry, formats)?)),
        ShaderTargetDialect::Msl => {
            let layout = kernel_layout(ir, ComputeTarget::Msl)?;
            let src = compute_text(ir, entry, &layout).map_err(GpuError::ShaderCompile)?;
            Ok(CompiledShaderBlob::Text(order_texture_accesses(src)))
        }
        ShaderTargetDialect::Hlsl => {
            let layout = kernel_layout(ir, ComputeTarget::Hlsl)?;
            let src = compute_text(ir, entry, &layout).map_err(GpuError::ShaderCompile)?;
            Ok(CompiledShaderBlob::Text(src))
        }
        ShaderTargetDialect::GlslEs300 => Err(GpuError::Unsupported(
            "compute shaders are not supported on GLSL ES 3.00".into(),
        )),
    }
}

/// Metal orders the accesses of storage textures only where the source says so: an invocation
/// reads back what it wrote after a fence, and a barrier covers the memory it names.
fn order_texture_accesses(src: String) -> String {
    const BUFFERS: &str = "threadgroup_barrier(mem_flags::mem_device | mem_flags::mem_threadgroup";
    let read_back = src.contains("access::read_write>");
    if !read_back && !src.contains("access::write>") { return src; }
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        out.push_str(&line.replace(BUFFERS, &format!("{BUFFERS} | mem_flags::mem_texture")));
        let texture = line.split_once(".write(").map(|(before, _)| before.trim_start());
        if let Some(texture) = texture.filter(|t| read_back && !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))) {
            write!(out, " {texture}.fence();").unwrap();
        }
        out.push('\n');
    }
    out
}

/// The sampler every kernel sampler slot gets: linear (which reads texel centres exactly as
/// nearest does), clamped to the edge (WebGPU's default address mode).
pub const KERNEL_SAMPLER: ComputeSampler = ComputeSampler { filter: 1, address: 1 };

/// The kernel layout of `ir` for `target`, with a sampler for each sampler slot the kernel
/// declares. A dispatch binds no samplers: Metal declares them `constexpr` in the kernel and
/// the other targets create them from the pipeline's sampler table.
pub fn kernel_layout(ir: &IrModule, target: ComputeTarget) -> Result<ComputeLayout, GpuError> {
    let mut layout = compute_target_layout(ir, target).map_err(GpuError::ShaderCompile)?;
    let slots = ir.globals.iter().filter_map(|g| match g.kind {
        IrGlobalKind::Sampler(slot) => Some(slot + 1),
        _ => None,
    });
    layout.samplers = vec![KERNEL_SAMPLER; slots.max().unwrap_or(0) as usize];
    Ok(layout)
}

/// Emit validated raw SPIR-V 1.3 modules for every entry point in `ir`.
pub fn emit_spirv_stages(ir: &IrModule, interface: &ShaderInterface) -> Result<CompiledSpirvStages, GpuError> {
    let mut out = CompiledSpirvStages::default();
    for (i, f) in ir.functions.iter().enumerate() {
        let Some(entry) = &f.entry else { continue };
        let words = if entry.stage == IrStage::Compute {
            emit_spirv_kernel(ir, i as FuncId, &interface.storage_formats)?
        } else {
            emit_spirv_render_stage(ir, i as FuncId, interface)?
        };
        match entry.stage {
            IrStage::Vertex => out.vertex = Some(words),
            IrStage::Fragment => out.fragment = Some(words),
            IrStage::Compute => out.compute = Some(words),
        }
    }
    Ok(out)
}

/// Unpack a `CompiledShaderBlob::SpirV` word stream into its stage module(s).
pub fn unpack_spirv_stages(words: &[u32]) -> Result<CompiledSpirvStages, GpuError> {
    if words.first() == Some(&SPIRV_PAIR_MAGIC) && words.len() >= 3 {
        let nv = words[1] as usize;
        let nf = words[2] as usize;
        if words.len() != 3 + nv + nf {
            return Err(GpuError::ShaderCompile("truncated packed SPIR-V pair".into()));
        }
        let v = words[3..3 + nv].to_vec();
        let f = words[3 + nv..].to_vec();
        validate_spirv_module(&v)?;
        validate_spirv_module(&f)?;
        return Ok(CompiledSpirvStages { vertex: Some(v), fragment: Some(f), compute: None });
    }
    validate_spirv_module(words)?;
    Ok(CompiledSpirvStages { compute: Some(words.to_vec()), ..Default::default() })
}

/// Structural validator verifying SPIR-V header magic, version, id bound, and instruction framing.
pub fn validate_spirv_module(words: &[u32]) -> Result<(), GpuError> {
    if words.len() < 5 {
        return Err(GpuError::ShaderCompile("SPIR-V module shorter than 5-word header".into()));
    }
    if words[0] != SPIRV_MAGIC {
        return Err(GpuError::ShaderCompile(format!("invalid SPIR-V magic 0x{:08x}", words[0])));
    }
    if words[3] == 0 {
        return Err(GpuError::ShaderCompile("SPIR-V id bound is zero".into()));
    }
    let mut at = 5usize;
    while at < words.len() {
        let wc = (words[at] >> 16) as usize;
        if wc == 0 || at + wc > words.len() {
            return Err(GpuError::ShaderCompile(format!("malformed SPIR-V instruction at word {at}")));
        }
        at += wc;
    }
    Ok(())
}

/// A texture's component type comes from its declaration or, for untyped
/// texture globals, the result of a sample or fetch.
fn integer_textures(ir: &IrModule, funcs: &[FuncId]) -> Result<HashMap<GlobalId, IrScalar>, GpuError> {
    let mut types = ir.integer_textures.clone();
    for &fi in funcs {
        let f = &ir.functions[fi as usize];
        for e in &f.exprs {
            let tex = match &e.kind {
                ExprKind::Sample(s) => s.tex,
                ExprKind::TexLoad(t, ..) => *t,
                _ => continue,
            };
            let Some(sc @ (IrScalar::I32 | IrScalar::U32)) = ir.scalar_of(e.ty) else { continue };
            let ExprKind::Global(g) = f.exprs[tex as usize].kind else {
                return Err(GpuError::Unsupported("indirect integer image".into()));
            };
            if types.insert(g, sc).is_some_and(|prev| prev != sc) {
                return Err(GpuError::ShaderCompile("inconsistent integer image type".into()));
            }
        }
    }
    Ok(types)
}

/// The SPIR-V of `entry`. A write by index to a two-lane vector picks the lane itself: NVIDIA's
/// compiler swaps the lanes of some vectors both written and read by index.
fn stage_words(ir: &IrModule, entry: FuncId) -> Result<Vec<u32>, GpuError> {
    let mut m = None;
    for (i, f) in ir.functions.iter().enumerate() {
        let two_lanes = |v: ExprId| matches!(ir.get(f.ty_of(v)), IrTy::Vec(2, _));
        if !f.exprs.iter().any(|e| matches!(e.kind, ExprKind::Index(v, _) if two_lanes(v))) { continue; }
        let mut f = f.clone();
        let mut body = std::mem::take(&mut f.body);
        if split_lane_writes(ir, &mut f, &mut body) {
            f.body = body;
            m.get_or_insert_with(|| ir.clone()).functions[i] = f;
        }
    }
    ir_to_spirv(m.as_ref().unwrap_or(ir), entry, false).map_err(GpuError::ShaderCompile)
}

fn split_lane_writes(ir: &IrModule, f: &mut IrFunction, body: &mut [Stmt]) -> bool {
    let mut any = false;
    for s in body {
        let place = match s {
            Stmt::If(_, a, b) => {
                any |= split_lane_writes(ir, f, a) | split_lane_writes(ir, f, b);
                continue;
            }
            Stmt::For(_, _, _, b) | Stmt::Loop(b) => {
                any |= split_lane_writes(ir, f, b);
                continue;
            }
            Stmt::Assign(place, _) | Stmt::CompoundAssign(place, ..) => *place,
            _ => continue,
        };
        let ExprKind::Index(vector, at) = f.exprs[place as usize].kind else { continue };
        if !matches!(ir.get(f.ty_of(vector)), IrTy::Vec(2, _)) { continue; }
        let ty = f.ty_of(place);
        let [first, second] = [0, 1].map(|lane| {
            let mut write = s.clone();
            if let Stmt::Assign(place, _) | Stmt::CompoundAssign(place, ..) = &mut write {
                *place = f.expr(ExprKind::Swizzle(vector, [lane, 0, 0, 0], 1), ty);
            }
            vec![write]
        });
        let zero = f.expr(ExprKind::Lit(if f.ty_of(at) == TY_I32 { IrLit::I32(0) } else { IrLit::U32(0) }), f.ty_of(at));
        let is_first = f.expr(ExprKind::Binary(BinOp::Eq, at, zero), TY_BOOL);
        *s = Stmt::If(is_first, first, second);
        any = true;
    }
    any
}

/// One draw stage's SPIR-V. The shared draw ABI declares every storage buffer read-only, so a
/// fragment stage that writes one drops that promise from its module. A vertex stage never
/// writes (`link` refuses it) and keeps it, as devices without vertex stores require.
fn draw_stage_words(ir: &IrModule, entry: FuncId) -> Result<Vec<u32>, GpuError> {
    use makepad_shader::spirv::{DECO_NON_WRITABLE, OP_MEMBER_DECORATE};
    let writable = IrGlobalKind::Io(IrIo::Storage(true));
    if ir.globals.iter().all(|g| g.kind != writable) {
        return stage_words(ir, entry);
    }
    let mut m = ir.clone();
    for g in &mut m.globals {
        if g.kind == writable { g.kind = IrGlobalKind::Io(IrIo::Storage(false)); }
    }
    let words = stage_words(&m, entry)?;
    if m.functions[entry as usize].entry.as_ref().is_none_or(|e| e.stage != IrStage::Fragment) { return Ok(words); }
    validate_spirv_module(&words)?;
    let mut out = words[..5].to_vec();
    for (op, args, inst) in spirv_insts(&words) {
        if op != OP_MEMBER_DECORATE || args.get(2) != Some(&DECO_NON_WRITABLE) { out.extend_from_slice(inst); }
    }
    Ok(out)
}

/// What becomes of the image descriptors the shared SPIR-V emitter declares: it interns sampled
/// images by shape with float texels, and numbers storage images from binding zero in the
/// formats the IR has.
#[derive(Default)]
struct ImageTypes {
    /// The sampled images of 32-bit integer texels, by binding: whether they are signed.
    integers: HashMap<u32, bool>,
    /// The storage images in IR order: their SPIR-V image format and binding.
    storage: Vec<(u32, u32)>,
}

impl ImageTypes {
    /// `sampled` and `storage` give the binding a texture global has in the emitted module.
    fn of(ir: &IrModule, entry: FuncId, formats: &StorageFormats, sampled: impl Fn(GlobalId) -> Option<u32>, storage: impl Fn(GlobalId) -> Option<u32>) -> Result<Self, GpuError> {
        let mut out = Self::default();
        for (g, scalar) in integer_textures(ir, &callees_first(ir, &[entry]))? {
            let binding = sampled(g).ok_or_else(|| GpuError::ShaderCompile("unbound integer image".into()))?;
            if out.integers.insert(binding, scalar == IrScalar::I32).is_some() {
                return Err(GpuError::ShaderCompile("conflicting integer image bindings".into()));
            }
        }
        for (g, global) in ir.globals.iter().enumerate() {
            let IrGlobalKind::StorageTexture(format) = global.kind else { continue };
            let g = g as GlobalId;
            let binding = storage(g).ok_or_else(|| GpuError::ShaderCompile("unbound storage image".into()))?;
            out.storage.push((formats.get(&g).copied().unwrap_or(format.spirv_format()), binding));
        }
        Ok(out)
    }
}

/// The SPIR-V image format of each storage texture global whose texel format the IR lacks.
pub type StorageFormats = HashMap<GlobalId, u32>;

/// The `OpTypeImage` format of texel format `format`, `None` for one no storage image has.
pub fn spirv_image_format(format: GpuTextureFormat) -> Option<u32> {
    use GpuTextureFormat::*;
    Some(match format {
        Rgba32Float => 1,
        Rgba16Float => 2,
        R32Float => 3,
        Rgba8Unorm | Bgra8Unorm => 4,
        Rgba8Snorm => 5,
        Rg32Float => 6,
        Rg16Float => 7,
        Rg11b10Ufloat => 8,
        R16Float => 9,
        Rgb10a2Unorm => 11,
        Rg8Unorm => 13,
        R8Unorm => 15,
        Rg8Snorm => 18,
        R8Snorm => 20,
        Rgba32Sint => 21,
        Rgba16Sint => 22,
        Rgba8Sint => 23,
        R32Sint => 24,
        Rg32Sint => 25,
        Rg16Sint => 26,
        Rg8Sint => 27,
        R16Sint => 28,
        R8Sint => 29,
        Rgba32Uint => 30,
        Rgba16Uint => 31,
        Rgba8Uint => 32,
        R32Uint => 33,
        Rgb10a2Uint => 34,
        Rg32Uint => 35,
        Rg16Uint => 36,
        Rg8Uint => 37,
        R16Uint => 38,
        R8Uint => 39,
        _ => return None,
    })
}

/// One draw stage's SPIR-V, its resources at the bindings their globals name.
pub fn emit_spirv_render_stage(ir: &IrModule, entry: FuncId, interface: &ShaderInterface) -> Result<Vec<u32>, GpuError> {
    let binding = |g: GlobalId| ir.globals[g as usize].binding;
    let mut words = draw_stage_words(ir, entry)?;
    if ir.functions[entry as usize].entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment) {
        words = fragment_sampling(words, interface)?;
    }
    retype_images(words, &ImageTypes::of(ir, entry, &interface.storage_formats, binding, binding)?)
}

/// The instructions of valid SPIR-V module `words`: each one's opcode, operands, and all words.
fn spirv_insts(words: &[u32]) -> impl Iterator<Item = (u32, &[u32], &[u32])> {
    let mut at = 5;
    std::iter::from_fn(move || {
        let start = at;
        at += (*words.get(start)? >> 16) as usize;
        Some((words[start] & 0xffff, &words[start + 1..at], &words[start..at]))
    })
}

/// Decorate fragment inputs at their sampling point, and turn the two reserved locations
/// into sample built-ins. SPIR-V's sample mask is an array, here of one word.
fn fragment_sampling(words: Vec<u32>, interface: &ShaderInterface) -> Result<Vec<u32>, GpuError> {
    use makepad_shader::spirv::*;
    const CAP_SAMPLE_RATE_SHADING: u32 = 35;

    validate_spirv_module(&words)?;
    let sampling = interface.sampling.iter().any(|s| *s != Sampling::Center);
    let mut inputs = HashSet::new();
    let (mut masks, mut index) = (HashSet::new(), false);
    for (op, args, _) in spirv_insts(&words) {
        match (op, args) {
            (OP_DECORATE, &[var, DECO_LOCATION, SAMPLE_MASK_LOCATION]) => { masks.insert(var); }
            (OP_DECORATE, &[_, DECO_LOCATION, SAMPLE_INDEX_LOCATION]) => index = true,
            (OP_VARIABLE, &[_, var, SC_INPUT, ..]) if sampling => { inputs.insert(var); }
            _ => {}
        }
    }
    if masks.is_empty() && !index && !sampling { return Ok(words); }

    let mut bound = words[3];
    let mut fresh = || { bound += 1; bound - 1 };
    let mut pointees = HashMap::new();
    let mut declared = Vec::new();
    // By mask variable: the pointer type of its word, and the word's index.
    let mut elements = HashMap::new();
    let mut out = words[..5].to_vec();
    if index || interface.sampling.contains(&Sampling::Sample) {
        spv_inst(&mut out, OP_CAPABILITY, &[CAP_SAMPLE_RATE_SHADING]);
    }
    for (op, args, inst) in spirv_insts(&words) {
        match (op, args) {
            (OP_DECORATE, &[var, DECO_LOCATION, SAMPLE_MASK_LOCATION]) => {
                spv_inst(&mut out, OP_DECORATE, &[var, DECO_BUILT_IN, BUILTIN_SAMPLE_MASK]);
                continue;
            }
            (OP_DECORATE, &[var, DECO_LOCATION, SAMPLE_INDEX_LOCATION]) => {
                spv_inst(&mut out, OP_DECORATE, &[var, DECO_BUILT_IN, BUILTIN_SAMPLE_ID]);
                continue;
            }
            (OP_DECORATE, &[var, DECO_LOCATION, loc]) if inputs.contains(&var) => {
                match interface.sampling(IrIoBinding::Location(loc)) {
                    Sampling::Centroid => spv_inst(&mut out, OP_DECORATE, &[var, DECO_CENTROID]),
                    Sampling::Sample => spv_inst(&mut out, OP_DECORATE, &[var, DECO_SAMPLE]),
                    Sampling::Center => {}
                }
            }
            (OP_TYPE_POINTER, &[id, _, pointee]) => { pointees.insert(id, pointee); }
            (OP_VARIABLE, &[ptr, var, storage, ..]) if masks.contains(&var) => {
                let word = *pointees.get(&ptr).ok_or_else(|| GpuError::ShaderCompile("a sample mask without a type".into()))?;
                let (one, zero, array, array_ptr) = (fresh(), fresh(), fresh(), fresh());
                spv_inst(&mut declared, OP_CONSTANT, &[word, one, 1]);
                spv_inst(&mut declared, OP_CONSTANT, &[word, zero, 0]);
                spv_inst(&mut declared, OP_TYPE_ARRAY, &[array, word, one]);
                spv_inst(&mut declared, OP_TYPE_POINTER, &[array_ptr, storage, array]);
                spv_inst(&mut declared, OP_VARIABLE, &[array_ptr, var, storage]);
                elements.insert(var, (ptr, zero));
                continue;
            }
            (OP_FUNCTION, _) => out.append(&mut declared),
            (OP_LOAD, &[_, _, var, ..]) | (OP_STORE, &[var, ..]) if elements.contains_key(&var) => {
                let ((ptr, zero), at) = (elements[&var], fresh());
                spv_inst(&mut out, OP_ACCESS_CHAIN, &[ptr, at, var, zero]);
                out.extend(inst.iter().enumerate().map(|(i, w)| if i == (if op == OP_LOAD { 3 } else { 1 }) { at } else { *w }));
                continue;
            }
            _ => {}
        }
        out.extend_from_slice(inst);
    }
    out[3] = bound;
    validate_spirv_module(&out)?;
    Ok(out)
}

/// A kernel's SPIR-V, its images at the bindings [`compute_target_layout`] gives them.
fn emit_spirv_kernel(ir: &IrModule, entry: FuncId, formats: &StorageFormats) -> Result<Vec<u32>, GpuError> {
    let words = stage_words(ir, entry)?;
    let binding = |g: GlobalId| Some(kernel_spirv_binding(ir, Some(g)));
    retype_images(words, &ImageTypes::of(ir, entry, formats, binding, binding)?)
}

/// Gives the image descriptors of SPIR-V module `words` their `types`: the types of the
/// descriptor, of what is loaded from it and of what is read through that change together, and
/// another descriptor of the original image type keeps it. A barrier that publishes storage
/// buffers publishes the storage images too.
fn retype_images(words: Vec<u32>, types: &ImageTypes) -> Result<Vec<u32>, GpuError> {
    use makepad_shader::spirv::*;
    const DECO_COHERENT: u32 = 23;
    const SEMANTICS_IMAGE_MEMORY: u32 = 0x800;

    validate_spirv_module(&words)?;
    if types.integers.is_empty() && types.storage.is_empty() { return Ok(words); }
    let insts = || spirv_insts(&words);
    // The image descriptors, each with the operands of its type (sampled type, dimension, depth,
    // arrayed, multisampled, sampled, format), and the types a new one can share.
    let mut known: HashMap<(u32, Vec<u32>), u32> = HashMap::new();
    let (mut bindings, mut images, mut pointers, mut vars) = (HashMap::new(), HashMap::new(), HashMap::new(), Vec::new());
    let mut set_zero = HashSet::new();
    let mut publishing = HashMap::new();
    let mut barrier = None;
    for (op, args, _) in insts() {
        match (op, args) {
            (OP_CONSTANT, &[ty, id, value]) if value & SEMANTICS_UNIFORM_MEMORY != 0 => { publishing.insert(id, (ty, value)); }
            (OP_CONTROL_BARRIER, &[_, _, semantics]) if publishing.contains_key(&semantics) => barrier = Some(semantics),
            (OP_DECORATE, &[id, DECO_BINDING, binding]) => { bindings.insert(id, binding); }
            (OP_DECORATE, &[id, DECO_DESCRIPTOR_SET, 0]) => { set_zero.insert(id); }
            (OP_TYPE_POINTER, &[id, SC_UNIFORM_CONSTANT, pointee]) => {
                known.insert((op, vec![SC_UNIFORM_CONSTANT, pointee]), id);
                pointers.insert(id, pointee);
            }
            (OP_VARIABLE, &[ptr, id, SC_UNIFORM_CONSTANT]) => {
                if let Some(&image) = pointers.get(&ptr).and_then(|image| images.get(image)) { vars.push((id, image)); }
            }
            (OP_TYPE_INT | OP_TYPE_VECTOR | OP_TYPE_IMAGE | OP_TYPE_SAMPLED_IMAGE, &[id, ref operands @ ..]) => {
                known.insert((op, operands.to_vec()), id);
                if op == OP_TYPE_IMAGE { images.insert(id, operands); }
            }
            _ => {}
        }
    }

    let mut head = words[..5].to_vec();
    let mut extended = false;
    let mut declared = Vec::new();
    // By id: a retyped descriptor or what is loaded from it, as its image type, sampled image
    // type and texel type (no sampled image nor texel of its own for a storage image).
    let mut values: HashMap<u32, (u32, Option<(u32, u32)>)> = HashMap::new();
    let mut rebound = HashMap::new();
    let mut used = HashSet::new();
    for (var, operands) in vars {
        let Some(&binding) = bindings.get(&var).filter(|_| set_zero.contains(&var)) else { return Err(GpuError::ShaderCompile("an image without a binding".into())) };
        let mut intern = |op, operands: Vec<u32>| {
            *known.entry((op, operands)).or_insert_with_key(|(op, operands)| {
                let id = head[3];
                head[3] += 1;
                spv_inst(&mut declared, *op, &[&[id][..], operands].concat());
                id
            })
        };
        let value = if operands[5] == 2 {
            let Some(&(format, binding)) = types.storage.get(binding as usize) else { return Err(GpuError::ShaderCompile("an unknown storage image".into())) };
            extended |= !matches!(format, 1..=5 | 21..=24 | 30..=33);
            rebound.insert(var, binding);
            (intern(OP_TYPE_IMAGE, [&operands[..6], &[format]].concat()), None)
        } else {
            let Some(&signed) = types.integers.get(&binding) else { continue };
            if !used.insert(binding) { return Err(GpuError::ShaderCompile("aliased image descriptor".into())); }
            let scalar = intern(OP_TYPE_INT, vec![32, u32::from(signed)]);
            let texel = intern(OP_TYPE_VECTOR, vec![scalar, 4]);
            let image = intern(OP_TYPE_IMAGE, [&[scalar][..], &operands[1..]].concat());
            (image, Some((intern(OP_TYPE_SAMPLED_IMAGE, vec![image]), texel)))
        };
        let ptr = intern(OP_TYPE_POINTER, vec![SC_UNIFORM_CONSTANT, value.0]);
        values.insert(var, value);
        spv_inst(&mut declared, OP_VARIABLE, &[ptr, var, SC_UNIFORM_CONSTANT]);
    }

    let barrier = barrier.filter(|_| !rebound.is_empty()).map(|semantics| {
        let (ty, value) = publishing[&semantics];
        head[3] += 1;
        spv_inst(&mut declared, OP_CONSTANT, &[ty, head[3] - 1, value | SEMANTICS_IMAGE_MEMORY]);
        (semantics, head[3] - 1)
    });

    let writes = insts().any(|(op, ..)| op == OP_IMAGE_WRITE);
    let mut out = head;
    if extended && !insts().any(|(op, args, _)| op == OP_CAPABILITY && args == [CAP_STORAGE_IMAGE_EXTENDED_FORMATS]) {
        spv_inst(&mut out, OP_CAPABILITY, &[CAP_STORAGE_IMAGE_EXTENDED_FORMATS]);
    }
    for (op, args, inst) in insts() {
        match (op, args) {
            (OP_DECORATE, &[id, DECO_BINDING, _]) if rebound.contains_key(&id) => {
                spv_inst(&mut out, OP_DECORATE, &[id, DECO_BINDING, rebound[&id]]);
                // (a vertex stage reads storage images, and may not declare that it writes them)
                if !writes { spv_inst(&mut out, OP_DECORATE, &[id, DECO_NON_WRITABLE]); }
                if barrier.is_some() { spv_inst(&mut out, OP_DECORATE, &[id, DECO_COHERENT]); }
                continue;
            }
            (OP_CONTROL_BARRIER, &[execution, memory, semantics]) => if let Some((_, images)) = barrier.filter(|b| b.0 == semantics) {
                spv_inst(&mut out, OP_CONTROL_BARRIER, &[execution, memory, images]);
                continue;
            },
            (OP_VARIABLE, &[_, id, SC_UNIFORM_CONSTANT]) if values.contains_key(&id) => continue,
            // After every other type and constant, which the new ones use.
            (OP_FUNCTION, _) => out.append(&mut declared),
            (OP_LOAD | OP_SAMPLED_IMAGE | OP_IMAGE_SAMPLE_IMPLICIT_LOD | OP_IMAGE_SAMPLE_EXPLICIT_LOD | OP_IMAGE_GATHER | OP_IMAGE_FETCH,
                &[_, id, src, ..]) => {
                if let Some(&(image, sampled)) = values.get(&src) {
                    let ty = match (op, sampled) {
                        (OP_LOAD, _) => image,
                        (OP_SAMPLED_IMAGE, Some((sampled, _))) => sampled,
                        (_, Some((_, texel))) => texel,
                        _ => return Err(GpuError::ShaderCompile("a storage image is sampled".into())),
                    };
                    if matches!(op, OP_LOAD | OP_SAMPLED_IMAGE) { values.insert(id, (image, sampled)); }
                    out.extend_from_slice(&[inst[0], ty]);
                    out.extend_from_slice(&args[1..]);
                    continue;
                }
            }
            _ => {}
        }
        out.extend_from_slice(inst);
    }
    validate_spirv_module(&out)?;
    Ok(out)
}

// --- Metal (MSL) Render Emitter ---

/// Makes fragment entry `f` write `mask` as its sample mask, or no more than it of the mask it
/// writes itself.
fn mask_output(f: &mut IrFunction, mask: u32) {
    fn narrow(f: &mut IrFunction, stmts: &mut [Stmt], slot: u32, mask: u32) {
        for s in stmts {
            match s {
                Stmt::Assign(to, value) if matches!(f.exprs[*to as usize].kind, ExprKind::EntryOut(o) if o == slot) => {
                    let mask = f.expr(ExprKind::Lit(IrLit::U32(mask)), TY_U32);
                    *value = f.expr(ExprKind::Binary(BinOp::BitAnd, *value, mask), TY_U32);
                }
                Stmt::If(_, yes, no) => {
                    narrow(f, yes, slot, mask);
                    narrow(f, no, slot, mask);
                }
                Stmt::For(_, _, _, body) | Stmt::Loop(body) => narrow(f, body, slot, mask),
                _ => {}
            }
        }
    }
    let Some(entry) = f.entry.as_mut() else { return };
    let binding = IrIoBinding::Location(SAMPLE_MASK_LOCATION);
    let mut body = std::mem::take(&mut f.body);
    if let Some(slot) = entry.outputs.iter().position(|o| o.binding == binding) {
        narrow(f, &mut body, slot as u32, mask);
    } else {
        entry.outputs.push(IrEntryIo { name: "sample_mask".into(), ty: TY_U32, binding });
        let slot = entry.outputs.len() as u32 - 1;
        let (to, mask) = (f.expr(ExprKind::EntryOut(slot), TY_U32), f.expr(ExprKind::Lit(IrLit::U32(mask)), TY_U32));
        body.insert(0, Stmt::Assign(to, mask));
    }
    f.body = body;
}

/// `ir` with each texel its colour samplers in `slots` read as `(r, 0, 0, 1)`. A WebGL program
/// makes its texture and sampler globals in pairs.
pub fn depth_as_red(ir: &IrModule, slots: u32) -> IrModule {
    let mut m = ir.clone();
    let globals = |pick: fn(&IrGlobalKind) -> Option<u32>| ir.globals.iter().enumerate()
        .filter_map(move |(g, glob)| Some((g as GlobalId, pick(&glob.kind)?)));
    let textures = globals(|k| matches!(k, IrGlobalKind::Io(IrIo::Texture(_))).then_some(0));
    let samplers = globals(|k| if let IrGlobalKind::Sampler(slot) = k { Some(*slot) } else { None });
    let depth: HashSet<GlobalId> = textures.zip(samplers)
        .filter(|(_, (_, slot))| slots.checked_shr(*slot).unwrap_or(0) & 1 != 0).map(|((g, _), _)| g).collect();
    let vec4f = m.vec_ty(4, IrScalar::F32);
    for f in &mut m.functions {
        for i in 0..f.exprs.len() {
            let tex = match &f.exprs[i].kind {
                ExprKind::Sample(s) if s.reference == NO_EXPR => s.tex,
                ExprKind::TexLoad(tex, ..) => *tex,
                _ => continue,
            };
            if f.exprs[i].ty != vec4f || !matches!(f.exprs[tex as usize].kind, ExprKind::Global(g) if depth.contains(&g)) { continue; }
            let texel = f.expr(f.exprs[i].kind.clone(), vec4f);
            let red = f.expr(ExprKind::Swizzle(texel, [0; 4], 1), TY_F32);
            let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
            f.exprs[i].kind = ExprKind::Construct(vec![red, zero, zero, one]);
        }
    }
    m
}

/// Whether `io` is `sample_mask` or `sample_index`, which no other stage's outputs hold.
fn is_sample_builtin(io: &IrEntryIo) -> bool {
    matches!(io.binding, IrIoBinding::Location(SAMPLE_MASK_LOCATION | SAMPLE_INDEX_LOCATION))
}

/// The struct a fragment stage with sample built-ins reads its `inputs` from, `_MpFragmentIn`,
/// and the lines that fill it from the varyings `_mp_in` and the parameters `_mp_<name>`.
fn fragment_input(cx: &TextCx, inputs: &[&IrEntryIo]) -> (String, String) {
    let mut decl = String::from("struct _MpFragmentIn {\n");
    let mut fill = String::from("    _MpFragmentIn input;\n");
    for io in inputs {
        writeln!(decl, "    {};", cx.decl(io.ty, &io.name)).ok();
        writeln!(fill, "    input.{0} = {1}{0};", io.name, if is_sample_builtin(io) { "_mp_" } else { "_mp_in." }).ok();
    }
    decl.push_str("};\n");
    (decl, fill)
}

fn render_entries(ir: &IrModule) -> [Option<usize>; 2] {
    [IrStage::Vertex, IrStage::Fragment].map(|stage| {
        ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == stage))
    })
}

/// Metal and HLSL share one helper section across both entry points.
fn render_bodies(cx: &mut TextCx, vs: Option<usize>, fs: Option<usize>) -> (Vec<FuncId>, String) {
    let funcs = match (vs, fs) {
        (Some(v), Some(f)) => callees_first(cx.m, &[v as FuncId, f as FuncId]),
        (Some(i), None) | (None, Some(i)) => callees_first(cx.m, &[i as FuncId]),
        (None, None) => Vec::new(),
    };
    let mut bodies = String::new();
    for &fi in &funcs {
        if cx.m.functions[fi as usize].entry.is_none() {
            cx.function(fi, &mut bodies);
        }
    }
    (funcs, bodies)
}

fn is_render_global(kind: IrGlobalKind) -> bool {
    matches!(kind,
        IrGlobalKind::Io(IrIo::Geometry | IrIo::DynInstance | IrIo::RustInstance | IrIo::Varying
            | IrIo::FragmentOutput(_) | IrIo::FragmentDepth | IrIo::FragmentPosition)
        | IrGlobalKind::VertexPosition | IrGlobalKind::InstanceIndex
    )
}

fn emit_metal_render(ir: &IrModule, interface: &ShaderInterface, sample_mask: u32) -> Result<String, GpuError> {
    let [vs, fs] = render_entries(ir);
    let Some(first) = vs.or(fs) else {
        return Err(GpuError::ShaderCompile("no vertex or fragment entry for Metal emit".into()));
    };
    let masked = fs.filter(|_| sample_mask != u32::MAX).map(|fi| {
        let mut m = ir.clone();
        mask_output(&mut m.functions[fi], sample_mask);
        m
    });
    let ir = masked.as_ref().unwrap_or(ir);
    let mut cx = TextCx::new(ir, Dialect::Metal, false);
    let (funcs, bodies) = render_bodies(&mut cx, vs, fs);

    let mut depth_cubes = HashSet::new();
    let tex_scalars = integer_textures(ir, &funcs)?;
    for &fi in &funcs {
        let f = &ir.functions[fi as usize];
        for expr in &f.exprs {
            let ExprKind::Sample(s) = &expr.kind else { continue };
            if s.kind == SampleKind::CompareLevel0 && s.tex_type == TextureType::TextureCube {
                if let ExprKind::Global(gid) = f.exprs[s.tex as usize].kind { depth_cubes.insert(gid); }
            }
        }
    }

    let mut out = String::new();
    out.push_str("#include <metal_stdlib>\nusing namespace metal;\n");

    emit_structs(&cx, &mut out);

    // Build `struct Mp`, resource parameter list, and fill statements
    out.push_str("struct Mp {\n    uint _mp_iter;\n");
    let mut resources = Vec::new();
    let mut fill = String::from("    Mp _mp = {};\n    _mp._mp_iter = 0u;\n");
    let mut buf_slot = 2u32;
    let mut tex_slot = 0u32;
    let uses = |b: Builtin| ir.functions.iter().any(|f| f.exprs.iter().any(|e| matches!(&e.kind, ExprKind::Builtin(op, _) if *op == b)));
    let image_access = match (uses(Builtin::StorageTextureRead), uses(Builtin::StorageTextureWrite)) { (true, true) => "read_write", (true, false) => "read", _ => "write" };

    for (g, glob) in ir.globals.iter().enumerate() {
        let gid = g as GlobalId;
        let pname = cx.plain_global_name(gid);
        let mut resource = |decl: std::fmt::Arguments<'_>, binding: &str, slot: u32| {
            writeln!(out, "    {decl};").ok();
            resources.push(format!("{decl} [[{binding}({slot})]]"));
            writeln!(fill, "    _mp.{pname} = {pname};").ok();
        };
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                let ty = cx.ty_name(glob.ty);
                resource(format_args!("constant {ty} *{pname}"), "buffer", buf_slot);
                buf_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Storage(writable)) => {
                let IrTy::Array(elem, _) = ir.get(glob.ty) else { continue };
                let ety = cx.ty_name(*elem);
                let qual = if writable { "" } else { "const " };
                resource(format_args!("{qual}device {ety} *{pname}"), "buffer", buf_slot);
                buf_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Texture(tt)) => {
                let scalar = tex_scalars.get(&gid).copied().unwrap_or(IrScalar::F32);
                let mty = if depth_cubes.contains(&gid) { "depthcube<float>".into() } else { cx.sampled_texture_type(tt, scalar) };
                resource(format_args!("{mty} {pname}"), "texture", tex_slot);
                tex_slot += 1;
            }
            IrGlobalKind::StorageTexture(format) => {
                let mty = cx.storage_texture_type(gid, format, image_access);
                resource(format_args!("{mty} {pname}"), "texture", tex_slot);
                tex_slot += 1;
            }
            IrGlobalKind::Sampler(slot) => {
                resource(format_args!("sampler {pname}"), "sampler", slot);
            }
            kind if is_render_global(kind) => {
                writeln!(out, "    {};", cx.decl(glob.ty, &pname)).ok();
            }
            _ => {}
        }
    }
    out.push_str("};\n");
    out.push_str(MSL_WEB_HELPERS);
    out.push_str(&bodies);

    // Emit VertexOut struct (from vertex outputs, or synthesized from fragment inputs if fragment-only)
    let entry = ir.functions[first].entry.as_ref().unwrap();
    let vout_ios = if vs.is_some() { &entry.outputs } else { &entry.inputs };
    out.push_str("struct _MpVertexOut {\n");
    for io in vout_ios {
        if vs.is_none() && (is_sample_builtin(io)
            || matches!(io.binding, IrIoBinding::Builtin(IrBuiltinIo::FrontFacing | IrBuiltinIo::PointCoord)))
        {
            continue;
        }
        match io.binding {
            IrIoBinding::Builtin(IrBuiltinIo::Position) => writeln!(out, "    float4 {} [[position]];", io.name).ok(),
            IrIoBinding::Builtin(IrBuiltinIo::PointSize) => writeln!(out, "    float {} [[point_size]];", io.name).ok(),
            _ => {
                let is_int = matches!(ir.scalar_of(io.ty), Some(IrScalar::I32 | IrScalar::U32 | IrScalar::Bool));
                let attr = match (ir.io_interp(io), interface.sampling(io.binding)) {
                    (IrInterp::Flat, _) => " [[flat]]",
                    (IrInterp::Perspective, _) if is_int => " [[flat]]",
                    (IrInterp::Linear, Sampling::Center) => " [[center_no_perspective]]",
                    (IrInterp::Linear, Sampling::Centroid) => " [[centroid_no_perspective]]",
                    (IrInterp::Linear, Sampling::Sample) => " [[sample_no_perspective]]",
                    (IrInterp::Perspective, Sampling::Center) => "",
                    (IrInterp::Perspective, Sampling::Centroid) => " [[centroid_perspective]]",
                    (IrInterp::Perspective, Sampling::Sample) => " [[sample_perspective]]",
                };
                writeln!(out, "    {}{};", cx.decl(io.ty, &io.name), attr).ok()
            }
        };
    }
    // WebGPU points are one pixel; Metal leaves an unwritten `[[point_size]]` undefined.
    let point_size = vs.is_some() && !vout_ios.iter().any(|io| io.binding == IrIoBinding::Builtin(IrBuiltinIo::PointSize));
    if point_size {
        out.push_str("    float _mp_point_size [[point_size]];\n");
    }
    out.push_str("};\n");

    // Vertex entry point
    if let Some(vi) = vs {
        let vf = &ir.functions[vi];
        let ve = vf.entry.as_ref().unwrap();
        let loc_inputs: Vec<&IrEntryIo> = ve.inputs.iter().filter(|io| matches!(io.binding, IrIoBinding::Location(_))).collect();
        let mut vparams = Vec::new();
        if !loc_inputs.is_empty() {
            // The HAL binds a draw's repacked vertex stream at buffer 0 and its instance
            // stream at buffer 1 (no `MTLVertexDescriptor`): attributes are fetched by hand.
            out.push_str(&metal_vertex_fetch_defaults(ir, &loc_inputs));
            vparams.push("constant uint *_mp_geom [[buffer(0)]]".to_string());
            vparams.push("constant uint *_mp_inst [[buffer(1)]]".to_string());
        }
        vparams.extend(resources.iter().cloned());
        let (mut vid, mut iid) = (None, None);
        for io in &ve.inputs {
            match io.binding {
                IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) => vid = Some(io.name.clone()),
                IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) => iid = Some(io.name.clone()),
                _ => {}
            }
        }
        if !loc_inputs.is_empty() {
            vid.get_or_insert_with(|| "_mp_vid".to_string());
            iid.get_or_insert_with(|| "_mp_iid".to_string());
        }
        if let Some(v) = &vid { vparams.push(format!("uint {v} [[vertex_id]]")); }
        if let Some(i) = &iid { vparams.push(format!("uint {i} [[instance_id]]")); }
        writeln!(out, "vertex _MpVertexOut vertex_main(\n    {}\n) {{", vparams.join(",\n    ")).ok();
        out.push_str(&fill);
        if let (Some(v), Some(i)) = (&vid, &iid) {
            for io in &loc_inputs {
                out.push_str(&metal_vertex_fetch(&cx, ir, io, v, i));
            }
        }
        out.push_str("    _MpVertexOut out_data = {};\n");
        if point_size {
            out.push_str("    out_data._mp_point_size = 1.0f;\n");
        }
        cx.stmts(vf, &vf.body, 1, &mut out);
        if !vf.body.last().is_some_and(|s| matches!(s, Stmt::Return(_))) {
            out.push_str("    return out_data;\n");
        }
        out.push_str("}\n");
    }

    // Fragment entry point
    if let Some(fi) = fs {
        let ff = &ir.functions[fi];
        let fe = ff.entry.as_ref().unwrap();
        // A fragment writing nothing (depth/stencil only) is `void`: its returns carry no value.
        let ret = if fe.outputs.is_empty() { "void" } else { "_MpFragmentOut" };
        out.push_str("struct _MpFragmentOut {\n");
        for io in &fe.outputs {
            match io.binding {
                IrIoBinding::Location(SAMPLE_MASK_LOCATION) => writeln!(out, "    uint {} [[sample_mask]];", io.name).ok(),
                IrIoBinding::Location(l) => writeln!(out, "    {} [[color({l})]];", cx.decl(io.ty, &io.name)).ok(),
                IrIoBinding::Builtin(IrBuiltinIo::FragDepth) => writeln!(out, "    float {} [[depth(any)]];", io.name).ok(),
                IrIoBinding::Builtin(IrBuiltinIo::FragDepthGreater) => writeln!(out, "    float {} [[depth(greater)]];", io.name).ok(),
                IrIoBinding::Builtin(IrBuiltinIo::FragDepthLess) => writeln!(out, "    float {} [[depth(less)]];", io.name).ok(),
                _ => None,
            };
        }
        out.push_str("};\n");
        let sampled = fe.inputs.iter().any(is_sample_builtin);
        let mut fparams = vec![format!("_MpVertexOut {} [[stage_in]]", if sampled { "_mp_in" } else { "input" })];
        for io in &fe.inputs {
            match io.binding {
                IrIoBinding::Location(SAMPLE_MASK_LOCATION) => fparams.push(format!("uint _mp_{} [[sample_mask]]", io.name)),
                IrIoBinding::Location(SAMPLE_INDEX_LOCATION) => fparams.push(format!("uint _mp_{} [[sample_id]]", io.name)),
                IrIoBinding::Builtin(IrBuiltinIo::FrontFacing) => fparams.push(format!("bool {} [[front_facing]]", io.name)),
                IrIoBinding::Builtin(IrBuiltinIo::PointCoord) => fparams.push(format!("float2 {} [[point_coord]]", io.name)),
                _ => {}
            }
        }
        fparams.extend(resources.iter().cloned());
        if sampled {
            let fields: Vec<_> = fe.inputs.iter().filter(|io| !matches!(io.binding, IrIoBinding::Builtin(IrBuiltinIo::FrontFacing | IrBuiltinIo::PointCoord))).collect();
            let (decl, inputs) = fragment_input(&cx, &fields);
            out.push_str(&decl);
            fill.push_str(&inputs);
        }
        writeln!(out, "fragment {ret} fragment_main(\n    {}\n) {{", fparams.join(",\n    ")).ok();
        out.push_str(&fill);
        if !fe.outputs.is_empty() {
            out.push_str("    _MpFragmentOut out_data = {};\n");
        }
        cx.stmts(ff, &ff.body, 1, &mut out);
        if !fe.outputs.is_empty() && !ff.body.last().is_some_and(|s| matches!(s, Stmt::Return(_))) {
            out.push_str("    return out_data;\n");
        }
        out.push_str("}\n");
    } else if masked.is_some() {
        writeln!(out, "struct _MpFragmentOut {{ uint mask [[sample_mask]]; }};\nfragment _MpFragmentOut fragment_main() {{ return {{ {sample_mask}u }}; }}").ok();
    } else {
        // A vertex-only (depth-only) pipeline: the HAL builds Metal pipelines from both
        // functions and leaves this empty stage out when no colour target is written.
        out.push_str("fragment void fragment_main() {}\n");
    }

    Ok(order_texture_accesses(out))
}

// --- HLSL SM5 Render Emitter ---

/// The location of a vertex input in the HAL's repacked streams, as MSL macros a pipeline
/// overrides (`gpu_core` prepends its layout's `#define`s): `_MP_VA<loc>_I` (1: instance
/// stream), `_MP_VA<loc>_O` (word offset in the element), `_MP_VA<loc>_N` (words the format
/// provides; 0: unbound) and the element strides `_MP_VSTRIDE` / `_MP_ISTRIDE` in words.
/// Without a pipeline layout the inputs are packed per vertex in location order.
fn metal_vertex_fetch_defaults(ir: &IrModule, inputs: &[&IrEntryIo]) -> String {
    let mut sorted: Vec<(u32, u32)> = inputs
        .iter()
        .flat_map(|io| vertex_input_slots(ir, io))
        .map(|(loc, n)| (loc, n.clamp(1, 4)))
        .collect();
    sorted.sort_unstable();
    let mut out = String::from("#ifndef _MP_VSTRIDE\n");
    let mut off = 0u32;
    for (loc, n) in &sorted {
        writeln!(out, "#define _MP_VA{loc}_I 0\n#define _MP_VA{loc}_O {off}\n#define _MP_VA{loc}_N {n}").ok();
        off += n;
    }
    writeln!(out, "#define _MP_VSTRIDE {off}\n#define _MP_ISTRIDE 1\n#endif").ok();
    for (loc, _) in &sorted {
        writeln!(out, "#ifndef _MP_VA{loc}_N\n#define _MP_VA{loc}_I 0\n#define _MP_VA{loc}_O 0\n#define _MP_VA{loc}_N 0\n#endif").ok();
    }
    out
}

/// The attribute slots vertex input `io` reads, each with its component count: one for a
/// scalar or vector, one per column for a matrix (at consecutive locations).
fn vertex_input_slots(ir: &IrModule, io: &IrEntryIo) -> Vec<(u32, u32)> {
    let IrIoBinding::Location(loc) = io.binding else { return Vec::new() };
    match ir.get(io.ty) {
        IrTy::Mat(cols, rows) => (0..*cols as u32).map(|c| (loc + c, *rows as u32)).collect(),
        _ => vec![(loc, ir.lanes(io.ty))],
    }
}

/// Reads vertex input `io` from the repacked streams (32-bit words: f32 bits, u32 or i32).
/// Components the format lacks are 0, and 1 for `w` (WebGPU vertex attribute defaults).
fn metal_vertex_fetch(cx: &TextCx, ir: &IrModule, io: &IrEntryIo, vid: &str, iid: &str) -> String {
    let decl = cx.decl(io.ty, &io.name);
    let slots = vertex_input_slots(ir, io);
    let Some(scalar) = ir.scalar_of(io.ty).filter(|_| slots.iter().all(|(_, n)| (1..=4).contains(n))) else {
        return format!("    {decl} = {{}};\n");
    };
    let (conv, zero, one): (fn(&str) -> String, &str, &str) = match scalar {
        IrScalar::I32 => (|w| format!("as_type<int>({w})"), "0", "1"),
        IrScalar::U32 => (|w| w.to_string(), "0u", "1u"),
        IrScalar::F16 => (|w| format!("half(as_type<float>({w}))"), "half(0.0)", "half(1.0)"),
        _ => (|w| format!("as_type<float>({w})"), "0.0f", "1.0f"),
    };
    let mut out = String::new();
    let mut values = Vec::with_capacity(slots.len());
    for &(loc, n) in &slots {
        writeln!(
            out,
            "    constant uint *_mp_p{loc} = (_MP_VA{loc}_I ? _mp_inst + {iid} * _MP_ISTRIDE : _mp_geom + {vid} * _MP_VSTRIDE) + _MP_VA{loc}_O;"
        )
        .ok();
        let comps: Vec<String> = (0..n)
            .map(|k| {
                let default = if k == 3 { one } else { zero };
                format!("(_MP_VA{loc}_N > {k} ? {} : {default})", conv(&format!("_mp_p{loc}[{k}]")))
            })
            .collect();
        values.push(comps.join(", "));
    }
    let value = match ir.get(io.ty) {
        IrTy::Mat(_, rows) => {
            let cols: Vec<String> = values.iter().map(|v| format!("float{rows}({v})")).collect();
            format!("{}({})", cx.ty_name(io.ty), cols.join(", "))
        }
        IrTy::Scalar(_) => values.concat(),
        _ => format!("{}({})", cx.ty_name(io.ty), values.concat()),
    };
    writeln!(out, "    {decl} = {value};").ok();
    out
}

fn emit_hlsl_render(ir: &IrModule, interface: &ShaderInterface) -> Result<String, GpuError> {
    let [vs, fs] = render_entries(ir);
    let mut cx = TextCx::new(ir, Dialect::Hlsl, false);
    let (funcs, bodies) = render_bodies(&mut cx, vs, fs);
    let mut entries = String::new();
    if let Some(vi) = vs {
        emit_hlsl_entry(&mut cx, vi as FuncId, interface, false, &mut entries);
    }
    if let Some(fi) = fs {
        emit_hlsl_entry(&mut cx, fi as FuncId, interface, true, &mut entries);
    }

    let mut out = String::from("#pragma pack_matrix(row_major)\n");
    emit_structs(&cx, &mut out);
    for &s in &cx.hlsl_ctors {
        let name = cx.struct_name(s);
        let sty = ir.types.iter().position(|t| *t == IrTy::Struct(s)).unwrap_or(0) as TyId;
        let mut params = Vec::new();
        let mut sets = String::new();
        for (i, fd) in ir.structs[s as usize].fields.iter().enumerate() {
            params.push(cx.decl(fd.ty, &format!("p{i}")));
            write!(sets, " r.{} = p{i};", cx.field_name(sty, i as u32)).ok();
        }
        writeln!(out, "{name} _mp_make_{name}({}) {{ {name} r;{sets} return r; }}", params.join(", ")).ok();
    }

    let mut cb_slot = 0u32;
    let mut t_slot = 0u32;
    let tex_scalars = integer_textures(ir, &funcs)?;
    for (g, glob) in ir.globals.iter().enumerate() {
        let gid = g as GlobalId;
        let pname = cx.plain_global_name(gid);
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                writeln!(out, "cbuffer cb_{cb_slot} : register(b{cb_slot}) {{ {} {pname}; }};", cx.ty_name(glob.ty)).ok();
                cb_slot += 1;
            }
            // A fragment stage's `read_write` buffer is a UAV; its slot follows the SRVs'.
            IrGlobalKind::Io(IrIo::Storage(true)) => {
                writeln!(out, "RWByteAddressBuffer {pname} : register(u{t_slot});").ok();
                t_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Storage(false)) => {
                writeln!(out, "ByteAddressBuffer {pname} : register(t{t_slot});").ok();
                t_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Texture(tt)) => {
                let scalar = tex_scalars.get(&gid).copied().unwrap_or(IrScalar::F32);
                writeln!(out, "{} {pname} : register(t{t_slot});", cx.sampled_texture_type(tt, scalar)).ok();
                t_slot += 1;
            }
            IrGlobalKind::StorageTexture(format) => {
                writeln!(out, "{} {pname} : register(u{t_slot});", cx.storage_texture_type(gid, format, "read_write")).ok();
                t_slot += 1;
            }
            IrGlobalKind::Sampler(slot) => {
                let cmp = matches!(ir.get(glob.ty), IrTy::Sampler(true));
                let sty = if cmp { "SamplerComparisonState" } else { "SamplerState" };
                writeln!(out, "{sty} _s{slot} : register(s{slot});").ok();
            }
            kind if is_render_global(kind) => {
                writeln!(out, "static {};", cx.decl(glob.ty, &pname)).ok();
            }
            _ => {}
        }
    }
    out.push_str("static uint _mp_iter = 0u;\n");
    out.push_str(HLSL_WEB_HELPERS);
    cx.hlsl_texture_helpers(&mut out);
    out.push_str(&bodies);
    out.push_str(&entries);
    Ok(out)
}

fn emit_hlsl_entry(
    cx: &mut TextCx,
    fi: FuncId,
    interface: &ShaderInterface,
    fragment: bool,
    out: &mut String,
) {
    let (in_name, out_name, fn_name) = if fragment {
        ("_MpVertexOut", "_MpPixelOut", "pixel_main")
    } else {
        ("_MpVertexIn", "_MpVertexOut", "vertex_main")
    };
    let m = cx.m;
    let f = &m.functions[fi as usize];
    let e = f.entry.as_ref().unwrap();
    if !fragment {
        writeln!(out, "struct {in_name} {{").ok();
        for io in &e.inputs {
            writeln!(out, "    {} : {};", cx.decl(io.ty, &io.name), hlsl_semantic(io.binding, false)).ok();
        }
        out.push_str("};\n");
    }
    writeln!(out, "struct {out_name} {{").ok();
    for io in &e.outputs {
        let interp = if !fragment {
            match (m.io_interp(io), interface.sampling(io.binding)) {
                (IrInterp::Flat, _) => "nointerpolation ",
                (IrInterp::Perspective, _) if m.scalar_of(io.ty).is_some_and(|s| !s.is_float()) => "nointerpolation ",
                (IrInterp::Linear, Sampling::Center) => "noperspective ",
                (IrInterp::Linear, Sampling::Centroid) => "noperspective centroid ",
                (IrInterp::Linear, Sampling::Sample) => "noperspective sample ",
                (IrInterp::Perspective, Sampling::Center) => "",
                (IrInterp::Perspective, Sampling::Centroid) => "centroid ",
                (IrInterp::Perspective, Sampling::Sample) => "sample ",
            }
        } else {
            ""
        };
        writeln!(out, "    {interp}{} : {};", cx.decl(io.ty, &io.name), hlsl_semantic(io.binding, fragment)).ok();
    }
    out.push_str("};\n");
    let mut params = format!("{in_name} input");
    let mut fill = String::new();
    if fragment && e.inputs.iter().any(is_sample_builtin) {
        params = format!("{in_name} _mp_in");
        for io in e.inputs.iter().filter(|io| is_sample_builtin(io)) {
            write!(params, ", uint _mp_{} : {}", io.name, hlsl_semantic(io.binding, false)).ok();
        }
        let (decl, inputs) = fragment_input(cx, &e.inputs.iter().collect::<Vec<_>>());
        out.push_str(&decl);
        fill = inputs;
    }
    // An entry writing nothing (a depth/stencil-only fragment) is `void`.
    if e.outputs.is_empty() {
        writeln!(out, "void {fn_name}({params}) {{").ok();
    } else {
        writeln!(out, "{out_name} {fn_name}({params}) {{\n    {out_name} out_data = ({out_name})0;").ok();
    }
    out.push_str(&fill);
    cx.stmts(f, &f.body, 1, out);
    if !e.outputs.is_empty() && !f.body.last().is_some_and(|s| matches!(s, Stmt::Return(_))) {
        out.push_str("    return out_data;\n");
    }
    out.push_str("}\n");
}

fn hlsl_semantic(b: IrIoBinding, frag_out: bool) -> String {
    match b {
        IrIoBinding::Builtin(IrBuiltinIo::Position) => "SV_POSITION".into(),
        IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) => "SV_VertexID".into(),
        IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) => "SV_InstanceID".into(),
        IrIoBinding::Builtin(IrBuiltinIo::ViewIndex) => "SV_ViewID".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FrontFacing) => "SV_IsFrontFace".into(),
        IrIoBinding::Builtin(IrBuiltinIo::PointSize) => "PSIZE".into(),
        IrIoBinding::Builtin(IrBuiltinIo::PointCoord) => "TEXCOORD15".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepth) => "SV_Depth".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepthGreater) => "SV_DepthGreaterEqual".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepthLess) => "SV_DepthLessEqual".into(),
        IrIoBinding::Location(SAMPLE_MASK_LOCATION) => "SV_Coverage".into(),
        IrIoBinding::Location(SAMPLE_INDEX_LOCATION) => "SV_SampleIndex".into(),
        IrIoBinding::Location(l) => if frag_out { format!("SV_TARGET{l}") } else { format!("TEXCOORD{l}") },
    }
}

// --- GLSL ES 3.00 Render Emitter ---

pub fn emit_glsl_render(ir: &IrModule) -> Result<(String, String), GpuError> {
    let [vs, fs] = render_entries(ir);
    if ir.functions.iter().filter_map(|f| f.entry.as_ref()).any(|e| e.inputs.iter().chain(&e.outputs).any(is_sample_builtin)) {
        return Err(GpuError::Unsupported("GLSL ES 3.00 has no sample_mask or sample_index".into()));
    }
    let mut cx = TextCx::new(ir, Dialect::Glsl, false);

    let mut shared = String::from(GLSL_WEB_PRELUDE);
    emit_structs(&cx, &mut shared);
    for (g, glob) in ir.globals.iter().enumerate() {
        let gid = g as GlobalId;
        let pname = cx.plain_global_name(gid);
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                writeln!(shared, "layout(std140) uniform ubo_{g} {{\n    {} {pname};\n}};", cx.ty_name(glob.ty)).ok();
            }
            IrGlobalKind::Io(IrIo::Texture(tt)) => {
                writeln!(shared, "uniform {} {pname};", cx.glsl_sampler_type(tt)).ok();
            }
            _ => {}
        }
    }

    let mut emit_stage = |index: Option<usize>, vertex: bool| {
        let Some(index) = index else { return String::new(); };
        let mut out = shared.clone();
        emit_glsl_private_globals(&cx, ir, vertex, &mut out);
        let f = &ir.functions[index];
        let entry = f.entry.as_ref().unwrap();
        // Locations are explicit only at the two ends of the pipeline.
        for (direction, ios, explicit) in [("in", &entry.inputs, vertex), ("out", &entry.outputs, !vertex)] {
            for io in ios {
                let IrIoBinding::Location(loc) = io.binding else { continue };
                let decl = cx.decl(io.ty, &io.name);
                if explicit {
                    writeln!(out, "layout(location = {loc}) {direction} {decl};").ok();
                } else {
                    let q = glsl_interp_qual(ir, io);
                    writeln!(out, "{q}{direction} {decl};").ok();
                }
            }
        }
        for fi in callees_first(ir, &[index as FuncId]) {
            if fi != index as FuncId {
                cx.function(fi, &mut out);
            }
        }
        out.push_str("void main() {\n");
        cx.stmts(f, &f.body, 1, &mut out);
        out.push_str("}\n");
        out
    };
    Ok((emit_stage(vs, true), emit_stage(fs, false)))
}

fn glsl_interp_qual(ir: &IrModule, io: &IrEntryIo) -> &'static str {
    if ir.io_interp(io) == IrInterp::Flat
        || matches!(ir.scalar_of(io.ty), Some(IrScalar::I32 | IrScalar::U32))
    {
        "flat "
    } else {
        ""
    }
}

fn emit_glsl_private_globals(cx: &TextCx, ir: &IrModule, vertex: bool, out: &mut String) {
    for (g, glob) in ir.globals.iter().enumerate() {
        let keep = match glob.kind {
            IrGlobalKind::Io(IrIo::Geometry) | IrGlobalKind::VertexPosition => vertex,
            IrGlobalKind::Io(IrIo::Varying) => true,
            IrGlobalKind::Io(IrIo::FragmentOutput(_) | IrIo::FragmentDepth | IrIo::FragmentPosition) => !vertex,
            _ => false,
        };
        if keep {
            writeln!(out, "{};", cx.decl(glob.ty, &cx.plain_global_name(g as GlobalId))).ok();
        }
    }
}

/// Emit all structs in dependency order, including nested array elements.
fn emit_structs(cx: &TextCx, out: &mut String) {
    let mut done = vec![false; cx.m.structs.len()];
    for s in 0..cx.m.structs.len() {
        emit_struct_def(cx, s as u32, &mut done, out);
    }
}

fn emit_struct_def(cx: &TextCx, s: u32, done: &mut [bool], out: &mut String) {
    if done[s as usize] {
        return;
    }
    done[s as usize] = true;
    let st = &cx.m.structs[s as usize];
    for f in &st.fields {
        let mut t = f.ty;
        while let IrTy::Array(e, _) = cx.m.get(t) {
            t = *e;
        }
        if let IrTy::Struct(inner) = cx.m.get(t) {
            emit_struct_def(cx, *inner, done, out);
        }
    }
    let sty = cx.m.types.iter().position(|t| *t == IrTy::Struct(s)).unwrap_or(0) as TyId;
    writeln!(out, "struct {} {{", cx.struct_name(s)).ok();
    for (k, f) in st.fields.iter().enumerate() {
        let fname = if cx.dialect == Dialect::Glsl { lid(f.name) } else { cx.field_name(sty, k as u32) };
        writeln!(out, "    {};", cx.decl(f.ty, &fname)).ok();
    }
    out.push_str("};\n");
}

const GLSL_WEB_PRELUDE: &str = "#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;
precision highp samplerCube;
precision highp sampler2DArray;
precision highp sampler3D;
precision highp sampler2DShadow;
precision highp sampler2DArrayShadow;
uint _mp_iter = 0u;
vec4 sample2d(sampler2D s, vec2 p) { return texture(s, p); }
vec4 sample2d_lod(sampler2D s, vec2 p, float l) { return textureLod(s, p, l); }
vec4 samplecube(samplerCube s, vec3 p) { return texture(s, p); }
vec4 samplecube_lod(samplerCube s, vec3 p, float l) { return textureLod(s, p, l); }
vec4 _mp_unpack_unorm4x8(uint u){ return vec4(float(u & 0xffu), float((u >> 8u) & 0xffu), float((u >> 16u) & 0xffu), float((u >> 24u) & 0xffu)) * (1.0 / 255.0); }
vec4 _mp_unpack_snorm4x8(uint u){ ivec4 i = ivec4(int(u << 24u), int(u << 16u), int(u << 8u), int(u)) >> 24; return clamp(vec4(i) / 127.0, -1.0, 1.0); }
";

const MSL_WEB_HELPERS: &str = "template <typename T> inline T _mp_rem(T a, T b) { return a - (a / b) * b; }
template <typename T> inline vec<T, 2> _mp_remv(vec<T, 2> a, vec<T, 2> b) { return vec<T, 2>(_mp_rem<T>(a.x, b.x), _mp_rem<T>(a.y, b.y)); }
template <typename T> inline vec<T, 3> _mp_remv(vec<T, 3> a, vec<T, 3> b) { return vec<T, 3>(_mp_rem<T>(a.x, b.x), _mp_rem<T>(a.y, b.y), _mp_rem<T>(a.z, b.z)); }
template <typename T> inline vec<T, 4> _mp_remv(vec<T, 4> a, vec<T, 4> b) { return vec<T, 4>(_mp_rem<T>(a.x, b.x), _mp_rem<T>(a.y, b.y), _mp_rem<T>(a.z, b.z), _mp_rem<T>(a.w, b.w)); }
inline uint _mp_pack_half2(float2 x) { return as_type<uint>(half2(x)); }
inline float4x4 _mp_inverse(float4x4 m) {
    float a00 = m[0][0], a01 = m[0][1], a02 = m[0][2], a03 = m[0][3];
    float a10 = m[1][0], a11 = m[1][1], a12 = m[1][2], a13 = m[1][3];
    float a20 = m[2][0], a21 = m[2][1], a22 = m[2][2], a23 = m[2][3];
    float a30 = m[3][0], a31 = m[3][1], a32 = m[3][2], a33 = m[3][3];
    float b00 = a00*a11 - a01*a10, b01 = a00*a12 - a02*a10, b02 = a00*a13 - a03*a10;
    float b03 = a01*a12 - a02*a11, b04 = a01*a13 - a03*a11, b05 = a02*a13 - a03*a12;
    float b06 = a20*a31 - a21*a30, b07 = a20*a32 - a22*a30, b08 = a20*a33 - a23*a30;
    float b09 = a21*a32 - a22*a31, b10 = a21*a33 - a23*a31, b11 = a22*a33 - a23*a32;
    float det = b00*b11 - b01*b10 + b02*b09 + b03*b08 - b04*b07 + b05*b06;
    if (det == 0.0) return float4x4(1.0);
    float id = 1.0 / det;
    return float4x4(
        float4((a11*b11-a12*b10+a13*b09)*id, (a02*b10-a01*b11-a03*b09)*id, (a31*b05-a32*b04+a33*b03)*id, (a22*b04-a21*b05-a23*b03)*id),
        float4((a12*b08-a10*b11-a13*b07)*id, (a00*b11-a02*b08+a03*b07)*id, (a32*b02-a30*b05-a33*b01)*id, (a20*b05-a22*b02+a23*b01)*id),
        float4((a10*b10-a11*b08+a13*b06)*id, (a01*b08-a00*b10-a03*b06)*id, (a30*b04-a31*b02+a33*b00)*id, (a21*b02-a20*b04-a23*b00)*id),
        float4((a11*b07-a10*b09-a12*b06)*id, (a00*b09-a01*b07+a02*b06)*id, (a31*b01-a30*b03-a32*b00)*id, (a20*b03-a21*b01+a22*b00)*id));
}
";

const HLSL_WEB_HELPERS: &str = "float2 _mp_unpack_half2x16(uint u) { return float2(f16tof32(u & 0xffff), f16tof32(u >> 16)); }
float2 _mp_unpack_unorm2x16(uint u) { return float2(float(u & 0xffff), float(u >> 16)) * (1.0 / 65535.0); }
float2 _mp_unpack_snorm2x16(uint u) { int2 i = int2(int(u << 16), int(u)) >> 16; return clamp(float2(i) / 32767.0, -1.0, 1.0); }
float4 _mp_unpack_unorm4x8(uint u) { return float4(float(u & 0xff), float((u >> 8) & 0xff), float((u >> 16) & 0xff), float((u >> 24) & 0xff)) * (1.0 / 255.0); }
float4 _mp_unpack_snorm4x8(uint u) { int4 i = int4(int(u << 24), int(u << 16), int(u << 8), int(u)) >> 24; return clamp(float4(i) / 127.0, -1.0, 1.0); }
float3 _mpTexSize3D(Texture3D tex) { uint w, h, d; tex.GetDimensions(w, h, d); return float3(w, h, d); }
float2 _mpTexSize2D(Texture2D tex) { uint w, h; tex.GetDimensions(w, h); return float2(w, h); }
float2 _mpTexSize2D(Texture2D<float> tex) { uint w, h; tex.GetDimensions(w, h); return float2(w, h); }
uint _mp_pack_half2(float2 x) { return f32tof16(x.x) | (f32tof16(x.y) << 16u); }
#define _mp_asinh(x) log((x) + sqrt((x) * (x) + 1.0))
#define _mp_acosh(x) log((x) + sqrt((x) * (x) - 1.0))
#define _mp_atanh(x) (0.5 * log((1.0 + (x)) / (1.0 - (x))))
";
