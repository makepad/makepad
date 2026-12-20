#![forbid(unsafe_code)]

//! Lower checked WGSL 1.0 modules to `makepad_shader::shader_ir::IrModule` with
//! unified raw `array<u32>` bounds-clamped storage buffers, runtime `arrayLength`,
//! `override` specialization, atomics, barriers, and native WebGPU `[0, 1]` clip Z.

use std::cell::Cell;
use std::collections::HashMap;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{GpuError, GpuShaderStage, GpuTextureViewDimension};

use crate::emit::{Sampling, VaryingSampling, SAMPLE_INDEX_LOCATION, SAMPLE_MASK_LOCATION};
use crate::{any_of, shader_ident_id};
use crate::wgsl_ast::*;
use crate::wgsl_check::*;
use crate::wgsl_const::CVal;
use crate::wgsl_link::{link_wgsl, LinkPart};
use crate::wgsl_lower_expr::wgsl_to_ir_ty;
use crate::lower::{break_unless, loop_stmt};
use crate::ShaderCompileLimits;

#[derive(Clone, Copy, Debug)]
pub(super) struct StorageBufBinding {
    pub(super) global: GlobalId,
    /// Compute: uniform global carrying word count. Render: field index in `bounds_ubo`.
    /// Neither: a workgroup word array, as long as its type says.
    pub(super) words_global: Option<GlobalId>,
    pub(super) words_ubo_field: Option<u32>,
    pub(super) writable: bool,
}

/// Where a private variable lives.
#[derive(Clone, Copy, Debug)]
pub(super) enum PrivateVar {
    /// In the entry point, which passes it to the helpers that use it.
    Entry,
    /// In the module: a render stage's helpers share it.
    Global(GlobalId),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TextureVar {
    pub(super) global: GlobalId,
    pub(super) ty: TyId,
    pub(super) tex_type: TextureType,
    /// The scalar of its texels.
    pub(super) texel: IrScalar,
    /// Storage images have no sampled view kind.
    pub(super) sampled: Option<SampledTextureKind>,
}

/// Global variables a part can read. Names and buffer types belong to the checked module.
#[derive(Default)]
pub(super) struct ModuleVars<'a> {
    pub(super) storage_bufs: HashMap<&'a str, (StorageBufBinding, &'a WgslType)>,
    pub(super) uniform_bufs: HashMap<&'a str, (GlobalId, TyId)>,
    pub(super) workgroup_vars: HashMap<&'a str, (GlobalId, TyId, bool /* scalar wrapped */)>,
    pub(super) private_vars: HashMap<&'a str, (PrivateVar, TyId)>,
    pub(super) textures: HashMap<&'a str, TextureVar>,
    pub(super) samplers: HashMap<&'a str, u32>,
}

pub(super) struct WgslLowerEnv<'a> {
    pub(super) checked: &'a CheckedWgslModule,
    pub(super) allow_f16: bool,
    pub(super) struct_tys: &'a [TyId],
    /// Per IR struct with padding fields, the IR field of each WGSL field (see `wgsl_link`).
    pub(super) field_ix: &'a HashMap<u32, Vec<u32>>,
    pub(super) cas_u32: TyId,
    pub(super) cas_i32: TyId,
    pub(super) bounds_ubo: Option<(GlobalId, TyId)>,
    /// The field of `bounds_ubo` a written fragment depth's range starts at.
    pub(super) depth_range_field: Option<u32>,
    pub(super) vars: ModuleVars<'a>,
    pub(super) fn_map: HashMap<&'a str, (FuncId, Vec<(TyId, bool)>, TyId)>,
    /// Per helper, the entry's private variables it takes after its own parameters.
    pub(super) fn_privates: HashMap<&'a str, Vec<&'a str>>,
    pub(super) vec2f: TyId,
    pub(super) vec3f: TyId,
    pub(super) vec4f: TyId,
    pub(super) vec3u: TyId,
    /// A pipeline compile (overrides specialised): an override-expression error fails it.
    pub(super) pipeline: bool,
    /// The module's IR expression limit, and the scalars folded constants expanded to so far
    /// (see `WgslCtx::const_expr`).
    pub(super) max_ir_exprs: usize,
    pub(super) folded_exprs: Cell<usize>,
}

impl WgslLowerEnv<'_> {
    /// The IR field of WGSL field `fi` of struct type `ty`.
    pub(super) fn ir_field(&self, m: &IrModule, ty: TyId, fi: usize) -> u32 {
        match m.get(ty) {
            IrTy::Struct(si) => self.field_ix.get(si).and_then(|ix| ix.get(fi).copied()).unwrap_or(fi as u32),
            _ => fi as u32,
        }
    }

    /// A fragment depth, clamped to the depth range of the viewport it is drawn in.
    fn in_depth_range(&self, f: &mut IrFunction, depth: ExprId) -> ExprId {
        let (Some((bg, bty)), Some(field)) = (self.bounds_ubo, self.depth_range_field) else { return depth };
        let block = f.expr(ExprKind::Global(bg), bty);
        let [min, max] = [field, field + 1].map(|fi| f.expr(ExprKind::Field(block, fi), TY_F32));
        f.expr(ExprKind::Builtin(Builtin::Clamp, vec![depth, min, max]), TY_F32)
    }

    /// The constructor operands of struct type `ty` from its WGSL fields' values: zero in its
    /// padding fields.
    pub(super) fn ir_struct_args(&self, m: &IrModule, f: &mut IrFunction, ty: TyId, vals: Vec<ExprId>) -> Vec<ExprId> {
        let IrTy::Struct(si) = m.get(ty) else { return vals };
        let Some(ix) = self.field_ix.get(si) else { return vals };
        let fields = &m.structs[*si as usize].fields;
        let mut out: Vec<Option<ExprId>> = vec![None; fields.len()];
        for (k, v) in vals.into_iter().enumerate() {
            if let Some(slot) = ix.get(k).and_then(|&i| out.get_mut(i as usize)) {
                *slot = Some(v);
            }
        }
        out.into_iter()
            .zip(fields)
            .map(|(v, fd)| v.unwrap_or_else(|| f.expr(ExprKind::Construct(Vec::new()), fd.ty)))
            .collect()
    }
}

pub fn lower_wgsl_module(
    checked: &CheckedWgslModule,
    entry_point: Option<&str>,
    allow_f16: bool,
    limits: &ShaderCompileLimits,
) -> Result<(IrModule, VaryingSampling), GpuError> {
    // Pick entry point(s)
    let mut vs_ep: Option<&WgslFnDecl> = None;
    let mut fs_ep: Option<&WgslFnDecl> = None;
    let mut cs_ep: Option<&WgslFnDecl> = None;
    let mut cs_wg = [1u32, 1, 1];

    for ep in &checked.reflection.entry_points {
        let f = checked.ast.functions.iter().find(|f| f.name == ep.name).unwrap();
        if let Some(wanted) = entry_point {
            if ep.name != wanted {
                continue;
            }
        }
        if ep.stage == GpuShaderStage::COMPUTE && cs_ep.is_none() {
            cs_ep = Some(f);
            cs_wg = ep.workgroup_size;
        } else if ep.stage == GpuShaderStage::VERTEX && vs_ep.is_none() {
            vs_ep = Some(f);
        } else if ep.stage == GpuShaderStage::FRAGMENT && fs_ep.is_none() {
            fs_ep = Some(f);
        }
    }

    let is_compute = if entry_point.is_some() {
        cs_ep.is_some()
    } else {
        cs_ep.is_some() && vs_ep.is_none() && fs_ep.is_none()
    };
    let mut entries = Vec::new();
    if is_compute {
        entries.push((IrStage::Compute, cs_ep.unwrap()));
    } else {
        if entry_point.is_some() && vs_ep.is_none() && fs_ep.is_none() {
            return Err(GpuError::ShaderCompile(
                "WGSL module has no matching @vertex, @fragment, or @compute entry point".into(),
            ));
        }
        entries.extend(vs_ep.map(|f| (IrStage::Vertex, f)));
        entries.extend(fs_ep.map(|f| (IrStage::Fragment, f)));
    }
    let part = LinkPart { checked, entries, prefix: "", workgroup: cs_wg };
    let (ir, layout) = link_wgsl(&[part], allow_f16, false, limits)?;
    Ok((ir, layout.sampling))
}

/// Lowers the body of helper function `fid`, pre-registered by the linker.
pub(super) fn lower_helper_body(
    m: &mut IrModule,
    env: &WgslLowerEnv<'_>,
    fid: FuncId,
    func: &WgslFnDecl,
) -> Result<(), GpuError> {
    let mut ir_f = std::mem::replace(&mut m.functions[fid as usize], IrFunction::new(String::new(), TY_VOID));
    let mut scopes = vec![HashMap::new()];
    for (pi, p) in func.params.iter().enumerate() {
        scopes[0].insert(
            p.name.clone(),
            WVar::Param(pi as u32, ir_f.params[pi].ty, ir_f.params[pi].inout),
        );
    }
    let mut privates = HashMap::new();
    for (k, &name) in env.fn_privates.get(func.name.as_str()).into_iter().flatten().enumerate() {
        let k = func.params.len() + k;
        privates.insert(name, WVar::Param(k as u32, ir_f.params[k].ty, true));
    }
    let mut lc = WgslCtx::new(m, &mut ir_f, env, scopes, Vec::new(), None);
    lc.privates = privates;
    for s in &func.body {
        lc.lower_stmt(s)?;
    }
    ir_f.body = lc.finish()?;
    m.functions[fid as usize] = ir_f;
    Ok(())
}

pub(super) fn lower_compute_entry(m: &mut IrModule, env: &WgslLowerEnv<'_>, func: &WgslFnDecl) -> Result<(), GpuError> {
    let mut ir_f = IrFunction::new("kernel_main".to_string(), TY_VOID);
    let mut scopes = vec![HashMap::new()];
    let mut stmts = Vec::new();
    for p in &func.params {
        let wt = resolve_wgsl_type(&p.ty, &env.checked.aliases, &env.checked.struct_map, &env.checked.consts)?;
        let ty = wgsl_to_ir_ty(m, &wt, env.struct_tys, env.allow_f16);
        let lid = ir_f.local(shader_ident_id(&p.name), 0, ty, false, LocalKind::User);
        let init = if let Some(bi) = p.attrs.iter().find_map(WgslAttr::builtin_name) {
            emit_compute_builtin(&mut ir_f, env, bi, m.workgroup)?
        } else if let WgslType::Struct(si) = wt {
            let mut vals = Vec::new();
            for field in &env.checked.structs[si].fields {
                let bi = field.builtin.as_deref().ok_or_else(|| GpuError::ShaderCompile("expected a compute builtin".into()))?;
                vals.push(emit_compute_builtin(&mut ir_f, env, bi, m.workgroup)?);
            }
            let vals = env.ir_struct_args(m, &mut ir_f, ty, vals);
            ir_f.expr(ExprKind::Construct(vals), ty)
        } else {
            NO_EXPR
        };
        stmts.push(Stmt::Local(lid, init));
        scopes[0].insert(p.name.clone(), WVar::Local(lid, ty));
    }
    zero_workgroup_vars(m, env, &mut ir_f, &mut stmts);

    let mut lc = WgslCtx::new(m, &mut ir_f, env, scopes, stmts, None);
    lc.initialize_private_vars()?;
    for s in &func.body {
        lc.lower_stmt(s)?;
    }
    ir_f.body = lc.finish()?;
    ir_f.entry = Some(IrEntry { stage: IrStage::Compute, inputs: Vec::new(), outputs: Vec::new() });
    m.functions.push(ir_f);
    Ok(())
}

/// WebGPU zero-initialises workgroup memory: the workgroup's invocations clear the entry's
/// workgroup arrays together (invocation `i` the elements `i`, `i + size`, ...), then meet at a
/// barrier before the entry's body runs.
fn zero_workgroup_vars(m: &mut IrModule, env: &WgslLowerEnv<'_>, f: &mut IrFunction, stmts: &mut Vec<Stmt>) {
    let mut arrays: Vec<GlobalId> = env.vars.workgroup_vars.values().map(|&(g, _, _)| g)
        .chain(env.vars.storage_bufs.values().filter(|(b, _)| b.words_global.is_none() && b.words_ubo_field.is_none()).map(|(b, _)| b.global))
        .collect();
    if arrays.is_empty() {
        return;
    }
    arrays.sort_unstable();
    let size = m.workgroup.iter().fold(1u32, |a, &d| a.saturating_mul(d.max(1)));
    let lix = f.expr(ExprKind::Builtin(Builtin::LocalIndex, Vec::new()), TY_U32);
    let first = f.local(shader_ident_id("wz_first"), 0, TY_U32, false, LocalKind::Temp);
    stmts.push(Stmt::Local(first, lix));
    for g in arrays {
        let IrTy::Array(elem, len) = *m.get(m.globals[g as usize].ty) else { continue };
        let zero = match *m.get(elem) {
            IrTy::Vec(n, s) => {
                let lanes = (0..n).map(|_| zero_scalar(f, s)).collect();
                f.expr(ExprKind::Construct(lanes), elem)
            }
            _ => zero_scalar(f, m.scalar_of(elem).unwrap_or(IrScalar::U32)),
        };
        // Round `k` clears element `first + k * size` while it lies in the array.
        let k = f.local(shader_ident_id("wz_k"), 0, TY_U32, true, LocalKind::Guard);
        let (k_e, first_e) = (f.expr(ExprKind::Local(k), TY_U32), f.expr(ExprKind::Local(first), TY_U32));
        let size_e = f.expr(ExprKind::Lit(IrLit::U32(size)), TY_U32);
        let step = f.expr(ExprKind::Binary(BinOp::Mul, k_e, size_e), TY_U32);
        let i = f.expr(ExprKind::Binary(BinOp::Add, first_e, step), TY_U32);
        let len_e = f.expr(ExprKind::Lit(IrLit::U32(len)), TY_U32);
        let inside = f.expr(ExprKind::Binary(BinOp::Lt, i, len_e), TY_BOOL);
        let array = f.expr(ExprKind::Global(g), m.globals[g as usize].ty);
        let place = f.expr(ExprKind::Index(array, i), elem);
        let (start, end) = (f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32), f.expr(ExprKind::Lit(IrLit::U32(len.div_ceil(size))), TY_U32));
        stmts.push(Stmt::For(k, start, end, vec![Stmt::If(inside, vec![Stmt::Assign(place, zero)], Vec::new())]));
    }
    stmts.push(Stmt::Expr(f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID)));
}

/// The zero of scalar `s` (an f16 zero is a converted f32 zero).
fn zero_scalar(f: &mut IrFunction, s: IrScalar) -> ExprId {
    match s {
        IrScalar::I32 => f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32),
        IrScalar::F32 => f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32),
        IrScalar::F16 => {
            let z = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
            f.expr(ExprKind::Convert(z), TY_F16)
        }
        _ => f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32),
    }
}

fn emit_compute_builtin(f: &mut IrFunction, env: &WgslLowerEnv<'_>, name: &str, workgroup: [u32; 3]) -> Result<ExprId, GpuError> {
    let op = match name {
        "workgroup_index" | "global_invocation_index" => {
            // Row-major in the group grid or the entire invocation grid. Only
            // the latter's row and plane strides include workgroup dimensions.
            let global = name == "global_invocation_index";
            let id = if global { Builtin::GlobalId } else { Builtin::GroupId };
            let pos = f.expr(ExprKind::Builtin(id, Vec::new()), env.vec3u);
            let groups = f.expr(ExprKind::Builtin(Builtin::GroupCount, Vec::new()), env.vec3u);
            let [x, y, z] = [0, 1, 2].map(|i| f.expr(ExprKind::Swizzle(pos, [i, 0, 0, 0], 1), TY_U32));
            let [width, height] = [0, 1].map(|i| {
                let count = f.expr(ExprKind::Swizzle(groups, [i, 0, 0, 0], 1), TY_U32);
                if !global || workgroup[i as usize] == 1 { return count; }
                let n = f.expr(ExprKind::Lit(IrLit::U32(workgroup[i as usize])), TY_U32);
                f.expr(ExprKind::Binary(BinOp::Mul, count, n), TY_U32)
            });
            let plane = f.expr(ExprKind::Binary(BinOp::Mul, height, z), TY_U32);
            let row = f.expr(ExprKind::Binary(BinOp::Add, y, plane), TY_U32);
            let offset = f.expr(ExprKind::Binary(BinOp::Mul, width, row), TY_U32);
            return Ok(f.expr(ExprKind::Binary(BinOp::Add, x, offset), TY_U32));
        }
        "global_invocation_id" => Builtin::GlobalId,
        "local_invocation_id" => Builtin::LocalId,
        "workgroup_id" => Builtin::GroupId,
        "num_workgroups" => Builtin::GroupCount,
        "local_invocation_index" => Builtin::LocalIndex,
        "subgroup_invocation_id" => Builtin::SubgroupLane,
        "subgroup_size" => Builtin::SubgroupSize,
        _ => return Err(GpuError::ShaderCompile(format!("unknown compute input '{name}'"))),
    };
    let rty = if matches!(op, Builtin::LocalIndex | Builtin::SubgroupLane | Builtin::SubgroupSize) {
        TY_U32
    } else {
        env.vec3u
    };
    Ok(f.expr(ExprKind::Builtin(op, Vec::new()), rty))
}

struct EntryRetMap {
    /// For struct returns: field index -> EntryOut index. For scalar/vec returns: `None` -> EntryOut(0).
    field_to_out: Option<Vec<u32>>,
    out_tys: Vec<TyId>,
    /// The EntryOut the fragment depth goes to.
    depth_out: Option<u32>,
}

fn set_interpolation(m: &mut IrModule, sampling: Option<&mut VaryingSampling>, binding: IrIoBinding, ty: TyId, attrs: &[WgslAttr]) {
    let IrIoBinding::Location(loc) = binding else { return };
    if matches!(m.scalar_of(ty), Some(IrScalar::I32 | IrScalar::U32)) {
        m.set_location_interp(loc, IrInterp::Flat);
        return;
    }
    for attr in attrs {
        let WgslAttr::Interpolate(mode, sample) = attr else { continue };
        m.set_location_interp(loc, match mode.as_str() {
            "flat" => IrInterp::Flat,
            "linear" => IrInterp::Linear,
            _ => IrInterp::Perspective,
        });
        // Only a fragment input can require per-sample execution. The vertex entry
        // may also have outputs that the selected fragment entry does not consume.
        let Some(point) = sampling.and_then(|s| s.get_mut(loc as usize)) else { return };
        *point = match sample.as_deref() {
            Some("centroid") => Sampling::Centroid,
            Some("sample") => Sampling::Sample,
            _ => Sampling::Center,
        };
        return;
    }
}

pub(super) fn lower_render_entry(
    m: &mut IrModule,
    env: &WgslLowerEnv<'_>,
    func: &WgslFnDecl,
    stage: IrStage,
    sampling: &mut VaryingSampling,
) -> Result<(), GpuError> {
    let entry_name = if stage == IrStage::Vertex { "vertex_main" } else { "fragment_main" };
    let mut ir_f = IrFunction::new(entry_name.to_string(), TY_VOID);
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut scopes = vec![HashMap::new()];
    let mut stmts = Vec::new();

    // Inputs from params (plain annotated params OR struct params)
    for p in &func.params {
        let wt = resolve_wgsl_type(&p.ty, &env.checked.aliases, &env.checked.struct_map, &env.checked.consts)?;
        let ty = wgsl_to_ir_ty(m, &wt, env.struct_tys, env.allow_f16);
        let lid = ir_f.local(shader_ident_id(&p.name), 0, ty, false, LocalKind::User);
        if let WgslType::Struct(si) = wt {
            let mut vals = Vec::new();
            for (field, decl) in env.checked.structs[si].fields.iter().zip(&env.checked.ast.structs[si].fields) {
                let fty = wgsl_to_ir_ty(m, &field.ty, env.struct_tys, env.allow_f16);
                let binding = attrs_to_io_binding(stage, field.location, &decl.attrs)?;
                if stage == IrStage::Fragment {
                    set_interpolation(m, Some(sampling), binding, fty, &decl.attrs);
                }
                let idx = inputs.len() as u32;
                let io_name = wgsl_io_name(stage, true, binding, &field.name);
                inputs.push(IrEntryIo { name: io_name, ty: fty, binding });
                vals.push(ir_f.expr(ExprKind::EntryIn(idx), fty));
            }
            let vals = env.ir_struct_args(m, &mut ir_f, ty, vals);
            let init = ir_f.expr(ExprKind::Construct(vals), ty);
            stmts.push(Stmt::Local(lid, init));
        } else {
            let loc = p.attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None });
            let binding = attrs_to_io_binding(stage, loc, &p.attrs)?;
            if stage == IrStage::Fragment {
                set_interpolation(m, Some(sampling), binding, ty, &p.attrs);
            }
            let idx = inputs.len() as u32;
            let io_name = wgsl_io_name(stage, true, binding, &p.name);
            inputs.push(IrEntryIo { name: io_name, ty, binding });
            let init = ir_f.expr(ExprKind::EntryIn(idx), ty);
            stmts.push(Stmt::Local(lid, init));
        }
        scopes[0].insert(p.name.clone(), WVar::Local(lid, ty));
    }

    // Sample-rate shading can supply the native sample's coordinates. WGSL
    // position.xy always denotes the pixel centre, even for a sample input.
    if stage == IrStage::Fragment && (sampling.contains(&Sampling::Sample)
        || inputs.iter().any(|io| io.binding == IrIoBinding::Location(SAMPLE_INDEX_LOCATION)))
    {
        let position = ir_f.exprs.iter().enumerate().find_map(|(i, e)| match e.kind {
            ExprKind::EntryIn(slot) if inputs[slot as usize].binding == IrIoBinding::Builtin(IrBuiltinIo::Position) => Some((i, slot)),
            _ => None,
        });
        if let Some((i, slot)) = position {
            let raw = ir_f.expr(ExprKind::EntryIn(slot), env.vec4f);
            let xy = ir_f.expr(ExprKind::Swizzle(raw, [0, 1, 0, 0], 2), env.vec2f);
            let pixel = ir_f.expr(ExprKind::Builtin(Builtin::Floor, vec![xy]), env.vec2f);
            let half = ir_f.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
            let offset = ir_f.expr(ExprKind::Construct(vec![half]), env.vec2f);
            let centre = ir_f.expr(ExprKind::Binary(BinOp::Add, pixel, offset), env.vec2f);
            let zw = ir_f.expr(ExprKind::Swizzle(raw, [2, 3, 0, 0], 2), env.vec2f);
            ir_f.exprs[i].kind = ExprKind::Construct(vec![centre, zw]);
        }
    }

    // Outputs from return type (plain annotated return OR struct return)
    let mut out_tys = Vec::new();
    let field_to_out = if let Some(rt) = &func.ret_ty {
        let wt = resolve_wgsl_type(rt, &env.checked.aliases, &env.checked.struct_map, &env.checked.consts)?;
        if let WgslType::Struct(si) = wt {
            let mut map = Vec::new();
            for (field, decl) in env.checked.structs[si].fields.iter().zip(&env.checked.ast.structs[si].fields) {
                let fty = wgsl_to_ir_ty(m, &field.ty, env.struct_tys, env.allow_f16);
                let binding = attrs_to_io_binding(stage, field.location, &decl.attrs)?;
                if stage == IrStage::Vertex {
                    set_interpolation(m, None, binding, fty, &decl.attrs);
                }
                let idx = outputs.len() as u32;
                let io_name = wgsl_io_name(stage, false, binding, &field.name);
                outputs.push(IrEntryIo { name: io_name, ty: fty, binding });
                out_tys.push(fty);
                map.push(idx);
            }
            Some(map)
        } else {
            let fty = wgsl_to_ir_ty(m, &wt, env.struct_tys, env.allow_f16);
            let loc = func.ret_attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None });
            let binding = attrs_to_io_binding(stage, loc, &func.ret_attrs)?;
            if stage == IrStage::Vertex {
                set_interpolation(m, None, binding, fty, &func.ret_attrs);
            }
            let io_name = wgsl_io_name(stage, false, binding, "out");
            outputs.push(IrEntryIo { name: io_name, ty: fty, binding });
            out_tys.push(fty);
            None
        }
    } else {
        None
    };

    // Initialize private globals if any
    let depth_out = outputs.iter().position(|o| matches!(o.binding,
        IrIoBinding::Builtin(IrBuiltinIo::FragDepth | IrBuiltinIo::FragDepthGreater | IrBuiltinIo::FragDepthLess)
    )).map(|i| i as u32);
    let ret = if !out_tys.is_empty() { Some(EntryRetMap { field_to_out, out_tys, depth_out }) } else { None };
    let mut lc = WgslCtx::new(m, &mut ir_f, env, scopes, stmts, ret);
    lc.initialize_private_vars()?;
    for s in &func.body {
        lc.lower_stmt(s)?;
    }
    ir_f.body = lc.finish()?;
    ir_f.entry = Some(IrEntry { stage, inputs, outputs });
    m.functions.push(ir_f);
    Ok(())
}

fn wgsl_io_name(stage: IrStage, is_input: bool, binding: IrIoBinding, raw: &str) -> String {
    match binding {
        IrIoBinding::Builtin(IrBuiltinIo::Position) => "position".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) => "vertex_index".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) => "instance_index".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::FrontFacing) => "front_facing".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::PointSize) => "point_size".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::PointCoord) => "point_coord".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepth | IrBuiltinIo::FragDepthGreater | IrBuiltinIo::FragDepthLess) => "frag_depth".to_string(),
        IrIoBinding::Builtin(IrBuiltinIo::ViewIndex) => "view_index".to_string(),
        IrIoBinding::Location(SAMPLE_MASK_LOCATION) => "sample_mask".to_string(),
        IrIoBinding::Location(SAMPLE_INDEX_LOCATION) => "sample_index".to_string(),
        IrIoBinding::Location(loc) => match (stage, is_input) {
            (IrStage::Vertex, true) => format!("in_loc{loc}_{raw}"),
            (IrStage::Vertex, false) | (IrStage::Fragment, true) => format!("v_loc{loc}"),
            (IrStage::Fragment, false) => format!("fb_{loc}"),
            _ => format!("io_{loc}_{raw}"),
        },
    }
}

fn attrs_to_io_binding(stage: IrStage, location: Option<u32>, attrs: &[WgslAttr]) -> Result<IrIoBinding, GpuError> {
    let Some(WgslAttr::Builtin(name, depth)) = attrs.iter().find(|a| matches!(a, WgslAttr::Builtin(..))) else {
        return Ok(IrIoBinding::Location(location.unwrap_or(0)));
    };
    Ok(match (name.as_str(), stage) {
        ("position", _) => IrIoBinding::Builtin(IrBuiltinIo::Position),
        ("vertex_index", IrStage::Vertex) => IrIoBinding::Builtin(IrBuiltinIo::VertexIndex),
        ("instance_index", IrStage::Vertex) => IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex),
        ("front_facing", IrStage::Fragment) => IrIoBinding::Builtin(IrBuiltinIo::FrontFacing),
        ("frag_depth", IrStage::Fragment) => IrIoBinding::Builtin(match depth {
            Some(WgslDepthMode::Greater) => IrBuiltinIo::FragDepthGreater,
            Some(WgslDepthMode::Less) => IrBuiltinIo::FragDepthLess,
            None => IrBuiltinIo::FragDepth,
        }),
        ("sample_mask", IrStage::Fragment) => IrIoBinding::Location(SAMPLE_MASK_LOCATION),
        ("sample_index", IrStage::Fragment) => IrIoBinding::Location(SAMPLE_INDEX_LOCATION),
        _ => return Err(GpuError::ShaderCompile(format!("@builtin({name}) is no input or output of this stage"))),
    })
}

#[derive(Clone, Copy)]
pub(super) enum WVar {
    Local(LocalId, TyId),
    Param(u32, TyId, bool),
    /// A function-scope `const`: index into `WgslCtx::const_vals`.
    Const(u32),
}

pub(super) struct StoragePath {
    pub(super) binding: StorageBufBinding,
    pub(super) byte_off: ExprId,
    pub(super) ty: WgslType,
}

pub(super) struct WgslCtx<'a, 'b> {
    pub(super) m: &'a mut IrModule,
    pub(super) f: &'a mut IrFunction,
    pub(super) env: &'a WgslLowerEnv<'b>,
    pub(super) scopes: Vec<HashMap<String, WVar>>,
    /// The module's private variables held by this entry point or passed to this helper.
    pub(super) privates: HashMap<&'a str, WVar>,
    pub(super) stmts: Vec<Stmt>,
    entry_ret_outputs: Option<EntryRetMap>,
    /// The values of the function-scope `const`s folded so far (`WVar::Const`), and the
    /// scalars they hold.
    pub(super) const_vals: Vec<crate::wgsl_const::CVal>,
    pub(super) const_leaves: usize,
    /// Module `const`s being lowered inline (see `module_const_expr`).
    pub(super) inline_consts: Vec<String>,
    /// The first abstract literal converted to a type it does not fit (see `coerce`).
    pub(super) deferred: Option<GpuError>,
    /// The abstract values behind the composites lowered to their default types.
    pub(super) abstracts: HashMap<ExprId, CVal>,
}

impl<'a, 'b> WgslCtx<'a, 'b> {
    fn new(
        m: &'a mut IrModule,
        f: &'a mut IrFunction,
        env: &'a WgslLowerEnv<'b>,
        scopes: Vec<HashMap<String, WVar>>,
        stmts: Vec<Stmt>,
        entry_ret_outputs: Option<EntryRetMap>,
    ) -> Self {
        Self {
            m,
            f,
            env,
            scopes,
            privates: HashMap::new(),
            stmts,
            entry_ret_outputs,
            const_vals: Vec::new(),
            const_leaves: 0,
            inline_consts: Vec::new(),
            deferred: None,
            abstracts: HashMap::new(),
        }
    }

    /// The lowered body, or the shader-creation error `coerce` deferred.
    fn initialize_private_vars(&mut self) -> Result<(), GpuError> {
        if self.env.vars.private_vars.is_empty() { return Ok(()); }
        let env = self.env;
        for g in &env.checked.globals {
            let Some(&(var, ty)) = self.env.vars.private_vars.get(g.name.as_str()) else { continue };
            let init = if let Some(expr) = &g.init {
                let v = self.lower_expr(expr)?;
                self.coerce(v, ty)
            } else {
                NO_EXPR
            };
            if let PrivateVar::Global(pg) = var {
                if init != NO_EXPR {
                    let dst = self.f.expr(ExprKind::Global(pg), ty);
                    self.stmts.push(Stmt::Assign(dst, init));
                }
            } else {
                let local = self.f.local(shader_ident_id(&g.name), 0, ty, true, LocalKind::User);
                self.stmts.push(Stmt::Local(local, init));
                self.privates.insert(&g.name, WVar::Local(local, ty));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<Stmt>, GpuError> {
        match self.deferred {
            Some(e) => Err(e),
            None => Ok(self.stmts),
        }
    }

    pub(super) fn lookup_var(&self, name: &str) -> Option<WVar> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name)).copied()
    }

    fn lower_block(&mut self, list: &[WgslStmt]) -> Result<Vec<Stmt>, GpuError> {
        let saved = std::mem::take(&mut self.stmts);
        self.scopes.push(HashMap::new());
        let res = list.iter().try_for_each(|stmt| self.lower_stmt(stmt));
        self.scopes.pop();
        let body = std::mem::replace(&mut self.stmts, saved);
        res?;
        Ok(body)
    }

    fn initializer(&mut self, value: ExprId, ty: TyId) -> Result<ExprId, GpuError> {
        // A concrete unsigned value cannot implicitly change type or splat
        // into a vector. Abstract integers can still materialize as u32.
        if self.f.ty_of(value) == TY_U32 && ty != TY_U32 {
            return Err(GpuError::ShaderCompile(format!("u32 initializer for {:?}", self.m.get(ty))));
        }
        Ok(self.coerce(value, ty))
    }

    fn lower_loop(
        &mut self, cond: Option<&WgslExpr>, body: &[WgslStmt], update: Option<&WgslStmt>,
    ) -> Result<(), GpuError> {
        let saved = std::mem::take(&mut self.stmts);
        if let Some(cond) = cond {
            let value = self.lower_expr(cond)?;
            let test = self.coerce(value, TY_BOOL);
            self.stmts.push(break_unless(self.f, test));
        }
        let body = self.lower_block(body)?;
        let head = std::mem::take(&mut self.stmts);
        if let Some(update) = update {
            self.lower_stmt(update)?;
        }
        let step = std::mem::replace(&mut self.stmts, saved);
        self.stmts.push(loop_stmt(head, body, step));
        Ok(())
    }

    fn lower_stmt(&mut self, stmt: &WgslStmt) -> Result<(), GpuError> {
        match stmt {
            WgslStmt::Block(b) => {
                let inner = self.lower_block(b)?;
                self.stmts.extend(inner);
            }
            WgslStmt::Const { name, ty, init } if self.try_const_decl(name, ty.as_ref(), init)? => {}
            WgslStmt::Let { name, ty, init } | WgslStmt::Const { name, ty, init } => {
                let val = self.lower_expr(init)?;
                let target_ty = match ty {
                    Some(te) => {
                        let wt = resolve_wgsl_type(te, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                        wgsl_to_ir_ty(self.m, &wt, self.env.struct_tys, self.env.allow_f16)
                    }
                    None => self.concretize_ty(self.f.ty_of(val)),
                };
                let val = self.initializer(val, target_ty)?;
                let lid = self.f.local(shader_ident_id(name), 0, target_ty, false, LocalKind::User);
                self.scopes.last_mut().unwrap().insert(name.clone(), WVar::Local(lid, target_ty));
                self.stmts.push(Stmt::Local(lid, val));
            }
            WgslStmt::Var { name, ty, init, .. } => {
                let init_val = match init {
                    Some(e) => Some(self.lower_expr(e)?),
                    None => None,
                };
                let target_ty = match ty {
                    Some(te) => {
                        let wt = resolve_wgsl_type(te, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                        wgsl_to_ir_ty(self.m, &wt, self.env.struct_tys, self.env.allow_f16)
                    }
                    None => init_val.map_or(TY_F32, |v| self.concretize_ty(self.f.ty_of(v))),
                };
                let init_expr = match init_val {
                    Some(v) => self.initializer(v, target_ty)?,
                    None => NO_EXPR,
                };
                let lid = self.f.local(shader_ident_id(name), 0, target_ty, true, LocalKind::User);
                self.scopes.last_mut().unwrap().insert(name.clone(), WVar::Local(lid, target_ty));
                self.stmts.push(Stmt::Local(lid, init_expr));
            }
            // A phony assignment marks its resources used; without an effect it evaluates nothing.
            WgslStmt::PhonyAssign(e) if self.effect_free(e) => self.lower_phony(e)?,
            // The checker has evaluated it.
            WgslStmt::ConstAssert(_) => {}
            WgslStmt::Expr(WgslExpr { kind: WgslExprKind::Call { callee, .. }, .. })
                if (callee == "dot" || Packed4x8::builtin(callee).is_some()) && !self.env.fn_map.contains_key(callee.as_str()) =>
            {
                return Err(GpuError::ShaderCompile(format!("result of '{callee}' must be used")));
            }
            WgslStmt::PhonyAssign(e) | WgslStmt::Expr(e) => {
                let id = self.lower_expr(e)?;
                if matches!(stmt, WgslStmt::Expr(_))
                    && matches!(self.f.exprs[id as usize].kind, ExprKind::Builtin(Builtin::TextureNumLayers | Builtin::TextureNumLevels, _))
                {
                    return Err(GpuError::ShaderCompile("a texture count must be used".into()));
                }
                if !matches!(self.f.exprs[id as usize].kind, ExprKind::Nop) {
                    self.stmts.push(Stmt::Expr(id));
                }
            }
            WgslStmt::IncDec { target, is_inc } => {
                let op = if *is_inc { WgslAssignOp::Add } else { WgslAssignOp::Sub };
                let one = WgslExpr { kind: WgslExprKind::AbstractInt(1), span: target.span };
                self.lower_assign(target, op, &one)?;
            }
            WgslStmt::Assign { lhs, op, rhs } => self.lower_assign(lhs, *op, rhs)?,
            WgslStmt::If { cond, then_body, else_body } => {
                let c = self.lower_expr(cond)?;
                let c = self.coerce(c, TY_BOOL);
                let tb = self.lower_block(then_body)?;
                let eb = if else_body.is_empty() { Vec::new() } else { self.lower_block(else_body)? };
                self.stmts.push(Stmt::If(c, tb, eb));
            }
            WgslStmt::Switch { expr, cases } => {
                let val = self.lower_expr(expr)?;
                let ty = self.concretize_ty(self.f.ty_of(val));
                let val = self.coerce(val, ty);
                let scr = self.f.local(shader_ident_id("sw"), 0, ty, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(scr, val));
                // The arms run in a loop of one round, which a `break` leaves.
                let skip = self.f.local(shader_ident_id("sk"), 0, TY_BOOL, true, LocalKind::Temp);
                let mut skips = false;
                let mut lbody = Vec::new();
                let mut def_body = Vec::new();
                for c in cases {
                    let mut cbody = self.lower_block(&c.body)?;
                    skips |= continue_after(&mut cbody, self.f, skip);
                    // The other cases come first: what is left goes to the default.
                    if c.is_default {
                        def_body = cbody;
                    } else {
                        let mut matches = Vec::with_capacity(c.selectors.len());
                        for sel in &c.selectors {
                            let sv = self.lower_expr(sel)?;
                            let sv = self.coerce(sv, ty);
                            let lv = self.f.expr(ExprKind::Local(scr), ty);
                            matches.push(self.f.expr(ExprKind::Binary(BinOp::Eq, lv, sv), TY_BOOL));
                        }
                        if let Some(cond) = any_of(self.f, matches) {
                            let mut arm = cbody;
                            arm.push(Stmt::Break);
                            lbody.push(Stmt::If(cond, arm, Vec::new()));
                        }
                    }
                }
                lbody.extend(def_body);
                lbody.push(Stmt::Break);
                if skips {
                    let no = self.f.expr(ExprKind::Lit(IrLit::Bool(false)), TY_BOOL);
                    self.stmts.push(Stmt::Local(skip, no));
                }
                self.stmts.push(Stmt::Loop(lbody));
                if skips {
                    let skip = self.f.expr(ExprKind::Local(skip), TY_BOOL);
                    self.stmts.push(Stmt::If(skip, vec![Stmt::Continue], Vec::new()));
                }
            }
            WgslStmt::For { init, cond, update, body } => {
                self.scopes.push(HashMap::new());
                if let Some(i) = init { self.lower_stmt(i)?; }
                self.lower_loop(cond.as_ref(), body, update.as_deref())?;
                self.scopes.pop();
            }
            WgslStmt::While { cond, body } => self.lower_loop(Some(cond), body, None)?,
            WgslStmt::Loop { body, continuing, break_if } => {
                // The continuing block sees the body's declarations, `break if` the block's.
                let saved = std::mem::take(&mut self.stmts);
                self.scopes.push(HashMap::new());
                for s in body { self.lower_stmt(s)?; }
                let body = std::mem::take(&mut self.stmts);
                self.scopes.push(HashMap::new());
                for s in continuing { self.lower_stmt(s)?; }
                if let Some(bi) = break_if {
                    let c = self.lower_expr(bi)?;
                    let c = self.coerce(c, TY_BOOL);
                    self.stmts.push(Stmt::If(c, vec![Stmt::Break], Vec::new()));
                }
                self.scopes.truncate(self.scopes.len() - 2);
                let step = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(loop_stmt(Vec::new(), body, step));
            }
            WgslStmt::Break => self.stmts.push(Stmt::Break),
            WgslStmt::Continue => self.stmts.push(Stmt::Continue),
            WgslStmt::Discard => self.stmts.push(Stmt::Discard),
            WgslStmt::Return(expr) => {
                if let Some(e) = expr {
                    let mut val = self.lower_expr(e)?;
                    // An entry point's results are read one by one.
                    if self.entry_ret_outputs.is_some() && !self.effect_free(e) { val = self.hold(val); }
                    if let Some(ret_map) = &self.entry_ret_outputs {
                        if let Some(field_map) = &ret_map.field_to_out {
                            let vty = self.f.ty_of(val);
                            for (fi, &out_idx) in field_map.iter().enumerate() {
                                let oty = ret_map.out_tys[out_idx as usize];
                                let fv = self.f.expr(ExprKind::Field(val, self.env.ir_field(self.m, vty, fi)), oty);
                                let fv = if ret_map.depth_out == Some(out_idx) { self.env.in_depth_range(self.f, fv) } else { fv };
                                let dst = self.f.expr(ExprKind::EntryOut(out_idx), oty);
                                self.stmts.push(Stmt::Assign(dst, fv));
                            }
                        } else {
                            let (oty, depth) = (ret_map.out_tys[0], ret_map.depth_out.is_some());
                            let v = self.coerce(val, oty);
                            let v = if depth { self.env.in_depth_range(self.f, v) } else { v };
                            let dst = self.f.expr(ExprKind::EntryOut(0), oty);
                            self.stmts.push(Stmt::Assign(dst, v));
                        }
                        self.stmts.push(Stmt::Return(NO_EXPR));
                    } else {
                        let v = self.coerce(val, self.f.ret);
                        self.stmts.push(Stmt::Return(v));
                    }
                } else {
                    self.stmts.push(Stmt::Return(NO_EXPR));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn effect_free(&self, e: &WgslExpr) -> bool {
        wgsl_effect_free(e, &|n| self.env.fn_map.contains_key(n))
    }

    /// The type of `e` when it is a resource or a member, element or lane of one, checked as it
    /// goes (its indices lowered as phony reads): none when `e` is no such place.
    fn resource_place_ty(&mut self, e: &WgslExpr) -> Result<Option<WgslType>, GpuError> {
        let bad = |what: String| GpuError::ShaderCompile(format!("WGSL {what}"));
        Ok(Some(match &e.kind {
            WgslExprKind::Ident(n) if self.is_resource(n) => {
                let Some(g) = self.env.checked.globals.iter().find(|g| g.name == *n) else { return Ok(None) };
                g.ty.clone()
            }
            WgslExprKind::Unary(WgslUnaryOp::AddrOf | WgslUnaryOp::Deref, a) => return self.resource_place_ty(a),
            WgslExprKind::Index(base, idx) => {
                let Some(t) = self.resource_place_ty(base)? else { return Ok(None) };
                self.lower_phony(idx)?;
                match t {
                    WgslType::Array(elem, _) => *elem,
                    WgslType::Vec(_, s) => WgslType::Scalar(s),
                    WgslType::Mat(_, r, s) => WgslType::Vec(r, s),
                    _ => return Err(bad(format!("cannot index a value of type {t:?}"))),
                }
            }
            WgslExprKind::Field(base, field) => {
                let Some(t) = self.resource_place_ty(base)? else { return Ok(None) };
                match t {
                    WgslType::Struct(si) => self.env.checked.structs[si].fields.iter().find(|f| f.name == *field).map(|f| f.ty.clone())
                        .ok_or_else(|| bad(format!("struct has no member '.{field}'")))?,
                    WgslType::Vec(n, s) => match crate::lower::swizzle::<false>(field) {
                        Some((lanes, k)) if lanes[..k as usize].iter().all(|&l| l < n) => if k == 1 { WgslType::Scalar(s) } else { WgslType::Vec(k, s) },
                        _ => return Err(bad(format!("invalid swizzle '.{field}'"))),
                    },
                    _ => return Err(bad(format!("no member '.{field}' on a value of type {t:?}"))),
                }
            }
            _ => return Ok(None),
        }))
    }

    /// Whether `name` is a module resource (a binding), not shadowed by a local.
    fn is_resource(&self, name: &str) -> bool {
        self.lookup_var(name).is_none() && self.env.checked.globals.iter().any(|g| g.binding.is_some() && g.name == name)
    }

    /// Validate the declaration even if a phony assignment needs no image binding.
    pub(super) fn view_query(&self, name: &str, args: &[WgslExpr]) -> Result<Builtin, GpuError> {
        let invalid = || GpuError::ShaderCompile(format!("invalid texture arguments to '{name}'"));
        let [WgslExpr { kind: WgslExprKind::Ident(id), .. }] = args else { return Err(invalid()) };
        if self.lookup_var(id).is_some() { return Err(invalid()); }
        let g = self.env.checked.globals.iter().find(|g| g.name == *id).ok_or_else(invalid)?;
        match (name, &g.ty) {
            ("textureNumLevels", WgslType::Texture { kind: SampledTextureKind::Sampled, .. }) => Ok(Builtin::TextureNumLevels),
            ("textureNumLayers", WgslType::Texture { dim, .. } | WgslType::StorageTexture { dim, .. })
                if matches!(dim, GpuTextureViewDimension::D2Array | GpuTextureViewDimension::CubeArray) => Ok(Builtin::TextureNumLayers),
            _ => Err(invalid()),
        }
    }

    /// Lowers what an effect-free phony assignment reads, for its const-expression errors, and
    /// emits nothing. Resources it names stay out of the program (the layout keeps them), so
    /// an expression naming one lowers only its other parts.
    fn lower_phony(&mut self, e: &WgslExpr) -> Result<(), GpuError> {
        // An address reads nothing but its indices.
        if let WgslExprKind::Unary(WgslUnaryOp::AddrOf, place) = &e.kind {
            let mut place = &**place;
            loop {
                place = match &place.kind {
                    WgslExprKind::Field(base, _) => base,
                    WgslExprKind::Index(base, i) => {
                        self.lower_phony(i)?;
                        base
                    }
                    _ => return Ok(()),
                };
            }
        }
        if self.resource_place_ty(e)?.is_some() {
            return Ok(());
        }
        let mut idents = Vec::new();
        collect_wgsl_expr_idents(e, &mut idents);
        if !idents.iter().any(|id| self.is_resource(id)) {
            return self.lower_expr(e).map(|_| ());
        }
        match &e.kind {
            WgslExprKind::Call { callee, args } if matches!(callee.as_str(), "textureNumLevels" | "textureNumLayers") => {
                self.view_query(callee, args).map(|_| ())
            }
            WgslExprKind::Call { args, .. } | WgslExprKind::TypeCall { args, .. } => args.iter().try_for_each(|a| self.lower_phony(a)),
            WgslExprKind::Unary(_, a) | WgslExprKind::Bitcast { arg: a, .. } | WgslExprKind::Field(a, _) => self.lower_phony(a),
            WgslExprKind::Binary(_, a, b) | WgslExprKind::Index(a, b) => {
                self.lower_phony(a)?;
                self.lower_phony(b)
            }
            _ => Ok(()),
        }
    }

    fn lower_assign(&mut self, lhs: &WgslExpr, op: WgslAssignOp, rhs: &WgslExpr) -> Result<(), GpuError> {
        let binary = op.compound().map(WgslBinOp::ir);
        // Storage buffer write: clamped word-level store!
        if let Some(mut sp) = self.try_storage_path(lhs)? {
            // The reference is taken once, before the value: an index with effects runs once.
            let at = self.f.local(shader_ident_id("sa"), 0, TY_U32, false, LocalKind::Temp);
            self.stmts.push(Stmt::Local(at, sp.byte_off));
            sp.byte_off = self.f.expr(ExprKind::Local(at), TY_U32);
            // A right side with effects comes after the value it is combined with.
            let cur = if binary.is_some() && !self.effect_free(rhs) {
                let cur = self.load_storage_value(sp.binding, sp.byte_off, &sp.ty)?;
                Some(self.hold(cur))
            } else {
                None
            };
            let rv = self.lower_expr(rhs)?;
            let target_ty = wgsl_to_ir_ty(self.m, &sp.ty, self.env.struct_tys, self.env.allow_f16);
            let final_val = if let Some(bop) = binary {
                let cur = match cur {
                    Some(cur) => cur,
                    None => self.load_storage_value(sp.binding, sp.byte_off, &sp.ty)?,
                };
                self.check_right(bop, target_ty, rhs)?;
                let v = self.binary(bop, cur, rv);
                self.coerce(v, target_ty)
            } else {
                self.coerce(rv, target_ty)
            };
            // A value stored word by word is evaluated once.
            let final_val = match sp.ty {
                WgslType::Scalar(_) | WgslType::Atomic(_) => final_val,
                _ => {
                    let tmp = self.f.local(shader_ident_id("st"), 0, target_ty, false, LocalKind::Temp);
                    self.stmts.push(Stmt::Local(tmp, final_val));
                    self.f.expr(ExprKind::Local(tmp), target_ty)
                }
            };
            self.store_storage_value(sp.binding, sp.byte_off, &sp.ty, final_val)?;
            return Ok(());
        }
        if let Some(array) = self.workgroup_array(lhs) {
            let v = self.lower_expr(rhs)?;
            let v = self.coerce(v, self.f.ty_of(array));
            let v = self.hold(v);
            self.copy_elements(array, v);
            return Ok(());
        }
        let mut p = self.lower_expr(lhs)?;
        let pt = self.f.ty_of(p);
        let effects = !self.effect_free(rhs);
        if effects || !self.effect_free(lhs) {
            p = self.hold_place(p);
        }
        let cur = if binary.is_some() && effects { self.hold(p) } else { p };
        let rv = self.lower_expr(rhs)?;
        let value = if let Some(bop) = binary {
            self.check_right(bop, pt, rhs)?;
            if !effects {
                let v = if matches!(bop, BinOp::Shl | BinOp::Shr) { rv } else { self.coerce(rv, pt) };
                self.stmts.push(Stmt::CompoundAssign(p, bop, v));
                return Ok(());
            }
            self.binary(bop, cur, rv)
        } else {
            rv
        };
        let v = self.coerce(value, pt);
        self.stmts.push(Stmt::Assign(p, v));
        Ok(())
    }

}

/// Makes each `continue` of `arm` leave the switch instead, with `skip` set for after it. Whether
/// there was any.
fn continue_after(arm: &mut Vec<Stmt>, f: &mut IrFunction, skip: LocalId) -> bool {
    let mut any = false;
    for i in 0..arm.len() {
        match &mut arm[i] {
            Stmt::If(_, a, b) => any |= continue_after(a, f, skip) | continue_after(b, f, skip),
            Stmt::Continue => {
                // Nothing after it runs.
                arm.truncate(i);
                let (skip, yes) = (f.expr(ExprKind::Local(skip), TY_BOOL), f.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL));
                arm.extend([Stmt::Assign(skip, yes), Stmt::Break]);
                return true;
            }
            _ => {}
        }
    }
    any
}
