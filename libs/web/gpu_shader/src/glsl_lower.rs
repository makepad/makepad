#![forbid(unsafe_code)]

//! Lower checked GLSL ES 1.00 / 3.00 ASTs into a unified `makepad_shader::shader_ir::IrModule`
//! with WebGL clip-space Z/Y remapping, `dFdy`/`gl_FrontFacing`/`gl_FragCoord` normalization,
//! and complete Three.js builtin coverage.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Instant;

use makepad_shader::shader_ids::ShaderTypeId;
use makepad_shader::shader_ir::*;
use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check::*;
use crate::glsl_lower_sampler::{LowerBudget, SamplerFn, SamplerRef, SpecCache};
use crate::{shader_ident_id, ShaderCompileLimits};

/// Lowers a checked program, failing as soon as loop unrolling or sampler-helper
/// specialization takes the IR past `limits` or the compile past its deadline from `started`.
pub fn lower_glsl_program(
    checked: &CheckedGlslProgram,
    limits: &ShaderCompileLimits,
    started: Instant,
) -> Result<IrModule, GpuError> {
    let budget = LowerBudget::new(limits, started);
    let mut m = IrModule::new();
    m.dynamic_samplers = true;

    let vec2f = m.vec_ty(2, IrScalar::F32);
    let vec3f = m.vec_ty(3, IrScalar::F32);
    let vec4f = m.vec_ty(4, IrScalar::F32);

    // 1. Register user structs + UBO structs
    let mut struct_tys: Vec<TyId> = Vec::with_capacity(checked.structs.len());
    for s in &checked.structs {
        let idx = m.structs.len() as u32;
        m.structs.push(IrStruct {
            name: shader_ident_id(&s.name),
            synth: None,
            pod: ShaderTypeId::VOID,
            fields: Vec::new(),
        });
        struct_tys.push(m.ty(IrTy::Struct(idx)));
    }
    for (i, s) in checked.structs.iter().enumerate() {
        let mut fields = Vec::with_capacity(s.fields.len());
        for (fname, fty) in &s.fields {
            fields.push(IrField {
                name: shader_ident_id(fname),
                ty: glsl_to_ir_ty(&mut m, fty, &struct_tys),
            });
        }
        m.structs[i].fields = fields;
    }

    // 2. Synthetic MpWebGlUniforms UBO at binding 0
    let mut loose_fields = Vec::with_capacity(checked.loose_uniforms.len());
    let mut loose_map: HashMap<String, (u32, TyId)> = HashMap::new();
    for u in &checked.loose_uniforms {
        let ty = glsl_to_ir_ty(&mut m, &u.ty, &struct_tys);
        loose_fields.push(IrField { name: shader_ident_id(&u.name), ty });
        loose_map.insert(u.name.clone(), (u.field_idx, ty));
    }
    let mp_uni_ty = m.synthetic_struct("MpWebGlUniforms", loose_fields);
    let mp_uni_g = m.global(
        IrGlobalKind::Io(IrIo::UniformBuffer),
        shader_ident_id("mp_webgl_uniforms"),
        mp_uni_ty,
    );
    m.globals[mp_uni_g as usize].binding = Some(0);
    let mut next_binding = 1u32;

    // 3. Named ES 3.00 UBOs
    let mut ubo_globals: Vec<(GlobalId, TyId)> = Vec::new();
    let mut ubo_by_inst: HashMap<String, usize> = HashMap::new();
    let mut ubo_anon_fields: HashMap<String, (usize, u32, TyId)> = HashMap::new();
    for (ui, ubo) in checked.ubos.iter().enumerate() {
        let sty = struct_tys[ubo.struct_idx];
        let g = m.global(
            IrGlobalKind::Io(IrIo::UniformBuffer),
            shader_ident_id(&ubo.block_name),
            sty,
        );
        m.globals[g as usize].binding = Some(next_binding);
        next_binding += 1;
        ubo_globals.push((g, sty));
        if let Some(inst) = &ubo.instance_name {
            ubo_by_inst.insert(inst.clone(), ui);
        } else {
            for (fi, (fname, fty, _)) in ubo.fields.iter().enumerate() {
                let ir_ty = glsl_to_ir_ty(&mut m, fty, &struct_tys);
                ubo_anon_fields.insert(fname.clone(), (ui, fi as u32, ir_ty));
            }
        }
    }

    // 4. Samplers & textures
    let mut sampler_map: HashMap<String, SamplerRef> = HashMap::new();
    let mut sampler_elems: HashMap<String, Vec<SamplerRef>> = HashMap::new();
    for s in &checked.samplers {
        let tt = s.kind.texture_type();
        let tex_ty = m.ty(IrTy::Texture(tt));
        let smp_ty = m.ty(IrTy::Sampler(s.kind.is_shadow()));
        for k in 0..s.array_len {
            let tname = if s.array_len == 1 { s.name.clone() } else { format!("{}_{k}", s.name) };
            let tg = m.global(IrGlobalKind::Io(IrIo::Texture(tt)), shader_ident_id(&tname), tex_ty);
            m.globals[tg as usize].binding = Some(next_binding);
            next_binding += 1;
            let sg = m.global(
                IrGlobalKind::Sampler(s.slot + k),
                shader_ident_id(&format!("s_{}", s.slot + k)),
                smp_ty,
            );
            m.globals[sg as usize].binding = Some(next_binding);
            next_binding += 1;
            if k == 0 {
                sampler_map.insert(s.name.clone(), (tg, s.slot, s.kind, tex_ty));
            }
            sampler_elems.entry(s.name.clone()).or_default().push((tg, s.slot + k, s.kind, tex_ty));
        }
    }

    // 5. Stage IO private globals
    let mut attrib_globals: Vec<(String, GlobalId, TyId, u32)> = Vec::new();
    for a in &checked.attributes {
        let ty = glsl_to_ir_ty(&mut m, &a.ty, &struct_tys);
        let g = m.global(IrGlobalKind::Io(IrIo::Geometry), shader_ident_id(&a.name), ty);
        attrib_globals.push((a.name.clone(), g, ty, a.location));
    }
    let mut varying_globals: Vec<(String, GlobalId, TyId, u32, IrInterp)> = Vec::new();
    for v in &checked.varyings {
        let ty = glsl_to_ir_ty(&mut m, &v.ty, &struct_tys);
        let g = m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id(&v.name), ty);
        m.set_location_interp(v.location, v.interp);
        varying_globals.push((v.name.clone(), g, ty, v.location, v.interp));
    }
    let mut frag_out_globals: Vec<(String, GlobalId, TyId, u32)> = Vec::new();
    for fo in &checked.frag_outputs {
        let ty = glsl_to_ir_ty(&mut m, &fo.ty, &struct_tys);
        let g = m.global(
            IrGlobalKind::Io(IrIo::FragmentOutput(fo.location as u8)),
            shader_ident_id(&fo.name),
            ty,
        );
        frag_out_globals.push((fo.name.clone(), g, ty, fo.location));
    }

    let vtx_pos_g = m.global(IrGlobalKind::VertexPosition, shader_ident_id("vtx_pos"), vec4f);
    let frag_pos_g = m.global(IrGlobalKind::Io(IrIo::FragmentPosition), shader_ident_id("frag_pos"), vec4f);
    let front_facing_g = checked.uses_front_facing.then(|| {
        m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id("wgl_front_facing"), TY_BOOL)
    });
    let point_size_g = checked.uses_point_size.then(|| {
        m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id("wgl_point_size"), TY_F32)
    });
    let point_coord_g = checked.uses_point_coord.then(|| {
        m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id("wgl_point_coord"), vec2f)
    });
    let frag_depth_g = checked.uses_frag_depth.then(|| {
        m.global(IrGlobalKind::Io(IrIo::FragmentDepth), shader_ident_id("frag_depth"), TY_F32)
    });
    let vertex_id_g = checked.uses_vertex_id.then(|| {
        m.global(IrGlobalKind::Io(IrIo::Geometry), shader_ident_id("wgl_vertex_id"), TY_I32)
    });
    let instance_id_g = checked.uses_instance_id.then(|| {
        m.global(IrGlobalKind::Io(IrIo::Geometry), shader_ident_id("wgl_instance_id"), TY_I32)
    });

    let env = SharedEnv {
        checked,
        struct_tys,
        mp_uni_g,
        mp_uni_ty,
        loose_map,
        ubo_globals,
        ubo_by_inst,
        ubo_anon_fields,
        sampler_map,
        sampler_elems,
        attrib_globals,
        varying_globals,
        frag_out_globals,
        vtx_pos_g,
        frag_pos_g,
        front_facing_g,
        point_size_g,
        point_coord_g,
        frag_depth_g,
        vertex_id_g,
        instance_id_g,
        vec2f,
        vec3f,
        vec4f,
    };

    // 6. Lower vertex stage + vertex_main
    let (vs_main_fn, vs_priv_inits) = lower_stage(&mut m, &env, GlslStage::Vertex, &budget)?;
    build_vertex_entry(&mut m, &env, vs_main_fn, vs_priv_inits);

    // 7. Lower fragment stage + fragment_main
    let (fs_main_fn, fs_priv_inits) = lower_stage(&mut m, &env, GlslStage::Fragment, &budget)?;
    build_fragment_entry(&mut m, &env, fs_main_fn, fs_priv_inits);

    Ok(m)
}

pub(super) struct SharedEnv<'a> {
    pub(super) checked: &'a CheckedGlslProgram,
    pub(super) struct_tys: Vec<TyId>,
    pub(super) mp_uni_g: GlobalId,
    pub(super) mp_uni_ty: TyId,
    pub(super) loose_map: HashMap<String, (u32, TyId)>,
    pub(super) ubo_globals: Vec<(GlobalId, TyId)>,
    pub(super) ubo_by_inst: HashMap<String, usize>,
    pub(super) ubo_anon_fields: HashMap<String, (usize, u32, TyId)>,
    /// Each sampler's first element, and every element of each sampler (arrays included).
    pub(super) sampler_map: HashMap<String, SamplerRef>,
    pub(super) sampler_elems: HashMap<String, Vec<SamplerRef>>,
    pub(super) attrib_globals: Vec<(String, GlobalId, TyId, u32)>,
    pub(super) varying_globals: Vec<(String, GlobalId, TyId, u32, IrInterp)>,
    pub(super) frag_out_globals: Vec<(String, GlobalId, TyId, u32)>,
    pub(super) vtx_pos_g: GlobalId,
    pub(super) frag_pos_g: GlobalId,
    pub(super) front_facing_g: Option<GlobalId>,
    pub(super) point_size_g: Option<GlobalId>,
    pub(super) point_coord_g: Option<GlobalId>,
    pub(super) frag_depth_g: Option<GlobalId>,
    pub(super) vertex_id_g: Option<GlobalId>,
    pub(super) instance_id_g: Option<GlobalId>,
    pub(super) vec2f: TyId,
    pub(super) vec3f: TyId,
    pub(super) vec4f: TyId,
}

#[derive(Clone)]
pub(super) struct FnSig {
    pub(super) id: FuncId,
    pub(super) name: String,
    pub(super) params: Vec<(TyId, bool)>,
    pub(super) ret: TyId,
}

struct StagePrivateInit {
    global: GlobalId,
    ty: TyId,
    init: GlslExpr,
}

fn lower_stage(
    m: &mut IrModule,
    env: &SharedEnv<'_>,
    stage: GlslStage,
    budget: &LowerBudget,
) -> Result<(FuncId, Vec<StagePrivateInit>), GpuError> {
    let unit = match stage {
        GlslStage::Vertex => &env.checked.vertex,
        GlslStage::Fragment => &env.checked.fragment,
    };
    let consts = match stage {
        GlslStage::Vertex => &env.checked.vs_consts,
        GlslStage::Fragment => &env.checked.fs_consts,
    };
    let prefix = if stage == GlslStage::Vertex { "vs" } else { "fs" };

    // Collect module-scope private/const variables
    let mut priv_vars: HashMap<String, (GlobalId, TyId)> = HashMap::new();
    let mut priv_inits: Vec<StagePrivateInit> = Vec::new();
    for d in &unit.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if v.qualifiers.storage == GlslStorage::None {
                let gty = resolve_type_spec(&v.ty, &env.checked.struct_map, consts)?;
                let ty = glsl_to_ir_ty(m, &gty, &env.struct_tys);
                let gname = format!("{prefix}_g_{}", v.name);
                let g = m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id(&gname), ty);
                priv_vars.insert(v.name.clone(), (g, ty));
                if let Some(init) = &v.init {
                    priv_inits.push(StagePrivateInit { global: g, ty, init: init.clone() });
                }
            }
        }
    }

    // Pre-register function signatures for overload resolution & recursion detection
    let mut fn_sigs: Vec<FnSig> = Vec::new();
    let mut fn_defs: Vec<(FuncId, &GlslFunction)> = Vec::new();
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    let mut main_fn: Option<FuncId> = None;
    // Helpers taking samplers are lowered per call site's samplers (glsl_lower_sampler).
    let mut sampler_fns: Vec<SamplerFn<'_>> = Vec::new();
    let spec_cache = SpecCache::default();

    for d in &unit.decls {
        if let GlslDecl::Function(func) = d {
            if func.body.is_none() {
                continue;
            }
            if let Some(sf) = SamplerFn::of(func) {
                sampler_fns.push(sf);
                continue;
            }
            let ret_g = resolve_type_spec(&func.ret, &env.checked.struct_map, consts)?;
            let ret = glsl_to_ir_ty(m, &ret_g, &env.struct_tys);
            let mut params = Vec::new();
            let mut ir_params = Vec::new();
            for (pi, p) in func.params.iter().enumerate() {
                let pt_g = resolve_type_spec(&p.ty, &env.checked.struct_map, consts)?;
                let pt = glsl_to_ir_ty(m, &pt_g, &env.struct_tys);
                let inout = matches!(p.dir, GlslParamDir::Out | GlslParamDir::InOut);
                params.push((pt, inout));
                let pname = if p.name.is_empty() { format!("arg{pi}") } else { p.name.clone() };
                ir_params.push(IrParam { name: shader_ident_id(&pname), shadow: 0, ty: pt, inout });
            }
            let cnt = name_counts.entry(func.name.clone()).or_insert(0);
            let ir_name = if *cnt == 0 {
                format!("{prefix}_{}", func.name)
            } else {
                format!("{prefix}_{}_o{}", func.name, *cnt)
            };
            *cnt += 1;
            let fid = m.functions.len() as FuncId;
            let mut ir_f = IrFunction::new(ir_name, ret);
            ir_f.params = ir_params;
            m.functions.push(ir_f);
            if func.name == "main" {
                main_fn = Some(fid);
            }
            fn_sigs.push(FnSig { id: fid, name: func.name.clone(), params, ret });
            fn_defs.push((fid, func));
        }
    }

    let main_fn = main_fn.ok_or_else(|| {
        GpuError::ShaderCompile(format!("GLSL {prefix} shader missing void main()"))
    })?;

    // Lower each function body
    for (fid, func) in fn_defs {
        let mut ir_f = std::mem::replace(&mut m.functions[fid as usize], IrFunction::new(String::new(), TY_VOID));
        let mut scopes: Vec<HashMap<String, VarRef>> = vec![HashMap::new()];
        for (pi, p) in func.params.iter().enumerate() {
            if !p.name.is_empty() {
                let inout = matches!(p.dir, GlslParamDir::Out | GlslParamDir::InOut);
                scopes[0].insert(p.name.clone(), VarRef::Param(pi as u32, ir_f.params[pi].ty, inout));
            }
        }
        let mut lc = LowerCtx {
            m,
            f: &mut ir_f,
            env,
            stage,
            consts,
            priv_vars: &priv_vars,
            fn_sigs: &fn_sigs,
            scopes,
            stmts: Vec::new(),
            sampler_params: HashMap::new(),
            loop_consts: Vec::new(),
            sampler_fns: &sampler_fns,
            spec_cache: &spec_cache,
            budget,
        };
        if let Some(body) = &func.body {
            for s in body {
                lc.lower_stmt(s)?;
            }
        }
        ir_f.body = lc.stmts;
        budget.commit(ir_f.exprs.len());
        m.functions[fid as usize] = ir_f;
    }

    Ok((main_fn, priv_inits))
}

fn build_vertex_entry(m: &mut IrModule, env: &SharedEnv<'_>, main_fn: FuncId, priv_inits: Vec<StagePrivateInit>) {
    let mut f = IrFunction::new("vertex_main".to_string(), TY_VOID);
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();

    // Inputs: vertex attributes + VertexID + InstanceID
    for (name, g, ty, loc) in &env.attrib_globals {
        let idx = inputs.len() as u32;
        inputs.push(IrEntryIo { name: format!("in_{name}"), ty: *ty, binding: IrIoBinding::Location(*loc) });
        let src = f.expr(ExprKind::EntryIn(idx), *ty);
        let dst = f.expr(ExprKind::Global(*g), *ty);
        f.body.push(Stmt::Assign(dst, src));
    }
    if let Some(vg) = env.vertex_id_g {
        let idx = inputs.len() as u32;
        inputs.push(IrEntryIo {
            name: "vertex_index".to_string(),
            ty: TY_U32,
            binding: IrIoBinding::Builtin(IrBuiltinIo::VertexIndex),
        });
        let raw = f.expr(ExprKind::EntryIn(idx), TY_U32);
        let cast = f.expr(ExprKind::Convert(raw), TY_I32);
        let dst = f.expr(ExprKind::Global(vg), TY_I32);
        f.body.push(Stmt::Assign(dst, cast));
    }
    if let Some(ig) = env.instance_id_g {
        let idx = inputs.len() as u32;
        inputs.push(IrEntryIo {
            name: "instance_index".to_string(),
            ty: TY_U32,
            binding: IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex),
        });
        let raw = f.expr(ExprKind::EntryIn(idx), TY_U32);
        let cast = f.expr(ExprKind::Convert(raw), TY_I32);
        let dst = f.expr(ExprKind::Global(ig), TY_I32);
        f.body.push(Stmt::Assign(dst, cast));
    }

    // Initialize stage private/const globals
    emit_priv_inits(m, &mut f, env, GlslStage::Vertex, &priv_inits);

    // Call user main()
    let call = f.expr(ExprKind::Call(main_fn, Vec::new()), TY_VOID);
    f.body.push(Stmt::Expr(call));

    // WebGL clip-space Y-flip & Z remap: pos.y *= _wgl_rt.x; pos.z = pos.z * 0.5 + pos.w * 0.5;
    let uni = f.expr(ExprKind::Global(env.mp_uni_g), env.mp_uni_ty);
    let rt = f.expr(ExprKind::Field(uni, env.checked.rt_field_idx), env.vec4f);
    let y_flip = f.expr(ExprKind::Swizzle(rt, [0, 0, 0, 0], 1), TY_F32);
    let pos = f.expr(ExprKind::Global(env.vtx_pos_g), env.vec4f);
    let pos_y = f.expr(ExprKind::Swizzle(pos, [1, 0, 0, 0], 1), TY_F32);
    let new_y = f.expr(ExprKind::Binary(BinOp::Mul, pos_y, y_flip), TY_F32);
    let pos_y_lhs = f.expr(ExprKind::Swizzle(pos, [1, 0, 0, 0], 1), TY_F32);
    f.body.push(Stmt::Assign(pos_y_lhs, new_y));

    let half = f.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
    let pos_z = f.expr(ExprKind::Swizzle(pos, [2, 0, 0, 0], 1), TY_F32);
    let pos_w = f.expr(ExprKind::Swizzle(pos, [3, 0, 0, 0], 1), TY_F32);
    let z_half = f.expr(ExprKind::Binary(BinOp::Mul, pos_z, half), TY_F32);
    let w_half = f.expr(ExprKind::Binary(BinOp::Mul, pos_w, half), TY_F32);
    let new_z = f.expr(ExprKind::Binary(BinOp::Add, z_half, w_half), TY_F32);
    let pos_z_lhs = f.expr(ExprKind::Swizzle(pos, [2, 0, 0, 0], 1), TY_F32);
    f.body.push(Stmt::Assign(pos_z_lhs, new_z));

    // Outputs: Position + PointSize + varyings
    outputs.push(IrEntryIo {
        name: "position".to_string(),
        ty: env.vec4f,
        binding: IrIoBinding::Builtin(IrBuiltinIo::Position),
    });
    let out_pos = f.expr(ExprKind::EntryOut(0), env.vec4f);
    f.body.push(Stmt::Assign(out_pos, pos));

    if let Some(psg) = env.point_size_g {
        let idx = outputs.len() as u32;
        outputs.push(IrEntryIo {
            name: "point_size".to_string(),
            ty: TY_F32,
            binding: IrIoBinding::Builtin(IrBuiltinIo::PointSize),
        });
        let src = f.expr(ExprKind::Global(psg), TY_F32);
        let dst = f.expr(ExprKind::EntryOut(idx), TY_F32);
        f.body.push(Stmt::Assign(dst, src));
    }
    for (name, g, ty, loc, interp) in &env.varying_globals {
        match m.get(*ty).clone() {
            IrTy::Array(et, count) => {
                let src_base = f.expr(ExprKind::Global(*g), *ty);
                for k in 0..count {
                    let idx = outputs.len() as u32;
                    outputs.push(IrEntryIo { name: format!("v_{name}_{k}"), ty: et, binding: IrIoBinding::Location(*loc + k) });
                    m.set_location_interp(*loc + k, *interp);
                    let ki = f.expr(ExprKind::Lit(IrLit::U32(k)), TY_U32);
                    let src = f.expr(ExprKind::Index(src_base, ki), et);
                    let dst = f.expr(ExprKind::EntryOut(idx), et);
                    f.body.push(Stmt::Assign(dst, src));
                }
            }
            IrTy::Mat(c, r) => {
                let col_ty = m.vec_ty(r, IrScalar::F32);
                let src_base = f.expr(ExprKind::Global(*g), *ty);
                for k in 0..c as u32 {
                    let idx = outputs.len() as u32;
                    outputs.push(IrEntryIo { name: format!("v_{name}_{k}"), ty: col_ty, binding: IrIoBinding::Location(*loc + k) });
                    m.set_location_interp(*loc + k, *interp);
                    let ki = f.expr(ExprKind::Lit(IrLit::U32(k)), TY_U32);
                    let src = f.expr(ExprKind::Index(src_base, ki), col_ty);
                    let dst = f.expr(ExprKind::EntryOut(idx), col_ty);
                    f.body.push(Stmt::Assign(dst, src));
                }
            }
            _ => {
                let idx = outputs.len() as u32;
                outputs.push(IrEntryIo { name: format!("v_{name}"), ty: *ty, binding: IrIoBinding::Location(*loc) });
                let src = f.expr(ExprKind::Global(*g), *ty);
                let dst = f.expr(ExprKind::EntryOut(idx), *ty);
                f.body.push(Stmt::Assign(dst, src));
            }
        }
    }
    f.body.push(Stmt::Return(NO_EXPR));
    f.entry = Some(IrEntry { stage: IrStage::Vertex, inputs, outputs });
    m.functions.push(f);
}

fn build_fragment_entry(m: &mut IrModule, env: &SharedEnv<'_>, main_fn: FuncId, priv_inits: Vec<StagePrivateInit>) {
    let mut f = IrFunction::new("fragment_main".to_string(), TY_VOID);
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();

    // Inputs: Position (gl_FragCoord) + FrontFacing + PointCoord + varyings
    inputs.push(IrEntryIo {
        name: "position".to_string(),
        ty: env.vec4f,
        binding: IrIoBinding::Builtin(IrBuiltinIo::Position),
    });
    let raw_pos = f.expr(ExprKind::EntryIn(0), env.vec4f);
    let uni = f.expr(ExprKind::Global(env.mp_uni_g), env.mp_uni_ty);
    let fy = f.expr(ExprKind::Field(uni, env.checked.frag_y_field_idx), env.vec2f);
    let fy_off = f.expr(ExprKind::Swizzle(fy, [0, 0, 0, 0], 1), TY_F32);
    let fy_scale = f.expr(ExprKind::Swizzle(fy, [1, 0, 0, 0], 1), TY_F32);
    let rx = f.expr(ExprKind::Swizzle(raw_pos, [0, 0, 0, 0], 1), TY_F32);
    let ry = f.expr(ExprKind::Swizzle(raw_pos, [1, 0, 0, 0], 1), TY_F32);
    let rz = f.expr(ExprKind::Swizzle(raw_pos, [2, 0, 0, 0], 1), TY_F32);
    let rw = f.expr(ExprKind::Swizzle(raw_pos, [3, 0, 0, 0], 1), TY_F32);
    let scaled_y = f.expr(ExprKind::Binary(BinOp::Mul, fy_scale, ry), TY_F32);
    let mapped_y = f.expr(ExprKind::Binary(BinOp::Add, fy_off, scaled_y), TY_F32);
    let frag_coord_val = f.expr(ExprKind::Construct(vec![rx, mapped_y, rz, rw]), env.vec4f);
    let frag_pos_dst = f.expr(ExprKind::Global(env.frag_pos_g), env.vec4f);
    f.body.push(Stmt::Assign(frag_pos_dst, frag_coord_val));

    if let Some(ffg) = env.front_facing_g {
        let idx = inputs.len() as u32;
        inputs.push(IrEntryIo {
            name: "front_facing".to_string(),
            ty: TY_BOOL,
            binding: IrIoBinding::Builtin(IrBuiltinIo::FrontFacing),
        });
        let raw_ff = f.expr(ExprKind::EntryIn(idx), TY_BOOL);
        let rt = f.expr(ExprKind::Field(uni, env.checked.rt_field_idx), env.vec4f);
        let rtx = f.expr(ExprKind::Swizzle(rt, [0, 0, 0, 0], 1), TY_F32);
        let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
        let non_neg = f.expr(ExprKind::Binary(BinOp::Ge, rtx, zero), TY_BOOL);
        let neg_ff = f.expr(ExprKind::Unary(UnOp::Not, raw_ff), TY_BOOL);
        let mapped_ff = f.expr(ExprKind::Select(non_neg, raw_ff, neg_ff), TY_BOOL);
        let dst = f.expr(ExprKind::Global(ffg), TY_BOOL);
        f.body.push(Stmt::Assign(dst, mapped_ff));
    }
    if let Some(pcg) = env.point_coord_g {
        let idx = inputs.len() as u32;
        inputs.push(IrEntryIo {
            name: "point_coord".to_string(),
            ty: env.vec2f,
            binding: IrIoBinding::Builtin(IrBuiltinIo::PointCoord),
        });
        let raw_pc = f.expr(ExprKind::EntryIn(idx), env.vec2f);
        let dst = f.expr(ExprKind::Global(pcg), env.vec2f);
        f.body.push(Stmt::Assign(dst, raw_pc));
    }
    for (name, g, ty, loc, _) in &env.varying_globals {
        match m.get(*ty).clone() {
            IrTy::Array(et, count) => {
                let dst_base = f.expr(ExprKind::Global(*g), *ty);
                for k in 0..count {
                    let idx = inputs.len() as u32;
                    inputs.push(IrEntryIo { name: format!("v_{name}_{k}"), ty: et, binding: IrIoBinding::Location(*loc + k) });
                    let src = f.expr(ExprKind::EntryIn(idx), et);
                    let ki = f.expr(ExprKind::Lit(IrLit::U32(k)), TY_U32);
                    let dst = f.expr(ExprKind::Index(dst_base, ki), et);
                    f.body.push(Stmt::Assign(dst, src));
                }
            }
            IrTy::Mat(c, r) => {
                let col_ty = m.vec_ty(r, IrScalar::F32);
                let dst_base = f.expr(ExprKind::Global(*g), *ty);
                for k in 0..c as u32 {
                    let idx = inputs.len() as u32;
                    inputs.push(IrEntryIo { name: format!("v_{name}_{k}"), ty: col_ty, binding: IrIoBinding::Location(*loc + k) });
                    let src = f.expr(ExprKind::EntryIn(idx), col_ty);
                    let ki = f.expr(ExprKind::Lit(IrLit::U32(k)), TY_U32);
                    let dst = f.expr(ExprKind::Index(dst_base, ki), col_ty);
                    f.body.push(Stmt::Assign(dst, src));
                }
            }
            _ => {
                let idx = inputs.len() as u32;
                inputs.push(IrEntryIo { name: format!("v_{name}"), ty: *ty, binding: IrIoBinding::Location(*loc) });
                let src = f.expr(ExprKind::EntryIn(idx), *ty);
                let dst = f.expr(ExprKind::Global(*g), *ty);
                f.body.push(Stmt::Assign(dst, src));
            }
        }
    }

    emit_priv_inits(m, &mut f, env, GlslStage::Fragment, &priv_inits);

    let call = f.expr(ExprKind::Call(main_fn, Vec::new()), TY_VOID);
    f.body.push(Stmt::Expr(call));

    for (name, g, ty, loc) in &env.frag_out_globals {
        let idx = outputs.len() as u32;
        outputs.push(IrEntryIo { name: format!("fb_{loc}_{name}"), ty: *ty, binding: IrIoBinding::Location(*loc) });
        let src = f.expr(ExprKind::Global(*g), *ty);
        let dst = f.expr(ExprKind::EntryOut(idx), *ty);
        f.body.push(Stmt::Assign(dst, src));
    }
    if let Some(fdg) = env.frag_depth_g {
        let idx = outputs.len() as u32;
        outputs.push(IrEntryIo {
            name: "frag_depth".to_string(),
            ty: TY_F32,
            binding: IrIoBinding::Builtin(IrBuiltinIo::FragDepth),
        });
        let src = f.expr(ExprKind::Global(fdg), TY_F32);
        let dst = f.expr(ExprKind::EntryOut(idx), TY_F32);
        f.body.push(Stmt::Assign(dst, src));
    }
    f.body.push(Stmt::Return(NO_EXPR));
    f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs, outputs });
    m.functions.push(f);
}

fn emit_priv_inits(
    m: &mut IrModule,
    f: &mut IrFunction,
    env: &SharedEnv<'_>,
    stage: GlslStage,
    inits: &[StagePrivateInit],
) {
    if inits.is_empty() {
        return;
    }
    let consts = if stage == GlslStage::Vertex { &env.checked.vs_consts } else { &env.checked.fs_consts };
    let empty_priv = HashMap::new();
    let empty_sigs = Vec::new();
    let no_spec = RefCell::default();
    let budget = LowerBudget::unbounded();
    let mut lc = LowerCtx {
        m,
        f,
        env,
        stage,
        consts,
        priv_vars: &empty_priv,
        fn_sigs: &empty_sigs,
        scopes: vec![HashMap::new()],
        stmts: Vec::new(),
        sampler_params: HashMap::new(),
        loop_consts: Vec::new(),
        sampler_fns: &[],
        spec_cache: &no_spec,
        budget: &budget,
    };
    for pi in inits {
        if let Ok(val) = lc.lower_expr(&pi.init) {
            let val = lc.coerce(val, pi.ty);
            let dst = lc.f.expr(ExprKind::Global(pi.global), pi.ty);
            lc.stmts.push(Stmt::Assign(dst, val));
        }
    }
    let stmts = lc.stmts;
    f.body.extend(stmts);
}

#[derive(Clone, Copy)]
pub(super) enum VarRef {
    Local(LocalId, TyId),
    Param(u32, TyId, bool),
}

pub(super) struct LowerCtx<'a, 'b> {
    pub(super) m: &'a mut IrModule,
    pub(super) f: &'a mut IrFunction,
    pub(super) env: &'a SharedEnv<'b>,
    pub(super) stage: GlslStage,
    pub(super) consts: &'a HashMap<String, i64>,
    pub(super) priv_vars: &'a HashMap<String, (GlobalId, TyId)>,
    pub(super) fn_sigs: &'a [FnSig],
    pub(super) scopes: Vec<HashMap<String, VarRef>>,
    pub(super) stmts: Vec<Stmt>,
    /// The samplers bound to the sampler (array) parameters of the specialization being
    /// lowered: one element for a sampler, every element for a sampler array.
    pub(super) sampler_params: HashMap<String, Vec<SamplerRef>>,
    /// Indices of the loops being unrolled, with their values in this copy.
    pub(super) loop_consts: Vec<(String, i64)>,
    pub(super) sampler_fns: &'a [SamplerFn<'a>],
    pub(super) spec_cache: &'a SpecCache,
    /// The program's IR and compile-time budget, charged while lowering expands.
    pub(super) budget: &'a LowerBudget,
}

impl<'a, 'b> LowerCtx<'a, 'b> {
    pub(super) fn lookup_var(&self, name: &str) -> Option<VarRef> {
        for s in self.scopes.iter().rev() {
            if let Some(&v) = s.get(name) {
                return Some(v);
            }
        }
        None
    }

    fn lower_block_to_vec(&mut self, stmt: &GlslStmt) -> Result<Vec<Stmt>, GpuError> {
        let saved = std::mem::take(&mut self.stmts);
        self.scopes.push(HashMap::new());
        let res = self.lower_stmt(stmt);
        self.scopes.pop();
        let body = std::mem::replace(&mut self.stmts, saved);
        res?;
        Ok(body)
    }

    pub(super) fn lower_stmt(&mut self, stmt: &GlslStmt) -> Result<(), GpuError> {
        self.charge()?;
        match stmt {
            GlslStmt::Empty => {}
            GlslStmt::Block(list) => {
                self.scopes.push(HashMap::new());
                for s in list {
                    self.lower_stmt(s)?;
                }
                self.scopes.pop();
            }
            GlslStmt::VarDecl(vars) => {
                for v in vars {
                    let gty = resolve_type_spec(&v.ty, &self.env.checked.struct_map, self.consts)?;
                    let ty = glsl_to_ir_ty(self.m, &gty, &self.env.struct_tys);
                    let init = if let Some(ie) = &v.init {
                        let e = self.lower_expr(ie)?;
                        self.coerce(e, ty)
                    } else {
                        NO_EXPR
                    };
                    let lid = self.f.local(shader_ident_id(&v.name), 0, ty, !v.qualifiers.is_const, LocalKind::User);
                    self.scopes.last_mut().unwrap().insert(v.name.clone(), VarRef::Local(lid, ty));
                    self.stmts.push(Stmt::Local(lid, init));
                }
            }
            GlslStmt::Expr(e) => {
                let id = self.lower_expr(e)?;
                if !matches!(self.f.exprs[id as usize].kind, ExprKind::Nop) {
                    self.stmts.push(Stmt::Expr(id));
                }
            }
            GlslStmt::If { cond, then_br, else_br } => {
                let c = self.lower_expr(cond)?;
                let c = self.coerce(c, TY_BOOL);
                let t = self.lower_block_to_vec(then_br)?;
                let e = match else_br {
                    Some(eb) => self.lower_block_to_vec(eb)?,
                    None => Vec::new(),
                };
                self.stmts.push(Stmt::If(c, t, e));
            }
            GlslStmt::For { init, cond, step, body } => {
                if self.try_unroll_sampler_loop(init.as_deref(), cond.as_ref(), step.as_ref(), body)? {
                    return Ok(());
                }
                self.scopes.push(HashMap::new());
                if let Some(i) = init {
                    self.lower_stmt(i)?;
                }
                let saved = std::mem::take(&mut self.stmts);
                if let Some(c) = cond {
                    let ce = self.lower_expr(c)?;
                    let ce = self.coerce(ce, TY_BOOL);
                    let neg = self.f.expr(ExprKind::Unary(UnOp::Not, ce), TY_BOOL);
                    self.stmts.push(Stmt::If(neg, vec![Stmt::Break], Vec::new()));
                }
                let mut lbody = self.lower_block_to_vec(body)?;
                let step_stmts = if let Some(st) = step {
                    let s2 = std::mem::take(&mut self.stmts);
                    let se = self.lower_expr(st)?;
                    if !matches!(self.f.exprs[se as usize].kind, ExprKind::Nop) {
                        self.stmts.push(Stmt::Expr(se));
                    }
                    std::mem::replace(&mut self.stmts, s2)
                } else {
                    Vec::new()
                };
                if !step_stmts.is_empty() {
                    inject_before_continue(&mut lbody, &step_stmts);
                }
                self.stmts.extend(lbody);
                self.stmts.extend(step_stmts);
                let full_loop = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(full_loop));
                self.scopes.pop();
            }
            GlslStmt::While { cond, body } => {
                let saved = std::mem::take(&mut self.stmts);
                let ce = self.lower_expr(cond)?;
                let ce = self.coerce(ce, TY_BOOL);
                let neg = self.f.expr(ExprKind::Unary(UnOp::Not, ce), TY_BOOL);
                self.stmts.push(Stmt::If(neg, vec![Stmt::Break], Vec::new()));
                let b = self.lower_block_to_vec(body)?;
                self.stmts.extend(b);
                let full_loop = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(full_loop));
            }
            GlslStmt::DoWhile { body, cond } => {
                let saved = std::mem::take(&mut self.stmts);
                let b = self.lower_block_to_vec(body)?;
                self.stmts.extend(b);
                let ce = self.lower_expr(cond)?;
                let ce = self.coerce(ce, TY_BOOL);
                let neg = self.f.expr(ExprKind::Unary(UnOp::Not, ce), TY_BOOL);
                self.stmts.push(Stmt::If(neg, vec![Stmt::Break], Vec::new()));
                let full_loop = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(full_loop));
            }
            GlslStmt::Switch { expr, cases } => {
                let val = self.lower_expr(expr)?;
                let ty = self.f.ty_of(val);
                let scr = self.f.local(shader_ident_id("sw"), 0, ty, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(scr, val));
                let mut loop_body = Vec::new();
                let mut default_body: Option<Vec<Stmt>> = None;
                let mut pending_conds: Vec<ExprId> = Vec::new();
                for c in cases {
                    if let Some(lbl) = &c.label {
                        let lv = self.lower_expr(lbl)?;
                        let lv = self.coerce(lv, ty);
                        let sv = self.f.expr(ExprKind::Local(scr), ty);
                        let eq = self.f.expr(ExprKind::Binary(BinOp::Eq, sv, lv), TY_BOOL);
                        pending_conds.push(eq);
                        if !c.stmts.is_empty() {
                            let mut cond = pending_conds[0];
                            for &next in &pending_conds[1..] {
                                cond = self.f.expr(ExprKind::Binary(BinOp::LogicOr, cond, next), TY_BOOL);
                            }
                            pending_conds.clear();
                            let saved = std::mem::take(&mut self.stmts);
                            for s in &c.stmts { self.lower_stmt(s)?; }
                            let stmts = std::mem::replace(&mut self.stmts, saved);
                            loop_body.push(Stmt::If(cond, stmts, Vec::new()));
                        }
                    } else {
                        let saved = std::mem::take(&mut self.stmts);
                        for s in &c.stmts { self.lower_stmt(s)?; }
                        default_body = Some(std::mem::replace(&mut self.stmts, saved));
                    }
                }
                if let Some(def) = default_body {
                    loop_body.extend(def);
                }
                loop_body.push(Stmt::Break);
                self.stmts.push(Stmt::Loop(loop_body));
            }
            GlslStmt::Break => self.stmts.push(Stmt::Break),
            GlslStmt::Continue => self.stmts.push(Stmt::Continue),
            GlslStmt::Discard => self.stmts.push(Stmt::Discard),
            GlslStmt::Return(expr) => {
                if let Some(e) = expr {
                    let v = self.lower_expr(e)?;
                    let v = self.coerce(v, self.f.ret);
                    self.stmts.push(Stmt::Return(v));
                } else {
                    self.stmts.push(Stmt::Return(NO_EXPR));
                }
            }
        }
        Ok(())
    }

}

pub(super) fn glsl_to_ir_ty(m: &mut IrModule, ty: &GlslType, struct_tys: &[TyId]) -> TyId {
    match ty {
        GlslType::Void => TY_VOID,
        GlslType::Bool => TY_BOOL,
        GlslType::Int => TY_I32,
        GlslType::Uint => TY_U32,
        GlslType::Float => TY_F32,
        GlslType::Vec(n) => m.vec_ty(*n, IrScalar::F32),
        GlslType::IVec(n) => m.vec_ty(*n, IrScalar::I32),
        GlslType::UVec(n) => m.vec_ty(*n, IrScalar::U32),
        GlslType::BVec(n) => m.vec_ty(*n, IrScalar::Bool),
        GlslType::Mat(c, r) => m.ty(IrTy::Mat(*c, *r)),
        GlslType::Sampler(k) => m.ty(IrTy::Texture(k.texture_type())),
        GlslType::Struct(idx) => struct_tys[*idx],
        GlslType::Array(elem, len) => {
            let et = glsl_to_ir_ty(m, elem, struct_tys);
            m.ty(IrTy::Array(et, *len))
        }
    }
}

fn inject_before_continue(stmts: &mut Vec<Stmt>, step: &[Stmt]) {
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
                inject_before_continue(a, step);
                inject_before_continue(b, step);
                i += 1;
            }
            _ => i += 1,
        }
    }
}
