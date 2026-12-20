//! Draw shader IR entry points (`vertex_main` / `fragment_main`) every backend
//! prints: geometry and instance records decoded by word offset (the
//! layout `ShaderOutput::instance_record` defines), uniforms copied from
//! their blocks, varyings packed into vec4s carrying only what the fragment
//! stage reads, and the XR variant (view index, view-dependent pass
//! matrices, the XR depth clip).
//!
//! Bindings (set 0) are the Vulkan/WebGPU layout the platform builds its
//! descriptor sets from: dyn uniforms at 2, uniform buffers at their
//! `buffer_index`, the scope uniforms after them, then textures, samplers,
//! the XR depth texture and the instance-record storage buffer.
#![forbid(unsafe_code)]

use relax_api::relax_api;

use crate::shader_ids::*;
use crate::shader_schema::{ShaderPacked, ShaderTypeKind, ShaderTypeInline};
use crate::shader_ir::*;
use crate::shader_output::*;

use makepad_live_id::{id, LiveId};
use std::collections::{HashMap, HashSet};

/// What the platform binds a draw shader's resources by. Plain data that crosses the
/// provided-crate boundary in `DrawSpirvView` (`IrDrawSpirvResult::view`): no Vec or String
/// here, or JIT code cannot read it. The storage buffers are the output's
/// (`ShaderOutput::storage_buffers`), which the platform binds by.
#[relax_api(plain)]
#[derive(Clone, Debug, Default)]
pub struct IrDrawInfo {
    pub dyn_uniform_binding: u32,
    pub texture_binding_base: u32,
    pub sampler_binding_base: u32,
    pub xr_depth_binding: u32,
    pub instance_binding: Option<u32>,
    pub geometry_slots: usize,
    pub instance_slots: usize,
    pub pick_binding: Option<u32>,
    pub pick_texture_base: Option<u32>,
    /// Which of the draw's textures each sampler reads, sampler by sampler (bit i: texture i;
    /// all bits: not known, a sampler past these or one reading a texture that is not a draw
    /// texture global): what a backend needs to pick a sampler the bound texture's format can
    /// be read with.
    pub sampler_textures: [u32; SAMPLER_TEXTURE_MASKS],
}

/// Samplers whose textures [`IrDrawInfo::sampler_textures`] names.
pub const SAMPLER_TEXTURE_MASKS: usize = 16;

/// The layout [`build_draw_entries`] gives a draw: its bindings and its geometry inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DrawEntryTarget {
    /// Vulkan SPIR-V: one descriptor set, the geometry record words as float attributes and
    /// the XR depth texture always declared (the HAL binds it on every draw).
    #[default]
    Vulkan,
    /// WGSL with Vulkan's binding numbers, all in `@group(0)`.
    Wgsl,
    /// WGSL in WebGPU's three groups: the standard uniforms (`@group(0)`, fixed numbers), the
    /// instance records (`@group(1)`) and the draw's own resources (`@group(2)`).
    WebGpu,
}

impl DrawEntryTarget {
    pub fn is_wgsl(self) -> bool {
        self != Self::Vulkan
    }
}

/// WebGPU's `@group(0)`: the standard uniform blocks, at the numbers every draw pipeline shares.
pub const WEBGPU_DRAW_PASS_BINDING: u32 = 0;
pub const WEBGPU_DRAW_LIST_BINDING: u32 = 1;
pub const WEBGPU_DRAW_CALL_BINDING: u32 = 2;
/// The dyn uniforms (`_mp_dyn_uniforms`, the web's `user_uniforms`).
pub const WEBGPU_USER_UNIFORMS_BINDING: u32 = 3;
/// The scope uniforms (`_mp_scope_uniforms`, the web's `live_uniforms`).
pub const WEBGPU_LIVE_UNIFORMS_BINDING: u32 = 4;
/// WebGPU's `@group(1)`: the instance records, the only binding there.
pub const WEBGPU_INSTANCE_BINDING: u32 = 0;

/// A uniform buffer's fixed `@group(0)` binding in WebGPU's layout: the standard blocks
/// only; any other uniform buffer is one of the draw's own (`@group(2)`).
pub fn webgpu_standard_uniform_binding(name: LiveId) -> Option<u32> {
    match name {
        n if n == id!(draw_pass) => Some(WEBGPU_DRAW_PASS_BINDING),
        n if n == id!(draw_list) => Some(WEBGPU_DRAW_LIST_BINDING),
        n if n == id!(draw_call) => Some(WEBGPU_DRAW_CALL_BINDING),
        _ => None,
    }
}

/// The group of a bound global in WebGPU's layout.
pub fn webgpu_group(global: &IrGlobal) -> u32 {
    match global.kind {
        IrGlobalKind::DynUniformBlock | IrGlobalKind::ScopeUniformBlock => 0,
        IrGlobalKind::Io(IrIo::UniformBuffer) if webgpu_standard_uniform_binding(global.name).is_some() => 0,
        IrGlobalKind::InstanceBuffer => 1,
        _ => 2,
    }
}

/// Whether a live `depth_clip(..)` remains: only then does a draw read the XR depth texture.
fn depth_clip_used(ir: &IrModule) -> bool {
    ir.functions.iter().any(|f| {
        let live = live_exprs(f);
        f.exprs.iter().enumerate().any(|(i, e)| live[i] && matches!(e.kind, ExprKind::DepthClip(..)))
    })
}

/// Which of the draw's textures (`ShaderIoKind::Texture`, bound from `texture_base` up) each
/// sampler reads, over every sample in the module.
pub(crate) fn sampler_textures(ir: &IrModule, output: &ShaderOutput, texture_base: u32) -> [u32; SAMPLER_TEXTURE_MASKS] {
    let textures = output.io.iter().filter(|io| matches!(io.kind, ShaderIoKind::Texture(_))).count() as u32;
    let mut masks = [0u32; SAMPLER_TEXTURE_MASKS];
    for f in &ir.functions {
        for e in &f.exprs {
            let ExprKind::Sample(s) = &e.kind else { continue };
            let Some(mask) = masks.get_mut(s.sampler as usize) else { continue };
            let index = match f.exprs[s.tex as usize].kind {
                ExprKind::Global(g) => ir.globals[g as usize].binding.map(|b| b.wrapping_sub(texture_base)),
                _ => None,
            };
            *mask |= match index {
                Some(i) if i < textures.min(32) => 1 << i,
                _ => u32::MAX,
            };
        }
    }
    masks
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    /// An f32 carrying a record word's bits (a vertex attribute lane).
    Attr,
    /// A record word as u32 (the instance storage buffer).
    Word,
    /// An f32 value (a varying lane).
    Numeric,
}

struct RecField {
    io: usize,
    pod: ShaderTypeId,
    slots: usize,
    offset: usize,
}

/// The instance fields the fragment stage reads, as they travel to it: their
/// record's words in flat integer varyings (`flat_instance_*`), so every
/// fragment gets exactly the record's values, as Metal's fragment fetch does.
/// As interpolated float lanes a constant came back perspective-corrected (an
/// enum's 2 as 1.9999999, read as 1: a ring drawn as a capsule). Each entry is
/// the field at its offset in that word stream, with its offset in the
/// instance record; then the stream's length in words.
fn fragment_instance_fields(output: &ShaderOutput, ir: &IrModule, instance: &[RecField]) -> (Vec<(RecField, usize)>, usize) {
    let fragment_reads = match ir.function_by_name("io_fragment") {
        Some(f) => {
            let funcs = ir.reachable(f);
            ir.globals_used(&funcs)
        }
        None => vec![false; ir.globals.len()],
    };
    let mut fields = Vec::new();
    let mut words = 0;
    for f in instance {
        let io = &output.io[f.io];
        let kind = match io.kind {
            ShaderIoKind::DynInstance => IrGlobalKind::Io(IrIo::DynInstance),
            _ => IrGlobalKind::Io(IrIo::RustInstance),
        };
        let read = match ir.find_global(kind, io.name) {
            Some(g) => fragment_reads.get(g as usize).copied().unwrap_or(false),
            None => false,
        };
        if read {
            fields.push((RecField { io: f.io, pod: f.pod, slots: f.slots, offset: words }, f.offset));
            words += f.slots;
        }
    }
    (fields, words)
}

/// Lanes a field takes in a record (`attribute`: the fetch words; else the
/// varying lanes, matching `Bld::flatten` and `Bld::reconstruct(_, Source::Numeric, _)`).
fn field_slots(ty: &ShaderTypeKind, attribute: bool) -> usize {
    if !attribute {
        return match ty {
            ShaderTypeKind::Packed(p) => p.logical_slots(),
            ShaderTypeKind::Vec(v) => v.dims(),
            ShaderTypeKind::Mat(m) => m.dim(),
            ShaderTypeKind::Struct { fields, .. } => {
                fields.iter().map(|f| field_slots(&f.ty.data.ty, false)).sum()
            }
            ShaderTypeKind::Void | ShaderTypeKind::ArrayBuilder | ShaderTypeKind::UndefinedStruct => 0,
            _ => ty.slots(),
        };
    }
    match ty {
        ShaderTypeKind::Packed(p) => p.size_of() / 4,
        _ => ty.slots(),
    }
}

fn is_pure_f16(ty: &ShaderTypeKind) -> bool {
    match ty {
        ShaderTypeKind::F16 => true,
        ShaderTypeKind::Vec(v) => matches!(
            v,
            crate::shader_schema::ShaderVec::Vec2h
                | crate::shader_schema::ShaderVec::Vec3h
                | crate::shader_schema::ShaderVec::Vec4h
        ),
        ShaderTypeKind::Struct { fields, .. } => {
            !fields.is_empty() && fields.iter().all(|f| is_pure_f16(&f.ty.data.ty))
        }
        _ => false,
    }
}

fn is_int_format(ty: &ShaderTypeKind) -> bool {
    use crate::shader_schema::ShaderVec as V;
    match ty {
        ShaderTypeKind::U32 | ShaderTypeKind::AtomicU32 | ShaderTypeKind::Bool | ShaderTypeKind::I32 | ShaderTypeKind::AtomicI32 => true,
        ShaderTypeKind::Vec(v) => matches!(
            v,
            V::Vec2u | V::Vec3u | V::Vec4u | V::Vec2b | V::Vec3b | V::Vec4b | V::Vec2i | V::Vec3i | V::Vec4i
        ),
        _ => false,
    }
}

fn push_field(types: &impl crate::shader_types::ShaderTypes, out: &mut Vec<RecField>, io_index: usize, pod: ShaderTypeId, attribute: bool, offset: &mut usize) {
    let ty = &types.type_data(pod).ty;
    let slots = field_slots(ty, attribute);
    let int = attribute && is_int_format(ty) && slots > 1;
    if int && (*offset & 3) != 0 {
        *offset += 4 - (*offset & 3);
    }
    out.push(RecField { io: io_index, pod, slots, offset: *offset });
    *offset += slots;
    if int && (*offset & 3) != 0 {
        *offset += 4 - (*offset & 3);
    }
}

fn record_end(fields: &[RecField]) -> usize {
    match fields.last() {
        Some(f) => f.offset + f.slots,
        None => 0,
    }
}

/// The IR global an io entry reads as (created if no function used it).
fn io_global(types: &impl crate::shader_types::ShaderTypes, output: &ShaderOutput, ir: &mut IrModule, io: usize) -> Option<GlobalId> {
    let kind = output.io[io].kind.clone();
    let name = output.io[io].name;
    let pod = output.io[io].ty;
    let gk = crate::shader_output::global_kind_of(&kind)?;
    let ty = match gk {
        IrGlobalKind::Io(IrIo::Texture(t)) => ir.ty(IrTy::Texture(t)),
        _ => ir.pod_ty(types, pod),
    };
    Some(ir.global(gk, name, ty))
}

struct Bld<'a> {
    f: IrFunction,
    m: &'a mut IrModule,
}

impl<'a> Bld<'a> {
    fn e(&mut self, kind: ExprKind, ty: TyId) -> ExprId {
        self.f.expr(kind, ty)
    }
    fn u32(&mut self, v: u32) -> ExprId {
        self.e(ExprKind::Lit(IrLit::U32(v)), TY_U32)
    }
    fn i32(&mut self, v: i32) -> ExprId {
        self.e(ExprKind::Lit(IrLit::I32(v)), TY_I32)
    }
    fn f32(&mut self, v: f32) -> ExprId {
        self.e(ExprKind::Lit(IrLit::F32(v)), TY_F32)
    }
    fn f16(&mut self, v: f32) -> ExprId {
        self.e(ExprKind::Lit(IrLit::F16(v)), TY_F16)
    }
    fn glob(&mut self, g: GlobalId) -> ExprId {
        let ty = self.m.globals[g as usize].ty;
        self.e(ExprKind::Global(g), ty)
    }
    fn lane(&mut self, v: ExprId, lane: u8) -> ExprId {
        let ty = self.f.ty_of(v);
        let s = self.m.scalar_of(ty).unwrap_or(IrScalar::F32);
        let st = self.m.scalar_ty(s);
        self.e(ExprKind::Swizzle(v, [lane, 0, 0, 0], 1), st)
    }
    fn bitcast(&mut self, v: ExprId, ty: TyId) -> ExprId {
        if self.f.ty_of(v) == ty {
            return v;
        }
        self.e(ExprKind::Bitcast(v), ty)
    }
    fn convert(&mut self, v: ExprId, ty: TyId) -> ExprId {
        if self.f.ty_of(v) == ty {
            return v;
        }
        self.e(ExprKind::Convert(v), ty)
    }
    fn bin(&mut self, op: BinOp, a: ExprId, b: ExprId, ty: TyId) -> ExprId {
        self.e(ExprKind::Binary(op, a, b), ty)
    }
    fn assign(&mut self, place: ExprId, v: ExprId) {
        self.f.body.push(Stmt::Assign(place, v));
    }

    /// A record lane converted to `target` (the WGSL text emitter's
    /// `wgsl_convert_scalar_expr`).
    fn scalar(&mut self, src: Source, x: ExprId, target: &ShaderTypeKind) -> ExprId {
        match target {
            ShaderTypeKind::F32 => match src {
                Source::Word => self.bitcast(x, TY_F32),
                _ => x,
            },
            ShaderTypeKind::F16 => {
                let f = match src {
                    Source::Word => self.bitcast(x, TY_F32),
                    _ => x,
                };
                self.convert(f, TY_F16)
            }
            ShaderTypeKind::U32 | ShaderTypeKind::AtomicU32 => match src {
                Source::Attr => self.bitcast(x, TY_U32),
                Source::Word => x,
                Source::Numeric => self.convert(x, TY_U32),
            },
            ShaderTypeKind::I32 | ShaderTypeKind::AtomicI32 => match src {
                Source::Attr | Source::Word => self.bitcast(x, TY_I32),
                Source::Numeric => self.convert(x, TY_I32),
            },
            ShaderTypeKind::Bool => match src {
                Source::Attr => {
                    let u = self.bitcast(x, TY_U32);
                    let z = self.u32(0);
                    self.bin(BinOp::Ne, u, z, TY_BOOL)
                }
                Source::Word => {
                    let z = self.u32(0);
                    self.bin(BinOp::Ne, x, z, TY_BOOL)
                }
                Source::Numeric => {
                    let z = self.f32(0.0);
                    self.bin(BinOp::Ne, x, z, TY_BOOL)
                }
            },
            _ => x,
        }
    }

    /// A record word's bits as u32.
    fn bits(&mut self, src: Source, x: ExprId) -> ExprId {
        match src {
            Source::Word => x,
            _ => self.bitcast(x, TY_U32),
        }
    }

    fn builtin(&mut self, op: Builtin, args: Vec<ExprId>, ty: TyId) -> ExprId {
        self.e(ExprKind::Builtin(op, args), ty)
    }

    /// A compact leaf from its words (the WGSL text emitter's rule).
    fn packed(&mut self, p: ShaderPacked, src: Source, lanes: &[ExprId], at: &mut usize) -> ExprId {
        let v2 = self.m.vec_ty(2, IrScalar::F32);
        let v4 = self.m.vec_ty(4, IrScalar::F32);
        if src == Source::Numeric {
            let n = p.logical_slots();
            let mut parts = Vec::new();
            for _ in 0..n {
                parts.push(take(lanes, at, self));
            }
            let ty = if p.is_vec4() { v4 } else { v2 };
            return self.e(ExprKind::Construct(parts), ty);
        }
        let w0 = take(lanes, at, self);
        let b0 = self.bits(src, w0);
        match p {
            ShaderPacked::F16x4 => {
                let w1 = take(lanes, at, self);
                let b1 = self.bits(src, w1);
                let a = self.builtin(Builtin::Unpack2x16Float, vec![b0], v2);
                let b = self.builtin(Builtin::Unpack2x16Float, vec![b1], v2);
                self.e(ExprKind::Construct(vec![a, b]), v4)
            }
            ShaderPacked::F16x2 => self.builtin(Builtin::Unpack2x16Float, vec![b0], v2),
            ShaderPacked::U16x2 => {
                let mask = self.u32(0xffff);
                let lo = self.bin(BinOp::BitAnd, b0, mask, TY_U32);
                let sh = self.u32(16);
                let hi = self.bin(BinOp::Shr, b0, sh, TY_U32);
                let lo = self.convert(lo, TY_F32);
                let hi = self.convert(hi, TY_F32);
                self.e(ExprKind::Construct(vec![lo, hi]), v2)
            }
            ShaderPacked::I16x2 => {
                let sh = self.u32(16);
                let up = self.bin(BinOp::Shl, b0, sh, TY_U32);
                let up = self.bitcast(up, TY_I32);
                let sh2 = self.u32(16);
                let lo = self.bin(BinOp::Shr, up, sh2, TY_I32);
                let w = self.bitcast(b0, TY_I32);
                let sh3 = self.u32(16);
                let hi = self.bin(BinOp::Shr, w, sh3, TY_I32);
                let lo = self.convert(lo, TY_F32);
                let hi = self.convert(hi, TY_F32);
                self.e(ExprKind::Construct(vec![lo, hi]), v2)
            }
            ShaderPacked::U16x2Norm => self.builtin(Builtin::Unpack2x16Unorm, vec![b0], v2),
            ShaderPacked::I16x2Norm => self.builtin(Builtin::Unpack2x16Snorm, vec![b0], v2),
            ShaderPacked::U8x4Norm => self.builtin(Builtin::Unpack4x8Unorm, vec![b0], v4),
            ShaderPacked::I8x4Norm => self.builtin(Builtin::Unpack4x8Snorm, vec![b0], v4),
        }
    }

    /// A value of `ty` rebuilt from record lanes (the WGSL text emitter's
    /// `wgsl_reconstruct_inline`).
    fn reconstruct(&mut self, types: &impl crate::shader_types::ShaderTypes, ty: &ShaderTypeInline, src: Source, lanes: &[ExprId], at: &mut usize) -> ExprId {
        match &ty.data.ty {
            ShaderTypeKind::Struct { fields, .. } => {
                let mut parts = Vec::new();
                for f in fields {
                    parts.push(self.reconstruct(types, &f.ty, src, lanes, at));
                }
                let t = self.m.pod_inline_ty(types, ty);
                self.e(ExprKind::Construct(parts), t)
            }
            ShaderTypeKind::Vec(v) => {
                let elem = v.elem_ty();
                let mut parts = Vec::new();
                for _ in 0..v.dims() {
                    let x = take(lanes, at, self);
                    parts.push(self.scalar(src, x, &elem));
                }
                let t = self.m.pod_inline_ty(types, ty);
                self.e(ExprKind::Construct(parts), t)
            }
            ShaderTypeKind::Mat(m) => {
                let mut parts = Vec::new();
                for _ in 0..m.dim() {
                    let x = take(lanes, at, self);
                    parts.push(self.scalar(src, x, &ShaderTypeKind::F32));
                }
                let t = self.m.pod_inline_ty(types, ty);
                self.e(ExprKind::Construct(parts), t)
            }
            ShaderTypeKind::Packed(p) => self.packed(*p, src, lanes, at),
            other => {
                let x = take(lanes, at, self);
                self.scalar(src, x, other)
            }
        }
    }

    /// A value's f32 lanes for the varying stream (the WGSL text emitter's
    /// `wgsl_flatten_inline`).
    fn flatten(&mut self, types: &impl crate::shader_types::ShaderTypes, ty: &ShaderTypeInline, v: ExprId, out: &mut Vec<ExprId>) {
        match &ty.data.ty {
            ShaderTypeKind::Struct { fields, .. } => {
                for (i, f) in fields.iter().enumerate() {
                    let ft = self.m.pod_inline_ty(types, &f.ty);
                    let fe = self.e(ExprKind::Field(v, i as u32), ft);
                    self.flatten(types, &f.ty, fe, out);
                }
            }
            ShaderTypeKind::Vec(vt) => {
                for c in 0..vt.dims() {
                    let x = self.lane(v, c as u8);
                    out.push(self.to_f32(x));
                }
            }
            ShaderTypeKind::Mat(m) => {
                let (cols, rows) = m.dims();
                let col_ty = self.m.vec_ty(rows as u8, IrScalar::F32);
                for c in 0..cols {
                    let ci = self.i32(c as i32);
                    let col = self.e(ExprKind::Index(v, ci), col_ty);
                    for r in 0..rows {
                        out.push(self.lane(col, r as u8));
                    }
                }
            }
            ShaderTypeKind::Packed(p) => {
                for c in 0..p.logical_slots() {
                    out.push(self.lane(v, c as u8));
                }
            }
            _ => out.push(self.to_f32(v)),
        }
    }

    fn flatten_f16(&mut self, types: &impl crate::shader_types::ShaderTypes, ty: &ShaderTypeInline, v: ExprId, out: &mut Vec<ExprId>) {
        match &ty.data.ty {
            ShaderTypeKind::Struct { fields, .. } => {
                for (i, f) in fields.iter().enumerate() {
                    let ft = self.m.pod_inline_ty(types, &f.ty);
                    let fe = self.e(ExprKind::Field(v, i as u32), ft);
                    self.flatten_f16(types, &f.ty, fe, out);
                }
            }
            ShaderTypeKind::Vec(vt) => {
                for c in 0..vt.dims() {
                    out.push(self.lane(v, c as u8));
                }
            }
            _ => out.push(v),
        }
    }

    fn to_f32(&mut self, x: ExprId) -> ExprId {
        let ty = self.f.ty_of(x);
        if ty == TY_F32 {
            return x;
        }
        if ty == TY_BOOL {
            let one = self.f32(1.0);
            let zero = self.f32(0.0);
            return self.e(ExprKind::Select(x, one, zero), TY_F32);
        }
        self.convert(x, TY_F32)
    }
}

fn take(lanes: &[ExprId], at: &mut usize, b: &mut Bld) -> ExprId {
    let v = match lanes.get(*at) {
        Some(e) => *e,
        None => b.f32(0.0),
    };
    *at += 1;
    v
}

/// Appends the draw entry points (and the XR depth-clip helper) for one
/// variant and assigns the bindings `target` lays out. Returns what the platform binds by.
pub fn build_draw_entries(output: &ShaderOutput, ir: &mut IrModule, types: &impl crate::shader_types::ShaderTypes, xr: bool, target: DrawEntryTarget) -> IrDrawInfo {
    let webgpu = target == DrawEntryTarget::WebGpu;
    let mut info = IrDrawInfo::default();

    // Records.
    let mut geometry = Vec::new();
    let mut instance = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::VertexBuffer = io.kind {
            push_field(types, &mut geometry, i, io.ty, true, &mut offset);
        }
    }
    let mut offset = 0;
    for rust in [false, true] {
        for (i, io) in output.io.iter().enumerate() {
            let wanted = match io.kind {
                ShaderIoKind::DynInstance => !rust,
                ShaderIoKind::RustInstance => rust,
                _ => false,
            };
            if wanted {
                if let Some(lane) = io.instance_lane {
                    let slots = field_slots(&types.type_data(io.ty).ty, true);
                    instance.push(RecField { io: i, pod: io.ty, slots, offset: lane });
                    offset = offset.max(lane + slots);
                } else { push_field(types, &mut instance, i, io.ty, true, &mut offset); }
            }
        }
    }
    info.geometry_slots = record_end(&geometry);
    info.instance_slots = record_end(&instance);

    let (frag_instance, instance_words) = fragment_instance_fields(output, ir, &instance);
    // The shader's own varyings, interpolated.
    let mut varyings = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::Varying = io.kind {
            push_field(types, &mut varyings, i, io.ty, false, &mut offset);
        }
    }
    let varying_slots = record_end(&varyings);

    // Bindings.
    info.dyn_uniform_binding = if webgpu { WEBGPU_USER_UNIFORMS_BINDING } else { 2 };
    let ub = output.get_uniform_buffer_bindings(types);
    let scope_binding = ub.scope_uniform_buffer_index.map(|v| v as u32);
    let mut max_reserved = info.dyn_uniform_binding;
    for io in &output.io {
        if let (ShaderIoKind::UniformBuffer, Some(idx)) = (&io.kind, io.buffer_index) {
            max_reserved = max_reserved.max(idx as u32);
        }
    }
    if let Some(s) = scope_binding {
        max_reserved = max_reserved.max(s);
    }
    // WebGPU numbers the draw's own resources in a group of their own.
    let mut next = if webgpu { 0 } else { max_reserved + 1 };

    let mut dyn_fields = Vec::new();
    let mut scope_fields = Vec::new();
    let mut dyn_ios = Vec::new();
    let mut scope_ios = Vec::new();
    for (i, io) in output.io.iter().enumerate() {
        match io.kind {
            ShaderIoKind::Uniform => {
                let t = ir.pod_ty(types, io.ty);
                dyn_fields.push(IrField { name: io.name, ty: t });
                dyn_ios.push(i);
            }
            ShaderIoKind::ScopeUniform => {
                let t = ir.pod_ty(types, io.ty);
                scope_fields.push(IrField { name: io.name, ty: t });
                scope_ios.push(i);
            }
            _ => {}
        }
    }
    let dyn_block = if dyn_fields.is_empty() {
        None
    } else {
        let t = ir.synthetic_struct("MpDynUniforms", dyn_fields);
        let g = ir.global(IrGlobalKind::DynUniformBlock, id!(_mp_dyn_uniforms), t);
        ir.globals[g as usize].binding = Some(info.dyn_uniform_binding);
        Some(g)
    };
    let scope_block = if scope_fields.is_empty() {
        None
    } else {
        let t = ir.synthetic_struct("MpScopeUniforms", scope_fields);
        let g = ir.global(IrGlobalKind::ScopeUniformBlock, id!(_mp_scope_uniforms), t);
        let binding = if webgpu { WEBGPU_LIVE_UNIFORMS_BINDING } else { scope_binding.unwrap_or(max_reserved + 1) };
        ir.globals[g as usize].binding = Some(binding);
        Some(g)
    };

    let mut texture_base = None;
    let mut sampler_base = None;
    // WebGPU: the draw's own uniform buffers follow its textures and samplers.
    let mut own_uniform_buffers = Vec::new();
    for i in 0..output.io.len() {
        match output.io[i].kind.clone() {
            ShaderIoKind::UniformBuffer => {
                if let Some(g) = io_global(types, output, ir, i) {
                    let binding = match webgpu {
                        true => webgpu_standard_uniform_binding(output.io[i].name),
                        false => Some(output.io[i].buffer_index.unwrap_or(3) as u32),
                    };
                    match binding {
                        Some(b) => ir.globals[g as usize].binding = Some(b),
                        None => own_uniform_buffers.push(g),
                    }
                }
            }
            ShaderIoKind::Texture(_) => {
                if texture_base.is_none() {
                    texture_base = Some(next);
                }
                if let Some(g) = io_global(types, output, ir, i) {
                    ir.globals[g as usize].binding = Some(next);
                }
                next += 1;
            }
            // A sampler io holds no global; Vulkan's numbering keeps its slot.
            ShaderIoKind::Sampler(_) if !webgpu => {
                if sampler_base.is_none() {
                    sampler_base = Some(next);
                }
                next += 1;
            }
            _ => {}
        }
    }
    for s in 0..output.samplers.len() {
        if sampler_base.is_none() {
            sampler_base = Some(next);
        }
        let compare = output.samplers[s].compare;
        let t = ir.ty(IrTy::Sampler(compare));
        let g = ir.global(IrGlobalKind::Sampler(s as u32), LiveId(s as u64), t);
        ir.globals[g as usize].binding = Some(next);
        next += 1;
    }
    for g in own_uniform_buffers {
        ir.globals[g as usize].binding = Some(next);
        next += 1;
    }
    // WGSL binds read-only storage buffers by number (Vulkan reads them by device address):
    // WebGPU after the draw's uniform buffers, one group after the instance records.
    let storage: Vec<GlobalId> = match target.is_wgsl() {
        true => (0..ir.globals.len() as GlobalId).filter(|g| ir.globals[*g as usize].kind == IrGlobalKind::Io(IrIo::Storage(false))).collect(),
        false => Vec::new(),
    };
    if webgpu {
        for g in &storage {
            ir.globals[*g as usize].binding = Some(next);
            next += 1;
        }
    }
    info.texture_binding_base = texture_base.unwrap_or(0);
    info.sampler_binding_base = sampler_base.unwrap_or(0);
    info.xr_depth_binding = next;
    let depth_tex = if xr { TextureType::TextureDepthArray } else { TextureType::TextureDepth };
    let dt = ir.ty(IrTy::Texture(depth_tex));
    // Vulkan declares the XR depth texture on every draw; WGSL only where `depth_clip` reads it.
    let xr_depth = match target.is_wgsl() && !depth_clip_used(ir) {
        true => None,
        // Both variants keep one global (the type follows the variant).
        false => Some(match ir.find_global(IrGlobalKind::XrDepth, id!(tex_xr_depth)) {
            Some(g) => {
                ir.globals[g as usize].ty = dt;
                g
            }
            None => ir.global(IrGlobalKind::XrDepth, id!(tex_xr_depth), dt),
        }),
    };
    if let Some(g) = xr_depth {
        ir.globals[g as usize].binding = Some(next);
    }
    let instance_binding = match webgpu {
        true => WEBGPU_INSTANCE_BINDING,
        false => crate::shader_ir_wgsl::wgsl_instance_binding(next),
    };
    if !webgpu {
        for (k, g) in storage.iter().enumerate() {
            ir.globals[*g as usize].binding = Some(instance_binding + 1 + k as u32);
        }
    }
    let inst_buffer = if info.instance_slots > 0 {
        let arr = ir.ty(IrTy::Array(TY_U32, 0));
        let g = ir.global(IrGlobalKind::InstanceBuffer, id!(_mp_inst), arr);
        ir.globals[g as usize].binding = Some(instance_binding);
        info.instance_binding = Some(instance_binding);
        Some(g)
    } else {
        None
    };

    let view_id = ir.global(IrGlobalKind::ViewId, id!(VIEW_ID), TY_I32);
    let iid = ir.global(IrGlobalKind::InstanceIndex, id!(_mp_instance_index), TY_U32);
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let vtx_pos = ir.global(IrGlobalKind::VertexPosition, id!(vertex_pos), vec4);

    // The XR depth clip helper (as the WGSL text emitter wrote it).
    if let Some(xr_depth) = xr_depth {
        build_depth_clip(ir, xr, xr_depth, view_id);
    }

    // Vertex.
    let geometry_vec4s = (info.geometry_slots + 3) / 4;
    // Vulkan reads the record words as float attributes. WGSL reads them as u32 (WebGPU's
    // `uint32xN` formats), which keep every bit: a packed half pair or unorm8x4 word through a
    // float attribute can come back NaN-canonicalised or flushed. The last input is as wide as
    // the words left.
    let geometry_input_tys: Vec<TyId> = (0..geometry_vec4s)
        .map(|i| match (target.is_wgsl(), (info.geometry_slots - i * 4).min(4)) {
            (false, _) => vec4,
            (true, 1) => TY_U32,
            (true, n) => ir.vec_ty(n as u8, IrScalar::U32),
        })
        .collect();
    let varying_vec4s = (varying_slots + 3) / 4;
    let mut inputs = vec![IrEntryIo {
        name: "instance_index".to_string(),
        ty: TY_U32,
        binding: IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex),
    }];
    if xr {
        inputs.push(IrEntryIo { name: "view_index".to_string(), ty: TY_I32, binding: IrIoBinding::Builtin(IrBuiltinIo::ViewIndex) });
    }
    let geo_in_base = inputs.len() as u32;
    for (i, ty) in geometry_input_tys.iter().enumerate() {
        inputs.push(IrEntryIo { name: format!("packed_geometry_{}", i), ty: *ty, binding: IrIoBinding::Location(i as u32) });
    }
    let mut outputs = vec![IrEntryIo { name: "position".to_string(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) }];
    for i in 0..varying_vec4s {
        outputs.push(IrEntryIo { name: format!("packed_varying_{}", i), ty: vec4, binding: IrIoBinding::Location(i as u32) });
    }
    let uvec4 = ir.vec_ty(4, IrScalar::U32);
    let instance_vec4s = instance_words.div_ceil(4);
    for i in 0..instance_vec4s {
        outputs.push(IrEntryIo { name: format!("flat_instance_{}", i), ty: uvec4, binding: IrIoBinding::Location((varying_vec4s + i) as u32) });
    }
    let vertex_fn = ir.function_by_name("io_vertex");
    let vertex_ret_vec4 = vertex_fn.map(|f| ir.functions[f as usize].ret == vec4).unwrap_or(false);

    let mut io_globals = Vec::new();
    for i in 0..output.io.len() {
        io_globals.push(io_global(types, output, ir, i));
    }

    let mut b = Bld { f: IrFunction::new("vertex_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Vertex, inputs, outputs });
    let iid_in = b.e(ExprKind::EntryIn(0), TY_U32);
    let g = b.glob(iid);
    b.assign(g, iid_in);
    let view = if xr { b.e(ExprKind::EntryIn(1), TY_I32) } else { b.i32(0) };
    let g = b.glob(view_id);
    b.assign(g, view);
    // Geometry.
    let mut geo_lanes = Vec::new();
    for i in 0..geometry_vec4s * 4 {
        let ty = geometry_input_tys[i / 4];
        let lanes = b.m.lanes(ty).max(1) as usize;
        if i % 4 >= lanes {
            continue;
        }
        let v = b.e(ExprKind::EntryIn(geo_in_base + (i / 4) as u32), ty);
        geo_lanes.push(if lanes == 1 { v } else { b.lane(v, (i % 4) as u8) });
    }
    let geo_source = if target.is_wgsl() { Source::Word } else { Source::Attr };
    for f in &geometry {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        let v = b.reconstruct(types, &inline, geo_source, &geo_lanes, &mut at);
        let place = b.glob(g);
        b.assign(place, v);
    }
    // Instance record words.
    if let Some(buf) = inst_buffer {
        let iid_e = b.glob(iid);
        let stride = b.u32(info.instance_slots as u32);
        let ib_v = b.bin(BinOp::Mul, iid_e, stride, TY_U32);
        let ib = b.f.local(id!(_mp_ib), 0, TY_U32, false, LocalKind::Temp);
        b.f.body.push(Stmt::Local(ib, ib_v));
        let mut words = Vec::new();
        for k in 0..info.instance_slots {
            let base = b.e(ExprKind::Local(ib), TY_U32);
            let kk = b.u32(k as u32);
            let idx = b.bin(BinOp::Add, base, kk, TY_U32);
            let arr = b.glob(buf);
            words.push(b.e(ExprKind::Index(arr, idx), TY_U32));
        }
        for f in &instance {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Word, &words, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
        // the fragment stage's instance fields: their record words, as they are
        for (f, record_at) in &frag_instance {
            for s in 0..f.slots {
                let slot = f.offset + s;
                let o = b.e(ExprKind::EntryOut(1 + (varying_vec4s + slot / 4) as u32), uvec4);
                let dst = b.lane(o, (slot % 4) as u8);
                let base = b.e(ExprKind::Local(ib), TY_U32);
                let kk = b.u32((record_at + s) as u32);
                let idx = b.bin(BinOp::Add, base, kk, TY_U32);
                let arr = b.glob(buf);
                let word = b.e(ExprKind::Index(arr, idx), TY_U32);
                b.assign(dst, word);
            }
        }
    }
    copy_uniforms(&mut b, dyn_block, &dyn_ios, scope_block, &scope_ios, &io_globals);
    let zero = b.f32(0.0);
    let one = b.f32(1.0);
    let init = b.e(ExprKind::Construct(vec![zero, zero, zero, one]), vec4);
    let g = b.glob(vtx_pos);
    b.assign(g, init);
    if let Some(vf) = vertex_fn {
        if vertex_ret_vec4 {
            let call = b.e(ExprKind::Call(vf, Vec::new()), vec4);
            let g = b.glob(vtx_pos);
            b.assign(g, call);
        } else {
            let call = b.e(ExprKind::Call(vf, Vec::new()), TY_VOID);
            b.f.body.push(Stmt::Expr(call));
        }
    }
    let pos = b.glob(vtx_pos);
    let out0 = b.e(ExprKind::EntryOut(0), vec4);
    b.assign(out0, pos);
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let v = b.glob(g);
        let mut lanes = Vec::new();
        b.flatten(types, &inline, v, &mut lanes);
        for s in 0..f.slots {
            let slot = f.offset + s;
            let src = match lanes.get(s) {
                Some(e) => *e,
                None => b.f32(0.0),
            };
            let o = b.e(ExprKind::EntryOut(1 + (slot / 4) as u32), vec4);
            let dst = b.lane(o, (slot % 4) as u8);
            b.assign(dst, src);
        }
    }
    b.f.body.push(Stmt::Return(NO_EXPR));
    let vertex_main = b.f;
    ir.functions.push(vertex_main);

    // Fragment.
    let mut inputs = Vec::new();
    if xr {
        inputs.push(IrEntryIo { name: "view_index".to_string(), ty: TY_I32, binding: IrIoBinding::Builtin(IrBuiltinIo::ViewIndex) });
    }
    inputs.push(IrEntryIo { name: "position".to_string(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) });
    let var_in_base = inputs.len() as u32;
    for i in 0..varying_vec4s {
        inputs.push(IrEntryIo { name: format!("packed_varying_{}", i), ty: vec4, binding: IrIoBinding::Location(i as u32) });
    }
    let inst_in_base = inputs.len() as u32;
    for i in 0..instance_vec4s {
        inputs.push(IrEntryIo { name: format!("flat_instance_{}", i), ty: uvec4, binding: IrIoBinding::Location((varying_vec4s + i) as u32) });
    }
    let mut frag_outputs = Vec::new();
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::FragmentOutput(index) = io.kind {
            frag_outputs.push((index, i));
        }
    }
    frag_outputs.sort_by_key(|(index, _)| *index);
    let mut outputs = Vec::new();
    for (index, i) in &frag_outputs {
        let t = ir.pod_ty(types, output.io[*i].ty);
        outputs.push(IrEntryIo { name: format!("fb{}", index), ty: t, binding: IrIoBinding::Location(*index as u32) });
    }
    let depth_out = push_frag_depth(output, &mut outputs, "frag_depth");
    let fragment_fn = ir.function_by_name("io_fragment");
    let mut b = Bld { f: IrFunction::new("fragment_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs, outputs });
    let view = if xr { b.e(ExprKind::EntryIn(0), TY_I32) } else { b.i32(0) };
    let g = b.glob(view_id);
    b.assign(g, view);
    let mut var_lanes = Vec::new();
    for i in 0..varying_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn(var_in_base + (i / 4) as u32), vec4);
        var_lanes.push(b.lane(v, (i % 4) as u8));
    }
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        let v = b.reconstruct(types, &inline, Source::Numeric, &var_lanes, &mut at);
        let place = b.glob(g);
        b.assign(place, v);
    }
    let mut inst_lanes = Vec::new();
    for i in 0..instance_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn(inst_in_base + (i / 4) as u32), uvec4);
        inst_lanes.push(b.lane(v, (i % 4) as u8));
    }
    for (f, _) in &frag_instance {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        let v = b.reconstruct(types, &inline, Source::Word, &inst_lanes, &mut at);
        let place = b.glob(g);
        b.assign(place, v);
    }
    copy_uniforms(&mut b, dyn_block, &dyn_ios, scope_block, &scope_ios, &io_globals);
    init_frag_depth(&mut b, depth_out, &io_globals);
    init_frag_position(&mut b, output, &io_globals, FragPositionFix::AsIs);
    if let Some(ff) = fragment_fn {
        let call = b.e(ExprKind::Call(ff, Vec::new()), TY_VOID);
        b.f.body.push(Stmt::Expr(call));
    }
    linear_light_output(&mut b, types, output, &io_globals);
    for (k, (_, i)) in frag_outputs.iter().enumerate() {
        let Some(g) = io_globals[*i] else { continue };
        let ty = b.m.globals[g as usize].ty;
        let v = b.glob(g);
        let o = b.e(ExprKind::EntryOut(k as u32), ty);
        b.assign(o, v);
    }
    write_frag_depth(&mut b, depth_out, &io_globals);
    b.f.body.push(Stmt::Return(NO_EXPR));
    let fragment_main = b.f;
    ir.functions.push(fragment_main);
    info
}

/// A shader that declares `fragment_depth(..)` gets one more fragment entry
/// output: the FragDepth builtin (conservative where the declaration
/// promises a direction). Returns (output index, io index).
fn push_frag_depth(output: &ShaderOutput, outputs: &mut Vec<IrEntryIo>, name: &str) -> Option<(u32, usize)> {
    let (io, mode) = output.io.iter().enumerate().find_map(|(i, io)| io.kind.fragment_depth().map(|m| (i, m)))?;
    let bi = match mode {
        FRAG_DEPTH_GREATER => IrBuiltinIo::FragDepthGreater,
        FRAG_DEPTH_LESS => IrBuiltinIo::FragDepthLess,
        _ => IrBuiltinIo::FragDepth,
    };
    let k = outputs.len() as u32;
    outputs.push(IrEntryIo { name: name.to_string(), ty: TY_F32, binding: IrIoBinding::Builtin(bi) });
    Some((k, io))
}

/// Before the fragment function: the depth output starts as the rasterised
/// depth (the fragment position's z), so a path that does not write it
/// behaves like an ordinary draw instead of writing 0.
fn init_frag_depth(b: &mut Bld, depth_out: Option<(u32, usize)>, io_globals: &[Option<GlobalId>]) {
    let Some((_, io)) = depth_out else { return };
    let Some(g) = io_globals[io] else { return };
    let entry = b.f.entry.as_ref().unwrap();
    let Some(k) = entry.inputs.iter().position(|i| i.binding == IrIoBinding::Builtin(IrBuiltinIo::Position)) else { return };
    let vec4 = entry.inputs[k].ty;
    let pos = b.e(ExprKind::EntryIn(k as u32), vec4);
    let z = b.lane(pos, 2);
    let place = b.glob(g);
    b.assign(place, z);
}

/// How a backend's position builtin differs from `fragment_position()`'s convention (pixels
/// from the target's top-left, window depth, 1 / clip w).
#[derive(Clone, Copy)]
enum FragPositionFix {
    /// Metal's `[[position]]`, Vulkan's FragCoord and WebGPU's `position` are it.
    AsIs,
    /// D3D's `SV_Position.w` is the clip w itself.
    ReciprocalW,
    /// GL counts rows from the bottom of the framebuffer: y becomes o.x + o.y * y with the
    /// host's `mp_frag_y` = o, (0, 1) where the clip Y flip stores rows top-down (texture
    /// passes, every HAL pass) and (height, -1) for a canvas drawn bottom-up.
    GlYOrigin(GlobalId),
}

/// Before the fragment function: a shader that declares `fragment_position()` reads the
/// fragment's position builtin in its convention.
fn init_frag_position(b: &mut Bld, output: &ShaderOutput, io_globals: &[Option<GlobalId>], fix: FragPositionFix) {
    let Some(io) = output.io.iter().position(|io| matches!(io.kind, ShaderIoKind::FragmentPosition)) else { return };
    let Some(g) = io_globals[io] else { return };
    let entry = b.f.entry.as_ref().unwrap();
    let Some(k) = entry.inputs.iter().position(|i| i.binding == IrIoBinding::Builtin(IrBuiltinIo::Position)) else { return };
    let vec4 = entry.inputs[k].ty;
    let pos = b.e(ExprKind::EntryIn(k as u32), vec4);
    let place = b.glob(g);
    b.assign(place, pos);
    match fix {
        FragPositionFix::AsIs => {}
        FragPositionFix::ReciprocalW => {
            let one = b.f32(1.0);
            let v = b.glob(g);
            let w = b.lane(v, 3);
            let inv = b.bin(BinOp::Div, one, w, TY_F32);
            let v = b.glob(g);
            let dst = b.lane(v, 3);
            b.assign(dst, inv);
        }
        FragPositionFix::GlYOrigin(origin) => {
            let o = b.glob(origin);
            let ox = b.lane(o, 0);
            let o = b.glob(origin);
            let oy = b.lane(o, 1);
            let v = b.glob(g);
            let y = b.lane(v, 1);
            let scaled = b.bin(BinOp::Mul, oy, y, TY_F32);
            let flipped = b.bin(BinOp::Add, ox, scaled, TY_F32);
            let v = b.glob(g);
            let dst = b.lane(v, 1);
            b.assign(dst, flipped);
        }
    }
}

/// The entry's last act: the depth the fragment function wrote goes out.
fn write_frag_depth(b: &mut Bld, depth_out: Option<(u32, usize)>, io_globals: &[Option<GlobalId>]) {
    let Some((k, io)) = depth_out else { return };
    let Some(g) = io_globals[io] else { return };
    let v = b.glob(g);
    let o = b.e(ExprKind::EntryOut(k), TY_F32);
    b.assign(o, v);
}

fn copy_uniforms(b: &mut Bld, dyn_block: Option<GlobalId>, dyn_ios: &[usize], scope_block: Option<GlobalId>, scope_ios: &[usize], io_globals: &[Option<GlobalId>]) {
    for (block, ios) in [(dyn_block, dyn_ios), (scope_block, scope_ios)] {
        let Some(block) = block else { continue };
        for (k, io) in ios.iter().enumerate() {
            let Some(g) = io_globals[*io] else { continue };
            let ty = b.m.globals[g as usize].ty;
            let blk = b.glob(block);
            let field = b.e(ExprKind::Field(blk, k as u32), ty);
            let place = b.glob(g);
            b.assign(place, field);
        }
    }
}

/// The uniform buffer `block`'s global (made here when the shader's own code never reads it)
/// and the index of its `field`; None for a shader without that buffer or field.
fn uniform_field(ir: &mut IrModule, types: &impl crate::shader_types::ShaderTypes, output: &ShaderOutput, block: LiveId, field: LiveId) -> Option<(GlobalId, u32, TyId)> {
    let io = output.io.iter().position(|io| matches!(io.kind, ShaderIoKind::UniformBuffer) && io.name == block)?;
    let g = io_global(types, output, ir, io)?;
    let IrTy::Struct(si) = ir.get(ir.globals[g as usize].ty).clone() else { return None };
    let (k, f) = ir.structs[si as usize].fields.iter().enumerate().find(|(_, f)| f.name == field)?;
    Some((g, k as u32, f.ty))
}

/// The output epilogue of a pass that holds linear light (`DrawPassUniforms::linear_light`,
/// `DrawPass::set_linear_light`): the shaders write display colour (gamma 2.2), and the first
/// colour output is decoded to linear light as it is written, so the target blends, and an
/// MSAA target resolves, in linear light. A call that blends over writes premultiplied colour
/// (`DrawCallUniforms::premultiplied`): it is unpremultiplied, decoded and premultiplied again
/// (alpha 0: nothing to decode, kept as it is). Any other call (no blending: in an MSAA pass its
/// alpha is coverage; a max blend) has its colour decoded as it is. In every other pass this is
/// one uniform compare per fragment; a shader without the pass or call uniforms is untouched.
fn linear_light_output(b: &mut Bld, types: &impl crate::shader_types::ShaderTypes, output: &ShaderOutput, io_globals: &[Option<GlobalId>]) {
    let Some(io) = output.io.iter().position(|io| matches!(io.kind, ShaderIoKind::FragmentOutput(0))) else { return };
    let Some(color) = io_globals[io] else { return };
    if *b.m.get(b.m.globals[color as usize].ty) != IrTy::Vec(4, IrScalar::F32) {
        return;
    }
    let (Some((pass, on_k, on_ty)), Some((call, pm_k, pm_ty))) = (
        uniform_field(b.m, types, output, id!(draw_pass), id!(linear_light)),
        uniform_field(b.m, types, output, id!(draw_call), id!(premultiplied)),
    ) else {
        return;
    };
    let vec4 = b.m.vec_ty(4, IrScalar::F32);
    // the colour decoded: per channel max(c (/ a), 0) ^ 2.2 (* a), alpha as it is
    fn decoded(b: &mut Bld, color: GlobalId, vec4: TyId, premultiplied: bool) -> Stmt {
        let mut lanes = Vec::with_capacity(4);
        for k in 0..3 {
            let c = b.glob(color);
            let mut x = b.lane(c, k);
            if premultiplied {
                let c = b.glob(color);
                let a = b.lane(c, 3);
                x = b.bin(BinOp::Div, x, a, TY_F32);
            }
            let zero = b.f32(0.0);
            let x = b.builtin(Builtin::Max, vec![x, zero], TY_F32);
            let gamma = b.f32(2.2);
            let mut x = b.builtin(Builtin::Pow, vec![x, gamma], TY_F32);
            if premultiplied {
                let c = b.glob(color);
                let a = b.lane(c, 3);
                x = b.bin(BinOp::Mul, x, a, TY_F32);
            }
            lanes.push(x);
        }
        let c = b.glob(color);
        lanes.push(b.lane(c, 3));
        let v = b.e(ExprKind::Construct(lanes), vec4);
        let place = b.glob(color);
        Stmt::Assign(place, v)
    }
    let over = decoded(b, color, vec4, true);
    let straight = decoded(b, color, vec4, false);
    let c = b.glob(color);
    let a = b.lane(c, 3);
    let zero = b.f32(0.0);
    let covered = b.bin(BinOp::Gt, a, zero, TY_BOOL);
    let blk = b.glob(call);
    let pm = b.e(ExprKind::Field(blk, pm_k), pm_ty);
    let half = b.f32(0.5);
    let premultiplied = b.bin(BinOp::Gt, pm, half, TY_BOOL);
    let blk = b.glob(pass);
    let on = b.e(ExprKind::Field(blk, on_k), on_ty);
    let half = b.f32(0.5);
    let linear = b.bin(BinOp::Gt, on, half, TY_BOOL);
    let body = vec![Stmt::If(premultiplied, vec![Stmt::If(covered, vec![over], Vec::new())], vec![straight])];
    b.f.body.push(Stmt::If(linear, body, Vec::new()));
}

/// The clip volume test at the top of `depth_clip`: discard the fragment when its world
/// position lies outside the draw list's `xr_clip` box while `xr_clip_on` is set. A shader
/// without the draw list uniforms (or a list struct without the fields) gets no test.
fn xr_clip_volume(b: &mut Bld, world: u32, vec4: TyId, vec3: TyId, mat4: TyId) {
    let mut list = None;
    for (i, g) in b.m.globals.iter().enumerate() {
        if g.kind == IrGlobalKind::Io(IrIo::UniformBuffer) && g.name == id!(draw_list) {
            list = Some(i as GlobalId);
        }
    }
    let Some(list) = list else { return };
    let IrTy::Struct(si) = b.m.get(b.m.globals[list as usize].ty).clone() else { return };
    let field = |name: LiveId| b.m.structs[si as usize].fields.iter().position(|f| f.name == name);
    let (Some(on_k), Some(box_k)) = (field(id!(xr_clip_on)), field(id!(xr_clip))) else { return };
    let blk = b.glob(list);
    let on = b.e(ExprKind::Field(blk, on_k as u32), TY_F32);
    let half = b.f32(0.5);
    let enabled = b.bin(BinOp::Gt, on, half, TY_BOOL);
    let blk = b.glob(list);
    let m = b.e(ExprKind::Field(blk, box_k as u32), mat4);
    let wv = b.e(ExprKind::Param(world), vec4);
    let q = b.bin(BinOp::Mul, m, wv, vec4);
    let xyz = b.e(ExprKind::Swizzle(q, [0, 1, 2, 0], 3), vec3);
    let a = b.builtin(Builtin::Abs, vec![xyz], vec3);
    let ax = b.lane(a, 0);
    let ay = b.lane(a, 1);
    let az = b.lane(a, 2);
    let mxy = b.builtin(Builtin::Max, vec![ax, ay], TY_F32);
    let mx = b.builtin(Builtin::Max, vec![mxy, az], TY_F32);
    let one = b.f32(1.0);
    let outside = b.bin(BinOp::Gt, mx, one, TY_BOOL);
    let c = b.bin(BinOp::LogicAnd, enabled, outside, TY_BOOL);
    b.f.body.push(Stmt::If(c, vec![Stmt::Discard], Vec::new()));
}

/// `depth_clip(world, color, clip)` as an IR function (the XR depth clip:
/// fragments behind the XR depth texture are discarded).
fn build_depth_clip(ir: &mut IrModule, xr: bool, xr_depth: GlobalId, view_id: GlobalId) {
    if !depth_clip_used(ir) {
        return;
    }
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let vec3 = ir.vec_ty(3, IrScalar::F32);
    let vec2u = ir.vec_ty(2, IrScalar::U32);
    let vec2i = ir.vec_ty(2, IrScalar::I32);
    let mat4 = ir.ty(IrTy::Mat(4, 4));
    let mut b = Bld { f: IrFunction::new("depth_clip".to_string(), vec4), m: ir };
    b.f.params.push(IrParam { name: id!(world), shadow: 0, ty: vec4, inout: false });
    b.f.params.push(IrParam { name: id!(color), shadow: 0, ty: vec4, inout: false });
    b.f.params.push(IrParam { name: id!(clip), shadow: 0, ty: TY_F32, inout: false });
    let world = 0u32;
    let color = 1u32;
    let clip = 2u32;
    let ret_color = |b: &mut Bld| -> Vec<Stmt> {
        let c = b.e(ExprKind::Param(color), vec4);
        vec![Stmt::Return(c)]
    };
    // The draw list's XR clip volume (`DrawListUniforms::xr_clip`) first, for every draw of the
    // list whatever its `clip`: if (xr_clip_on > 0.5 && any(abs((xr_clip * world).xyz) > 1))
    // discard. Both variants: an XR picture drawn side by side is two passes of the window
    // variant. Off (every list but an XR box stage's) it is one uniform compare.
    xr_clip_volume(&mut b, world, vec4, vec3, mat4);
    // if (clip < 0.5) return color
    let p = b.e(ExprKind::Param(clip), TY_F32);
    let half = b.f32(0.5);
    let c = b.bin(BinOp::Lt, p, half, TY_BOOL);
    let r = ret_color(&mut b);
    b.f.body.push(Stmt::If(c, r, Vec::new()));
    let dp = b.e(ExprKind::PassMatrix(PassMatrix::DepthProjection), mat4);
    let dv = b.e(ExprKind::PassMatrix(PassMatrix::DepthView), mat4);
    let dp_l = b.f.local(id!(depth_projection), 0, mat4, false, LocalKind::Temp);
    b.f.body.push(Stmt::Local(dp_l, dp));
    let dv_l = b.f.local(id!(depth_view), 0, mat4, false, LocalKind::Temp);
    b.f.body.push(Stmt::Local(dv_l, dv));
    // if (abs(depth_view[3].w - 1.0) > 0.5) return color
    let dvr = b.e(ExprKind::Local(dv_l), mat4);
    let three = b.i32(3);
    let col = b.e(ExprKind::Index(dvr, three), vec4);
    let w = b.lane(col, 3);
    let one = b.f32(1.0);
    let d = b.bin(BinOp::Sub, w, one, TY_F32);
    let a = b.builtin(Builtin::Abs, vec![d], TY_F32);
    let half = b.f32(0.5);
    let c = b.bin(BinOp::Gt, a, half, TY_BOOL);
    let r = ret_color(&mut b);
    b.f.body.push(Stmt::If(c, r, Vec::new()));
    // depth_pos = depth_projection * depth_view * world
    let dpr = b.e(ExprKind::Local(dp_l), mat4);
    let dvr = b.e(ExprKind::Local(dv_l), mat4);
    let m = b.bin(BinOp::Mul, dpr, dvr, mat4);
    let wv = b.e(ExprKind::Param(world), vec4);
    let pos = b.bin(BinOp::Mul, m, wv, vec4);
    let pos_l = b.f.local(id!(depth_pos), 0, vec4, false, LocalKind::Temp);
    b.f.body.push(Stmt::Local(pos_l, pos));
    // if (abs(depth_pos.w) < 0.000001) return color
    let pr = b.e(ExprKind::Local(pos_l), vec4);
    let pw = b.lane(pr, 3);
    let a = b.builtin(Builtin::Abs, vec![pw], TY_F32);
    let eps = b.f32(0.000001);
    let c = b.bin(BinOp::Lt, a, eps, TY_BOOL);
    let r = ret_color(&mut b);
    b.f.body.push(Stmt::If(c, r, Vec::new()));
    // depth_hc = (depth_pos.xyz / vec3(depth_pos.w)) * 0.5 + 0.5
    let pr = b.e(ExprKind::Local(pos_l), vec4);
    let xyz = b.e(ExprKind::Swizzle(pr, [0, 1, 2, 0], 3), vec3);
    let pr2 = b.e(ExprKind::Local(pos_l), vec4);
    let pw = b.lane(pr2, 3);
    let pw3 = b.e(ExprKind::Construct(vec![pw]), vec3);
    let div = b.bin(BinOp::Div, xyz, pw3, vec3);
    let h = b.f32(0.5);
    let h3 = b.e(ExprKind::Construct(vec![h]), vec3);
    let mul = b.bin(BinOp::Mul, div, h3, vec3);
    let h = b.f32(0.5);
    let h3 = b.e(ExprKind::Construct(vec![h]), vec3);
    let hc = b.bin(BinOp::Add, mul, h3, vec3);
    let hc_l = b.f.local(id!(depth_hc), 0, vec3, false, LocalKind::Temp);
    b.f.body.push(Stmt::Local(hc_l, hc));
    // dims
    let tex = b.glob(xr_depth);
    let dims = b.e(ExprKind::TexSize(tex), vec2u);
    let dims_l = b.f.local(id!(dims), 0, vec2u, false, LocalKind::Temp);
    b.f.body.push(Stmt::Local(dims_l, dims));
    let dx = {
        let d = b.e(ExprKind::Local(dims_l), vec2u);
        b.lane(d, 0)
    };
    let dy = {
        let d = b.e(ExprKind::Local(dims_l), vec2u);
        b.lane(d, 1)
    };
    let z0 = b.u32(0);
    let c1 = b.bin(BinOp::Eq, dx, z0, TY_BOOL);
    let z0 = b.u32(0);
    let c2 = b.bin(BinOp::Eq, dy, z0, TY_BOOL);
    let c = b.bin(BinOp::LogicOr, c1, c2, TY_BOOL);
    let r = ret_color(&mut b);
    b.f.body.push(Stmt::If(c, r, Vec::new()));
    let mut coords = Vec::new();
    for lane in 0..2u8 {
        let hcr = b.e(ExprKind::Local(hc_l), vec3);
        let h = b.lane(hcr, lane);
        let d = b.e(ExprKind::Local(dims_l), vec2u);
        let dl = b.lane(d, lane);
        let dlf = b.convert(dl, TY_F32);
        let prod = b.bin(BinOp::Mul, h, dlf, TY_F32);
        let pi = b.convert(prod, TY_I32);
        let d = b.e(ExprKind::Local(dims_l), vec2u);
        let dl = b.lane(d, lane);
        let dli = b.convert(dl, TY_I32);
        let one = b.i32(1);
        let m1 = b.bin(BinOp::Sub, dli, one, TY_I32);
        let zero = b.i32(0);
        let hi = b.builtin(Builtin::Max, vec![m1, zero], TY_I32);
        let zero = b.i32(0);
        coords.push(b.builtin(Builtin::Clamp, vec![pi, zero, hi], TY_I32));
    }
    let coord = b.e(ExprKind::Construct(coords), vec2i);
    let layer = if xr { b.glob(view_id) } else { NO_EXPR };
    let lod = b.i32(0);
    let tex = b.glob(xr_depth);
    let z = b.e(ExprKind::TexLoad(tex, coord, layer, lod), TY_F32);
    // if (z >= min(depth_hc.z, 1.0)) return color: the fragment is clipped only where the depth
    // picture holds something nearer. An empty texel (1.0, also the 1x1 stand-in bound when there
    // is no depth picture) never clips, so a draw whose `world` lies past the depth camera's far
    // plane while its own depth is pinned inside the range (a sky dome at depth 1) is kept.
    let hcr = b.e(ExprKind::Local(hc_l), vec3);
    let hz = b.lane(hcr, 2);
    let one = b.f32(1.0);
    let hz = b.builtin(Builtin::Min, vec![hz, one], TY_F32);
    let c = b.bin(BinOp::Ge, z, hz, TY_BOOL);
    let r = ret_color(&mut b);
    b.f.body.push(Stmt::If(c, r, Vec::new()));
    b.f.body.push(Stmt::Discard);
    let zero = b.f32(0.0);
    let z4 = b.e(ExprKind::Construct(vec![zero]), vec4);
    b.f.body.push(Stmt::Return(z4));
    let f = b.f;
    ir.functions.push(f);
}

/// A draw shader's SPIR-V: the window and the XR variant's vertex and
/// fragment binaries, from one IR compile.
#[derive(Default)]
pub struct IrDrawSpirv {
    pub info: IrDrawInfo,
    pub vertex: Vec<u32>,
    pub fragment: Vec<u32>,
}

/// Both variants' SPIR-V of a compiled draw shader.
pub fn draw_spirv(output: &ShaderOutput, types: &impl crate::shader_types::ShaderTypes) -> Result<[IrDrawSpirv; 2], String> {
    let window = draw_variant_spirv(output, types, false)?;
    let xr = draw_variant_spirv(output, types, true)?;
    Ok([window, xr])
}

pub fn draw_variant_spirv(output: &ShaderOutput, types: &impl crate::shader_types::ShaderTypes, xr: bool) -> Result<IrDrawSpirv, String> {
    draw_variant_spirv_with_pick(output, types, xr, false)
}

#[path = "shader_ir_pick.rs"]
mod spirv_pick;

fn draw_variant_spirv_with_pick(output: &ShaderOutput, types: &impl crate::shader_types::ShaderTypes, xr: bool, pick: bool) -> Result<IrDrawSpirv, String> {
    let mut ir = output.ir.clone();
    crate::shader_ir_precise::lower_precise(&mut ir, true);
    let mut info = build_draw_entries(output, &mut ir, types, xr, DrawEntryTarget::Vulkan);
    if pick { spirv_pick::apply(output, &mut ir, &mut info)?; }
    info.sampler_textures = sampler_textures(&ir, output, info.texture_binding_base);
    let (Some(v), Some(f)) = (ir.function_by_name("vertex_main"), ir.function_by_name("fragment_main")) else {
        return Err("draw shader has no entry points".to_string());
    };
    let vertex = crate::shader_ir_spirv::ir_to_spirv(&ir, v, xr).map_err(|e| format!("vertex: {}", e))?;
    let fragment = crate::shader_ir_spirv::ir_to_spirv(&ir, f, xr).map_err(|e| format!("fragment: {}", e))?;
    Ok(IrDrawSpirv { info, vertex, fragment })
}

/// GLSL ES 3.00's minimum MAX_VERTEX_ATTRIBS: the vertex inputs every GL ES
/// 3 and WebGL 2 device takes. Instance data past them are read from the
/// instance data texture (`mp_inst_data`).
pub const GLSL_MAX_VERTEX_ATTRIBS: usize = 16;
/// WebGL's largest vertex attribute stride, in bytes.
pub const WEBGL_MAX_ATTRIB_STRIDE: usize = 255;
/// GL ES 3.0's minimum MAX_VERTEX_ATTRIB_STRIDE, in bytes.
pub const GLES_MAX_ATTRIB_STRIDE: usize = 2048;
/// The instance data texture's row, as a shift: 2048 words, GL ES 3.0's minimum
/// MAX_TEXTURE_SIZE. A layer of the array texture is 2048 such rows, one window of 4M words.
/// The GL backend's `WORD_ROW` and the web page's `MAKEPAD_INSTANCE_WORD_ROW` are the same row.
pub const INSTANCE_WORD_ROW_SHIFT: u32 = 11;

/// What the GL printer needs beyond the IR.
#[relax_api(plain)]
#[derive(Clone, Debug, Default)]
pub struct GlDrawInfo {
    pub geometry_slots: usize,
    pub instance_slots: usize,
    pub varying_slots: usize,
    /// The first instance vec4 read from the instance data texture (None:
    /// every instance vec4 is an attribute).
    pub instance_fetch_from: Option<usize>,
    /// Compact geometry formats: typed attributes (`geom_*`) instead of
    /// packed vec4s.
    pub typed_geometry: bool,
}

fn has_compact(types: &impl crate::shader_types::ShaderTypes, output: &ShaderOutput) -> bool {
    for io in &output.io {
        if matches!(io.kind, ShaderIoKind::VertexBuffer | ShaderIoKind::DynInstance | ShaderIoKind::RustInstance)
            && types.type_data(io.ty).ty.has_compact_format()
        {
            return true;
        }
    }
    false
}

/// A record field by GL's rule: f32 lanes, an integer vector on a 4-lane
/// boundary in attribute records.
fn push_gl_field(types: &impl crate::shader_types::ShaderTypes, out: &mut Vec<RecField>, io_index: usize, pod: ShaderTypeId, attribute: bool, offset: &mut usize) {
    let ty = &types.type_data(pod).ty;
    let slots = if attribute { ty.slots() } else { field_slots(ty, false) };
    let int = attribute && is_int_format(ty) && slots > 1;
    if int && (*offset & 3) != 0 {
        *offset += 4 - (*offset & 3);
    }
    out.push(RecField { io: io_index, pod, slots, offset: *offset });
    *offset += slots;
    if int && (*offset & 3) != 0 {
        *offset += 4 - (*offset & 3);
    }
}

/// The logical type a typed (compact) attribute arrives as.
fn gl_attr_ty(ir: &mut IrModule, ty: &ShaderTypeKind) -> TyId {
    use crate::shader_schema::ShaderVec as V;
    match ty {
        ShaderTypeKind::Packed(p) => ir.vec_ty(if p.is_vec4() { 4 } else { 2 }, IrScalar::F32),
        ShaderTypeKind::F32 | ShaderTypeKind::F16 => TY_F32,
        ShaderTypeKind::U32 | ShaderTypeKind::AtomicU32 | ShaderTypeKind::Bool => TY_U32,
        ShaderTypeKind::I32 | ShaderTypeKind::AtomicI32 => TY_I32,
        ShaderTypeKind::Vec(v) => {
            let (n, s) = match v {
                V::Vec2f | V::Vec2h => (2, IrScalar::F32),
                V::Vec3f | V::Vec3h => (3, IrScalar::F32),
                V::Vec4f | V::Vec4h => (4, IrScalar::F32),
                V::Vec2u | V::Vec2b => (2, IrScalar::U32),
                V::Vec3u | V::Vec3b => (3, IrScalar::U32),
                V::Vec4u | V::Vec4b => (4, IrScalar::U32),
                V::Vec2i => (2, IrScalar::I32),
                V::Vec3i => (3, IrScalar::I32),
                V::Vec4i => (4, IrScalar::I32),
            };
            ir.vec_ty(n, s)
        }
        _ => TY_F32,
    }
}

/// Appends GL's `vertex_main` / `fragment_main` (the GLSL ES 3.00 entry
/// points the GL and WebGL 2 backends link): geometry and instance records
/// from packed vec4 attributes (instance vec4s past the attribute limit from
/// the instance data texture; compact geometry from typed attributes),
/// uniforms read in place from their blocks, varyings packed as on every
/// backend, and GL's clip space (Y flipped for bottom-up targets, z moved
/// to -w..w unless Vulkan renders).
pub fn build_gl_entries(output: &ShaderOutput, ir: &mut IrModule, types: &impl crate::shader_types::ShaderTypes) -> GlDrawInfo {
    let mut info = GlDrawInfo::default();
    let typed = has_compact(types, output);
    info.typed_geometry = typed;
    let mut geometry = Vec::new();
    let mut instance = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::VertexBuffer = io.kind {
            push_gl_field(types, &mut geometry, i, io.ty, true, &mut offset);
        }
    }
    let mut offset = 0;
    for rust in [false, true] {
        for (i, io) in output.io.iter().enumerate() {
            let wanted = match io.kind {
                ShaderIoKind::DynInstance => !rust,
                ShaderIoKind::RustInstance => rust,
                _ => false,
            };
            if wanted {
                push_gl_field(types, &mut instance, i, io.ty, true, &mut offset);
            }
        }
    }
    info.geometry_slots = record_end(&geometry);
    info.instance_slots = record_end(&instance);
    let geometry_vec4s = (info.geometry_slots + 3) / 4;
    let instance_vec4s = (info.instance_slots + 3) / 4;
    if !typed && geometry_vec4s + instance_vec4s > GLSL_MAX_VERTEX_ATTRIBS {
        let max_stride = if output.glsl_webgl2 { WEBGL_MAX_ATTRIB_STRIDE } else { GLES_MAX_ATTRIB_STRIDE };
        info.instance_fetch_from = if info.instance_slots * 4 > max_stride {
            Some(0)
        } else {
            Some(GLSL_MAX_VERTEX_ATTRIBS.saturating_sub(geometry_vec4s))
        };
    }

    // The instance fields the fragment stage reads: exact in flat integer
    // varyings, as on Vulkan (`fragment_instance_fields`). GL's record comes
    // in as typed or float attributes, so they carry the fields' value lanes'
    // bits rather than the record's words.
    let mut frag_instance = Vec::new();
    let mut offset = 0;
    for (f, _) in fragment_instance_fields(output, ir, &instance).0 {
        push_gl_field(types, &mut frag_instance, f.io, f.pod, false, &mut offset);
    }
    let flat_vec4s = record_end(&frag_instance).div_ceil(4);
    let mut varyings = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::Varying = io.kind {
            push_gl_field(types, &mut varyings, i, io.ty, false, &mut offset);
        }
    }
    info.varying_slots = record_end(&varyings);
    let varying_vec4s = (info.varying_slots + 3) / 4;

    let mut io_globals = Vec::new();
    for i in 0..output.io.len() {
        io_globals.push(io_global(types, output, ir, i));
    }
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let vtx_pos = ir.global(IrGlobalKind::VertexPosition, id!(vertex_pos), vec4);
    let flip = ir.global(IrGlobalKind::ClipYFlip, id!(mp_clip_y_flip), TY_F32);

    // Vertex.
    let mut inputs = Vec::new();
    let mut typed_inputs = Vec::new();
    if typed {
        for (i, io) in output.io.iter().enumerate() {
            let prefix = match io.kind {
                ShaderIoKind::VertexBuffer => "geom",
                ShaderIoKind::DynInstance | ShaderIoKind::RustInstance => "inst",
                _ => continue,
            };
            let pod = types.type_data(io.ty).ty.clone();
            match &pod {
                ShaderTypeKind::Struct { fields, .. } => {
                    for (k, f) in fields.iter().enumerate() {
                        let t = gl_attr_ty(ir, &f.ty.data.ty);
                        typed_inputs.push((i, Some(k), inputs.len() as u32));
                        inputs.push(IrEntryIo { name: format!("{}_{}", prefix, f.name), ty: t, binding: IrIoBinding::Location(0) });
                    }
                }
                other => {
                    let t = gl_attr_ty(ir, other);
                    typed_inputs.push((i, None, inputs.len() as u32));
                    inputs.push(IrEntryIo { name: format!("{}_{}", prefix, io.name), ty: t, binding: IrIoBinding::Location(0) });
                }
            }
        }
    }
    let geo_in_base = inputs.len() as u32;
    if !typed {
        for k in 0..geometry_vec4s {
            inputs.push(IrEntryIo { name: format!("packed_geometry_{}", k), ty: vec4, binding: IrIoBinding::Location(k as u32) });
        }
    }
    let inst_in_base = inputs.len() as u32;
    let attr_instance_vec4s = match info.instance_fetch_from {
        Some(from) => from.min(instance_vec4s),
        None => instance_vec4s,
    };
    if !typed {
        for k in 0..attr_instance_vec4s {
            inputs.push(IrEntryIo { name: format!("packed_instance_{}", k), ty: vec4, binding: IrIoBinding::Location(0) });
        }
    }
    let mut outputs = vec![IrEntryIo { name: "gl_Position".to_string(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) }];
    for k in 0..varying_vec4s {
        outputs.push(IrEntryIo { name: format!("packed_varying_{}", k), ty: vec4, binding: IrIoBinding::Location(k as u32) });
    }
    let uvec4 = ir.vec_ty(4, IrScalar::U32);
    for k in 0..flat_vec4s {
        outputs.push(IrEntryIo { name: format!("flat_instance_{}", k), ty: uvec4, binding: IrIoBinding::Location((varying_vec4s + k) as u32) });
    }
    let vertex_fn = ir.function_by_name("io_vertex");
    let vertex_ret_vec4 = vertex_fn.map(|f| ir.functions[f as usize].ret == vec4).unwrap_or(false);
    let mut b = Bld { f: IrFunction::new("vertex_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Vertex, inputs, outputs });
    if typed {
        for (io, field, input) in &typed_inputs {
            let Some(g) = io_globals[*io] else { continue };
            let gty = b.m.globals[g as usize].ty;
            let it = b.f.entry.as_ref().unwrap().inputs[*input as usize].ty;
            let v = b.e(ExprKind::EntryIn(*input), it);
            let base = b.glob(g);
            match field {
                Some(k) => {
                    let ft = match b.m.get(gty).clone() {
                        IrTy::Struct(s) => b.m.structs[s as usize].fields[*k].ty,
                        _ => it,
                    };
                    let place = b.e(ExprKind::Field(base, *k as u32), ft);
                    let v = b.convert(v, ft);
                    b.assign(place, v);
                }
                None => {
                    let v = b.convert(v, gty);
                    b.assign(base, v);
                }
            }
        }
    } else {
        let mut geo_lanes = Vec::new();
        for i in 0..geometry_vec4s * 4 {
            let v = b.e(ExprKind::EntryIn(geo_in_base + (i / 4) as u32), vec4);
            geo_lanes.push(b.lane(v, (i % 4) as u8));
        }
        let mut inst_lanes = Vec::new();
        for i in 0..instance_vec4s * 4 {
            let k = i / 4;
            if k < attr_instance_vec4s {
                let v = b.e(ExprKind::EntryIn(inst_in_base + k as u32), vec4);
                inst_lanes.push(b.lane(v, (i % 4) as u8));
            } else if i < info.instance_slots {
                inst_lanes.push(b.e(ExprKind::InstanceTexWord(i as u32), TY_F32));
            } else {
                inst_lanes.push(b.f32(0.0));
            }
        }
        for (fields, lanes) in [(&geometry, &geo_lanes), (&instance, &inst_lanes)] {
            for f in fields.iter() {
                let Some(g) = io_globals[f.io] else { continue };
                let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
                let mut at = f.offset;
                gl_assign_reconstructed(&mut b, types, g, &inline, Source::Attr, lanes, &mut at);
            }
        }
    }
    // the fragment stage's instance fields: the record's values, as they are
    for f in &frag_instance {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let v = b.glob(g);
        let mut lanes = Vec::new();
        b.flatten(types, &inline, v, &mut lanes);
        for s in 0..f.slots {
            let slot = f.offset + s;
            let src = match lanes.get(s) {
                Some(e) => b.bitcast(*e, TY_U32),
                None => b.u32(0),
            };
            let o = b.e(ExprKind::EntryOut(1 + (varying_vec4s + slot / 4) as u32), uvec4);
            let dst = b.lane(o, (slot % 4) as u8);
            b.assign(dst, src);
        }
    }
    let zero = b.f32(0.0);
    let one = b.f32(1.0);
    let init = b.e(ExprKind::Construct(vec![zero, zero, zero, one]), vec4);
    let g = b.glob(vtx_pos);
    b.assign(g, init);
    if let Some(vf) = vertex_fn {
        if vertex_ret_vec4 {
            let call = b.e(ExprKind::Call(vf, Vec::new()), vec4);
            let g = b.glob(vtx_pos);
            b.assign(g, call);
        } else {
            let call = b.e(ExprKind::Call(vf, Vec::new()), TY_VOID);
            b.f.body.push(Stmt::Expr(call));
        }
    }
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let v = b.glob(g);
        let mut lanes = Vec::new();
        b.flatten(types, &inline, v, &mut lanes);
        for s in 0..f.slots {
            let slot = f.offset + s;
            let src = match lanes.get(s) {
                Some(e) => *e,
                None => b.f32(0.0),
            };
            let o = b.e(ExprKind::EntryOut(1 + (slot / 4) as u32), vec4);
            let dst = b.lane(o, (slot % 4) as u8);
            b.assign(dst, src);
        }
    }
    // gl_Position: Y flipped for bottom-up targets; clip z from 0..w to
    // GL's -w..w (not when Vulkan renders this source).
    let p = b.glob(vtx_pos);
    let x = b.lane(p, 0);
    let p = b.glob(vtx_pos);
    let y = b.lane(p, 1);
    let fl = b.glob(flip);
    let half = b.f32(0.5);
    let flipped = b.bin(BinOp::Gt, fl, half, TY_BOOL);
    let ny = b.e(ExprKind::Unary(UnOp::Neg, y), TY_F32);
    let p = b.glob(vtx_pos);
    let y2 = b.lane(p, 1);
    let y = b.e(ExprKind::Select(flipped, ny, y2), TY_F32);
    let p = b.glob(vtx_pos);
    let z = b.lane(p, 2);
    let p = b.glob(vtx_pos);
    let w = b.lane(p, 3);
    let z = if output.use_vulkan {
        z
    } else {
        let two = b.f32(2.0);
        let z2 = b.bin(BinOp::Mul, two, z, TY_F32);
        let p = b.glob(vtx_pos);
        let w2 = b.lane(p, 3);
        b.bin(BinOp::Sub, z2, w2, TY_F32)
    };
    let pos = b.e(ExprKind::Construct(vec![x, y, z, w]), vec4);
    let out0 = b.e(ExprKind::EntryOut(0), vec4);
    b.assign(out0, pos);
    let vertex_main = b.f;
    ir.functions.push(vertex_main);

    // Fragment.
    let mut inputs = Vec::new();
    for k in 0..varying_vec4s {
        inputs.push(IrEntryIo { name: format!("packed_varying_{}", k), ty: vec4, binding: IrIoBinding::Location(k as u32) });
    }
    for k in 0..flat_vec4s {
        inputs.push(IrEntryIo { name: format!("flat_instance_{}", k), ty: uvec4, binding: IrIoBinding::Location((varying_vec4s + k) as u32) });
    }
    let mut outputs = Vec::new();
    let mut frag_outputs = Vec::new();
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::FragmentOutput(index) = io.kind {
            let t = ir.pod_ty(types, io.ty);
            frag_outputs.push(i);
            outputs.push(IrEntryIo { name: format!("_mp_frag_{}", index), ty: t, binding: IrIoBinding::Location(index as u32) });
        }
    }
    let depth_out = push_frag_depth(output, &mut outputs, "gl_FragDepth");
    let reads_position = output.io.iter().any(|io| matches!(io.kind, ShaderIoKind::FragmentPosition));
    if depth_out.is_some() || reads_position {
        inputs.push(IrEntryIo { name: "gl_FragCoord".to_string(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) });
    }
    let frag_y = reads_position.then(|| {
        let vec2 = ir.vec_ty(2, IrScalar::F32);
        ir.global(IrGlobalKind::FragYOrigin, id!(mp_frag_y), vec2)
    });
    let fragment_fn = ir.function_by_name("io_fragment");
    let mut b = Bld { f: IrFunction::new("fragment_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs, outputs });
    let mut var_lanes = Vec::new();
    for i in 0..varying_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn((i / 4) as u32), vec4);
        var_lanes.push(b.lane(v, (i % 4) as u8));
    }
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        gl_assign_reconstructed(&mut b, types, g, &inline, Source::Numeric, &var_lanes, &mut at);
    }
    let mut flat_lanes = Vec::new();
    for i in 0..flat_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn((varying_vec4s + i / 4) as u32), uvec4);
        let w = b.lane(v, (i % 4) as u8);
        flat_lanes.push(b.bitcast(w, TY_F32));
    }
    for f in &frag_instance {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        gl_assign_reconstructed(&mut b, types, g, &inline, Source::Numeric, &flat_lanes, &mut at);
    }
    init_frag_depth(&mut b, depth_out, &io_globals);
    if let Some(origin) = frag_y {
        init_frag_position(&mut b, output, &io_globals, FragPositionFix::GlYOrigin(origin));
    }
    if let Some(ff) = fragment_fn {
        let call = b.e(ExprKind::Call(ff, Vec::new()), TY_VOID);
        b.f.body.push(Stmt::Expr(call));
    }
    linear_light_output(&mut b, types, output, &io_globals);
    for (k, i) in frag_outputs.iter().enumerate() {
        let Some(g) = io_globals[*i] else { continue };
        let ty = b.m.globals[g as usize].ty;
        let v = b.glob(g);
        let o = b.e(ExprKind::EntryOut(k as u32), ty);
        b.assign(o, v);
    }
    write_frag_depth(&mut b, depth_out, &io_globals);
    let fragment_main = b.f;
    ir.functions.push(fragment_main);
    info
}

/// A record field into its global: a struct one field at a time (some GL ES
/// drivers, the Android emulator's ANGLE/SwiftShader among them, reject
/// struct constructors there).
fn gl_assign_reconstructed(b: &mut Bld, types: &impl crate::shader_types::ShaderTypes, g: GlobalId, ty: &ShaderTypeInline, src: Source, lanes: &[ExprId], at: &mut usize) {
    if let ShaderTypeKind::Struct { fields, .. } = &ty.data.ty {
        for (k, f) in fields.iter().enumerate() {
            let v = b.reconstruct(types, &f.ty, src, lanes, at);
            let ft = b.m.pod_inline_ty(types, &f.ty);
            let base = b.glob(g);
            let place = b.e(ExprKind::Field(base, k as u32), ft);
            b.assign(place, v);
        }
        return;
    }
    let v = b.reconstruct(types, ty, src, lanes, at);
    let place = b.glob(g);
    b.assign(place, v);
}

/// What the HLSL printer needs beyond the IR.
#[derive(Clone, Debug, Default)]
pub struct HlslDrawInfo {
    pub storage_buffers: Vec<crate::shader_ir_compute::ComputeBufferBinding>,
    pub instance_slots: usize,
    /// The semantic of each `vertex_main` input (D3D11's input layout names
    /// geometry `GEOM<letter><chunk>`, one letter per geometry input).
    pub vertex_semantics: Vec<String>,
}

/// D3D11's input chunks of a value of `slots` floats (matrices row by row).
pub fn hlsl_slot_chunks(slots: usize) -> Vec<usize> {
    match slots {
        0 => Vec::new(),
        9 => vec![3, 3, 3],
        16 => vec![4, 4, 4, 4],
        _ => {
            let mut rem = slots;
            let mut chunks = Vec::new();
            while rem > 0 {
                let c = rem.min(4);
                chunks.push(c);
                rem -= c;
            }
            chunks
        }
    }
}

/// The semantic letters of input `index` (A..Z, AA..AZ, BA..).
pub fn index_to_semantic(index: usize) -> String {
    const LETTERS: &[u8; 26] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut value = index;
    let mut out = Vec::new();
    loop {
        out.push(LETTERS[value % 26] as char);
        if value < 26 {
            break;
        }
        value = value / 26 - 1;
    }
    out.iter().rev().collect()
}

/// Appends D3D11's `vertex_main` / `fragment_main`: geometry from the input
/// elements D3D11's input layout declares (one semantic per geometry input,
/// a compact struct one per field, wider values in float chunks), instance
/// records read by instance id from the instance word buffer, uniforms read
/// in place from their constant buffers, varyings packed as on every
/// backend. No XR variant and no depth clip (`depth_clip` returns its
/// colour).
pub fn build_hlsl_entries(output: &ShaderOutput, ir: &mut IrModule, types: &impl crate::shader_types::ShaderTypes) -> HlslDrawInfo {
    let mut info = HlslDrawInfo::default();
    info.storage_buffers = output.storage_buffers.clone();
    let mut instance = Vec::new();
    let mut offset = 0;
    for rust in [false, true] {
        for (i, io) in output.io.iter().enumerate() {
            let wanted = match io.kind {
                ShaderIoKind::DynInstance => !rust,
                ShaderIoKind::RustInstance => rust,
                _ => false,
            };
            if wanted {
                if let Some(lane) = io.instance_lane {
                    let slots = field_slots(&types.type_data(io.ty).ty, true);
                    instance.push(RecField { io: i, pod: io.ty, slots, offset: lane });
                    offset = offset.max(lane + slots);
                } else { push_field(types, &mut instance, i, io.ty, true, &mut offset); }
            }
        }
    }
    info.instance_slots = record_end(&instance);

    // The instance fields the pixel stage reads: their record words in
    // nointerpolation integer varyings, as on Vulkan (`build_draw_entries`).
    let (frag_instance, instance_words) = fragment_instance_fields(output, ir, &instance);
    let mut varyings = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::Varying = io.kind {
            push_field(types, &mut varyings, i, io.ty, false, &mut offset);
        }
    }
    let varying_vec4s = (record_end(&varyings) + 3) / 4;
    let instance_vec4s = instance_words.div_ceil(4);

    let mut io_globals = Vec::new();
    for i in 0..output.io.len() {
        io_globals.push(io_global(types, output, ir, i));
    }
    let inst_buffer = if info.instance_slots > 0 {
        let arr = ir.ty(IrTy::Array(TY_U32, 0));
        Some(ir.global(IrGlobalKind::InstanceBuffer, id!(_mp_inst), arr))
    } else {
        None
    };
    let inst_base = inst_buffer.map(|_| ir.global(IrGlobalKind::InstanceBase, id!(_mp_inst_base), TY_U32));
    let iid = ir.global(IrGlobalKind::InstanceIndex, id!(_mp_instance_index), TY_U32);
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let vtx_pos = ir.global(IrGlobalKind::VertexPosition, id!(vertex_pos), vec4);

    // Vertex inputs: geometry as D3D11's input layout declares it.
    enum Geo {
        /// A value read whole from one typed input.
        Whole(usize, u32),
        /// One field of a compact struct from its typed input.
        Field(usize, usize, u32),
        /// A value rebuilt from float chunks (first input, chunk count).
        Chunks(usize, u32, usize),
    }
    let mut inputs = Vec::new();
    let mut geo = Vec::new();
    let mut sem = 0usize;
    for (i, io) in output.io.iter().enumerate() {
        if !matches!(io.kind, ShaderIoKind::VertexBuffer) {
            continue;
        }
        let pod = types.type_data(io.ty).ty.clone();
        match &pod {
            ShaderTypeKind::Struct { fields, .. } if pod.has_compact_format() => {
                for (k, f) in fields.iter().enumerate() {
                    let t = gl_attr_ty(ir, &f.ty.data.ty);
                    geo.push(Geo::Field(i, k, inputs.len() as u32));
                    info.vertex_semantics.push(format!("GEOM{}", index_to_semantic(sem)));
                    inputs.push(IrEntryIo { name: format!("geom_{}_{}", io.name, f.name), ty: t, binding: IrIoBinding::Location(0) });
                    sem += 1;
                }
            }
            other => {
                let slots = other.slots();
                if slots > 4 || matches!(other, ShaderTypeKind::Struct { .. }) {
                    let chunks = hlsl_slot_chunks(slots);
                    geo.push(Geo::Chunks(i, inputs.len() as u32, chunks.len()));
                    for (k, n) in chunks.iter().enumerate() {
                        let t = if *n == 1 { TY_F32 } else { ir.vec_ty(*n as u8, IrScalar::F32) };
                        info.vertex_semantics.push(format!("GEOM{}{}", index_to_semantic(sem), k));
                        inputs.push(IrEntryIo { name: format!("geom_{}_{}", io.name, k), ty: t, binding: IrIoBinding::Location(0) });
                    }
                } else {
                    let t = gl_attr_ty(ir, other);
                    geo.push(Geo::Whole(i, inputs.len() as u32));
                    info.vertex_semantics.push(format!("GEOM{}", index_to_semantic(sem)));
                    inputs.push(IrEntryIo { name: format!("geom_{}", io.name), ty: t, binding: IrIoBinding::Location(0) });
                }
                sem += 1;
            }
        }
    }
    let iid_in = inputs.len() as u32;
    info.vertex_semantics.push("SV_InstanceID".to_string());
    inputs.push(IrEntryIo { name: "instance_index".to_string(), ty: TY_U32, binding: IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) });

    let mut outputs = vec![IrEntryIo { name: "position".to_string(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) }];
    for k in 0..varying_vec4s {
        outputs.push(IrEntryIo { name: format!("packed_varying_{}", k), ty: vec4, binding: IrIoBinding::Location(k as u32) });
    }
    let uvec4 = ir.vec_ty(4, IrScalar::U32);
    for k in 0..instance_vec4s {
        outputs.push(IrEntryIo { name: format!("flat_instance_{}", k), ty: uvec4, binding: IrIoBinding::Location((varying_vec4s + k) as u32) });
    }
    let frag_inputs = outputs.clone();
    let vertex_fn = ir.function_by_name("io_vertex");
    let vertex_ret_vec4 = vertex_fn.map(|f| ir.functions[f as usize].ret == vec4).unwrap_or(false);

    let mut b = Bld { f: IrFunction::new("vertex_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Vertex, inputs, outputs });
    let v = b.e(ExprKind::EntryIn(iid_in), TY_U32);
    let g = b.glob(iid);
    b.assign(g, v);
    for item in &geo {
        match *item {
            Geo::Whole(io, input) => {
                let Some(g) = io_globals[io] else { continue };
                let gty = b.m.globals[g as usize].ty;
                let it = b.f.entry.as_ref().unwrap().inputs[input as usize].ty;
                let v = b.e(ExprKind::EntryIn(input), it);
                let v = b.convert(v, gty);
                let place = b.glob(g);
                b.assign(place, v);
            }
            Geo::Field(io, k, input) => {
                let Some(g) = io_globals[io] else { continue };
                let gty = b.m.globals[g as usize].ty;
                let it = b.f.entry.as_ref().unwrap().inputs[input as usize].ty;
                let ft = match b.m.get(gty).clone() {
                    IrTy::Struct(s) => b.m.structs[s as usize].fields[k].ty,
                    _ => it,
                };
                let v = b.e(ExprKind::EntryIn(input), it);
                let v = b.convert(v, ft);
                let base = b.glob(g);
                let place = b.e(ExprKind::Field(base, k as u32), ft);
                b.assign(place, v);
            }
            Geo::Chunks(io, first, count) => {
                let Some(g) = io_globals[io] else { continue };
                let mut lanes = Vec::new();
                for c in 0..count {
                    let it = b.f.entry.as_ref().unwrap().inputs[first as usize + c].ty;
                    let n = b.m.lanes(it);
                    let v = b.e(ExprKind::EntryIn(first + c as u32), it);
                    if n <= 1 {
                        lanes.push(v);
                    } else {
                        for l in 0..n {
                            let v = b.e(ExprKind::EntryIn(first + c as u32), it);
                            lanes.push(b.lane(v, l as u8));
                        }
                    }
                }
                let pod = output.io[io].ty;
                let inline = ShaderTypeInline { id: pod, data: types.type_data(pod).clone() };
                let mut at = 0;
                gl_assign_reconstructed(&mut b, types, g, &inline, Source::Attr, &lanes, &mut at);
            }
        }
    }
    if let Some(buf) = inst_buffer {
        let iid_e = b.glob(iid);
        let base_e = b.glob(inst_base.expect("instance base with the instance buffer"));
        let first = b.bin(BinOp::Add, iid_e, base_e, TY_U32);
        let stride = b.u32(info.instance_slots as u32);
        let ib_v = b.bin(BinOp::Mul, first, stride, TY_U32);
        let ib = b.f.local(id!(_mp_ib), 0, TY_U32, false, LocalKind::Temp);
        b.f.body.push(Stmt::Local(ib, ib_v));
        let mut words = Vec::new();
        for k in 0..info.instance_slots {
            let base = b.e(ExprKind::Local(ib), TY_U32);
            let kk = b.u32(k as u32);
            let idx = b.bin(BinOp::Add, base, kk, TY_U32);
            let arr = b.glob(buf);
            words.push(b.e(ExprKind::Index(arr, idx), TY_U32));
        }
        for f in &instance {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            gl_assign_reconstructed(&mut b, types, g, &inline, Source::Word, &words, &mut at);
        }
        // the pixel stage's instance fields: their record words, as they are
        for (f, record_at) in &frag_instance {
            for s in 0..f.slots {
                let slot = f.offset + s;
                let o = b.e(ExprKind::EntryOut(1 + (varying_vec4s + slot / 4) as u32), uvec4);
                let dst = b.lane(o, (slot % 4) as u8);
                let base = b.e(ExprKind::Local(ib), TY_U32);
                let kk = b.u32((record_at + s) as u32);
                let idx = b.bin(BinOp::Add, base, kk, TY_U32);
                let arr = b.glob(buf);
                let word = b.e(ExprKind::Index(arr, idx), TY_U32);
                b.assign(dst, word);
            }
        }
    }
    let zero = b.f32(0.0);
    let one = b.f32(1.0);
    let init = b.e(ExprKind::Construct(vec![zero, zero, zero, one]), vec4);
    let g = b.glob(vtx_pos);
    b.assign(g, init);
    if let Some(vf) = vertex_fn {
        if vertex_ret_vec4 {
            let call = b.e(ExprKind::Call(vf, Vec::new()), vec4);
            let g = b.glob(vtx_pos);
            b.assign(g, call);
        } else {
            let call = b.e(ExprKind::Call(vf, Vec::new()), TY_VOID);
            b.f.body.push(Stmt::Expr(call));
        }
    }
    let pos = b.glob(vtx_pos);
    let out0 = b.e(ExprKind::EntryOut(0), vec4);
    b.assign(out0, pos);
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let v = b.glob(g);
        let mut lanes = Vec::new();
        b.flatten(types, &inline, v, &mut lanes);
        for s in 0..f.slots {
            let slot = f.offset + s;
            let src = match lanes.get(s) {
                Some(e) => *e,
                None => b.f32(0.0),
            };
            let o = b.e(ExprKind::EntryOut(1 + (slot / 4) as u32), vec4);
            let dst = b.lane(o, (slot % 4) as u8);
            b.assign(dst, src);
        }
    }
    b.f.body.push(Stmt::Return(NO_EXPR));
    let vertex_main = b.f;
    ir.functions.push(vertex_main);

    // Fragment: its input is the vertex stage's output.
    let mut outputs = Vec::new();
    let mut frag_outputs = Vec::new();
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::FragmentOutput(index) = io.kind {
            frag_outputs.push((index, i));
        }
    }
    frag_outputs.sort_by_key(|(index, _)| *index);
    for (index, i) in &frag_outputs {
        let t = ir.pod_ty(types, output.io[*i].ty);
        outputs.push(IrEntryIo { name: format!("fb{}", index), ty: t, binding: IrIoBinding::Location(*index as u32) });
    }
    let depth_out = push_frag_depth(output, &mut outputs, "frag_depth");
    let fragment_fn = ir.function_by_name("io_fragment");
    let mut b = Bld { f: IrFunction::new("fragment_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs: frag_inputs, outputs });
    let mut var_lanes = Vec::new();
    for i in 0..varying_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn(1 + (i / 4) as u32), vec4);
        var_lanes.push(b.lane(v, (i % 4) as u8));
    }
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        gl_assign_reconstructed(&mut b, types, g, &inline, Source::Numeric, &var_lanes, &mut at);
    }
    let mut inst_lanes = Vec::new();
    for i in 0..instance_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn(1 + (varying_vec4s + i / 4) as u32), uvec4);
        inst_lanes.push(b.lane(v, (i % 4) as u8));
    }
    for (f, _) in &frag_instance {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        gl_assign_reconstructed(&mut b, types, g, &inline, Source::Word, &inst_lanes, &mut at);
    }
    init_frag_depth(&mut b, depth_out, &io_globals);
    init_frag_position(&mut b, output, &io_globals, FragPositionFix::ReciprocalW);
    if let Some(ff) = fragment_fn {
        let call = b.e(ExprKind::Call(ff, Vec::new()), TY_VOID);
        b.f.body.push(Stmt::Expr(call));
    }
    linear_light_output(&mut b, types, output, &io_globals);
    for (k, (_, i)) in frag_outputs.iter().enumerate() {
        let Some(g) = io_globals[*i] else { continue };
        let ty = b.m.globals[g as usize].ty;
        let v = b.glob(g);
        let o = b.e(ExprKind::EntryOut(k as u32), ty);
        b.assign(o, v);
    }
    write_frag_depth(&mut b, depth_out, &io_globals);
    b.f.body.push(Stmt::Return(NO_EXPR));
    let fragment_main = b.f;
    ir.functions.push(fragment_main);
    info
}

/// Native SPIR-V compilation result, inspected without exposing Result or Vec layout.
#[relax_api(handle)]
pub struct IrDrawSpirvResult {
    result: Result<[IrDrawSpirv; 2], String>,
}
#[relax_api]
impl IrDrawSpirvResult {
    pub fn source(&self, index: usize) -> Option<&IrDrawSpirv> {
        self.result.as_ref().ok().and_then(|sources| sources.get(index))
    }
    pub fn error(&self) -> Option<&str> { self.result.as_ref().err().map(String::as_str) }
    /// Both variants (window, XR) as plain data, or the error, in one call.
    #[relax_api]
    pub fn view(&self) -> DrawSpirvResultView<'_> {
        match &self.result {
            Ok([a, b]) => DrawSpirvResultView { error: None, stages: [a.view(), b.view()] },
            Err(e) => DrawSpirvResultView { error: Some(e), stages: Default::default() },
        }
    }
}

/// [`IrDrawSpirvResult::view`].
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Default)]
pub struct DrawSpirvResultView<'a> {
    pub error: Option<&'a str>,
    pub stages: [DrawSpirvView<'a>; 2],
}

/// One SPIR-V variant of a draw shader: both stages' words and their bindings.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Default)]
pub struct DrawSpirvView<'a> {
    pub info: IrDrawInfo,
    pub vertex: &'a [u32],
    pub fragment: &'a [u32],
}
/// Without `xr` the XR stages stay empty: only a headset's multiview passes draw with them.
pub fn draw_spirv_result(output: &ShaderOutput, types: &impl crate::shader_types::ShaderTypes, xr: bool) -> IrDrawSpirvResult {
    if xr { return IrDrawSpirvResult { result: draw_spirv(output, types) }; }
    IrDrawSpirvResult { result: draw_variant_spirv(output, types, false).map(|window| [window, IrDrawSpirv::default()]) }
}
/// Pick passes are never multiview, so the XR stages stay empty.
pub fn draw_pick_spirv_result(output: &ShaderOutput, types: &impl crate::shader_types::ShaderTypes) -> IrDrawSpirvResult {
    IrDrawSpirvResult { result: draw_variant_spirv_with_pick(output, types, false, true).map(|window| [window, IrDrawSpirv::default()]) }
}
impl IrDrawSpirv {
    fn view(&self) -> DrawSpirvView<'_> {
        DrawSpirvView { info: self.info.clone(), vertex: &self.vertex, fragment: &self.fragment }
    }
    pub fn vertex(&self) -> &[u32] { &self.vertex }
    pub fn fragment(&self) -> &[u32] { &self.fragment }
    pub fn info(&self) -> &IrDrawInfo { &self.info }
}
impl IrDrawInfo {
    pub fn dyn_uniform_binding(&self) -> u32 { self.dyn_uniform_binding }
    pub fn texture_binding_base(&self) -> u32 { self.texture_binding_base }
    pub fn sampler_binding_base(&self) -> u32 { self.sampler_binding_base }
    pub fn xr_depth_binding(&self) -> u32 { self.xr_depth_binding }
    pub fn instance_binding(&self) -> Option<u32> { self.instance_binding }
    pub fn geometry_slots(&self) -> usize { self.geometry_slots }
    pub fn instance_slots(&self) -> usize { self.instance_slots }
    pub fn pick_binding(&self) -> Option<u32> { self.pick_binding }
    pub fn pick_texture_base(&self) -> Option<u32> { self.pick_texture_base }
    pub fn sampler_textures(&self) -> &[u32; SAMPLER_TEXTURE_MASKS] { &self.sampler_textures }
}

/// What the Metal printer needs beyond the IR.
#[relax_api(plain)]
#[derive(Clone, Debug, Default)]
pub struct MetalDrawInfo {
    pub storage_buffers: Vec<crate::shader_ir_compute::ComputeBufferBinding>,
    /// Words of one instance record (`buffer(1)`).
    pub instance_words: usize,
    /// Words of one vertex (`buffer(0)`, the geometry's packed layout).
    pub geometry_words: usize,
}

/// Appends Metal's `vertex_main` / `fragment_main`: the vertex read from
/// the geometry buffer (`buffer(0)`) by vertex id as tight words (the
/// packed vertex layout), the instance record from the instance buffer
/// (`buffer(1)`) by instance id at the words of the record layout,
/// uniforms read in place through the context, varyings packed as on every
/// backend. No XR variant and no depth clip.
pub fn build_metal_entries(output: &ShaderOutput, ir: &mut IrModule, types: &impl crate::shader_types::ShaderTypes) -> MetalDrawInfo {
    let mut info = MetalDrawInfo::default();
    info.storage_buffers = output.storage_buffers.clone();
    let mut geometry = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::VertexBuffer = io.kind {
            let slots = field_slots(&types.type_data(io.ty).ty, true);
            geometry.push(RecField { io: i, pod: io.ty, slots, offset });
            offset += slots;
        }
    }
    info.geometry_words = record_end(&geometry);
    let mut instance = Vec::new();
    let mut offset = 0;
    for rust in [false, true] {
        for (i, io) in output.io.iter().enumerate() {
            let wanted = match io.kind {
                ShaderIoKind::DynInstance => !rust,
                ShaderIoKind::RustInstance => rust,
                _ => false,
            };
            if wanted {
                if let Some(lane) = io.instance_lane {
                    let slots = field_slots(&types.type_data(io.ty).ty, true);
                    instance.push(RecField { io: i, pod: io.ty, slots, offset: lane });
                    offset = offset.max(lane + slots);
                } else { push_field(types, &mut instance, i, io.ty, true, &mut offset); }
            }
        }
    }
    info.instance_words = record_end(&instance);

    let fragment_reads = match ir.function_by_name("io_fragment") {
        Some(f) => {
            let funcs = ir.reachable(f);
            ir.globals_used(&funcs)
        }
        None => vec![false; ir.globals.len()],
    };
    // The fragment stage reads the instance fields it uses from the
    // instance buffer by the instance id (passed flat), as the vertex stage
    // does: exactly the record's values, and the varyings carry only the
    // shader's own varyings.
    let mut frag_instance = Vec::new();
    for f in &instance {
        let io = &output.io[f.io];
        let kind = match io.kind {
            ShaderIoKind::DynInstance => IrGlobalKind::Io(IrIo::DynInstance),
            _ => IrGlobalKind::Io(IrIo::RustInstance),
        };
        let read = match ir.find_global(kind, io.name) {
            Some(g) => fragment_reads.get(g as usize).copied().unwrap_or(false),
            None => false,
        };
        if read {
            frag_instance.push(RecField { io: f.io, pod: f.pod, slots: f.slots, offset: f.offset });
        }
    }
    // Scalar and vector varyings travel as themselves (their own type and
    // slot, as Apple GPUs interpolate them; packing them into float4 lanes
    // moves edge pixels), the rest packed into float4 lanes.
    let mut typed = Vec::new();
    let mut varyings = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::Varying = io.kind {
            let pod = &types.type_data(io.ty).ty;
            if matches!(pod, ShaderTypeKind::F32 | ShaderTypeKind::F16 | ShaderTypeKind::Vec(_)) {
                typed.push(i);
            } else {
                push_field(types, &mut varyings, i, io.ty, false, &mut offset);
            }
        }
    }
    let varying_vec4s = (record_end(&varyings) + 3) / 4;

    let mut io_globals = Vec::new();
    for i in 0..output.io.len() {
        io_globals.push(io_global(types, output, ir, i));
    }
    let words = ir.ty(IrTy::Array(TY_U32, 0));
    let geom_buffer = if info.geometry_words > 0 { Some(ir.global(IrGlobalKind::InstanceBuffer, id!(_mp_geom), words)) } else { None };
    let inst_buffer = if info.instance_words > 0 { Some(ir.global(IrGlobalKind::InstanceBuffer, id!(_mp_inst), words)) } else { None };
    let iid = ir.global(IrGlobalKind::InstanceIndex, id!(_mp_instance_index), TY_U32);
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let vtx_pos = ir.global(IrGlobalKind::VertexPosition, id!(vertex_pos), vec4);

    let inputs = vec![
        IrEntryIo { name: "vertex_index".to_string(), ty: TY_U32, binding: IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) },
        IrEntryIo { name: "instance_index".to_string(), ty: TY_U32, binding: IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) },
    ];
    let mut outputs = vec![IrEntryIo { name: "position".to_string(), ty: vec4, binding: IrIoBinding::Builtin(IrBuiltinIo::Position) }];
    let mut typed_out = Vec::new();
    for (k, i) in typed.iter().enumerate() {
        let t = ir.pod_ty(types, output.io[*i].ty);
        typed_out.push((*i, outputs.len() as u32, t));
        outputs.push(IrEntryIo { name: format!("var_{}", output.io[*i].name), ty: t, binding: IrIoBinding::Location(k as u32) });
    }
    let packed_base = outputs.len() as u32;
    for k in 0..varying_vec4s {
        outputs.push(IrEntryIo { name: format!("packed_varying_{}", k), ty: vec4, binding: IrIoBinding::Location((typed.len() + k) as u32) });
    }
    let iid_out = outputs.len() as u32;
    outputs.push(IrEntryIo { name: "instance_id".to_string(), ty: TY_U32, binding: IrIoBinding::Location((typed.len() + varying_vec4s) as u32) });
    let frag_inputs = outputs.clone();
    let vertex_fn = ir.function_by_name("io_vertex");
    let vertex_ret_vec4 = vertex_fn.map(|f| ir.functions[f as usize].ret == vec4).unwrap_or(false);

    let mut b = Bld { f: IrFunction::new("vertex_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Vertex, inputs, outputs });
    let v = b.e(ExprKind::EntryIn(1), TY_U32);
    let g = b.glob(iid);
    b.assign(g, v);
    for (buf, fields, stride, index_in) in [(geom_buffer, &geometry, info.geometry_words, 0u32), (inst_buffer, &instance, info.instance_words, 1u32)] {
        let Some(buf) = buf else { continue };
        let index = b.e(ExprKind::EntryIn(index_in), TY_U32);
        let st = b.u32(stride as u32);
        let base_v = b.bin(BinOp::Mul, index, st, TY_U32);
        let base = b.f.local(if index_in == 0 { id!(_mp_vb) } else { id!(_mp_ib) }, 0, TY_U32, false, LocalKind::Temp);
        b.f.body.push(Stmt::Local(base, base_v));
        let mut words = Vec::new();
        for k in 0..stride {
            let be = b.e(ExprKind::Local(base), TY_U32);
            let kk = b.u32(k as u32);
            let idx = b.bin(BinOp::Add, be, kk, TY_U32);
            let arr = b.glob(buf);
            words.push(b.e(ExprKind::Index(arr, idx), TY_U32));
        }
        for f in fields.iter() {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Word, &words, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
    }
    let zero = b.f32(0.0);
    let one = b.f32(1.0);
    let init = b.e(ExprKind::Construct(vec![zero, zero, zero, one]), vec4);
    let g = b.glob(vtx_pos);
    b.assign(g, init);
    if let Some(vf) = vertex_fn {
        if vertex_ret_vec4 {
            let call = b.e(ExprKind::Call(vf, Vec::new()), vec4);
            let g = b.glob(vtx_pos);
            b.assign(g, call);
        } else {
            let call = b.e(ExprKind::Call(vf, Vec::new()), TY_VOID);
            b.f.body.push(Stmt::Expr(call));
        }
    }
    let pos = b.glob(vtx_pos);
    let out0 = b.e(ExprKind::EntryOut(0), vec4);
    b.assign(out0, pos);
    let iid_v = b.e(ExprKind::EntryIn(1), TY_U32);
    let iid_o = b.e(ExprKind::EntryOut(iid_out), TY_U32);
    b.assign(iid_o, iid_v);
    for (io, out, t) in &typed_out {
        let Some(g) = io_globals[*io] else { continue };
        let v = b.glob(g);
        let o = b.e(ExprKind::EntryOut(*out), *t);
        b.assign(o, v);
    }
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let v = b.glob(g);
        let mut lanes = Vec::new();
        b.flatten(types, &inline, v, &mut lanes);
        for s in 0..f.slots {
            let slot = f.offset + s;
            let src = match lanes.get(s) {
                Some(e) => *e,
                None => b.f32(0.0),
            };
            let o = b.e(ExprKind::EntryOut(packed_base + (slot / 4) as u32), vec4);
            let dst = b.lane(o, (slot % 4) as u8);
            b.assign(dst, src);
        }
    }
    b.f.body.push(Stmt::Return(NO_EXPR));
    let vertex_main = b.f;
    ir.functions.push(vertex_main);

    let mut outputs = Vec::new();
    let mut frag_outputs = Vec::new();
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::FragmentOutput(index) = io.kind {
            frag_outputs.push((index, i));
        }
    }
    frag_outputs.sort_by_key(|(index, _)| *index);
    for (index, i) in &frag_outputs {
        let t = ir.pod_ty(types, output.io[*i].ty);
        outputs.push(IrEntryIo { name: format!("fb{}", index), ty: t, binding: IrIoBinding::Location(*index as u32) });
    }
    let depth_out = push_frag_depth(output, &mut outputs, "frag_depth");
    let fragment_fn = ir.function_by_name("io_fragment");
    let mut b = Bld { f: IrFunction::new("fragment_main".to_string(), TY_VOID), m: ir };
    b.f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs: frag_inputs, outputs });
    for (io, out, t) in &typed_out {
        let Some(g) = io_globals[*io] else { continue };
        let v = b.e(ExprKind::EntryIn(*out), *t);
        let place = b.glob(g);
        b.assign(place, v);
    }
    let mut var_lanes = Vec::new();
    for i in 0..varying_vec4s * 4 {
        let v = b.e(ExprKind::EntryIn(packed_base + (i / 4) as u32), vec4);
        var_lanes.push(b.lane(v, (i % 4) as u8));
    }
    for f in &varyings {
        let Some(g) = io_globals[f.io] else { continue };
        let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
        let mut at = f.offset;
        let v = b.reconstruct(types, &inline, Source::Numeric, &var_lanes, &mut at);
        let place = b.glob(g);
        b.assign(place, v);
    }
    if let (Some(buf), false) = (inst_buffer, frag_instance.is_empty()) {
        let iid_in = b.e(ExprKind::EntryIn(iid_out), TY_U32);
        let st = b.u32(info.instance_words as u32);
        let base_v = b.bin(BinOp::Mul, iid_in, st, TY_U32);
        let base = b.f.local(id!(_mp_ib), 0, TY_U32, false, LocalKind::Temp);
        b.f.body.push(Stmt::Local(base, base_v));
        let mut words = Vec::new();
        for k in 0..info.instance_words {
            let be = b.e(ExprKind::Local(base), TY_U32);
            let kk = b.u32(k as u32);
            let idx = b.bin(BinOp::Add, be, kk, TY_U32);
            let arr = b.glob(buf);
            words.push(b.e(ExprKind::Index(arr, idx), TY_U32));
        }
        for f in &frag_instance {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Word, &words, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
    }
    init_frag_depth(&mut b, depth_out, &io_globals);
    init_frag_position(&mut b, output, &io_globals, FragPositionFix::AsIs);
    if let Some(ff) = fragment_fn {
        let call = b.e(ExprKind::Call(ff, Vec::new()), TY_VOID);
        b.f.body.push(Stmt::Expr(call));
    }
    linear_light_output(&mut b, types, output, &io_globals);
    for (k, (_, i)) in frag_outputs.iter().enumerate() {
        let Some(g) = io_globals[*i] else { continue };
        let ty = b.m.globals[g as usize].ty;
        let v = b.glob(g);
        let o = b.e(ExprKind::EntryOut(k as u32), ty);
        b.assign(o, v);
    }
    write_frag_depth(&mut b, depth_out, &io_globals);
    b.f.body.push(Stmt::Return(NO_EXPR));
    let fragment_main = b.f;
    ir.functions.push(fragment_main);
    info
}

/// The attribute addresses of a SASS stage program: the position at `SASS_ATTR_POSITION`,
/// generic lanes from `SASS_ATTR_GENERIC` (four to an attribute), and the two index words.
pub const SASS_ATTR_POSITION: u32 = 0x70;
pub const SASS_ATTR_GENERIC: u32 = 0x80;
pub const SASS_ATTR_INSTANCE_ID: u32 = 0x2f8;
pub const SASS_ATTR_VERTEX_ID: u32 = 0x2fc;
/// Vertex attributes (of four lanes) a SASS vertex program can read.
pub const SASS_MAX_ATTRIBUTES: usize = 32;
/// Generic lanes the vertex stage can hand to the fragment stage.
pub const SASS_MAX_VARYING_LANES: usize = 128;
/// Colour targets a SASS fragment program can write.
pub const SASS_MAX_TARGETS: usize = 8;

/// How a lane travels from the vertex to the fragment stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SassInterp {
    #[default]
    Perspective,
    /// Linear in window space: the position words.
    ScreenLinear,
    /// Uninterpolated (the provoking vertex's word): instance fields the fragment reads.
    Flat,
}

/// One 32-bit lane of a SASS draw: flat component `comp` of IR global `global` at attribute
/// address `addr` (a fragment output: `16 * target + 4 * lane`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SassLane {
    pub global: GlobalId,
    pub comp: u32,
    pub addr: u32,
    pub interp: SassInterp,
}

/// A uniform in constant bank 0: `words` tight 32-bit words at byte
/// `offset`, the value's flat components in order (a matrix column by column, a struct field
/// by field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SassUniform {
    pub io: usize,
    pub global: GlobalId,
    pub offset: u32,
    pub words: u32,
}

/// A texture and sampler pair. The bank-0 word at byte `offset` holds the texture header's
/// pool index in bits 19:0 and the sampler's from bit 20. Handles for the same texture
/// are consecutive. `sampler` is None for a texture queried only for its dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SassTexture {
    pub io: usize,
    pub global: GlobalId,
    pub offset: u32,
    pub sampler: Option<u32>,
}

/// A field of the vertex or of the instance record: `words` 32-bit words from word `offset`,
/// for the vertex buffer or instance field `io`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SassField {
    pub io: usize,
    pub offset: usize,
    pub words: usize,
}

/// What a SASS pipeline needs beyond the IR: the two entries, where every lane of their
/// inputs and outputs lives, and the layout of constant bank 0.
#[derive(Clone, Debug, Default)]
pub struct SassDrawInfo {
    pub vertex: FuncId,
    pub fragment: FuncId,
    /// Words of one vertex (stream 0, stepped per vertex) and of one instance record (stream
    /// 1, stepped per instance). Attribute `a` is words `4a..4a+4` of the vertex; the
    /// instance record's attributes follow the vertex's.
    pub geometry_words: usize,
    pub instance_words: usize,
    /// The fields of the vertex and of the instance record, in record order.
    pub geometry: Vec<SassField>,
    pub instance: Vec<SassField>,
    pub vs_in: Vec<SassLane>,
    pub varyings: Vec<SassLane>,
    pub fs_out: Vec<SassLane>,
    pub uniforms: Vec<SassUniform>,
    pub textures: Vec<SassTexture>,
    /// Textures a stage reads the size of (`tex.size()`): (index into `textures`, bank-0 byte
    /// offset of its two f32 words, width then height).
    pub tex_sizes: Vec<(u32, u32)>,
    /// Bytes of constant bank 0: the uniforms, then the texture handles, then the sizes.
    pub cbuf0_bytes: u32,
}

/// Two selected entries and the source-global to draw-global maps for their bindings.
#[derive(Clone, Debug)]
pub struct MergedDrawIr {
    pub ir: IrModule,
    pub vertex: FuncId,
    pub fragment: FuncId,
    pub vs_globals: Vec<GlobalId>,
    pub fs_globals: Vec<GlobalId>,
}

fn draw_entry(ir: &IrModule, id: FuncId, stage: IrStage) -> Result<&IrEntry, String> {
    let f = ir.functions.get(id as usize).ok_or_else(|| format!("{stage:?} function {id} out of range"))?;
    let Some(entry) = f.entry.as_ref().filter(|e| e.stage == stage) else {
        return Err(format!("function {id} is not a {stage:?} entry"));
    };
    if f.ret != TY_VOID || !f.params.is_empty() {
        return Err(format!("{stage:?} entry must be parameterless and void"));
    }
    Ok(entry)
}

// Structs may be registered before their fields. Visit the validated type DAG
// children first, including types reachable only from reflection globals.
fn draw_type_order(ir: &IrModule) -> Vec<TyId> {
    let mut order = Vec::with_capacity(ir.types.len());
    let mut seen = vec![false; ir.types.len()];
    let mut stack = Vec::new();
    for root in 0..ir.types.len() as TyId {
        stack.push((root, false));
        while let Some((ty, ready)) = stack.pop() {
            if ready {
                order.push(ty);
            } else if !seen[ty as usize] {
                seen[ty as usize] = true;
                stack.push((ty, true));
                match ir.get(ty) {
                    IrTy::Array(elem, _) => stack.push((*elem, false)),
                    IrTy::Struct(s) => stack.extend(ir.structs[*s as usize].fields.iter().map(|f| (f.ty, false))),
                    _ => {}
                }
            }
        }
    }
    order
}

/// Link two stages, retaining distinct globals even when both stages came from
/// the same module. Sampler slots are module-local, descriptor bindings are
/// preserved. Fragment interpolation overrides take precedence.
pub fn merge_draw_ir(vs: &IrModule, vs_entry: FuncId, fs: &IrModule, fs_entry: FuncId) -> Result<MergedDrawIr, String> {
    let mut ir = IrModule::new();
    let mut structs = HashMap::new();
    let mut slots = HashSet::new();
    let mut free_slot = 0u32;
    let mut import = |src: &IrModule, root: FuncId, stage| -> Result<_, String> {
        draw_entry(src, root, stage)?;
        crate::spirv_read::ir_check(src)?;
        ir.precise |= src.precise;
        ir.dynamic_samplers |= src.dynamic_samplers;
        ir.location_interp.extend(&src.location_interp);
        let mut types = vec![TY_VOID; src.types.len()];
        for id in draw_type_order(src) {
            let ty = match src.get(id) {
                IrTy::Array(elem, n) => IrTy::Array(types[*elem as usize], *n),
                IrTy::Struct(index) => {
                    let mut s = src.structs[*index as usize].clone();
                    for field in &mut s.fields { field.ty = types[field.ty as usize]; }
                    let fields: Vec<_> = s.fields.iter().map(|f| (f.name, f.ty)).collect();
                    let key = (s.name, s.synth, s.pod, fields);
                    IrTy::Struct(*structs.entry(key).or_insert_with(|| {
                        let index = ir.structs.len() as u32;
                        ir.structs.push(s);
                        index
                    }))
                }
                other => other.clone(),
            };
            types[id as usize] = ir.ty(ty);
        }

        let mut globals = Vec::with_capacity(src.globals.len());
        let mut samplers = HashMap::new();
        for g in &src.globals {
            let mut g = g.clone();
            g.ty = types[g.ty as usize];
            if let IrGlobalKind::Sampler(old) = g.kind {
                let slot = if slots.insert(old) {
                    old
                } else {
                    while !slots.insert(free_slot) {
                        free_slot = free_slot.checked_add(1).ok_or("no free sampler slot")?;
                    }
                    free_slot
                };
                if samplers.insert(old, slot).is_some() {
                    return Err(format!("duplicate {stage:?} sampler slot {old}"));
                }
                g.kind = IrGlobalKind::Sampler(slot);
            }
            globals.push(ir.globals.len() as GlobalId);
            ir.globals.push(g);
        }

        // Expression, local, parameter and statement references are function-local.
        // Keep each arena intact and translate only the module-wide references.
        let funcs = src.reachable(root);
        let mut ids = vec![None; src.functions.len()];
        for (i, &id) in funcs.iter().enumerate() {
            ids[id as usize] = Some((ir.functions.len() + i) as FuncId);
        }
        let entry = ir.functions.len() as FuncId;
        for id in funcs {
            let mut f = src.functions[id as usize].clone();
            f.ret = types[f.ret as usize];
            for p in &mut f.params { p.ty = types[p.ty as usize]; }
            for l in &mut f.locals { l.ty = types[l.ty as usize]; }
            if let Some(e) = &mut f.entry {
                for io in e.inputs.iter_mut().chain(&mut e.outputs) { io.ty = types[io.ty as usize]; }
            }
            for e in &mut f.exprs {
                e.ty = types[e.ty as usize];
                match &mut e.kind {
                    ExprKind::Global(g) => *g = globals[*g as usize],
                    ExprKind::Call(callee, _) => match ids[*callee as usize] {
                        Some(id) => *callee = id,
                        // A dead call can refer to an otherwise unreachable function.
                        None => e.kind = ExprKind::Nop,
                    },
                    ExprKind::Sample(s) => {
                        if let Some(slot) = samplers.get(&s.sampler) { s.sampler = *slot; }
                    }
                    _ => {}
                }
            }
            ir.functions.push(f);
        }
        Ok((entry, globals))
    };
    let (vertex, vs_globals) = import(vs, vs_entry, IrStage::Vertex)?;
    let (fragment, fs_globals) = import(fs, fs_entry, IrStage::Fragment)?;
    crate::spirv_read::ir_check(&ir)?;
    Ok(MergedDrawIr { ir, vertex, fragment, vs_globals, fs_globals })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexStep {
    Vertex,
    Instance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexAttr {
    pub location: u32,
    pub step: VertexStep,
    /// Offset in 32-bit words from the start of the selected record.
    pub word_offset: usize,
    /// One to four consecutive f32, u32 or i32 words.
    pub words: usize,
}

#[derive(Clone, Debug, Default)]
pub struct DrawVertexLayout {
    pub vertex_words: usize,
    pub instance_words: usize,
    pub attrs: Vec<VertexAttr>,
}

fn lanes(global: GlobalId, n: usize, first: u32, interp: SassInterp) -> impl Iterator<Item = SassLane> {
    (0..n as u32).map(move |comp| SassLane { global, comp, addr: first + 4 * comp, interp })
}

fn word(b: &mut Bld, buf: GlobalId, k: usize, ty: TyId) -> ExprId {
    let arr = b.glob(buf);
    let kk = b.u32(k as u32);
    b.e(ExprKind::Index(arr, kk), ty)
}

fn draw_io_shape(ir: &IrModule, io: &IrEntryIo) -> Result<(IrScalar, usize), String> {
    match ir.scalar_of(io.ty) {
        Some(s @ (IrScalar::F32 | IrScalar::I32 | IrScalar::U32)) if ir.lanes(io.ty) != 0 => Ok((s, ir.lanes(io.ty) as usize)),
        _ => Err(format!("{:?} requires an f32, i32 or u32 scalar or vector, got {:?}", io.binding, ir.get(io.ty))),
    }
}

// An output declaration alone does not produce a value for the rasterizer.
fn written_outputs(f: &IrFunction) -> HashSet<u32> {
    let mut written = HashSet::new();
    let mut mark = |mut place: ExprId| loop {
        match f.exprs[place as usize].kind {
            ExprKind::EntryOut(i) => { written.insert(i); break }
            ExprKind::Field(base, _) | ExprKind::Index(base, _) | ExprKind::Swizzle(base, ..) => place = base,
            _ => break,
        }
    };
    let mut blocks = vec![&f.body];
    while let Some(block) = blocks.pop() {
        for stmt in block {
            match stmt {
                Stmt::Assign(dst, _) | Stmt::CompoundAssign(dst, ..) => mark(*dst),
                Stmt::If(_, a, b) => blocks.extend([a, b]),
                Stmt::For(_, _, _, body) | Stmt::Loop(body) => blocks.push(body),
                _ => {}
            }
        }
    }
    for (e, live) in f.exprs.iter().zip(live_exprs(f)) {
        if let ExprKind::AddrOf(place) = e.kind {
            if live { mark(place); }
        }
    }
    written
}

/// Turn a stage into an ordinary function called by a fall-through entry.
/// A return, even from nested control flow, must still reach the ISA epilogue.
fn wrap_draw_entry(mut b: Bld, id: FuncId, inputs: &[GlobalId], outputs: &[GlobalId]) {
    let body = b.m.functions.len() as FuncId;
    let call = b.e(ExprKind::Call(body, Vec::new()), TY_VOID);
    b.f.body.push(Stmt::Expr(call));
    let mut f = std::mem::replace(&mut b.m.functions[id as usize], b.f);
    f.entry = None;
    for e in &mut f.exprs {
        match e.kind {
            ExprKind::EntryIn(i) => e.kind = ExprKind::Global(inputs[i as usize]),
            ExprKind::EntryOut(i) => e.kind = ExprKind::Global(outputs[i as usize]),
            _ => {}
        }
    }
    b.m.functions.push(f);
}

/// Lower a pair of typed stage interfaces in place. Field `io` values are
/// vertex locations and resource `io` values are global IDs in `ir`. The two
/// selected function IDs remain the parameterless, void draw roots.
pub fn build_sass_entries_from_ir(
    ir: &mut IrModule,
    vertex_entry: FuncId,
    fragment_entry: FuncId,
    layout: &DrawVertexLayout,
) -> Result<SassDrawInfo, String> {
    use IrBuiltinIo::*;
    use IrIoBinding::{Builtin, Location};
    let vs = draw_entry(ir, vertex_entry, IrStage::Vertex)?;
    let fs = draw_entry(ir, fragment_entry, IrStage::Fragment)?;
    crate::spirv_read::ir_check(ir)?;
    for list in [&vs.inputs, &vs.outputs, &fs.inputs, &fs.outputs] {
        let mut seen = HashSet::new();
        for io in list {
            let key = match io.binding { Builtin(b) => (true, b as u32), Location(loc) => (false, loc) };
            if !seen.insert(key) { return Err(format!("duplicate draw binding {:?}", io.binding)); }
        }
    }
    let mut info = SassDrawInfo {
        vertex: vertex_entry, fragment: fragment_entry,
        geometry_words: layout.vertex_words, instance_words: layout.instance_words,
        ..Default::default()
    };
    let geometry_attrs = layout.vertex_words.div_ceil(4);
    let attrs = geometry_attrs + layout.instance_words.div_ceil(4);
    if attrs > SASS_MAX_ATTRIBUTES {
        return Err(format!("a draw of {attrs} vertex attributes: {SASS_MAX_ATTRIBUTES} at most"));
    }
    let mut by_location = HashMap::new();
    for a in &layout.attrs {
        let stride = match a.step { VertexStep::Vertex => layout.vertex_words, VertexStep::Instance => layout.instance_words };
        if !(1..=4).contains(&a.words) || a.word_offset.checked_add(a.words).is_none_or(|end| end > stride) {
            return Err(format!("attribute {} needs 1..=4 words inside its {stride}-word record", a.location));
        }
        if by_location.insert(a.location, a).is_some() {
            return Err(format!("duplicate vertex attribute location {}", a.location));
        }
    }
    let integer_sizes = draw_resources(ir, &mut info)?;

    // Allocate fresh identities even for an input module that already has
    // similarly named globals. Publish them only after checking both stages.
    let mut globals = Vec::new();
    let mut global = |kind, name, ty| {
        let g = (ir.globals.len() + globals.len()) as GlobalId;
        globals.push(IrGlobal { kind, name, ty, binding: None });
        g
    };
    let mut vs_in = Vec::new();
    let mut fetches = Vec::new();
    for io in &vs.inputs {
        let g = match io.binding {
            Location(loc) => {
                let Some(&a) = by_location.get(&loc) else { return Err(format!("missing vertex attribute at location {loc}")) };
                let (scalar, words) = draw_io_shape(ir, io)?;
                if words != a.words {
                    return Err(format!("attribute {loc} has {} words for {:?}", a.words, ir.get(io.ty)));
                }
                let (kind, fields) = match a.step {
                    VertexStep::Vertex => (IrIo::Geometry, &mut info.geometry),
                    VertexStep::Instance => (IrIo::DynInstance, &mut info.instance),
                };
                fields.push(SassField { io: loc as usize, offset: a.word_offset, words: a.words });
                let g = global(IrGlobalKind::Io(kind), LiveId::from_str_num("_mp_attr", loc.into()), io.ty);
                fetches.push((g, a, scalar.ty_id()));
                g
            }
            Builtin(b @ (VertexIndex | InstanceIndex)) => {
                if !matches!(io.ty, TY_U32 | TY_I32) { return Err(format!("{b:?} requires i32 or u32")); }
                let (kind, name, addr) = match b {
                    VertexIndex => (IrGlobalKind::Io(IrIo::Geometry), id!(_mp_vertex_index), SASS_ATTR_VERTEX_ID),
                    _ => (IrGlobalKind::InstanceIndex, id!(_mp_instance_index), SASS_ATTR_INSTANCE_ID),
                };
                let g = global(kind, name, io.ty);
                info.vs_in.extend(lanes(g, 1, addr, SassInterp::Flat));
                g
            }
            Builtin(b) => return Err(format!("unsupported vertex input {b:?}")),
        };
        vs_in.push(g);
    }
    info.geometry.sort_by_key(|f| f.offset);
    info.instance.sort_by_key(|f| f.offset);

    let written = written_outputs(&ir.functions[vertex_entry as usize]);
    let mut vs_out = Vec::new();
    let mut varyings = HashMap::new();
    let mut position = None;
    for (i, io) in vs.outputs.iter().enumerate() {
        let g = match io.binding {
            Builtin(Position) => {
                if *ir.get(io.ty) != IrTy::Vec(4, IrScalar::F32) { return Err("vertex Position requires vec4<f32>".into()); }
                let g = global(IrGlobalKind::VertexPosition, id!(vertex_pos), io.ty);
                if written.contains(&(i as u32)) { position = Some(g); }
                g
            }
            Location(loc) => {
                let g = global(IrGlobalKind::Io(IrIo::Varying), LiveId::from_str_num("_mp_varying", loc.into()), io.ty);
                if written.contains(&(i as u32)) { varyings.insert(loc, (g, io.ty)); }
                g
            }
            Builtin(b) => return Err(format!("unsupported vertex output {b:?}")),
        };
        vs_out.push(g);
    }
    let pos = position.ok_or("vertex stage does not write Position")?;
    info.varyings.extend(lanes(pos, 4, SASS_ATTR_POSITION, SassInterp::ScreenLinear));
    let fragment = &ir.functions[fragment_entry as usize];
    let read: HashSet<_> = fragment.exprs.iter().zip(live_exprs(fragment)).filter_map(|(e, live)| match e.kind {
        ExprKind::EntryIn(i) if live => Some(i as usize),
        _ => None,
    }).collect();
    let mut fs_in = Vec::new();
    let mut packed = Vec::new();
    for (i, io) in fs.inputs.iter().enumerate() {
        let g = match io.binding {
            Builtin(Position) => {
                if *ir.get(io.ty) != IrTy::Vec(4, IrScalar::F32) { return Err("FragCoord requires vec4<f32>".into()); }
                let g = global(IrGlobalKind::Io(IrIo::FragmentPosition), id!(_mp_frag_coord), io.ty);
                info.varyings.extend(lanes(g, 4, SASS_ATTR_POSITION, SassInterp::ScreenLinear));
                g
            }
            Location(loc) if !read.contains(&i) => {
                global(IrGlobalKind::Io(IrIo::Varying), LiveId::from_str_num("_mp_unused", loc.into()), io.ty)
            }
            Location(loc) => {
                let Some(&(g, ty)) = varyings.get(&loc) else {
                    return Err(format!("vertex stage does not write fragment input location {loc}"));
                };
                if ty != io.ty {
                    return Err(format!("varying location {loc} type mismatch: {:?} vs {:?}", ir.get(ty), ir.get(io.ty)));
                }
                let (scalar, n) = draw_io_shape(ir, io)?;
                let interp = match ir.io_interp(io) {
                    IrInterp::Flat => SassInterp::Flat,
                    IrInterp::Linear => SassInterp::ScreenLinear,
                    IrInterp::Perspective if scalar == IrScalar::F32 => SassInterp::Perspective,
                    IrInterp::Perspective => SassInterp::Flat,
                };
                packed.push((g, n, interp));
                g
            }
            Builtin(b) => return Err(format!("unsupported fragment input {b:?}")),
        };
        fs_in.push(g);
    }
    // Some rasterizers select interpolation per four-word slot.
    let mut lane = 0usize;
    for mode in [SassInterp::Perspective, SassInterp::ScreenLinear, SassInterp::Flat] {
        lane = lane.next_multiple_of(4);
        for &(g, n, interp) in &packed {
            if interp != mode { continue }
            if lane + n > SASS_MAX_VARYING_LANES {
                return Err(format!("a draw supports at most {SASS_MAX_VARYING_LANES} varying lanes"));
            }
            info.varyings.extend(lanes(g, n, SASS_ATTR_GENERIC + 4 * lane as u32, interp));
            lane += n;
        }
    }
    let mut fs_out = Vec::new();
    for io in &fs.outputs {
        let Location(target) = io.binding else { return Err(format!("unsupported fragment output {:?}", io.binding)) };
        if target >= SASS_MAX_TARGETS as u32 || ir.scalar_of(io.ty) != Some(IrScalar::F32) || ir.lanes(io.ty) == 0 {
            return Err(format!("colour output {target} of {:?}: f32 lanes of targets 0..{SASS_MAX_TARGETS} only", ir.get(io.ty)));
        }
        let g = global(IrGlobalKind::Io(IrIo::FragmentOutput(target as u8)), LiveId::from_str_num("_mp_color", target.into()), io.ty);
        info.fs_out.extend(lanes(g, ir.lanes(io.ty) as usize, 16 * target, SassInterp::Flat));
        fs_out.push(g);
    }

    // Bank 0 carries dimensions as f32. Keep the integer conversion explicit
    // so targets that load the two words directly see the same numeric size.
    for (id, index) in integer_sizes {
        let ty = ir.vec_ty(2, IrScalar::F32);
        let f = &mut ir.functions[id as usize];
        let size = f.expr(f.exprs[index].kind.clone(), ty);
        f.exprs[index].kind = ExprKind::Convert(size);
    }
    ir.globals.extend(globals);
    let mut vertex = Bld { f: IrFunction::new("vertex_main".into(), TY_VOID), m: ir };
    for (step, name, stride, base) in [
        (VertexStep::Vertex, id!(_mp_geom), layout.vertex_words, 0),
        (VertexStep::Instance, id!(_mp_inst), layout.instance_words, 4 * geometry_attrs),
    ] {
        if stride == 0 { continue }
        let ty = vertex.m.ty(IrTy::Array(TY_U32, stride as u32));
        let buf = vertex.m.globals.len() as GlobalId;
        vertex.m.globals.push(IrGlobal { kind: IrGlobalKind::InstanceBuffer, name, ty, binding: None });
        info.vs_in.extend(lanes(buf, stride, SASS_ATTR_GENERIC + 4 * base as u32, SassInterp::Flat));
        for &(g, a, scalar) in &fetches {
            if a.step != step { continue }
            let ty = vertex.m.globals[g as usize].ty;
            let mut parts = Vec::new();
            for k in a.word_offset..a.word_offset + a.words {
                let raw = word(&mut vertex, buf, k, TY_U32);
                parts.push(vertex.bitcast(raw, scalar));
            }
            let value = if parts.len() == 1 { parts[0] } else { vertex.e(ExprKind::Construct(parts), ty) };
            let dst = vertex.glob(g);
            vertex.assign(dst, value);
        }
    }
    wrap_draw_entry(vertex, vertex_entry, &vs_in, &vs_out);
    let fragment = Bld { f: IrFunction::new("fragment_main".into(), TY_VOID), m: ir };
    wrap_draw_entry(fragment, fragment_entry, &fs_in, &fs_out);
    crate::spirv_read::ir_check(ir)?;
    Ok(info)
}

/// Tight bank-0 word counts. A runtime array, unsupported leaf or overflowing
/// composite cannot be placed in the bank. Compute shared subtypes just once.
fn sass_flat_words(ir: &IrModule, accepts: impl Fn(IrScalar) -> bool) -> Vec<Option<u32>> {
    let mut words = vec![None::<u32>; ir.types.len()];
    for ty in draw_type_order(ir) {
        words[ty as usize] = match *ir.get(ty) {
            IrTy::Array(elem, n) if n != 0 => words[elem as usize].and_then(|w| w.checked_mul(n)),
            IrTy::Struct(s) => ir.structs[s as usize].fields.iter()
                .try_fold(0u32, |sum, f| sum.checked_add(words[f.ty as usize]?)),
            IrTy::Mat(c, r) => Some(u32::from(c) * u32::from(r)),
            IrTy::Scalar(s) | IrTy::Vec(_, s) if accepts(s) => Some(ir.lanes(ty)),
            _ => None,
        };
    }
    words
}

impl SassDrawInfo {
    fn bank_words(&mut self, words: u32) -> Result<u32, String> {
        let offset = self.cbuf0_bytes;
        self.cbuf0_bytes = words.checked_mul(4).and_then(|size| offset.checked_add(size))
            .ok_or("draw constant bank size overflow")?;
        Ok(offset)
    }

    fn uniform(&mut self, io: usize, global: GlobalId, words: Option<u32>) -> Result<(), String> {
        let words = words.ok_or_else(|| format!("draw uniform {global} requires a fixed number of 32-bit words"))?;
        let offset = self.bank_words(words)?;
        self.uniforms.push(SassUniform { io, global, offset, words });
        Ok(())
    }

    fn texture(&mut self, io: usize, global: GlobalId, sampler: Option<u32>) -> Result<(), String> {
        let offset = self.bank_words(1)?;
        self.textures.push(SassTexture { io, global, offset, sampler });
        Ok(())
    }

    fn texture_size(&mut self, index: usize) -> Result<(), String> {
        let offset = self.bank_words(2)?;
        self.tex_sizes.push((index as u32, offset));
        Ok(())
    }
}

fn draw_resources(ir: &IrModule, info: &mut SassDrawInfo) -> Result<Vec<(FuncId, usize)>, String> {
    let mut used = vec![false; ir.globals.len()];
    let mut samplers = HashMap::new();
    let mut sizes = HashSet::new();
    let mut integer_sizes = Vec::new();
    let mut seen = HashSet::new();
    for id in ir.reachable(info.vertex).into_iter().chain(ir.reachable(info.fragment)) {
        if !seen.insert(id) { continue }
        let f = &ir.functions[id as usize];
        for (index, (e, live)) in f.exprs.iter().zip(live_exprs(f)).enumerate() {
            if !live { continue }
            let (tex, sampler) = match &e.kind {
                ExprKind::Global(g) => {
                    used[*g as usize] = true;
                    continue
                }
                ExprKind::Sample(s) => (s.tex, Some(s.sampler)),
                ExprKind::TexSize(t) => {
                    match ir.get(e.ty) {
                        IrTy::Vec(2, IrScalar::F32) => {}
                        IrTy::Vec(2, IrScalar::U32 | IrScalar::I32) => integer_sizes.push((id, index)),
                        ty => return Err(format!("unsupported draw texture size type {ty:?}")),
                    }
                    (*t, None)
                }
                _ => continue,
            };
            let ExprKind::Global(g) = f.exprs[tex as usize].kind else {
                return Err("draw texture must be a global".into());
            };
            if !matches!(ir.globals[g as usize].kind, IrGlobalKind::Io(IrIo::Texture(_))) {
                return Err(format!("global {g} is not a sampled texture"));
            }
            if let Some(slot) = sampler {
                if samplers.insert(g, slot).is_some_and(|old| old != slot) {
                    return Err(format!("texture {g} is read through two samplers"));
                }
            } else {
                sizes.insert(g);
            }
        }
    }
    let words = sass_flat_words(ir, |s| matches!(s, IrScalar::Bool | IrScalar::F32 | IrScalar::I32 | IrScalar::U32));
    for (i, g) in ir.globals.iter().enumerate() {
        if !used[i] { continue }
        match g.kind {
            IrGlobalKind::Io(IrIo::Uniform | IrIo::ScopeUniform | IrIo::UniformBuffer) =>
                info.uniform(i, i as GlobalId, words[g.ty as usize])?,
            IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d | TextureType::TextureDepth)) => {}
            // Frontends also use ordinary scratch globals within a stage.
            IrGlobalKind::Io(IrIo::Geometry | IrIo::DynInstance | IrIo::RustInstance | IrIo::Varying |
                IrIo::FragmentPosition | IrIo::FragmentOutput(_)) |
            IrGlobalKind::VertexPosition | IrGlobalKind::IterCounter | IrGlobalKind::InstanceIndex => {}
            kind => return Err(format!("unsupported draw resource {kind:?} at global {i}")),
        }
    }
    for (i, g) in ir.globals.iter().enumerate() {
        if used[i] && matches!(g.kind, IrGlobalKind::Io(IrIo::Texture(_))) {
            let global = i as GlobalId;
            info.texture(i, global, samplers.get(&global).copied())?;
        }
    }
    for i in 0..info.textures.len() {
        if sizes.contains(&info.textures[i].global) { info.texture_size(i)?; }
    }
    Ok(integer_sizes)
}

/// Appends the SASS draw entries `vertex_main` / `fragment_main` (MakepadOS's bare-metal 3D
/// path, `makepad_os_nv_sass::compile_draw`) and says where their globals live.
///
/// The entries have no parameters, no entry I/O and no `return`: everything crosses a stage
/// boundary through a global the stage compiler places by `SassDrawInfo`. The vertex is
/// stream 0 and the instance record stream 1, both as tight words read through attribute
/// lanes (`_mp_geom`, `_mp_inst`) and rebuilt as on Metal; the position is `vertex_pos`,
/// written as the shader left it (the pass's viewport decides the target's orientation).
/// Varyings travel as f32 lanes (`_mp_varyings`, perspective-correct), the instance fields
/// the fragment stage reads as uninterpolated words (`_mp_flat`), so a fragment sees exactly
/// the record's values. `fragment_position()` is the fragment's own position words. Uniforms
/// (the draw's, the scope's and the uniform buffers) are read in place from constant bank 0.
///
/// Refused: more than 32 attributes or 128 varying lanes, a fragment depth output, a colour
/// output that is not f32 lanes, and the instance index in the fragment stage.
pub fn build_sass_entries(output: &ShaderOutput, ir: &mut IrModule, types: &impl crate::shader_types::ShaderTypes) -> Result<SassDrawInfo, String> {
    // The single-view entries read pass matrices directly from DrawPassUniforms.
    // Include helper functions: the stock quad reads its matrices in a vertex helper.
    for fi in 0..ir.functions.len() {
        let mut block_expr = None;
        for ei in 0..ir.functions[fi].exprs.len() {
            let ExprKind::PassMatrix(which) = ir.functions[fi].exprs[ei].kind else { continue };
            let name = crate::shader_ir_text::pass_matrix_name(which);
            let (global, field, ty) = uniform_field(ir, types, output, id!(draw_pass), LiveId::from_str(name))
                .ok_or_else(|| format!("SASS pass matrix {which:?} requires draw_pass.{name}"))?;
            let block_ty = ir.globals[global as usize].ty;
            let f = &mut ir.functions[fi];
            let base = *block_expr.get_or_insert_with(|| f.expr(ExprKind::Global(global), block_ty));
            if f.exprs[ei].ty != ty {
                return Err(format!("SASS pass matrix {which:?} differs in type from draw_pass.{name}"));
            }
            f.exprs[ei].kind = ExprKind::Field(base, field);
        }
    }
    let mut info = SassDrawInfo::default();
    let mut geometry = Vec::new();
    let mut offset = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::VertexBuffer = io.kind {
            let slots = field_slots(&types.type_data(io.ty).ty, true);
            geometry.push(RecField { io: i, pod: io.ty, slots, offset });
            offset += slots;
        }
    }
    info.geometry_words = record_end(&geometry);
    let mut instance = Vec::new();
    let mut offset = 0;
    for rust in [false, true] {
        for (i, io) in output.io.iter().enumerate() {
            let wanted = match io.kind {
                ShaderIoKind::DynInstance => !rust,
                ShaderIoKind::RustInstance => rust,
                _ => false,
            };
            if wanted {
                if let Some(lane) = io.instance_lane {
                    let slots = field_slots(&types.type_data(io.ty).ty, true);
                    instance.push(RecField { io: i, pod: io.ty, slots, offset: lane });
                    offset = offset.max(lane + slots);
                } else {
                    push_field(types, &mut instance, i, io.ty, true, &mut offset);
                }
            }
        }
    }
    info.instance_words = instance.iter().map(|f| f.offset + f.slots).max().unwrap_or(0);
    let fields = |record: &[RecField]| record.iter().map(|f| SassField { io: f.io, offset: f.offset, words: f.slots }).collect();
    (info.geometry, info.instance) = (fields(&geometry), fields(&instance));
    let geometry_attrs = info.geometry_words.div_ceil(4);
    let attrs = geometry_attrs + info.instance_words.div_ceil(4);
    if attrs > SASS_MAX_ATTRIBUTES {
        return Err(format!("a draw of {attrs} vertex attributes ({} vertex words, {} instance words): {SASS_MAX_ATTRIBUTES} at most", info.geometry_words, info.instance_words));
    }
    if output.io.iter().any(|io| io.kind.fragment_depth().is_some()) {
        return Err("a fragment depth output is not supported on SASS".into());
    }
    let (frag_instance, flat_words) = fragment_instance_fields(output, ir, &instance);
    let mut varyings = Vec::new();
    let mut varyings_f16 = Vec::new();
    let mut offset = 0;
    let mut offset_f16 = 0;
    for (i, io) in output.io.iter().enumerate() {
        if let ShaderIoKind::Varying = io.kind {
            if is_pure_f16(&types.type_data(io.ty).ty) {
                push_field(types, &mut varyings_f16, i, io.ty, false, &mut offset_f16);
            } else {
                push_field(types, &mut varyings, i, io.ty, false, &mut offset);
            }
        }
    }
    let varying_lanes = record_end(&varyings);
    let varying_f16_lanes = record_end(&varyings_f16);
    let flat_base = varying_lanes.div_ceil(4) * 4;
    let f16_base = (flat_base + flat_words).div_ceil(4) * 4;
    let total_varying_lanes = if varying_f16_lanes > 0 {
        f16_base + varying_f16_lanes
    } else {
        flat_base + flat_words
    };
    if total_varying_lanes > SASS_MAX_VARYING_LANES {
        return Err(format!(
            "a draw of {varying_lanes} f32 varying lanes, {flat_words} flat instance words, and {varying_f16_lanes} f16 varying lanes: {SASS_MAX_VARYING_LANES} lanes at most"
        ));
    }

    let mut io_globals = Vec::new();
    for i in 0..output.io.len() {
        io_globals.push(io_global(types, output, ir, i));
    }
    let lane_array = |ir: &mut IrModule, kind: IrGlobalKind, name: LiveId, elem: TyId, n: usize| {
        if n == 0 {
            return None;
        }
        let ty = ir.ty(IrTy::Array(elem, n as u32));
        Some(ir.global(kind, name, ty))
    };
    let geom_buffer = lane_array(ir, IrGlobalKind::InstanceBuffer, id!(_mp_geom), TY_U32, info.geometry_words);
    let inst_buffer = lane_array(ir, IrGlobalKind::InstanceBuffer, id!(_mp_inst), TY_U32, info.instance_words);
    let varying_buffer = lane_array(ir, IrGlobalKind::Io(IrIo::Varying), id!(_mp_varyings), TY_F32, varying_lanes);
    let varying_f16_buffer = lane_array(ir, IrGlobalKind::Io(IrIo::Varying), id!(_mp_varyings_f16), TY_F16, varying_f16_lanes);
    let flat_buffer = lane_array(ir, IrGlobalKind::Io(IrIo::Varying), id!(_mp_flat), TY_U32, flat_words);
    let iid = ir.global(IrGlobalKind::InstanceIndex, id!(_mp_instance_index), TY_U32);
    let vec4 = ir.vec_ty(4, IrScalar::F32);
    let vtx_pos = ir.global(IrGlobalKind::VertexPosition, id!(vertex_pos), vec4);
    let vertex_fn = ir.function_by_name("io_vertex");
    let fragment_fn = ir.function_by_name("io_fragment");
    if let Some(f) = fragment_fn {
        let funcs = ir.reachable(f);
        if ir.globals_used(&funcs).get(iid as usize).copied().unwrap_or(false) {
            return Err("the instance index in the fragment stage is not supported on SASS".into());
        }
    }
    let vertex_ret_vec4 = vertex_fn.map(|f| ir.functions[f as usize].ret == vec4).unwrap_or(false);
    let mut b = Bld { f: IrFunction::new("vertex_main".to_string(), TY_VOID), m: ir };
    let mut instance_words = Vec::new();
    for (buf, fields, stride, per_instance) in [(geom_buffer, &geometry, info.geometry_words, false), (inst_buffer, &instance, info.instance_words, true)] {
        let Some(buf) = buf else { continue };
        let mut words = Vec::new();
        for k in 0..stride {
            words.push(word(&mut b, buf, k, TY_U32));
        }
        for f in fields.iter() {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Word, &words, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
        if per_instance {
            instance_words = words;
        }
    }
    let zero = b.f32(0.0);
    let one = b.f32(1.0);
    let init = b.e(ExprKind::Construct(vec![zero, zero, zero, one]), vec4);
    let g = b.glob(vtx_pos);
    b.assign(g, init);
    if let Some(vf) = vertex_fn {
        if vertex_ret_vec4 {
            let call = b.e(ExprKind::Call(vf, Vec::new()), vec4);
            let g = b.glob(vtx_pos);
            b.assign(g, call);
        } else {
            let call = b.e(ExprKind::Call(vf, Vec::new()), TY_VOID);
            b.f.body.push(Stmt::Expr(call));
        }
    }
    if let Some(buf) = varying_buffer {
        for f in &varyings {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let v = b.glob(g);
            let mut lanes = Vec::new();
            b.flatten(types, &inline, v, &mut lanes);
            for s in 0..f.slots {
                let src = match lanes.get(s) {
                    Some(e) => *e,
                    None => b.f32(0.0),
                };
                let dst = word(&mut b, buf, f.offset + s, TY_F32);
                b.assign(dst, src);
            }
        }
    }
    if let Some(buf) = varying_f16_buffer {
        for f in &varyings_f16 {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let v = b.glob(g);
            let mut lanes = Vec::new();
            b.flatten_f16(types, &inline, v, &mut lanes);
            for s in 0..f.slots {
                let src = match lanes.get(s) {
                    Some(e) => *e,
                    None => b.f16(0.0),
                };
                let dst = word(&mut b, buf, f.offset + s, TY_F16);
                b.assign(dst, src);
            }
        }
    }
    if let Some(buf) = flat_buffer {
        for (f, record_offset) in &frag_instance {
            for s in 0..f.slots {
                let src = match instance_words.get(record_offset + s) {
                    Some(e) => *e,
                    None => b.u32(0),
                };
                let dst = word(&mut b, buf, f.offset + s, TY_U32);
                b.assign(dst, src);
            }
        }
    }
    let vertex_main = b.f;
    info.vertex = ir.functions.len() as FuncId;
    ir.functions.push(vertex_main);

    let mut b = Bld { f: IrFunction::new("fragment_main".to_string(), TY_VOID), m: ir };
    if let Some(buf) = varying_buffer {
        let mut lanes = Vec::new();
        for k in 0..varying_lanes {
            lanes.push(word(&mut b, buf, k, TY_F32));
        }
        for f in &varyings {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Numeric, &lanes, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
    }
    if let Some(buf) = varying_f16_buffer {
        let mut lanes = Vec::new();
        for k in 0..varying_f16_lanes {
            lanes.push(word(&mut b, buf, k, TY_F16));
        }
        for f in &varyings_f16 {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Numeric, &lanes, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
    }
    if let Some(buf) = flat_buffer {
        let mut words = Vec::new();
        for k in 0..flat_words {
            words.push(word(&mut b, buf, k, TY_U32));
        }
        for (f, _) in &frag_instance {
            let Some(g) = io_globals[f.io] else { continue };
            let inline = ShaderTypeInline { id: f.pod, data: types.type_data(f.pod).clone() };
            let mut at = f.offset;
            let v = b.reconstruct(types, &inline, Source::Word, &words, &mut at);
            let place = b.glob(g);
            b.assign(place, v);
        }
    }
    if let Some(ff) = fragment_fn {
        let call = b.e(ExprKind::Call(ff, Vec::new()), TY_VOID);
        b.f.body.push(Stmt::Expr(call));
    }
    linear_light_output(&mut b, types, output, &io_globals);
    let fragment_main = b.f;
    info.fragment = ir.functions.len() as FuncId;
    ir.functions.push(fragment_main);

    // Where the lanes live.
    let generic = |lane: usize| SASS_ATTR_GENERIC + 4 * lane as u32;
    if let Some(g) = geom_buffer {
        info.vs_in.extend(lanes(g, info.geometry_words, generic(0), SassInterp::Flat));
    }
    if let Some(g) = inst_buffer {
        info.vs_in.extend(lanes(g, info.instance_words, generic(4 * geometry_attrs), SassInterp::Flat));
    }
    info.vs_in.push(SassLane { global: iid, comp: 0, addr: SASS_ATTR_INSTANCE_ID, interp: SassInterp::Flat });
    info.varyings.extend(lanes(vtx_pos, 4, SASS_ATTR_POSITION, SassInterp::ScreenLinear));
    if let Some(g) = varying_buffer {
        info.varyings.extend(lanes(g, varying_lanes, generic(0), SassInterp::Perspective));
    }
    if let Some(g) = flat_buffer {
        info.varyings.extend(lanes(g, flat_words, generic(flat_base), SassInterp::Flat));
    }
    if let Some(g) = varying_f16_buffer {
        info.varyings.extend(lanes(g, varying_f16_lanes, generic(f16_base), SassInterp::Perspective));
    }
    let uniform_words = sass_flat_words(ir, |_| true);
    for (i, io) in output.io.iter().enumerate() {
        let Some(g) = io_globals[i] else { continue };
        let ty = ir.globals[g as usize].ty;
        match io.kind {
            ShaderIoKind::FragmentPosition => info.varyings.extend(lanes(g, 4, SASS_ATTR_POSITION, SassInterp::ScreenLinear)),
            ShaderIoKind::FragmentOutput(target) => {
                let n = ir.lanes(ty) as usize;
                if n == 0 || ir.scalar_of(ty) != Some(IrScalar::F32) || usize::from(target) >= SASS_MAX_TARGETS {
                    return Err(format!("colour output {target} of {:?}: f32 lanes of targets 0..{SASS_MAX_TARGETS} only", ir.get(ty)));
                }
                info.fs_out.extend(lanes(g, n, 16 * u32::from(target), SassInterp::Flat));
            }
            ShaderIoKind::Uniform | ShaderIoKind::ScopeUniform | ShaderIoKind::UniformBuffer => {
                info.uniform(i, g, uniform_words[ty as usize])?;
            }
            _ => {}
        }
    }
    for (i, io) in output.io.iter().enumerate() {
        let (ShaderIoKind::Texture(_), Some(g)) = (&io.kind, io_globals[i]) else { continue };
        let mut samplers = Vec::new();
        for f in &ir.functions {
            for e in &f.exprs {
                let ExprKind::Sample(s) = &e.kind else { continue };
                if !matches!(f.exprs[s.tex as usize].kind, ExprKind::Global(t) if t == g) {
                    continue;
                }
                if !samplers.contains(&Some(s.sampler)) {
                    samplers.push(Some(s.sampler));
                }
            }
        }
        if samplers.is_empty() {
            samplers.push(None);
        }
        for sampler in samplers {
            info.texture(i, g, sampler)?;
        }
    }
    // The textures either stage reads the size of: the ISA has no size query, so the sizes
    // travel as two f32 words each after the handles.
    for k in 0..info.textures.len() {
        let t = &info.textures[k];
        if k != 0 && info.textures[k - 1].io == t.io {
            continue;
        }
        let sized = ir.functions.iter().any(|f| {
            f.exprs.iter().any(|e| matches!(e.kind, ExprKind::TexSize(x) if matches!(f.exprs[x as usize].kind, ExprKind::Global(g) if g == t.global)))
        });
        if sized {
            info.texture_size(k)?;
        }
    }
    Ok(info)
}

impl IrModule {
    /// The draw owner's uniform block, shared by backend entry points and host packers.
    pub fn draw_uniform_block(&mut self, types: &impl crate::shader_types::ShaderTypes, output: &ShaderOutput) -> (TyId, Vec<usize>) {
        let mut fields = Vec::new();
        let mut indices = Vec::new();
        for (index, io) in output.io.iter().enumerate() {
            if matches!(io.kind, ShaderIoKind::Uniform) {
                let ty = self.pod_ty(types, io.ty);
                fields.push(IrField { name: io.name, ty });
                indices.push(index);
            }
        }
        (self.synthetic_struct("MpDynUniforms", fields), indices)
    }
}
