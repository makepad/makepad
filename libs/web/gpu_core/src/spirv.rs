#![forbid(unsafe_code)]

//! A WebGL or WGSL render program in HAL Vulkan's draw ABI (`makepad_hal::spirv::SpirvPipeline`),
//! as Metal's takes MSL with its vertex fetch: the program's IR with
//! - its vertex inputs read from the repacked streams (the per-vertex words as the f32 lanes of
//!   vertex inputs at locations 0.., the per-instance words from the instance storage buffer
//!   indexed by the instance index, as draw shaders read theirs),
//! - its resources renumbered into the descriptor layout the HAL makes from the payload: the
//!   uniform blocks on their HAL slots, then the textures, the sampler slots and the instance
//!   buffer, each run contiguous,
//!
//! and both stages emitted.

use makepad_hal::spirv::{SpirvPipeline, SpirvSampler};
use makepad_hal::{TEXTURE_SHAPE_3D, TEXTURE_SHAPE_STORAGE};
use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_gpu_shader::emit::{emit_spirv_render_stage, ShaderInterface};
use makepad_web_gpu_shader::{render_slots, shader_ident_id, ShaderTargetDialect};
use makepad_web_types::{GpuError, GpuPrimitiveTopology};

use crate::pipeline::VertexFetchLayout;

/// How a HAL backend that takes SPIR-V binds a draw's uniforms and instance records.
#[derive(Clone, Copy)]
pub(crate) enum DrawAbi<'a> {
    /// Uniform blocks on their HAL slots, instance records in a storage buffer.
    Vulkan,
    /// See [`crate::agx`].
    Agx { bindings: &'a [u32] },
}

/// The `SpirvPipeline` payload of render program `ir` with its interface and vertex streams.
pub fn spirv_render_payload(ir: &IrModule, interface: &ShaderInterface, fetch: &VertexFetchLayout, topology: GpuPrimitiveTopology) -> Result<SpirvPipeline, GpuError> {
    render_payload(ir, interface, fetch, topology, DrawAbi::Vulkan)
}

pub(crate) fn render_payload(ir: &IrModule, interface: &ShaderInterface, fetch: &VertexFetchLayout, topology: GpuPrimitiveTopology, abi: DrawAbi) -> Result<SpirvPipeline, GpuError> {
    let mut m = ir.clone();
    let slots = render_slots(&m, ShaderTargetDialect::SpirV);
    for (i, (g, _)) in slots.storage.iter().enumerate() {
        m.globals[*g as usize].binding = Some(i as u32);
    }
    let mut texture_base = 0;
    for (g, slot) in &slots.ubos {
        let binding = match abi {
            DrawAbi::Vulkan => *slot,
            DrawAbi::Agx { bindings } => crate::agx::uniform_source(bindings, *slot)?,
        };
        m.globals[*g as usize].binding = Some(binding);
        texture_base = texture_base.max(binding + 1);
    }
    let mut textures = Vec::with_capacity(slots.textures.len());
    for (i, g) in slots.textures.iter().enumerate() {
        m.globals[*g as usize].binding = Some(texture_base + i as u32);
        textures.push(texture_shape(&m, *g)?);
    }
    let sampler_base = texture_base + textures.len() as u32;
    let sampler_count = slots.sampler_count();
    let mut samplers = vec![SpirvSampler { filter: 1, address: 1, compare: false, pixel: false, anisotropy: 1 }; sampler_count as usize];
    for (g, slot) in &slots.samplers {
        m.globals[*g as usize].binding = Some(sampler_base + slot);
        samplers[*slot as usize].compare |= matches!(m.get(m.globals[*g as usize].ty), IrTy::Sampler(true));
    }
    let sampler_textures = sampler_textures(&m, &slots.textures, sampler_count);
    let instance_binding = sampler_base + sampler_count;
    let reads_instances = fetch_vertex_inputs(&mut m, fetch, match abi {
        DrawAbi::Vulkan => InstanceFetch::Buffer(instance_binding),
        DrawAbi::Agx { .. } => InstanceFetch::Inputs(crate::agx::INSTANCE_LOCATION),
    })?;
    if topology == GpuPrimitiveTopology::PointList {
        write_point_size(&mut m);
    }
    let stage = |m: &IrModule, stage: IrStage| m.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == stage));
    let vs = stage(&m, IrStage::Vertex).ok_or_else(|| GpuError::ShaderCompile("render program without a vertex entry".into()))?;
    // the HAL builds both stages: a vertex-only (depth-only) program gets one writing nothing
    let fs = match stage(&m, IrStage::Fragment) {
        Some(fs) => fs,
        None => {
            let mut f = IrFunction::new("fragment_main".to_string(), TY_VOID);
            f.body.push(Stmt::Return(NO_EXPR));
            f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs: Vec::new(), outputs: Vec::new() });
            m.functions.push(f);
            m.functions.len() - 1
        }
    };
    Ok(SpirvPipeline {
        vertex: emit_spirv_render_stage(&m, vs as FuncId, interface)?,
        fragment: emit_spirv_render_stage(&m, fs as FuncId, interface)?,
        texture_base,
        sampler_base,
        depth_binding: u32::MAX,
        instance_binding: if reads_instances { instance_binding } else { u32::MAX },
        pick_binding: u32::MAX,
        pick_texture_base: u32::MAX,
        textures,
        samplers,
        sampler_textures,
        xr_vertex: Vec::new(),
        xr_fragment: Vec::new(),
    })
}

/// Non-mipmapped nearest sampling of a volume is one array lookup, with W
/// addressed in normalized coordinates before selecting the layer. The host
/// supplies depth and wrap mode in texture order after the WebGL uniforms.
pub(crate) fn lower_volume_samples(m: &mut IrModule) -> Result<bool, GpuError> {
    let volumes: Vec<_> = m.globals.iter().enumerate().filter_map(|(i, g)|
        (g.kind == IrGlobalKind::Io(IrIo::Texture(TextureType::Texture3d))).then_some(i)).collect();
    if volumes.is_empty() { return Ok(false); }
    // Other operations need native 3D views. Retain the native pipeline requirement.
    for f in &m.functions {
        for e in &f.exprs {
            match &e.kind {
                ExprKind::TexLoad(tex, ..) if matches!(m.get(f.ty_of(*tex)), IrTy::Texture(TextureType::Texture3d)) => return Ok(false),
                ExprKind::Sample(s) if s.tex_type == TextureType::Texture3d && s.kind != SampleKind::Implicit => return Ok(false),
                _ => {}
            }
        }
    }
    let Some((ubo, block)) = m.globals.iter().enumerate().find(|(_, g)| g.kind == IrGlobalKind::Io(IrIo::UniformBuffer)) else {
        return Err(GpuError::ShaderCompile("missing WebGL draw uniforms".into()));
    };
    let block_ty = block.ty;
    let IrTy::Struct(si) = *m.get(block_ty) else { return Err(GpuError::ShaderCompile("expected WebGL uniform block".into())) };
    let vec3 = m.vec_ty(3, IrScalar::F32);
    let vec4 = m.vec_ty(4, IrScalar::F32);
    let array_ty = m.ty(IrTy::Texture(TextureType::Texture2dArray));
    let mut fields = std::collections::HashMap::new();
    for g in volumes {
        let block = &mut m.structs[si as usize];
        fields.insert(g as GlobalId, block.fields.len() as u32);
        block.fields.push(IrField { name: shader_ident_id(&format!("_mp_slice_{g}")), ty: vec4 });
        m.globals[g].kind = IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2dArray));
        m.globals[g].ty = array_ty;
    }
    let helper = m.functions.len() as FuncId;
    for f in &mut m.functions {
        for i in 0..f.exprs.len() {
            match &f.exprs[i].kind {
                ExprKind::Global(g) if fields.contains_key(g) => f.exprs[i].ty = array_ty,
                ExprKind::Sample(s) if s.tex_type == TextureType::Texture3d => {
                    let ExprKind::Global(g) = f.exprs[s.tex as usize].kind else {
                        return Err(GpuError::Unsupported("indirect volume read".into()));
                    };
                    let coord = s.coord;
                    if f.ty_of(coord) != vec3 { return Err(GpuError::ShaderCompile("expected a 3D coordinate".into())); }
                    let block = f.expr(ExprKind::Global(ubo as GlobalId), block_ty);
                    let params = f.expr(ExprKind::Field(block, fields[&g]), vec4);
                    let coord = f.expr(ExprKind::Call(helper, vec![coord, params]), vec3);
                    let ExprKind::Sample(s) = &mut f.exprs[i].kind else { unreachable!() };
                    s.coord = coord;
                    s.tex_type = TextureType::Texture2dArray;
                }
                _ => {}
            }
        }
    }

    // A function parameter evaluates even a coordinate with side effects once.
    let mut f = IrFunction::new("_mp_volume_coord".into(), vec3);
    for (name, ty) in [("coord", vec3), ("view", vec4)] {
        f.params.push(IrParam { name: shader_ident_id(name), shadow: 0, ty, inout: false });
    }
    let coord = f.expr(ExprKind::Param(0), vec3);
    let view = f.expr(ExprKind::Param(1), vec4);
    let mut lane = |v, n| f.expr(ExprKind::Swizzle(v, [n,0,0,0], 1), TY_F32);
    let (x, y, z) = (lane(coord, 0), lane(coord, 1), lane(coord, 2));
    let (depth, mode) = (lane(view, 0), lane(view, 1));
    let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
    let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let two = f.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
    let half = f.expr(ExprKind::Binary(BinOp::Div, z, two), TY_F32);
    let period = f.expr(ExprKind::Builtin(Builtin::Fract, vec![half]), TY_F32);
    let twice = f.expr(ExprKind::Binary(BinOp::Mul, period, two), TY_F32);
    let centered = f.expr(ExprKind::Binary(BinOp::Sub, twice, one), TY_F32);
    let dist = f.expr(ExprKind::Builtin(Builtin::Abs, vec![centered]), TY_F32);
    let mirrored = f.expr(ExprKind::Binary(BinOp::Sub, one, dist), TY_F32);
    let repeated = f.expr(ExprKind::Builtin(Builtin::Fract, vec![z]), TY_F32);
    let clamp = f.expr(ExprKind::Builtin(Builtin::Clamp, vec![z, zero, one]), TY_F32);
    let repeat = f.expr(ExprKind::Binary(BinOp::Eq, mode, one), TY_BOOL);
    let mirror = f.expr(ExprKind::Binary(BinOp::Eq, mode, two), TY_BOOL);
    let normal = f.expr(ExprKind::Select(repeat, repeated, clamp), TY_F32);
    let wrapped = f.expr(ExprKind::Select(mirror, mirrored, normal), TY_F32);
    let scaled = f.expr(ExprKind::Binary(BinOp::Mul, wrapped, depth), TY_F32);
    let layer = f.expr(ExprKind::Builtin(Builtin::Floor, vec![scaled]), TY_F32);
    // Array sampling clamps to the last layer at the upper edge.
    let result = f.expr(ExprKind::Construct(vec![x, y, layer]), vec3);
    f.body.push(Stmt::Return(result));
    m.functions.push(f);
    Ok(true)
}

/// The HAL texture shape (`SpirvPipeline::textures`) of texture global `g`.
fn texture_shape(m: &IrModule, g: GlobalId) -> Result<u32, GpuError> {
    if matches!(m.globals[g as usize].kind, IrGlobalKind::StorageTexture(_)) { return Ok(TEXTURE_SHAPE_STORAGE); }
    match m.get(m.globals[g as usize].ty) {
        IrTy::Texture(TextureType::Texture2d) => Ok(0),
        IrTy::Texture(TextureType::TextureCube) => Ok(1),
        IrTy::Texture(TextureType::Texture2dArray) => Ok(2),
        IrTy::Texture(TextureType::TextureDepth) => Ok(3),
        IrTy::Texture(TextureType::TextureDepthArray) => Ok(4),
        IrTy::Texture(TextureType::Texture3d) => Ok(TEXTURE_SHAPE_3D),
        other => Err(GpuError::Unsupported(format!("a {other:?} texture in a draw"))),
    }
}

/// Which textures each sampler slot reads (bit i: texture i), all bits for a slot whose
/// texture is not a global where it samples (a texture passed down as a parameter).
fn sampler_textures(m: &IrModule, textures: &[GlobalId], sampler_count: u32) -> Vec<u32> {
    let mut reads = vec![0u32; sampler_count as usize];
    for f in &m.functions {
        for e in &f.exprs {
            let ExprKind::Sample(s) = &e.kind else { continue };
            let Some(r) = reads.get_mut(s.sampler as usize) else { continue };
            let texture = match f.exprs[s.tex as usize].kind {
                ExprKind::Global(g) => textures.iter().position(|t| *t == g),
                _ => None,
            };
            *r |= match texture {
                Some(i) if i < 32 => 1 << i,
                _ => u32::MAX,
            };
        }
    }
    reads.into_iter().map(|r| if r == 0 { u32::MAX } else { r }).collect()
}

/// Where the vertex entry reads the instance stream.
#[derive(Clone, Copy, PartialEq)]
enum InstanceFetch {
    /// A storage buffer at this binding, by the instance index.
    Buffer(u32),
    /// Vertex inputs from this location, like the vertex stream's. Each stream then ends in an
    /// input of just the words left.
    Inputs(u32),
}

/// Rewrites the vertex entry's location inputs into reads of the repacked streams (`fetch`):
/// the per-vertex words become the f32 lanes of vec4 inputs at locations 0.. (the HAL's vertex
/// layout), the per-instance words come from where `instances` says. A component its attribute
/// lacks is 0, and 1 for `w` (an input without an attribute: 0, 0, 0, 1). Whether the program
/// reads an instance buffer.
fn fetch_vertex_inputs(m: &mut IrModule, fetch: &VertexFetchLayout, instances: InstanceFetch) -> Result<bool, GpuError> {
    let Some(fi) = m.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Vertex)) else { return Ok(false) };
    let old = m.functions[fi].entry.clone().unwrap();
    if !old.inputs.iter().any(|io| matches!(io.binding, IrIoBinding::Location(_))) {
        return Ok(false);
    }
    let vec4 = m.vec_ty(4, IrScalar::F32);
    // what each input becomes: kept (its new index) or an attribute read into a local
    enum Input { Kept(u32), Attribute(LocalId) }
    let mut inputs = Vec::new();
    let mut map = Vec::with_capacity(old.inputs.len());
    let mut attributes = Vec::new();
    for io in &old.inputs {
        match io.binding {
            IrIoBinding::Location(_) => {
                let local = m.functions[fi].local(shader_ident_id(&format!("_mp_{}", io.name)), 0, io.ty, false, LocalKind::Temp);
                map.push(Input::Attribute(local));
                attributes.push((io.clone(), local));
            }
            _ => {
                map.push(Input::Kept(inputs.len() as u32));
                inputs.push(io.clone());
            }
        }
    }
    let lanes_at = inputs.len() as u32;
    let whole = matches!(instances, InstanceFetch::Buffer(_));
    for k in 0..fetch.strides[0].div_ceil(4) {
        let ty = if whole { vec4 } else { lane_ty(m, fetch.strides[0], k) };
        inputs.push(IrEntryIo { name: format!("_mp_geom{k}"), ty, binding: IrIoBinding::Location(k) });
    }
    let instance_lanes_at = inputs.len() as u32;
    if let InstanceFetch::Inputs(base) = instances {
        for k in 0..fetch.strides[1].div_ceil(4) {
            inputs.push(IrEntryIo { name: format!("_mp_inst{k}"), ty: lane_ty(m, fetch.strides[1], k), binding: IrIoBinding::Location(base + k) });
        }
    }
    let lane_tys: Vec<TyId> = inputs.iter().map(|io| io.ty).collect();
    let reads_instances = whole && fetch.strides[1] > 0 && attributes.iter().any(|(io, _)| {
        slots(m, io).iter().any(|(loc, _)| fetch.at(*loc).is_some_and(|a| a.instance))
    });
    let instance_buffer = reads_instances.then(|| {
        let ty = m.ty(IrTy::Array(TY_U32, 0));
        let g = m.global(IrGlobalKind::InstanceBuffer, shader_ident_id("_mp_inst"), ty);
        m.globals[g as usize].binding = match instances { InstanceFetch::Buffer(binding) => Some(binding), InstanceFetch::Inputs(_) => None };
        g
    });
    let iid = match inputs.iter().position(|io| io.binding == IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex)) {
        Some(i) => i as u32,
        None if reads_instances => {
            inputs.push(IrEntryIo { name: "_mp_instance_index".into(), ty: TY_U32, binding: IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) });
            inputs.len() as u32 - 1
        }
        None => u32::MAX,
    };
    let column_tys: Vec<Vec<(TyId, IrScalar)>> = attributes.iter().map(|(io, _)| {
        let scalar = m.scalar_of(io.ty).unwrap_or(IrScalar::F32);
        slots(m, io).iter().map(|(_, n)| (if *n == 1 { m.scalar_ty(scalar) } else { m.vec_ty(*n as u8, scalar) }, scalar)).collect()
    }).collect();
    let attribute_slots: Vec<_> = attributes.iter().map(|(io, _)| slots(m, io)).collect();
    let matrices: Vec<bool> = attributes.iter().map(|(io, _)| matches!(m.get(io.ty), IrTy::Mat(..))).collect();

    let f = &mut m.functions[fi];
    for e in &mut f.exprs {
        if let ExprKind::EntryIn(i) = e.kind {
            e.kind = match map[i as usize] { Input::Kept(n) => ExprKind::EntryIn(n), Input::Attribute(l) => ExprKind::Local(l) };
        }
    }
    let mut prelude = Vec::new();
    let record = instance_buffer.map(|_| {
        let id = f.expr(ExprKind::EntryIn(iid), TY_U32);
        let stride = f.expr(ExprKind::Lit(IrLit::U32(fetch.strides[1])), TY_U32);
        let at = f.expr(ExprKind::Binary(BinOp::Mul, id, stride), TY_U32);
        let local = f.local(shader_ident_id("_mp_ib"), 0, TY_U32, false, LocalKind::Temp);
        prelude.push(Stmt::Local(local, at));
        local
    });
    for ((((io, local), columns), slots), matrix) in attributes.iter().zip(&column_tys).zip(&attribute_slots).zip(&matrices) {
        let mut parts = Vec::with_capacity(slots.len());
        for ((loc, n), (column_ty, scalar)) in slots.iter().zip(columns) {
            let attr = fetch.at(*loc);
            let comps: Vec<ExprId> = (0..*n).map(|k| match attr.filter(|a| a.words > k) {
                Some(a) if a.instance && whole => {
                    let (buf, base) = (instance_buffer.unwrap(), record.unwrap());
                    let base = f.expr(ExprKind::Local(base), TY_U32);
                    let off = f.expr(ExprKind::Lit(IrLit::U32(a.offset + k)), TY_U32);
                    let at = f.expr(ExprKind::Binary(BinOp::Add, base, off), TY_U32);
                    let arr = f.expr(ExprKind::Global(buf), m.globals[buf as usize].ty);
                    let word = f.expr(ExprKind::Index(arr, at), TY_U32);
                    from_word(f, word, *scalar)
                }
                Some(a) => {
                    let w = a.offset + k;
                    let input = if a.instance { instance_lanes_at } else { lanes_at } + w / 4;
                    let ty = lane_tys[input as usize];
                    let mut x = f.expr(ExprKind::EntryIn(input), ty);
                    if ty != TY_F32 { x = f.expr(ExprKind::Swizzle(x, [(w % 4) as u8, 0, 0, 0], 1), TY_F32); }
                    from_f32(f, x, *scalar)
                }
                None => default_component(f, *scalar, k == 3),
            }).collect();
            parts.push(if comps.len() == 1 { comps[0] } else { f.expr(ExprKind::Construct(comps), *column_ty) });
        }
        let value = if *matrix { f.expr(ExprKind::Construct(parts), io.ty) } else { parts[0] };
        prelude.push(Stmt::Local(*local, value));
    }
    prelude.append(&mut f.body);
    f.body = prelude;
    f.entry.as_mut().unwrap().inputs = inputs;
    Ok(reads_instances)
}

/// The type of input `k` of a stream of `stride` words, four words to an input.
fn lane_ty(m: &mut IrModule, stride: u32, k: u32) -> TyId {
    match stride - 4 * k {
        1 => TY_F32,
        n => m.vec_ty(n.min(4) as u8, IrScalar::F32),
    }
}

/// The attribute slots vertex input `io` reads, each with its component count: one for a
/// scalar or vector, one per column for a matrix (at consecutive locations).
fn slots(m: &IrModule, io: &IrEntryIo) -> Vec<(u32, u32)> {
    let IrIoBinding::Location(loc) = io.binding else { return Vec::new() };
    match m.get(io.ty) {
        IrTy::Mat(cols, rows) => (0..*cols as u32).map(|c| (loc + c, *rows as u32)).collect(),
        _ => vec![(loc, m.lanes(io.ty).clamp(1, 4))],
    }
}

/// A stream word (u32) as a component of scalar type `s`.
fn from_word(f: &mut IrFunction, word: ExprId, s: IrScalar) -> ExprId {
    match s {
        IrScalar::U32 => word,
        IrScalar::I32 => f.expr(ExprKind::Bitcast(word), TY_I32),
        _ => {
            let x = f.expr(ExprKind::Bitcast(word), TY_F32);
            from_f32(f, x, s)
        }
    }
}

/// A vertex input lane (the stream word's bits as f32) as a component of scalar type `s`.
fn from_f32(f: &mut IrFunction, x: ExprId, s: IrScalar) -> ExprId {
    match s {
        IrScalar::I32 => f.expr(ExprKind::Bitcast(x), TY_I32),
        IrScalar::U32 => f.expr(ExprKind::Bitcast(x), TY_U32),
        IrScalar::F16 => f.expr(ExprKind::Convert(x), TY_F16),
        _ => x,
    }
}

fn default_component(f: &mut IrFunction, s: IrScalar, one: bool) -> ExprId {
    let v = u32::from(one);
    match s {
        IrScalar::I32 => f.expr(ExprKind::Lit(IrLit::I32(v as i32)), TY_I32),
        IrScalar::U32 => f.expr(ExprKind::Lit(IrLit::U32(v)), TY_U32),
        IrScalar::F16 => f.expr(ExprKind::Lit(IrLit::F16(v as f32)), TY_F16),
        _ => f.expr(ExprKind::Lit(IrLit::F32(v as f32)), TY_F32),
    }
}

/// Points are one pixel unless the vertex stage writes a size: Vulkan leaves an unwritten
/// `PointSize` undefined.
fn write_point_size(m: &mut IrModule) {
    let Some(f) = m.functions.iter_mut().find(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Vertex)) else { return };
    let entry = f.entry.as_mut().unwrap();
    if entry.outputs.iter().any(|io| io.binding == IrIoBinding::Builtin(IrBuiltinIo::PointSize)) {
        return;
    }
    let index = entry.outputs.len() as u32;
    entry.outputs.push(IrEntryIo { name: "_mp_point_size".into(), ty: TY_F32, binding: IrIoBinding::Builtin(IrBuiltinIo::PointSize) });
    let dst = f.expr(ExprKind::EntryOut(index), TY_F32);
    let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    f.body.insert(0, Stmt::Assign(dst, one));
}
