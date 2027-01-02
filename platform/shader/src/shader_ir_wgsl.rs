//! WGSL from the shader IR: the module WebGPU runs, with the draw entry
//! points of shader_ir_draw.rs. One layout keeps the Vulkan SPIR-V's binding
//! numbers in `@group(0)`; WebGPU's (`WgslEmitOptions::three_group_layout`)
//! splits them over three groups (`shader_ir_draw::webgpu_group`).
//!
//! Uniform blocks are laid out as std140, as the GL backend declares them and
//! the web's uniform stream packs them: a member WGSL places otherwise gets an
//! explicit `@size`, and a value WGSL cannot hold in a uniform block (a bool,
//! a half, a two-row matrix column, an array element under 16 bytes) is held
//! as another type and converted where it is read (`uniform_read`).

use crate::shader_ir::*;
use crate::shader_ir_draw::{build_draw_entries, sampler_textures, webgpu_group, DrawEntryTarget, IrDrawInfo};
use crate::shader_ir_text::*;
use crate::shader_output::{SamplerFilter, ShaderIoKind, ShaderOutput, TextureType};

use crate::shader_types::ShaderTypes;
use makepad_live_id::{id, LiveId};
use std::fmt::Write;

/// The binding of the instance-record storage buffer in the one-group layout:
/// after every other binding (the XR depth texture is the last of those).
pub fn wgsl_instance_binding(xr_depth_binding: u32) -> u32 {
    xr_depth_binding + 1
}

/// What a WGSL module may use and how its bindings are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WgslEmitOptions {
    /// Halves print as `f16` under `enable f16;` (the device has `shader-f16`); off, as `f32`.
    /// `pack2x16float` / `unpack2x16float` are core WGSL either way.
    pub allow_f16: bool,
    /// WebGPU's three groups (`shader_ir_draw::DrawEntryTarget::WebGpu`); off, the Vulkan
    /// binding numbers in `@group(0)`.
    pub three_group_layout: bool,
    /// `diagnostic(off, derivative_uniformity);`: derivatives and implicit-LOD samples in
    /// non-uniform control flow (after a conditional discard, under a varying `if`) keep the
    /// quad semantics GLSL, HLSL and Metal give them.
    pub diagnostic_off_uniformity: bool,
}

impl Default for WgslEmitOptions {
    fn default() -> Self {
        Self { allow_f16: true, three_group_layout: false, diagnostic_off_uniformity: false }
    }
}

impl WgslEmitOptions {
    /// What a WebGPU device runs: three groups, quad derivatives, halves where it has them.
    pub fn webgpu(allow_f16: bool) -> Self {
        Self { allow_f16, three_group_layout: true, diagnostic_off_uniformity: true }
    }
}

/// A texture's view dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslTextureDim {
    D2,
    D2Array,
    D3,
    Cube,
    CubeArray,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WgslTextureBinding {
    pub name: LiveId,
    pub binding: u32,
    pub dim: WgslTextureDim,
    /// Declared `texture_depth_*` (WebGPU sample type `depth`).
    pub depth: bool,
    /// A filtering sampler reads it (sample type `float`); else only nearest samplers,
    /// `textureLoad` or `textureDimensions` do (`unfilterable-float`, which also takes depth,
    /// r32float and rgba32float textures).
    pub filterable: bool,
    /// The XR depth texture `depth_clip` reads, not one of the draw's texture slots.
    pub xr_depth: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WgslSamplerBinding {
    /// The sampler's index in `ShaderOutput::samplers`.
    pub index: u32,
    pub binding: u32,
    /// Linear or anisotropic (WebGPU `filtering`); else `non-filtering`.
    pub filtering: bool,
    /// A comparison sampler (`sampler_comparison`).
    pub compare: bool,
}

/// What a uniform block holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WgslUniformKind {
    DrawPass,
    DrawList,
    DrawCall,
    /// The dyn uniforms (`_mp_dyn_uniforms`, the web's `user_uniforms`).
    User,
    /// The scope uniforms (`_mp_scope_uniforms`, the web's `live_uniforms`).
    Live,
    /// One of the draw's own uniform buffers.
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WgslUniformBinding {
    pub name: LiveId,
    pub kind: WgslUniformKind,
    pub group: u32,
    pub binding: u32,
    /// The block's std140 size in bytes (its minimum binding size).
    pub size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WgslStorageBinding {
    pub name: LiveId,
    pub binding: u32,
}

/// Everything a draw's WGSL binds, as a WebGPU pipeline layout needs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WgslBindingTable {
    /// The group of the textures, samplers, own uniform buffers and storage buffers: 2 in
    /// WebGPU's three groups, 0 in the one-group layout.
    pub resource_group: u32,
    pub uniforms: Vec<WgslUniformBinding>,
    pub textures: Vec<WgslTextureBinding>,
    pub samplers: Vec<WgslSamplerBinding>,
    /// Read-only storage buffers (`var<storage, read>`).
    pub storage_buffers: Vec<WgslStorageBinding>,
    /// The instance records' (group, binding); None for a draw without instance fields.
    pub instance: Option<(u32, u32)>,
}

#[derive(Clone)]
pub struct WgslDrawShaderSource {
    pub wgsl: String,
    pub dyn_uniform_binding: u32,
    pub texture_binding_base: u32,
    pub sampler_binding_base: u32,
    pub xr_depth_binding: u32,
    pub geometry_slots: usize,
    pub instance_slots: usize,
    pub bindings: WgslBindingTable,
    /// The module enables `f16` (the device needs `shader-f16`).
    pub uses_f16: bool,
    /// Laid out in WebGPU's three groups.
    pub three_group_layout: bool,
}

/// A draw shader's WGSL in the one-group layout (`WgslEmitOptions::default`).
pub fn draw_wgsl(output: &ShaderOutput, types: &impl ShaderTypes, xr: bool) -> Result<(String, IrDrawInfo), String> {
    draw_wgsl_info(output, types, xr, &WgslEmitOptions::default()).map(|(source, info)| (source.wgsl, info))
}

/// A draw shader's WGSL module and its bindings.
pub fn draw_wgsl_with(output: &ShaderOutput, types: &impl ShaderTypes, xr: bool, options: &WgslEmitOptions) -> Result<WgslDrawShaderSource, String> {
    draw_wgsl_info(output, types, xr, options).map(|(source, _)| source)
}

fn draw_wgsl_info(output: &ShaderOutput, types: &impl ShaderTypes, xr: bool, options: &WgslEmitOptions) -> Result<(WgslDrawShaderSource, IrDrawInfo), String> {
    if output.ir.globals.iter().any(|g| g.kind == IrGlobalKind::Io(IrIo::Storage(true))) {
        return Err("writable storage buffers in draw shaders need Metal, Vulkan or D3D11".into());
    }
    let mut ir = output.ir.clone();
    crate::shader_ir_precise::lower_precise(&mut ir, true);
    let target = if options.three_group_layout { DrawEntryTarget::WebGpu } else { DrawEntryTarget::Wgsl };
    let mut info = build_draw_entries(output, &mut ir, types, xr, target);
    info.sampler_textures = sampler_textures(&ir, output, info.texture_binding_base);
    let (Some(v), Some(f)) = (ir.function_by_name("vertex_main"), ir.function_by_name("fragment_main")) else {
        return Err("draw shader has no entry points".to_string());
    };
    lower_vertex_samples(&mut ir, v, f);
    let (wgsl, uses_f16) = emit_wgsl(&ir, &[v, f], xr, options);
    let source = WgslDrawShaderSource {
        wgsl,
        dyn_uniform_binding: info.dyn_uniform_binding,
        texture_binding_base: info.texture_binding_base,
        sampler_binding_base: info.sampler_binding_base,
        xr_depth_binding: info.xr_depth_binding,
        geometry_slots: info.geometry_slots,
        instance_slots: info.instance_slots,
        bindings: binding_table(&ir, output, &info, options),
        uses_f16,
        three_group_layout: options.three_group_layout,
    };
    Ok((source, info))
}

/// Outside a fragment stage there are no derivatives: WGSL refuses `textureSample` there, where
/// the other backends read level 0. What `vertex` samples without a level gets that one, in a
/// copy of each function that `fragment` runs too and there still takes the level it needs.
fn lower_vertex_samples(ir: &mut IrModule, vertex: FuncId, fragment: FuncId) {
    let implicit = |e: &Expr| matches!(&e.kind, ExprKind::Sample(s) if matches!(s.kind, SampleKind::Implicit | SampleKind::Bias));
    let mut lowered = ir.reachable(vertex);
    lowered.retain(|f| ir.reachable(*f).iter().any(|g| ir.functions[*g as usize].exprs.iter().any(implicit)));
    let shared = ir.reachable(fragment);
    let mut moved = Vec::new();
    for f in &mut lowered {
        if !shared.contains(f) { continue }
        let mut copy = ir.functions[*f as usize].clone();
        copy.name.push_str("_level0");
        moved.push((*f, ir.functions.len() as FuncId));
        *f = ir.functions.len() as FuncId;
        ir.functions.push(copy);
    }
    for f in lowered {
        let func = &mut ir.functions[f as usize];
        let level = func.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
        for e in &mut func.exprs {
            match &mut e.kind {
                ExprKind::Sample(s) if matches!(s.kind, SampleKind::Implicit | SampleKind::Bias) => (s.kind, s.lod) = (SampleKind::Lod, level),
                ExprKind::Call(callee, _) => if let Some((_, to)) = moved.iter().find(|(from, _)| from == callee) { *callee = *to; },
                _ => {}
            }
        }
    }
}

fn binding_group(glob: &IrGlobal, options: &WgslEmitOptions) -> u32 {
    if options.three_group_layout { webgpu_group(glob) } else { 0 }
}

fn uniform_kind(glob: &IrGlobal) -> Option<WgslUniformKind> {
    Some(match glob.kind {
        IrGlobalKind::DynUniformBlock => WgslUniformKind::User,
        IrGlobalKind::ScopeUniformBlock => WgslUniformKind::Live,
        IrGlobalKind::Io(IrIo::UniformBuffer) => match glob.name {
            n if n == id!(draw_pass) => WgslUniformKind::DrawPass,
            n if n == id!(draw_list) => WgslUniformKind::DrawList,
            n if n == id!(draw_call) => WgslUniformKind::DrawCall,
            _ => WgslUniformKind::Custom,
        },
        _ => return None,
    })
}

fn texture_dim(tt: TextureType) -> WgslTextureDim {
    match tt {
        TextureType::Texture1dArray | TextureType::Texture2dArray | TextureType::TextureDepthArray => WgslTextureDim::D2Array,
        TextureType::Texture3d | TextureType::Texture3dArray => WgslTextureDim::D3,
        TextureType::TextureCube => WgslTextureDim::Cube,
        TextureType::TextureCubeArray => WgslTextureDim::CubeArray,
        TextureType::Texture1d | TextureType::Texture2d | TextureType::TextureDepth | TextureType::TextureVideo => WgslTextureDim::D2,
    }
}

/// The bindings the module declares, each list in binding order.
fn binding_table(ir: &IrModule, output: &ShaderOutput, info: &IrDrawInfo, options: &WgslEmitOptions) -> WgslBindingTable {
    let mut table = WgslBindingTable { resource_group: if options.three_group_layout { 2 } else { 0 }, ..Default::default() };
    let textures = output.io.iter().filter(|io| matches!(io.kind, ShaderIoKind::Texture(_))).count() as u32;
    // The textures a filtering sampler reads (a sampler whose textures are not known: all).
    let mut filtered = 0u32;
    for (s, sampler) in output.samplers.iter().enumerate() {
        let filtering = (sampler.filter == SamplerFilter::Linear || sampler.anisotropy > 1) && !sampler.compare;
        if filtering {
            filtered |= info.sampler_textures.get(s).copied().unwrap_or(u32::MAX);
        }
    }
    for glob in &ir.globals {
        let Some(binding) = glob.binding else { continue };
        let group = binding_group(glob, options);
        match glob.kind {
            IrGlobalKind::Io(IrIo::Texture(_)) | IrGlobalKind::XrDepth => {
                let IrTy::Texture(tt) = *ir.get(glob.ty) else { continue };
                let depth = matches!(tt, TextureType::TextureDepth | TextureType::TextureDepthArray);
                let xr_depth = glob.kind == IrGlobalKind::XrDepth;
                let slot = binding.wrapping_sub(info.texture_binding_base);
                let filterable = !depth && !xr_depth && slot < textures && (slot >= 32 || filtered & (1 << slot) != 0);
                table.textures.push(WgslTextureBinding { name: glob.name, binding, dim: texture_dim(tt), depth, filterable, xr_depth });
            }
            IrGlobalKind::Sampler(index) => {
                let Some(sampler) = output.samplers.get(index as usize) else { continue };
                let filtering = (sampler.filter == SamplerFilter::Linear || sampler.anisotropy > 1) && !sampler.compare;
                table.samplers.push(WgslSamplerBinding { index, binding, filtering, compare: sampler.compare });
            }
            IrGlobalKind::Io(IrIo::Storage(false)) => table.storage_buffers.push(WgslStorageBinding { name: glob.name, binding }),
            IrGlobalKind::InstanceBuffer => table.instance = Some((group, binding)),
            _ => {
                if let Some(kind) = uniform_kind(glob) {
                    let size = std140_layout(ir, glob.ty).0;
                    table.uniforms.push(WgslUniformBinding { name: glob.name, kind, group, binding, size });
                }
            }
        }
    }
    table.uniforms.sort_by_key(|u| (u.group, u.binding));
    table.textures.sort_by_key(|t| t.binding);
    table.samplers.sort_by_key(|s| s.binding);
    table.storage_buffers.sort_by_key(|s| s.binding);
    table
}

fn builtin_name(b: IrBuiltinIo) -> &'static str {
    match b {
        IrBuiltinIo::Position => "position",
        IrBuiltinIo::VertexIndex => "vertex_index",
        IrBuiltinIo::InstanceIndex => "instance_index",
        IrBuiltinIo::ViewIndex => "view_index",
        IrBuiltinIo::FrontFacing => "front_facing",
        IrBuiltinIo::PointSize => "point_size",
        IrBuiltinIo::PointCoord => "point_coord",
        IrBuiltinIo::FragDepth | IrBuiltinIo::FragDepthGreater | IrBuiltinIo::FragDepthLess => "frag_depth",
    }
}

pub(crate) fn compute_input(op: Builtin) -> Option<(&'static str, &'static str)> {
    Some(match op {
        Builtin::GlobalId => ("global_invocation_id", "vec3u"),
        Builtin::LocalId => ("local_invocation_id", "vec3u"),
        Builtin::GroupId => ("workgroup_id", "vec3u"),
        Builtin::GroupCount => ("num_workgroups", "vec3u"),
        Builtin::LocalIndex => ("local_invocation_index", "u32"),
        _ => return None,
    })
}

// ---- uniform blocks (std140) ----

fn round_up(v: u32, align: u32) -> u32 {
    v.div_ceil(align) * align
}

fn is_uniform_global(kind: IrGlobalKind) -> bool {
    matches!(kind, IrGlobalKind::Io(IrIo::UniformBuffer) | IrGlobalKind::DynUniformBlock | IrGlobalKind::ScopeUniformBlock)
}

/// A uniform value's std140 (size, align) in bytes, every scalar a 32-bit lane (a bool or a
/// half too, as the GL backend declares them): what the host's uniform stream packs.
pub fn std140_layout(m: &IrModule, ty: TyId) -> (u32, u32) {
    match m.get(ty) {
        IrTy::Vec(n, _) => (4 * *n as u32, if *n == 2 { 8 } else { 16 }),
        IrTy::Mat(c, _) => (16 * *c as u32, 16),
        IrTy::Array(el, n) => {
            let (size, align) = std140_layout(m, *el);
            let align = align.max(16);
            (round_up(size, align) * *n, align)
        }
        IrTy::Struct(s) => (std140_offsets(m, *s).1, 16),
        _ => (4, 4),
    }
}

/// A struct's std140 member offsets and size.
pub fn std140_offsets(m: &IrModule, s: u32) -> (Vec<u32>, u32) {
    let mut offset = 0;
    let mut align = 16;
    let mut offsets = Vec::new();
    for field in &m.structs[s as usize].fields {
        let (size, a) = std140_layout(m, field.ty);
        offset = round_up(offset, a);
        offsets.push(offset);
        offset += size;
        align = align.max(a);
    }
    (offsets, round_up(offset, align))
}

/// Whether an array of `el` in a uniform block holds each element in a 16-byte wrapper
/// (`_mp_u16_*`): std140 strides it 16 bytes, WGSL 4 or 8.
pub(crate) fn uniform_padded(m: &IrModule, el: TyId) -> bool {
    matches!(m.get(el), IrTy::Scalar(_) | IrTy::Vec(2, _))
}

/// Whether a uniform block holds a value of `ty` as another type, read through a conversion.
pub(crate) fn uniform_needs_read(m: &IrModule, ty: TyId, f16: bool) -> bool {
    match m.get(ty) {
        IrTy::Scalar(IrScalar::Bool) | IrTy::Vec(_, IrScalar::Bool) => true,
        IrTy::Scalar(IrScalar::F16) | IrTy::Vec(_, IrScalar::F16) => f16,
        IrTy::Mat(_, 2) => true,
        IrTy::Array(el, _) => uniform_padded(m, *el) || uniform_needs_read(m, *el, f16),
        IrTy::Struct(s) => m.structs[*s as usize].fields.iter().any(|fd| uniform_needs_read(m, fd.ty, f16)),
        _ => false,
    }
}

/// The type a uniform block declares for a value of `ty`.
fn uniform_decl(cx: &TextCx, ty: TyId) -> String {
    let m = cx.m;
    match m.get(ty) {
        IrTy::Scalar(IrScalar::Bool) => "u32".to_string(),
        IrTy::Vec(n, IrScalar::Bool) => format!("vec{}u", n),
        IrTy::Scalar(IrScalar::F16) => "f32".to_string(),
        IrTy::Vec(n, IrScalar::F16) => format!("vec{}f", n),
        IrTy::Mat(c, 2) => format!("array<vec4f, {}>", c),
        IrTy::Array(el, n) if uniform_padded(m, *el) => format!("array<{}, {}>", padded_name(cx, *el), n),
        IrTy::Array(el, n) => format!("array<{}, {}>", uniform_decl(cx, *el), n),
        IrTy::Struct(s) if uniform_needs_read(m, ty, cx.wgsl_f16) => format!("_mp_u_{}", cx.struct_name(*s)),
        _ => cx.ty_name(ty),
    }
}

/// The 16-byte wrapper of an array element.
fn padded_name(cx: &TextCx, el: TyId) -> String {
    format!("_mp_u16_{}", uniform_decl(cx, el))
}

/// A uniform value as `ty` from its place in the block (`place`, as the block holds it).
pub(crate) fn uniform_read(cx: &TextCx, ty: TyId, place: &str) -> String {
    let m = cx.m;
    if !uniform_needs_read(m, ty, cx.wgsl_f16) {
        return place.to_string();
    }
    match m.get(ty) {
        IrTy::Scalar(IrScalar::Bool) => format!("({} != 0u)", place),
        IrTy::Vec(n, IrScalar::Bool) => format!("({} != vec{}u(0u))", place, n),
        IrTy::Scalar(IrScalar::F16) | IrTy::Vec(_, IrScalar::F16) => format!("{}({})", cx.ty_name(ty), place),
        IrTy::Mat(c, _) => {
            let columns: Vec<_> = (0..*c).map(|k| format!("{}[{}].xy", place, k)).collect();
            format!("mat{}x2f({})", c, columns.join(", "))
        }
        IrTy::Array(el, n) => {
            let padded = uniform_padded(m, *el);
            let parts: Vec<_> = (0..*n)
                .map(|k| uniform_read(cx, *el, &if padded { format!("{}[{}].v", place, k) } else { format!("{}[{}]", place, k) }))
                .collect();
            format!("{}({})", cx.ty_name(ty), parts.join(", "))
        }
        IrTy::Struct(s) => {
            let parts: Vec<_> = m.structs[*s as usize].fields.iter().enumerate()
                .map(|(k, fd)| uniform_read(cx, fd.ty, &format!("{}.{}", place, cx.field_name(ty, k as u32))))
                .collect();
            format!("{}({})", cx.struct_name(*s), parts.join(", "))
        }
        _ => place.to_string(),
    }
}

/// The WGSL (size, align) of what a uniform block declares for `ty` (`uniform_decl`), its
/// structs padded to their std140 size.
fn uniform_decl_layout(m: &IrModule, ty: TyId) -> (u32, u32) {
    match m.get(ty) {
        IrTy::Vec(2, _) => (8, 8),
        IrTy::Vec(3, _) => (12, 16),
        IrTy::Vec(..) => (16, 16),
        IrTy::Mat(c, _) => (16 * *c as u32, 16),
        IrTy::Array(el, n) if uniform_padded(m, *el) => (16 * *n, uniform_decl_layout(m, *el).1),
        IrTy::Array(el, n) => {
            let (size, align) = uniform_decl_layout(m, *el);
            (round_up(size, align) * *n, align)
        }
        IrTy::Struct(s) => {
            let align = m.structs[*s as usize].fields.iter().map(|fd| uniform_decl_layout(m, fd.ty).1).max().unwrap_or(4);
            (std140_offsets(m, *s).1, align)
        }
        _ => (4, 4),
    }
}

/// The structs and array elements in uniform blocks: (struct, whether it holds a member as
/// another type) and the element types that take a 16-byte wrapper.
fn uniform_types(cx: &TextCx) -> (Vec<u32>, Vec<TyId>) {
    let m = cx.m;
    let mut structs = Vec::new();
    let mut padded = Vec::new();
    let mut stack: Vec<TyId> = m.globals.iter().filter(|g| g.binding.is_some() && is_uniform_global(g.kind)).map(|g| g.ty).collect();
    while let Some(ty) = stack.pop() {
        match m.get(ty) {
            IrTy::Struct(s) if !structs.contains(s) => {
                structs.push(*s);
                stack.extend(m.structs[*s as usize].fields.iter().map(|fd| fd.ty));
            }
            IrTy::Array(el, _) => {
                if uniform_padded(m, *el) && !padded.iter().any(|p| uniform_decl(cx, *p) == uniform_decl(cx, *el)) {
                    padded.push(*el);
                }
                stack.push(*el);
            }
            _ => {}
        }
    }
    (structs, padded)
}

/// The `@size` each member of a uniform-block struct takes so that the members sit at their
/// std140 offsets (None: its WGSL size already gets there).
fn uniform_member_sizes(m: &IrModule, s: u32) -> Vec<Option<u32>> {
    let (offsets, size) = std140_offsets(m, s);
    let fields = &m.structs[s as usize].fields;
    (0..fields.len())
        .map(|k| {
            let span = offsets.get(k + 1).copied().unwrap_or(size) - offsets[k];
            (span != uniform_decl_layout(m, fields[k].ty).0).then_some(span)
        })
        .collect()
}

/// The WGSL module of `entries` and everything they reach (one group, halves as halves).
pub fn ir_to_wgsl(m: &IrModule, entries: &[FuncId], xr: bool) -> String {
    emit_wgsl(m, entries, xr, &WgslEmitOptions::default()).0
}

/// The WGSL module of `entries` and everything they reach; whether it enables `f16`.
fn emit_wgsl(m: &IrModule, entries: &[FuncId], xr: bool, options: &WgslEmitOptions) -> (String, bool) {
    let mut cx = TextCx::new(m, Dialect::Wgsl, xr);
    cx.wgsl_f16 = options.allow_f16;
    let (uniform_structs, padded) = uniform_types(&cx);
    cx.wgsl_uniform_reads = m.globals.iter().any(|g| g.binding.is_some() && is_uniform_global(g.kind) && uniform_needs_read(m, g.ty, cx.wgsl_f16));
    let mut funcs = Vec::new();
    for e in entries {
        for f in m.reachable(*e) {
            if !funcs.contains(&f) {
                funcs.push(f);
            }
        }
    }
    // Function bodies first: they tell which helpers the module needs.
    let mut bodies = String::new();
    let mut i = funcs.len();
    while i > 0 {
        i -= 1;
        let fi = funcs[i];
        if m.functions[fi as usize].entry.is_some() {
            continue;
        }
        cx.function(fi, &mut bodies);
    }
    let mut entry_text = String::new();
    let mut compute_inputs = Vec::new();
    for e in entries {
        let f = &m.functions[*e as usize];
        let Some(entry) = &f.entry else { continue };
        let (stage, base) = match entry.stage {
            IrStage::Vertex => ("vertex", "VertexMain"),
            IrStage::Fragment => ("fragment", "FragmentMain"),
            IrStage::Compute => {
                // Helpers can read the invocation inputs too.
                let mut inputs = Vec::new();
                for fi in m.reachable(*e) {
                    for expr in &m.functions[fi as usize].exprs {
                        let ExprKind::Builtin(op, _) = expr.kind else { continue };
                        let Some(input) = compute_input(op) else { continue };
                        if !inputs.contains(&input) { inputs.push(input); }
                        if !compute_inputs.contains(&input) { compute_inputs.push(input); }
                    }
                }
                let [x, y, z] = m.workgroup;
                let args: Vec<_> = inputs.iter().map(|(n, t)| format!("@builtin({n}) {n}: {t}")).collect();
                writeln!(entry_text, "@compute @workgroup_size({x}, {y}, {z})\nfn {}({}) {{", f.name, args.join(", ")).ok();
                for (n, _) in inputs { writeln!(entry_text, "    _mp_{n} = {n};").ok(); }
                cx.stmts(f, &f.body, 1, &mut entry_text);
                entry_text.push_str("}\n");
                continue;
            }
        };
        writeln!(entry_text, "struct {}In {{", base).ok();
        for io in &entry.inputs {
            let flat = entry.stage == IrStage::Fragment && int_location(m, io);
            writeln!(entry_text, "    {}{} {}: {},", io_attr(io.binding), if flat { " @interpolate(flat)" } else { "" }, io.name, cx.ty_name(io.ty)).ok();
        }
        entry_text.push_str("}\n");
        let has_out = !entry.outputs.is_empty();
        if has_out {
            writeln!(entry_text, "struct {}Out {{", base).ok();
            for io in &entry.outputs {
                let flat = entry.stage == IrStage::Vertex && int_location(m, io);
                writeln!(entry_text, "    {}{} {}: {},", io_attr(io.binding), if flat { " @interpolate(flat)" } else { "" }, io.name, cx.ty_name(io.ty)).ok();
            }
            entry_text.push_str("}\n");
        }
        writeln!(entry_text, "@{}", stage).ok();
        if has_out {
            writeln!(entry_text, "fn {}(in: {}In) -> {}Out {{", f.name, base, base).ok();
            writeln!(entry_text, "    var out_data: {}Out;", base).ok();
        } else {
            writeln!(entry_text, "fn {}(in: {}In) {{", f.name, base).ok();
        }
        cx.stmts(f, &f.body, 1, &mut entry_text);
        entry_text.push_str("}\n");
    }

    let mut decls = String::new();
    for (n, t) in compute_inputs { writeln!(decls, "var<private> _mp_{n}: {t};").ok(); }
    for (s, st) in m.structs.iter().enumerate() {
        let s = s as u32;
        let sty = m.types.iter().position(|t| *t == IrTy::Struct(s)).unwrap_or(0) as TyId;
        let uniform = uniform_structs.contains(&s);
        // A struct a uniform block holds as itself takes the std140 padding in place; one it
        // holds otherwise gets a twin of its own (`_mp_u_<name>`).
        let twin = uniform && uniform_needs_read(m, sty, cx.wgsl_f16);
        let sizes = if uniform { uniform_member_sizes(m, s) } else { vec![None; st.fields.len()] };
        writeln!(decls, "struct {} {{", cx.struct_name(s)).ok();
        for (k, f) in st.fields.iter().enumerate() {
            let size = match sizes[k] { Some(n) if !twin => format!("@size({}) ", n), _ => String::new() };
            writeln!(decls, "    {}{}: {},", size, cx.field_name(sty, k as u32), cx.ty_name(f.ty)).ok();
        }
        if st.fields.is_empty() {
            decls.push_str("    _mp_empty: u32,\n");
        }
        decls.push_str("}\n");
        if twin {
            writeln!(decls, "struct _mp_u_{} {{", cx.struct_name(s)).ok();
            for (k, f) in st.fields.iter().enumerate() {
                let size = sizes[k].map(|n| format!("@size({}) ", n)).unwrap_or_default();
                writeln!(decls, "    {}{}: {},", size, cx.field_name(sty, k as u32), uniform_decl(&cx, f.ty)).ok();
            }
            decls.push_str("}\n");
        }
    }
    for el in &padded {
        writeln!(decls, "struct {} {{\n    @size(16) v: {},\n}}", padded_name(&cx, *el), uniform_decl(&cx, *el)).ok();
    }
    for (g, glob) in m.globals.iter().enumerate() {
        let name = cx.global_name(g as GlobalId);
        let ty = cx.ty_name(glob.ty);
        let group = binding_group(glob, options);
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) | IrGlobalKind::DynUniformBlock | IrGlobalKind::ScopeUniformBlock => {
                let empty = matches!(m.get(glob.ty), IrTy::Struct(s) if m.structs[*s as usize].fields.is_empty());
                if let (Some(b), false) = (glob.binding, empty) {
                    writeln!(decls, "@group({}) @binding({}) var<uniform> {}: {};", group, b, name, uniform_decl(&cx, glob.ty)).ok();
                }
            }
            IrGlobalKind::InstanceBuffer => {
                if let Some(b) = glob.binding {
                    writeln!(decls, "@group({}) @binding({}) var<storage, read> {}: {};", group, b, name, ty).ok();
                }
            }
            IrGlobalKind::Io(IrIo::Storage(writable)) => {
                let access = if writable { "read_write" } else { "read" };
                let b = glob.binding.unwrap_or(g as u32);
                writeln!(decls, "@group({group}) @binding({b}) var<storage, {access}> {name}: {ty};").ok();
            }
            IrGlobalKind::Io(IrIo::Texture(_)) | IrGlobalKind::XrDepth | IrGlobalKind::Sampler(_) => {
                if let Some(b) = glob.binding {
                    writeln!(decls, "@group({}) @binding({}) var {}: {};", group, b, name, ty).ok();
                }
            }
            _ => {
                writeln!(decls, "var<private> {}: {};", name, ty).ok();
            }
        }
    }
    if cx.needs_pass_helpers {
        for which in [PassMatrix::CameraProjection, PassMatrix::CameraView, PassMatrix::DepthProjection, PassMatrix::DepthView, PassMatrix::CameraInv] {
            let n = pass_matrix_name(which);
            writeln!(
                decls,
                "fn mp_draw_pass_{0}() -> mat4x4f {{\n    if (VIEW_ID != 0) {{\n        return unibuf_draw_pass.{0}_r;\n    }}\n    return unibuf_draw_pass.{0};\n}}",
                n
            )
            .ok();
        }
    }
    if cx.needs_inverse {
        decls.push_str(WGSL_INVERSE4);
    }
    let mut out = String::new();
    let uses_f16 = cx.uses_f16.get() && options.allow_f16;
    if uses_f16 {
        out.push_str("enable f16;\n");
    }
    if options.diagnostic_off_uniformity {
        out.push_str("diagnostic(off, derivative_uniformity);\n");
    }
    out.push_str(&decls);
    out.push_str(&bodies);
    out.push_str(&entry_text);
    (out, uses_f16)
}

/// An integer user-defined varying (a vertex output or fragment input at a
/// location): WGSL requires it flat.
fn int_location(m: &IrModule, io: &IrEntryIo) -> bool {
    matches!(io.binding, IrIoBinding::Location(_)) && matches!(m.scalar_of(io.ty), Some(IrScalar::I32 | IrScalar::U32))
}

fn io_attr(b: IrIoBinding) -> String {
    match b {
        IrIoBinding::Builtin(bi) => format!("@builtin({})", builtin_name(bi)),
        IrIoBinding::Location(l) => format!("@location({})", l),
    }
}

/// WGSL has no matrix inverse: the cofactor expansion of a mat4x4f.
const WGSL_INVERSE4: &str = "fn _mp_inverse4(m: mat4x4f) -> mat4x4f {
    let a00 = m[0][0]; let a01 = m[0][1]; let a02 = m[0][2]; let a03 = m[0][3];
    let a10 = m[1][0]; let a11 = m[1][1]; let a12 = m[1][2]; let a13 = m[1][3];
    let a20 = m[2][0]; let a21 = m[2][1]; let a22 = m[2][2]; let a23 = m[2][3];
    let a30 = m[3][0]; let a31 = m[3][1]; let a32 = m[3][2]; let a33 = m[3][3];
    let b00 = a00 * a11 - a01 * a10; let b01 = a00 * a12 - a02 * a10;
    let b02 = a00 * a13 - a03 * a10; let b03 = a01 * a12 - a02 * a11;
    let b04 = a01 * a13 - a03 * a11; let b05 = a02 * a13 - a03 * a12;
    let b06 = a20 * a31 - a21 * a30; let b07 = a20 * a32 - a22 * a30;
    let b08 = a20 * a33 - a23 * a30; let b09 = a21 * a32 - a22 * a31;
    let b10 = a21 * a33 - a23 * a31; let b11 = a22 * a33 - a23 * a32;
    let det = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    let inv = 1.0 / det;
    return mat4x4f(
        vec4f(a11 * b11 - a12 * b10 + a13 * b09, a02 * b10 - a01 * b11 - a03 * b09, a31 * b05 - a32 * b04 + a33 * b03, a22 * b04 - a21 * b05 - a23 * b03) * inv,
        vec4f(a12 * b08 - a10 * b11 - a13 * b07, a00 * b11 - a02 * b08 + a03 * b07, a32 * b02 - a30 * b05 - a33 * b01, a20 * b05 - a22 * b02 + a23 * b01) * inv,
        vec4f(a10 * b10 - a11 * b08 + a13 * b06, a01 * b08 - a00 * b10 - a03 * b06, a30 * b04 - a31 * b02 + a33 * b00, a21 * b02 - a20 * b04 - a23 * b00) * inv,
        vec4f(a11 * b07 - a10 * b09 - a12 * b06, a00 * b09 - a01 * b07 + a02 * b06, a31 * b01 - a30 * b03 - a32 * b00, a20 * b03 - a21 * b01 + a22 * b00) * inv);
}
";

impl WgslDrawShaderSource {
    pub fn wgsl(&self) -> &str { &self.wgsl }
}
