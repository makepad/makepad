#![forbid(unsafe_code)]

//! Lower checked WGSL 1.0 modules to `makepad_shader::shader_ir::IrModule` with
//! unified raw `array<u32>` bounds-clamped storage buffers, runtime `arrayLength`,
//! `override` specialization, atomics, barriers, and native WebGPU `[0, 1]` clip Z.

use std::collections::HashMap;

use makepad_shader::shader_ids::ShaderTypeId;
use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{GpuError, GpuShaderStage};

use crate::shader_ident_id;
use crate::wgsl_ast::*;
use crate::wgsl_check::*;
use crate::wgsl_lower_expr::{assign_to_binop, has_runtime_array_or_atomic, wgsl_to_ir_ty};

#[derive(Clone, Copy, Debug)]
pub(super) struct StorageBufBinding {
    pub(super) global: GlobalId,
    /// Compute: uniform global carrying word count. Render: field index in `bounds_ubo`.
    pub(super) words_global: Option<GlobalId>,
    pub(super) words_ubo_field: Option<u32>,
    pub(super) writable: bool,
}

#[derive(Clone)]
pub(super) struct WgslLowerEnv<'a> {
    pub(super) checked: &'a CheckedWgslModule,
    #[allow(dead_code)]
    pub(super) is_compute: bool,
    pub(super) allow_f16: bool,
    pub(super) struct_tys: Vec<TyId>,
    pub(super) cas_struct_u32: Option<TyId>,
    pub(super) cas_struct_i32: Option<TyId>,
    pub(super) bounds_ubo: Option<(GlobalId, TyId)>,
    pub(super) storage_bufs: HashMap<String, (StorageBufBinding, WgslType)>,
    pub(super) uniform_bufs: HashMap<String, (GlobalId, TyId, WgslType)>,
    pub(super) workgroup_vars: HashMap<String, (GlobalId, TyId, bool /* scalar wrapped */)>,
    pub(super) private_vars: HashMap<String, (GlobalId, TyId)>,
    pub(super) textures: HashMap<String, (GlobalId, TyId, TextureType, bool /* storage */)>,
    pub(super) samplers: HashMap<String, u32>,
    pub(super) fn_map: HashMap<String, (FuncId, Vec<(TyId, bool)>, TyId)>,
    pub(super) vec2f: TyId,
    pub(super) vec3f: TyId,
    pub(super) vec4f: TyId,
    pub(super) vec3u: TyId,
}

pub fn lower_wgsl_module(
    checked: &CheckedWgslModule,
    entry_point: Option<&str>,
    allow_f16: bool,
) -> Result<IrModule, GpuError> {
    let mut m = IrModule::new();
    m.dynamic_samplers = true;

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
    if is_compute {
        m.workgroup = cs_wg;
    } else if vs_ep.is_none() && fs_ep.is_none() {
        return Err(GpuError::ShaderCompile(
            "WGSL module has no matching @vertex, @fragment, or @compute entry point".into(),
        ));
    }

    let vec2f = m.vec_ty(2, IrScalar::F32);
    let vec3f = m.vec_ty(3, IrScalar::F32);
    let vec4f = m.vec_ty(4, IrScalar::F32);
    let vec3u = m.vec_ty(3, IrScalar::U32);
    let u32_arr_ty = m.ty(IrTy::Array(TY_U32, 0));

    // 1. Register non-runtime-array structs in IrModule
    let mut struct_tys = vec![TY_VOID; checked.structs.len()];
    for (i, s) in checked.structs.iter().enumerate() {
        if has_runtime_array_or_atomic(&WgslType::Struct(i), &checked.structs) {
            continue;
        }
        let idx = m.structs.len() as u32;
        m.structs.push(IrStruct {
            name: shader_ident_id(&s.name),
            synth: None,
            pod: ShaderTypeId::VOID,
            fields: Vec::new(),
        });
        struct_tys[i] = m.ty(IrTy::Struct(idx));
    }
    for (i, s) in checked.structs.iter().enumerate() {
        if struct_tys[i] == TY_VOID {
            continue;
        }
        let IrTy::Struct(ir_idx) = *m.get(struct_tys[i]) else { continue };
        let mut fields = Vec::with_capacity(s.fields.len());
        for f in &s.fields {
            fields.push(IrField {
                name: shader_ident_id(&f.name),
                ty: wgsl_to_ir_ty(&mut m, &f.ty, &struct_tys, allow_f16),
            });
        }
        m.structs[ir_idx as usize].fields = fields;
    }

    // Helper structs for atomicCompareExchangeWeak
    let cas_u32 = m.synthetic_struct(
        "MpAtomicCasU32",
        vec![
            IrField { name: shader_ident_id("old_value"), ty: TY_U32 },
            IrField { name: shader_ident_id("exchanged"), ty: TY_BOOL },
        ],
    );
    let cas_i32 = m.synthetic_struct(
        "MpAtomicCasI32",
        vec![
            IrField { name: shader_ident_id("old_value"), ty: TY_I32 },
            IrField { name: shader_ident_id("exchanged"), ty: TY_BOOL },
        ],
    );

    // 2. Register globals (deterministic order by (group, binding, name))
    let mut ordered_globals: Vec<&CheckedWgslGlobal> = checked.globals.iter().collect();
    ordered_globals.sort_by_key(|g| (g.group.unwrap_or(u32::MAX), g.binding.unwrap_or(u32::MAX)));

    let mut next_binding = 0u32;
    let mut next_sampler = 0u32;
    let mut storage_bufs = HashMap::new();
    let mut uniform_bufs = HashMap::new();
    let mut workgroup_vars = HashMap::new();
    let mut private_vars = HashMap::new();
    let mut textures = HashMap::new();
    let mut samplers = HashMap::new();

    // Count render storage buffers to decide if we need hidden MpWgpuBounds UBO
    let render_storage_count = if is_compute {
        0
    } else {
        ordered_globals
            .iter()
            .filter(|g| matches!(g.space, WgslAddrSpace::Storage { .. }))
            .count()
    };
    let bounds_ubo = if render_storage_count > 0 {
        let mut bfields = Vec::new();
        for k in 0..render_storage_count {
            bfields.push(IrField { name: shader_ident_id(&format!("wgpu_buf_words_{k}")), ty: TY_U32 });
        }
        let bty = m.synthetic_struct("MpWgpuBounds", bfields);
        let bg = m.global(IrGlobalKind::Io(IrIo::UniformBuffer), shader_ident_id("mp_wgpu_bounds"), bty);
        m.globals[bg as usize].binding = Some(next_binding);
        next_binding += 1;
        Some((bg, bty))
    } else {
        None
    };

    let mut storage_slot = 0u32;
    for g in ordered_globals {
        match (&g.space, &g.ty) {
            (WgslAddrSpace::Storage { read_write }, _) => {
                let writable = *read_write && is_compute;
                let sg = m.global(
                    IrGlobalKind::Io(IrIo::Storage(writable)),
                    shader_ident_id(&g.name),
                    u32_arr_ty,
                );
                m.globals[sg as usize].binding = Some(storage_slot);
                let (wg, wf) = if is_compute {
                    let ug = m.global(
                        IrGlobalKind::Io(IrIo::Uniform),
                        shader_ident_id(&format!("wgpu_buf_words_{storage_slot}")),
                        TY_U32,
                    );
                    (Some(ug), None)
                } else {
                    (None, Some(storage_slot))
                };
                storage_bufs.insert(
                    g.name.clone(),
                    (
                        StorageBufBinding {
                            global: sg,
                            words_global: wg,
                            words_ubo_field: wf,
                            writable,
                        },
                        g.ty.clone(),
                    ),
                );
                storage_slot += 1;
            }
            (WgslAddrSpace::Uniform, _) if is_compute => {
                // Compute uniform buffers lower cleanly to read-only raw array<u32> storage buffers (§3.2.3)!
                let sg = m.global(
                    IrGlobalKind::Io(IrIo::Storage(false)),
                    shader_ident_id(&g.name),
                    u32_arr_ty,
                );
                m.globals[sg as usize].binding = Some(storage_slot);
                let ug = m.global(
                    IrGlobalKind::Io(IrIo::Uniform),
                    shader_ident_id(&format!("wgpu_buf_words_{storage_slot}")),
                    TY_U32,
                );
                storage_bufs.insert(
                    g.name.clone(),
                    (
                        StorageBufBinding {
                            global: sg,
                            words_global: Some(ug),
                            words_ubo_field: None,
                            writable: false,
                        },
                        g.ty.clone(),
                    ),
                );
                storage_slot += 1;
            }
            (WgslAddrSpace::Uniform, _) => {
                let ir_ty = wgsl_to_ir_ty(&mut m, &g.ty, &struct_tys, allow_f16);
                let ug = m.global(
                    IrGlobalKind::Io(IrIo::UniformBuffer),
                    shader_ident_id(&g.name),
                    ir_ty,
                );
                m.globals[ug as usize].binding = Some(next_binding);
                next_binding += 1;
                uniform_bufs.insert(g.name.clone(), (ug, ir_ty, g.ty.clone()));
            }
            (WgslAddrSpace::Workgroup, _) => {
                let (ir_ty, scalar_wrapped) = match &g.ty {
                    WgslType::Array(elem, Some(n)) => {
                        let et = wgsl_to_ir_ty(&mut m, elem, &struct_tys, allow_f16);
                        (m.ty(IrTy::Array(et, *n)), false)
                    }
                    other => {
                        let et = wgsl_to_ir_ty(&mut m, other, &struct_tys, allow_f16);
                        (m.ty(IrTy::Array(et, 1)), true)
                    }
                };
                let wg = m.global(IrGlobalKind::Io(IrIo::Workgroup), shader_ident_id(&g.name), ir_ty);
                workgroup_vars.insert(g.name.clone(), (wg, ir_ty, scalar_wrapped));
            }
            (WgslAddrSpace::Private, _) => {
                let ir_ty = wgsl_to_ir_ty(&mut m, &g.ty, &struct_tys, allow_f16);
                let pg = m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id(&g.name), ir_ty);
                private_vars.insert(g.name.clone(), (pg, ir_ty));
            }
            (_, WgslType::Texture { tex_type, .. }) => {
                let ir_ty = m.ty(IrTy::Texture(*tex_type));
                let tg = m.global(
                    IrGlobalKind::Io(IrIo::Texture(*tex_type)),
                    shader_ident_id(&g.name),
                    ir_ty,
                );
                m.globals[tg as usize].binding = Some(next_binding);
                next_binding += 1;
                textures.insert(g.name.clone(), (tg, ir_ty, *tex_type, false));
            }
            (_, WgslType::StorageTexture { ir_format, .. }) => {
                let ir_ty = m.ty(IrTy::Texture(TextureType::Texture2d));
                let sg = m.global(
                    IrGlobalKind::StorageTexture(*ir_format),
                    shader_ident_id(&g.name),
                    ir_ty,
                );
                m.globals[sg as usize].binding = Some(next_binding);
                next_binding += 1;
                textures.insert(g.name.clone(), (sg, ir_ty, TextureType::Texture2d, true));
            }
            (_, WgslType::Sampler(cmp)) => {
                let slot = next_sampler;
                next_sampler += 1;
                let ir_ty = m.ty(IrTy::Sampler(*cmp));
                let sg = m.global(
                    IrGlobalKind::Sampler(slot),
                    shader_ident_id(&format!("s_{slot}")),
                    ir_ty,
                );
                m.globals[sg as usize].binding = Some(next_binding);
                next_binding += 1;
                samplers.insert(g.name.clone(), slot);
            }
            _ => {}
        }
    }

    // 3. Pre-register non-entry helper functions
    let mut fn_map = HashMap::new();
    let mut helper_defs: Vec<(FuncId, &WgslFnDecl)> = Vec::new();
    for f in &checked.ast.functions {
        let is_entry = f.attrs.iter().any(|a| matches!(a, WgslAttr::Vertex | WgslAttr::Fragment | WgslAttr::Compute));
        if is_entry {
            continue;
        }
        let ret = match &f.ret_ty {
            Some(rt) => {
                let wt = resolve_wgsl_type(rt, &checked.aliases, &checked.struct_map, &checked.consts)?;
                wgsl_to_ir_ty(&mut m, &wt, &struct_tys, allow_f16)
            }
            None => TY_VOID,
        };
        let mut ir_params = Vec::new();
        let mut sig_params = Vec::new();
        for p in &f.params {
            let wt = resolve_wgsl_type(&p.ty, &checked.aliases, &checked.struct_map, &checked.consts)?;
            let (pt, inout) = match wt {
                WgslType::Ptr(_, inner) => (wgsl_to_ir_ty(&mut m, &inner, &struct_tys, allow_f16), true),
                other => (wgsl_to_ir_ty(&mut m, &other, &struct_tys, allow_f16), false),
            };
            sig_params.push((pt, inout));
            ir_params.push(IrParam { name: shader_ident_id(&p.name), shadow: 0, ty: pt, inout });
        }
        let fid = m.functions.len() as FuncId;
        let mut ir_f = IrFunction::new(format!("fn_{}", f.name), ret);
        ir_f.params = ir_params;
        m.functions.push(ir_f);
        fn_map.insert(f.name.clone(), (fid, sig_params, ret));
        helper_defs.push((fid, f));
    }

    let env = WgslLowerEnv {
        checked,
        is_compute,
        allow_f16,
        struct_tys,
        cas_struct_u32: Some(cas_u32),
        cas_struct_i32: Some(cas_i32),
        bounds_ubo,
        storage_bufs,
        uniform_bufs,
        workgroup_vars,
        private_vars,
        textures,
        samplers,
        fn_map,
        vec2f,
        vec3f,
        vec4f,
        vec3u,
    };

    // 4. Lower helper function bodies
    for (fid, func) in helper_defs {
        let mut ir_f = std::mem::replace(&mut m.functions[fid as usize], IrFunction::new(String::new(), TY_VOID));
        let mut scopes = vec![HashMap::new()];
        for (pi, p) in func.params.iter().enumerate() {
            scopes[0].insert(
                p.name.clone(),
                WVar::Param(pi as u32, ir_f.params[pi].ty, ir_f.params[pi].inout),
            );
        }
        let mut lc = WgslCtx { m: &mut m, f: &mut ir_f, env: &env, scopes, stmts: Vec::new(), entry_ret_outputs: None };
        for s in &func.body {
            lc.lower_stmt(s)?;
        }
        ir_f.body = lc.stmts;
        m.functions[fid as usize] = ir_f;
    }

    // 5. Lower entry points
    if is_compute {
        lower_compute_entry(&mut m, &env, cs_ep.unwrap())?;
    } else {
        if let Some(vf) = vs_ep {
            lower_render_entry(&mut m, &env, vf, IrStage::Vertex)?;
        }
        if let Some(ff) = fs_ep {
            lower_render_entry(&mut m, &env, ff, IrStage::Fragment)?;
        }
    }

    Ok(m)
}

fn lower_compute_entry(m: &mut IrModule, env: &WgslLowerEnv<'_>, func: &WgslFnDecl) -> Result<(), GpuError> {
    let mut ir_f = IrFunction::new("kernel_main".to_string(), TY_VOID);
    let mut scopes = vec![HashMap::new()];
    let mut stmts = Vec::new();
    for p in &func.params {
        let wt = resolve_wgsl_type(&p.ty, &env.checked.aliases, &env.checked.struct_map, &env.checked.consts)?;
        let ty = wgsl_to_ir_ty(m, &wt, &env.struct_tys, env.allow_f16);
        let lid = ir_f.local(shader_ident_id(&p.name), 0, ty, false, LocalKind::User);
        let init = if let Some(bi) = p.attrs.iter().find_map(|a| if let WgslAttr::Builtin(b) = a { Some(b.as_str()) } else { None }) {
            emit_compute_builtin(&mut ir_f, env, bi, ty)
        } else if let WgslType::Struct(si) = wt {
            let mut vals = Vec::new();
            for field in &env.checked.structs[si].fields {
                let fty = wgsl_to_ir_ty(m, &field.ty, &env.struct_tys, env.allow_f16);
                let bi = field.builtin.as_deref().unwrap_or("global_invocation_id");
                vals.push(emit_compute_builtin(&mut ir_f, env, bi, fty));
            }
            ir_f.expr(ExprKind::Construct(vals), ty)
        } else {
            NO_EXPR
        };
        stmts.push(Stmt::Local(lid, init));
        scopes[0].insert(p.name.clone(), WVar::Local(lid, ty));
    }

    let mut lc = WgslCtx { m, f: &mut ir_f, env, scopes, stmts, entry_ret_outputs: None };
    for s in &func.body {
        lc.lower_stmt(s)?;
    }
    ir_f.body = lc.stmts;
    ir_f.entry = Some(IrEntry { stage: IrStage::Compute, inputs: Vec::new(), outputs: Vec::new() });
    m.functions.push(ir_f);
    Ok(())
}

fn emit_compute_builtin(f: &mut IrFunction, env: &WgslLowerEnv<'_>, name: &str, ty: TyId) -> ExprId {
    let op = match name {
        "global_invocation_id" => Builtin::GlobalId,
        "local_invocation_id" => Builtin::LocalId,
        "workgroup_id" => Builtin::GroupId,
        "num_workgroups" => Builtin::GroupCount,
        "local_invocation_index" => Builtin::LocalIndex,
        "subgroup_invocation_id" => Builtin::SubgroupLane,
        "subgroup_size" => Builtin::SubgroupSize,
        _ => Builtin::GlobalId,
    };
    let rty = if matches!(op, Builtin::LocalIndex | Builtin::SubgroupLane | Builtin::SubgroupSize) {
        TY_U32
    } else {
        env.vec3u
    };
    let e = f.expr(ExprKind::Builtin(op, Vec::new()), rty);
    if rty == ty { e } else { f.expr(ExprKind::Convert(e), ty) }
}

struct EntryRetMap {
    /// For struct returns: field index -> EntryOut index. For scalar/vec returns: `None` -> EntryOut(0).
    field_to_out: Option<Vec<u32>>,
    out_tys: Vec<TyId>,
}

fn lower_render_entry(
    m: &mut IrModule,
    env: &WgslLowerEnv<'_>,
    func: &WgslFnDecl,
    stage: IrStage,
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
        let ty = wgsl_to_ir_ty(m, &wt, &env.struct_tys, env.allow_f16);
        let lid = ir_f.local(shader_ident_id(&p.name), 0, ty, false, LocalKind::User);
        if let WgslType::Struct(si) = wt {
            let mut vals = Vec::new();
            for field in &env.checked.structs[si].fields {
                let fty = wgsl_to_ir_ty(m, &field.ty, &env.struct_tys, env.allow_f16);
                let binding = attrs_to_io_binding(field.location, field.builtin.as_deref());
                if let IrIoBinding::Location(loc) = binding {
                    if stage == IrStage::Fragment && field.interp != IrInterp::Perspective {
                        m.set_location_interp(loc, field.interp);
                    }
                }
                let idx = inputs.len() as u32;
                let io_name = wgsl_io_name(stage, true, binding, &field.name);
                inputs.push(IrEntryIo { name: io_name, ty: fty, binding });
                vals.push(ir_f.expr(ExprKind::EntryIn(idx), fty));
            }
            let init = ir_f.expr(ExprKind::Construct(vals), ty);
            stmts.push(Stmt::Local(lid, init));
        } else {
            let loc = p.attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None });
            let bi = p.attrs.iter().find_map(|a| if let WgslAttr::Builtin(b) = a { Some(b.as_str()) } else { None });
            let binding = attrs_to_io_binding(loc, bi);
            let idx = inputs.len() as u32;
            let io_name = wgsl_io_name(stage, true, binding, &p.name);
            inputs.push(IrEntryIo { name: io_name, ty, binding });
            let init = ir_f.expr(ExprKind::EntryIn(idx), ty);
            stmts.push(Stmt::Local(lid, init));
        }
        scopes[0].insert(p.name.clone(), WVar::Local(lid, ty));
    }

    // Outputs from return type (plain annotated return OR struct return)
    let mut out_tys = Vec::new();
    let field_to_out = if let Some(rt) = &func.ret_ty {
        let wt = resolve_wgsl_type(rt, &env.checked.aliases, &env.checked.struct_map, &env.checked.consts)?;
        if let WgslType::Struct(si) = wt {
            let mut map = Vec::new();
            for field in &env.checked.structs[si].fields {
                let fty = wgsl_to_ir_ty(m, &field.ty, &env.struct_tys, env.allow_f16);
                let binding = attrs_to_io_binding(field.location, field.builtin.as_deref());
                if let IrIoBinding::Location(loc) = binding {
                    if stage == IrStage::Vertex && field.interp != IrInterp::Perspective {
                        m.set_location_interp(loc, field.interp);
                    }
                }
                let idx = outputs.len() as u32;
                let io_name = wgsl_io_name(stage, false, binding, &field.name);
                outputs.push(IrEntryIo { name: io_name, ty: fty, binding });
                out_tys.push(fty);
                map.push(idx);
            }
            Some(map)
        } else {
            let fty = wgsl_to_ir_ty(m, &wt, &env.struct_tys, env.allow_f16);
            let loc = func.ret_attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None });
            let bi = func.ret_attrs.iter().find_map(|a| if let WgslAttr::Builtin(b) = a { Some(b.as_str()) } else { None });
            let binding = attrs_to_io_binding(loc, bi);
            let io_name = wgsl_io_name(stage, false, binding, "out");
            outputs.push(IrEntryIo { name: io_name, ty: fty, binding });
            out_tys.push(fty);
            None
        }
    } else {
        None
    };

    // Initialize private globals if any
    let mut lc = WgslCtx {
        m,
        f: &mut ir_f,
        env,
        scopes,
        stmts,
        entry_ret_outputs: if !out_tys.is_empty() { Some(EntryRetMap { field_to_out, out_tys }) } else { None },
    };
    for g in &env.checked.globals {
        if g.space == WgslAddrSpace::Private {
            if let (Some(init), Some(&(pg, pty))) = (&g.init, env.private_vars.get(&g.name)) {
                let v = lc.lower_expr(init)?;
                let v = lc.coerce(v, pty);
                let dst = lc.f.expr(ExprKind::Global(pg), pty);
                lc.stmts.push(Stmt::Assign(dst, v));
            }
        }
    }
    for s in &func.body {
        lc.lower_stmt(s)?;
    }
    ir_f.body = lc.stmts;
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
        IrIoBinding::Location(loc) => match (stage, is_input) {
            (IrStage::Vertex, true) => format!("in_loc{loc}_{raw}"),
            (IrStage::Vertex, false) | (IrStage::Fragment, true) => format!("v_loc{loc}"),
            (IrStage::Fragment, false) => format!("fb_{loc}"),
            _ => format!("io_{loc}_{raw}"),
        },
    }
}

fn attrs_to_io_binding(location: Option<u32>, builtin: Option<&str>) -> IrIoBinding {
    if let Some(bi) = builtin {
        let b = match bi {
            "position" => IrBuiltinIo::Position,
            "vertex_index" => IrBuiltinIo::VertexIndex,
            "instance_index" => IrBuiltinIo::InstanceIndex,
            "front_facing" => IrBuiltinIo::FrontFacing,
            "frag_depth" => IrBuiltinIo::FragDepth,
            _ => IrBuiltinIo::Position,
        };
        return IrIoBinding::Builtin(b);
    }
    IrIoBinding::Location(location.unwrap_or(0))
}

#[derive(Clone, Copy)]
pub(super) enum WVar {
    Local(LocalId, TyId),
    Param(u32, TyId, bool),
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
    pub(super) stmts: Vec<Stmt>,
    entry_ret_outputs: Option<EntryRetMap>,
}

impl<'a, 'b> WgslCtx<'a, 'b> {
    pub(super) fn lookup_var(&self, name: &str) -> Option<WVar> {
        for s in self.scopes.iter().rev() {
            if let Some(&v) = s.get(name) {
                return Some(v);
            }
        }
        None
    }

    fn lower_block(&mut self, list: &[WgslStmt]) -> Result<Vec<Stmt>, GpuError> {
        let saved = std::mem::take(&mut self.stmts);
        self.scopes.push(HashMap::new());
        let res = (|| -> Result<(), GpuError> {
            for s in list { self.lower_stmt(s)?; }
            Ok(())
        })();
        self.scopes.pop();
        let body = std::mem::replace(&mut self.stmts, saved);
        res?;
        Ok(body)
    }

    fn lower_stmt(&mut self, stmt: &WgslStmt) -> Result<(), GpuError> {
        match stmt {
            WgslStmt::Block(b) => {
                let inner = self.lower_block(b)?;
                self.stmts.extend(inner);
            }
            WgslStmt::Let { name, ty, init } | WgslStmt::Const { name, ty, init } => {
                let val = self.lower_expr(init)?;
                let target_ty = match ty {
                    Some(te) => {
                        let wt = resolve_wgsl_type(te, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                        wgsl_to_ir_ty(self.m, &wt, &self.env.struct_tys, self.env.allow_f16)
                    }
                    None => self.concretize_ty(self.f.ty_of(val)),
                };
                let val = self.coerce(val, target_ty);
                let lid = self.f.local(shader_ident_id(name), 0, target_ty, false, LocalKind::User);
                self.scopes.last_mut().unwrap().insert(name.clone(), WVar::Local(lid, target_ty));
                self.stmts.push(Stmt::Local(lid, val));
            }
            WgslStmt::Var { name, ty, init } => {
                let init_val = match init {
                    Some(e) => Some(self.lower_expr(e)?),
                    None => None,
                };
                let target_ty = match ty {
                    Some(te) => {
                        let wt = resolve_wgsl_type(te, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                        wgsl_to_ir_ty(self.m, &wt, &self.env.struct_tys, self.env.allow_f16)
                    }
                    None => init_val.map_or(TY_F32, |v| self.concretize_ty(self.f.ty_of(v))),
                };
                let init_expr = match init_val {
                    Some(v) => self.coerce(v, target_ty),
                    None => NO_EXPR,
                };
                let lid = self.f.local(shader_ident_id(name), 0, target_ty, true, LocalKind::User);
                self.scopes.last_mut().unwrap().insert(name.clone(), WVar::Local(lid, target_ty));
                self.stmts.push(Stmt::Local(lid, init_expr));
            }
            WgslStmt::PhonyAssign(e) | WgslStmt::Expr(e) => {
                let id = self.lower_expr(e)?;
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
                let mut lbody = Vec::new();
                let mut def_body = Vec::new();
                for c in cases {
                    let cbody = self.lower_block(&c.body)?;
                    if c.is_default && c.selectors.is_empty() {
                        def_body = cbody;
                    } else {
                        let mut cond: Option<ExprId> = None;
                        for sel in &c.selectors {
                            let sv = self.lower_expr(sel)?;
                            let sv = self.coerce(sv, ty);
                            let lv = self.f.expr(ExprKind::Local(scr), ty);
                            let eq = self.f.expr(ExprKind::Binary(BinOp::Eq, lv, sv), TY_BOOL);
                            cond = Some(match cond {
                                Some(prev) => self.f.expr(ExprKind::Binary(BinOp::LogicOr, prev, eq), TY_BOOL),
                                None => eq,
                            });
                        }
                        if let Some(cond) = cond {
                            let mut arm = cbody;
                            arm.push(Stmt::Break);
                            lbody.push(Stmt::If(cond, arm, Vec::new()));
                        }
                    }
                }
                lbody.extend(def_body);
                lbody.push(Stmt::Break);
                self.stmts.push(Stmt::Loop(lbody));
            }
            WgslStmt::For { init, cond, update, body } => {
                self.scopes.push(HashMap::new());
                if let Some(i) = init { self.lower_stmt(i)?; }
                let saved = std::mem::take(&mut self.stmts);
                if let Some(c) = cond {
                    let ce = self.lower_expr(c)?;
                    let ce = self.coerce(ce, TY_BOOL);
                    let neg = self.f.expr(ExprKind::Unary(UnOp::Not, ce), TY_BOOL);
                    self.stmts.push(Stmt::If(neg, vec![Stmt::Break], Vec::new()));
                }
                let mut b = self.lower_block(body)?;
                let upd = match update {
                    Some(u) => {
                        let s2 = std::mem::take(&mut self.stmts);
                        self.lower_stmt(u)?;
                        std::mem::replace(&mut self.stmts, s2)
                    }
                    None => Vec::new(),
                };
                if !upd.is_empty() {
                    hoist_before_continue(&mut b, &upd);
                }
                self.stmts.extend(b);
                self.stmts.extend(upd);
                let lbody = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(lbody));
                self.scopes.pop();
            }
            WgslStmt::While { cond, body } => {
                let saved = std::mem::take(&mut self.stmts);
                let ce = self.lower_expr(cond)?;
                let ce = self.coerce(ce, TY_BOOL);
                let neg = self.f.expr(ExprKind::Unary(UnOp::Not, ce), TY_BOOL);
                self.stmts.push(Stmt::If(neg, vec![Stmt::Break], Vec::new()));
                let b = self.lower_block(body)?;
                self.stmts.extend(b);
                let lbody = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(lbody));
            }
            WgslStmt::Loop { body, continuing, break_if } => {
                let saved = std::mem::take(&mut self.stmts);
                let mut b = self.lower_block(body)?;
                let mut cont_stmts = self.lower_block(continuing)?;
                if let Some(bi) = break_if {
                    let s2 = std::mem::take(&mut self.stmts);
                    let c = self.lower_expr(bi)?;
                    let c = self.coerce(c, TY_BOOL);
                    let extra = std::mem::replace(&mut self.stmts, s2);
                    cont_stmts.extend(extra);
                    cont_stmts.push(Stmt::If(c, vec![Stmt::Break], Vec::new()));
                }
                if !cont_stmts.is_empty() {
                    hoist_before_continue(&mut b, &cont_stmts);
                }
                self.stmts.extend(b);
                self.stmts.extend(cont_stmts);
                let lbody = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(lbody));
            }
            WgslStmt::Break => self.stmts.push(Stmt::Break),
            WgslStmt::Continue => self.stmts.push(Stmt::Continue),
            WgslStmt::Discard => self.stmts.push(Stmt::Discard),
            WgslStmt::Return(expr) => {
                if let Some(e) = expr {
                    let val = self.lower_expr(e)?;
                    if let Some(ret_map) = &self.entry_ret_outputs {
                        if let Some(field_map) = &ret_map.field_to_out {
                            for (fi, &out_idx) in field_map.iter().enumerate() {
                                let oty = ret_map.out_tys[out_idx as usize];
                                let fv = self.f.expr(ExprKind::Field(val, fi as u32), oty);
                                let dst = self.f.expr(ExprKind::EntryOut(out_idx), oty);
                                self.stmts.push(Stmt::Assign(dst, fv));
                            }
                        } else {
                            let oty = ret_map.out_tys[0];
                            let v = self.coerce(val, oty);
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

    fn lower_assign(&mut self, lhs: &WgslExpr, op: WgslAssignOp, rhs: &WgslExpr) -> Result<(), GpuError> {
        // Storage buffer write: clamped word-level store!
        if let Some(sp) = self.try_storage_path(lhs)? {
            let rv = self.lower_expr(rhs)?;
            let target_ty = wgsl_to_ir_ty(self.m, &sp.ty, &self.env.struct_tys, self.env.allow_f16);
            let final_val = if op == WgslAssignOp::Assign {
                self.coerce(rv, target_ty)
            } else {
                let cur = self.load_storage_value(&sp)?;
                let rv = self.coerce(rv, target_ty);
                self.f.expr(ExprKind::Binary(assign_to_binop(op), cur, rv), target_ty)
            };
            self.store_storage_value(&sp, final_val)?;
            return Ok(());
        }
        let p = self.lower_expr(lhs)?;
        let pt = self.f.ty_of(p);
        let rv = self.lower_expr(rhs)?;
        if op == WgslAssignOp::Assign {
            let v = self.coerce(rv, pt);
            self.stmts.push(Stmt::Assign(p, v));
        } else {
            let bop = assign_to_binop(op);
            let v = if matches!(bop, BinOp::Shl | BinOp::Shr) { rv } else { self.coerce(rv, pt) };
            self.stmts.push(Stmt::CompoundAssign(p, bop, v));
        }
        Ok(())
    }

}

fn hoist_before_continue(stmts: &mut Vec<Stmt>, step: &[Stmt]) {
    let mut i = 0;
    while i < stmts.len() {
        match &mut stmts[i] {
            Stmt::Continue => {
                for (k, s) in step.iter().enumerate() {
                    stmts.insert(i + k, s.clone());
                }
                i += step.len() + 1;
            }
            Stmt::If(_, a, b) => {
                hoist_before_continue(a, step);
                hoist_before_continue(b, step);
                i += 1;
            }
            _ => i += 1,
        }
    }
}
