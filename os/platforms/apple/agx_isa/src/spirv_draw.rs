//! Draw programs that arrive as SPIR-V: HAL's `spirv::SpirvPipeline` payload, compiled to
//! Apple9 code when the driver makes the pipeline.
//!
//! The interface carries the bindings. A uniform block's binding is its [`block`] number, texture
//! `i` is at `texture_base + i` and sampler `i` at `sampler_base + i`. Vertex inputs are the f32
//! words of the two streams, four to a location: the vertex stream from location 0, the instance
//! stream from [`INSTANCE_LOCATION`]. Only the last input of a stream may be narrower, and it ends
//! the record.
use crate::binary::{block, AgxDrawBinary, DrawOptions, DrawSource, SpirvTexture};
use makepad_shader::{
    makepad_live_id::LiveId, shader_ir::*,
    shader_ir_draw::{build_sass_entries_from_ir, merge_draw_ir, DrawVertexLayout, SassDrawInfo, VertexAttr, VertexStep},
    shader_output::TextureType, spirv_read::{spirv_to_ir, SpirvModule, SpirvReflection},
};
use std::collections::{HashMap, HashSet};

/// The first word of a `SpirvPipeline` payload.
pub const MAGIC: u32 = 0x4856_4b34;
pub const INSTANCE_LOCATION: u32 = 32;
/// The largest uniform block, `HalInfo::effective_max_uniform_block` of this HAL.
const MAX_UNIFORM_BLOCK: u32 = 65_536;

pub(crate) fn is_payload(bytes: &[u8]) -> bool { bytes.starts_with(&MAGIC.to_le_bytes()) }

/// What a draw needs of the payload: its two stages and where their textures and samplers start.
struct Payload { vertex: Vec<u32>, fragment: Vec<u32>, textures: [u32; 2], samplers: [u32; 2] }

impl Payload {
    fn read(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() % 4 != 0 { return Err("SPIR-V payload is not word aligned".into()); }
        let words: Vec<u32> = bytes.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        let &[MAGIC, nv, nf, texture_base, sampler_base, depth, instances, pick, pick_textures, nt, ns, nxv, nxf, ref body @ ..] = &words[..] else {
            return Err("invalid SPIR-V payload header".into());
        };
        if [depth, instances, pick, pick_textures] != [u32::MAX; 4] {
            return Err("AGX draws have no depth, instance or pick bindings".into());
        }
        if (nxv, nxf) != (0, 0) { return Err("AGX draws have no multiview stages".into()); }
        // Each sampler has five words of state and one of the textures it reads.
        let tables = u64::from(nt) + 6 * u64::from(ns);
        let sizes = tables + u64::from(nv) + u64::from(nf);
        if sizes != body.len() as u64 { return Err("invalid SPIR-V payload lengths".into()); }
        if body[..nt as usize].iter().any(|&shape| shape != 0) {
            return Err("AGX draws sample plain 2D textures only".into());
        }
        // A sampler's filter and wrap come with each draw. These two would change the program.
        if body[nt as usize..].chunks_exact(5).take(ns as usize).any(|s| s[2..4] != [0, 0]) {
            return Err("AGX draws have no comparison or pixel-coordinate samplers".into());
        }
        let (vertex, rest) = body[tables as usize..].split_at(nv as usize);
        Ok(Self { vertex: vertex.to_vec(), fragment: rest[..nf as usize].to_vec(), textures: [texture_base, nt], samplers: [sampler_base, ns] })
    }
}

/// Which of a payload's resources a binding names, `[base, count]` being where they are.
fn index(binding: Option<u32>, [base, count]: [u32; 2], what: &str) -> Result<u8, String> {
    binding.and_then(|b| b.checked_sub(base)).filter(|&i| i < count).and_then(|i| u8::try_from(i).ok())
        .ok_or_else(|| format!("SPIR-V {what} at binding {binding:?} is outside the payload's"))
}

pub(crate) fn compile(bytes: &[u8]) -> Result<AgxDrawBinary, String> {
    let payload = Payload::read(bytes)?;
    let read = |words: &[u32], stage| -> Result<(SpirvModule, FuncId), String> {
        let module = spirv_to_ir(words).map_err(|e| format!("{stage:?} SPIR-V: {e}"))?;
        let mut entries = module.entries.iter().filter(|e| e.stage == stage).map(|e| e.func);
        let (Some(entry), None) = (entries.next(), entries.next()) else { return Err(format!("SPIR-V needs one {stage:?} entry")) };
        check_descriptors(&module.reflection)?;
        if module.reflection.resources.iter().any(|r| r.integer_texels) { return Err("AGX draws sample no integer textures".into()); }
        Ok((module, entry))
    };
    let (vs, vs_entry) = read(&payload.vertex, IrStage::Vertex)?;
    let (fs, fs_entry) = read(&payload.fragment, IrStage::Fragment)?;
    let layout = vertex_layout(&vs.ir, vs_entry)?;
    let mut link = merge_draw_ir(&vs.ir, vs_entry, &fs.ir, fs_entry)?;
    let made = lower_textures(&mut link.ir)?;
    let info = build_sass_entries_from_ir(&mut link.ir, link.vertex, link.fragment, &layout)?;
    check_uniforms(&link.ir, &info)?;
    let options = DrawOptions { blend: None, ..Default::default() };
    let mut bin = AgxDrawBinary::compile_entries(&link.ir, &info, options, DrawSource::Spirv)?;
    let samplers: HashMap<u32, Option<u32>> = link.ir.globals.iter().filter_map(|g| match g.kind {
        IrGlobalKind::Sampler(slot) => Some((slot, g.binding)),
        _ => None,
    }).collect();
    bin.spirv = Some(info.textures.iter().map(|t| Ok(SpirvTexture {
        texture: index(link.ir.globals[t.global as usize].binding, payload.textures, "texture")?,
        // The texel centres read through one that `lower_textures` made are the same through any.
        sampler: match t.sampler {
            Some(slot) if !made.contains(&slot) => Some(index(samplers.get(&slot).copied().flatten(), payload.samplers, "sampler")?),
            _ => None,
        },
    })).collect::<Result<_, String>>()?);
    Ok(bin)
}

/// Refuses the descriptors that name no resource of the payload, or the same one twice. The IR's
/// own bindings do not tell: the reader gives those a free number.
fn check_descriptors(reflection: &SpirvReflection) -> Result<(), String> {
    if let Some(id) = reflection.unbound.first() { return Err(format!("SPIR-V descriptor %{id} has no set or binding")); }
    let mut taken = HashSet::new();
    for r in &reflection.resources {
        if r.set != 0 { return Err(format!("SPIR-V descriptor in set {}, not set 0", r.set)); }
        if !taken.insert(r.binding) { return Err(format!("SPIR-V has two descriptors at binding {}", r.binding)); }
    }
    Ok(())
}

fn vertex_layout(ir: &IrModule, entry: FuncId) -> Result<DrawVertexLayout, String> {
    let entry = ir.functions[entry as usize].entry.as_ref().ok_or("SPIR-V vertex stage without an entry")?;
    let mut inputs: Vec<(u32, usize)> = entry.inputs.iter().filter_map(|io| match io.binding {
        IrIoBinding::Location(at) => Some((at, io.ty)),
        IrIoBinding::Builtin(_) => None,
    }).map(|(at, ty)| match ir.get(ty) {
        IrTy::Scalar(IrScalar::F32) | IrTy::Vec(_, IrScalar::F32) => Ok((at, ir.lanes(ty) as usize)),
        ty => Err(format!("vertex input {at} is a {ty:?}, not words of an f32 stream")),
    }).collect::<Result<_, String>>()?;
    inputs.sort_unstable();
    let mut layout = DrawVertexLayout::default();
    for (location, words) in inputs {
        let (step, at, stride) = if location < INSTANCE_LOCATION { (VertexStep::Vertex, location, &mut layout.vertex_words) }
            else { (VertexStep::Instance, location - INSTANCE_LOCATION, &mut layout.instance_words) };
        // The strides follow from the locations, so a gap would shift every record.
        if *stride != 4 * at as usize || !(1..=4).contains(&words) {
            return Err(format!("vertex input {location} leaves a gap in its stream"));
        }
        layout.attrs.push(VertexAttr { location, step, word_offset: *stride, words });
        *stride += words;
    }
    Ok(layout)
}

/// Rewrites what the ISA has no instruction for, and returns the sampler slots it made. A HAL
/// texture here has one level, so a bias selects nothing, a read of any level but the first is an
/// error, and a texel load is a sample of the texel's centre.
fn lower_textures(ir: &mut IrModule) -> Result<Vec<u32>, String> {
    let vec2 = ir.vec_ty(2, IrScalar::F32);
    let mut slots = HashMap::new();
    let mut free = 0;
    for g in &ir.globals {
        if let IrGlobalKind::Sampler(slot) = g.kind { free = free.max(slot + 1); }
    }
    for f in &mut ir.functions {
        for i in 0..f.exprs.len() {
            let ExprKind::Sample(s) = &f.exprs[i].kind else { continue };
            if s.kind == SampleKind::Lod && !f.is_const_zero(s.lod) { return Err(NO_LEVELS.into()); }
            let ExprKind::Sample(s) = &mut f.exprs[i].kind else { unreachable!() };
            if s.kind == SampleKind::Bias {
                s.kind = SampleKind::Implicit;
                s.lod = NO_EXPR;
            }
            let (tex, sampler) = (s.tex, s.sampler);
            if let ExprKind::Global(g) = f.exprs[tex as usize].kind { slots.insert(g, sampler); }
        }
    }
    let mut made = Vec::new();
    for f in &mut ir.functions {
        for i in 0..f.exprs.len() {
            let ExprKind::TexLoad(tex, coord, NO_EXPR, lod) = f.exprs[i].kind else { continue };
            if !f.is_const_zero(lod) { return Err(NO_LEVELS.into()); }
            let ExprKind::Global(g) = f.exprs[tex as usize].kind else { return Err("AGX texel load needs a texture global".into()) };
            if ir.globals[g as usize].kind != IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d)) {
                return Err("AGX draws load texels of 2D textures only".into());
            }
            let sampler = *slots.entry(g).or_insert_with(|| {
                made.push(free);
                free += 1;
                free - 1
            });
            let texel = f.expr(ExprKind::Convert(coord), vec2);
            let half = f.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
            let half = f.expr(ExprKind::Construct(vec![half; 2]), vec2);
            let centre = f.expr(ExprKind::Binary(BinOp::Add, texel, half), vec2);
            let size = f.expr(ExprKind::TexSize(tex), vec2);
            let coord = f.expr(ExprKind::Binary(BinOp::Div, centre, size), vec2);
            let lod = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            f.exprs[i].kind = ExprKind::Sample(Box::new(IrSample {
                tex, tex_type: TextureType::Texture2d, sampler, kind: SampleKind::Lod, method: LiveId(0),
                coord, lod, dx: NO_EXPR, dy: NO_EXPR, reference: NO_EXPR,
            }));
        }
    }
    let ty = ir.ty(IrTy::Sampler(false));
    for &slot in &made {
        ir.global(IrGlobalKind::Sampler(slot), LiveId::from_str_num("_mp_texel_sampler", slot.into()), ty);
    }
    Ok(made)
}

const NO_LEVELS: &str = "AGX draws read a texture's first level only";

/// Refuses the uniforms that have no block or are larger than one, before anything is allocated by
/// their size, and what no layout has: values of other than 32 bits, and empty records, of which
/// an array takes time to lay out without a word to show for it.
fn check_uniforms(ir: &IrModule, info: &SassDrawInfo) -> Result<(), String> {
    if info.cbuf0_bytes as usize > block::COUNT * MAX_UNIFORM_BLOCK as usize {
        return Err(format!("a draw of {} uniform bytes", info.cbuf0_bytes));
    }
    let mut pending = Vec::new();
    for u in &info.uniforms {
        let g = &ir.globals[u.global as usize];
        if g.kind != IrGlobalKind::Io(IrIo::UniformBuffer) || g.binding.is_none_or(|b| b as usize >= block::COUNT) {
            return Err(format!("SPIR-V uniform at binding {:?} is no HAL block", g.binding));
        }
        if u.words > MAX_UNIFORM_BLOCK / 4 {
            return Err(format!("SPIR-V uniform block of {} words, {} at most", u.words, MAX_UNIFORM_BLOCK / 4));
        }
        pending.push(g.ty);
    }
    let mut seen = HashSet::new();
    while let Some(ty) = pending.pop() {
        if !seen.insert(ty) { continue; }
        match ir.get(ty) {
            IrTy::Array(elem, _) => pending.push(*elem),
            IrTy::Struct(s) => {
                let fields = &ir.structs[*s as usize].fields;
                if fields.is_empty() { return Err("SPIR-V uniform has an empty record".into()); }
                pending.extend(fields.iter().map(|f| f.ty));
            }
            IrTy::Scalar(s) | IrTy::Vec(_, s) if !matches!(s, IrScalar::F32 | IrScalar::I32 | IrScalar::U32) => {
                return Err(format!("SPIR-V uniform has a {s:?}"));
            }
            _ => {}
        }
    }
    Ok(())
}
