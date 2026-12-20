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
use crate::glsl_lower_sampler::{LowerBudget, SamplerRef, SpecCache};
use crate::glsl_lower_ubo::{load_mp_frag_y, load_mp_rt};
use crate::lower::{break_unless, loop_stmt};
use crate::glsl_raster::RasterGlobals;
use crate::{any_of, shader_ident_id, ShaderCompileLimits};

/// Lowers a checked program, failing as soon as loop unrolling or sampler-helper
/// specialization takes the IR past `limits` or the compile past its deadline from `started`.
pub fn lower_glsl_program(
    checked: &CheckedGlslProgram,
    limits: &ShaderCompileLimits,
    started: Instant,
) -> Result<IrModule, GpuError> {
    let budget = LowerBudget::new(limits, started);
    let mut m = IrModule::new();
    // Keep WebGL's precise pipeline policy when emitting arithmetic into SPIR-V.
    m.precise = true;
    m.dynamic_samplers = true;

    let vec2f = m.vec_ty(2, IrScalar::F32);
    let vec3f = m.vec_ty(3, IrScalar::F32);
    let vec4f = m.vec_ty(4, IrScalar::F32);
    let uvec4 = m.vec_ty(4, IrScalar::U32);

    // 1. Register user structs + UBO structs (disambiguate cross-stage name collisions)
    let mut struct_tys: Vec<TyId> = Vec::with_capacity(checked.structs.len());
    let mut seen_struct_names = std::collections::HashSet::with_capacity(checked.structs.len());
    for (i, s) in checked.structs.iter().enumerate() {
        let emitted = if seen_struct_names.insert(s.name.as_str()) { s.name.clone() } else { format!("_wgl_s{i}_{}", s.name) };
        let idx = m.structs.len() as u32;
        m.structs.push(IrStruct { name: shader_ident_id(&emitted), synth: None, pod: ShaderTypeId::VOID, fields: Vec::new() });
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

    // 2. Synthetic MpWebGlUniforms UBO at binding 0: user loose uniforms live in `_w` (`uvec4[N]`
    // in exact std140 layout up to `rt_offset`), followed by two 16-byte rows of draw state.
    let rt_offset = checked.reflection.rt_uniform_offset.unwrap_or(0);
    let mp_chunks = rt_offset / 16;
    let mut mp_fields = Vec::new();
    let mp_arr_ty = if mp_chunks > 0 {
        let arr_ty = m.ty(IrTy::Array(uvec4, mp_chunks));
        mp_fields.push(IrField { name: shader_ident_id("_w"), ty: arr_ty });
        Some(arr_ty)
    } else {
        None
    };
    let rt_ir_idx = mp_fields.len() as u32;
    mp_fields.push(IrField { name: shader_ident_id("_wgl_rt"), ty: vec4f });
    let frag_y_ir_idx = mp_fields.len() as u32;
    mp_fields.push(IrField { name: shader_ident_id("_wgl_frag_y"), ty: vec2f });
    let zero_to_one_idx = mp_fields.len() as u32;
    mp_fields.push(IrField { name: shader_ident_id("_wgl_zero_to_one"), ty: TY_I32 });
    let draw_id_idx = mp_fields.len() as u32;
    mp_fields.push(IrField { name: shader_ident_id("_wgl_draw_id"), ty: TY_I32 });
    let texture_queries = (checked.texture_query_slots != 0).then(|| {
        let ivec4 = m.vec_ty(4, IrScalar::I32);
        let ty = m.ty(IrTy::Array(ivec4, checked.texture_query_slots));
        let field = mp_fields.len() as u32;
        mp_fields.push(IrField { name: shader_ident_id("_wgl_texture_views"), ty });
        (field, ty)
    });
    let raster_row = checked.raster.needs_row().then(|| {
        mp_fields.push(IrField { name: shader_ident_id("_wgl_raster"), ty: uvec4 });
        mp_fields.len() as u32 - 1
    });
    let mut loose_map: HashMap<String, (u32, GlslType)> = HashMap::new();
    for u in &checked.loose_uniforms {
        if u.name != "_wgl_rt" && u.name != "_wgl_frag_y" {
            loose_map.insert(u.name.clone(), (u.byte_offset, u.ty.clone()));
        }
    }
    let mp_uni_ty = m.synthetic_struct("MpWebGlUniforms", mp_fields);
    let mp_uni_g = m.global(
        IrGlobalKind::Io(IrIo::UniformBuffer),
        shader_ident_id("mp_webgl_uniforms"),
        mp_uni_ty,
    );
    m.globals[mp_uni_g as usize].binding = Some(0);
    let mut next_binding = 1u32;

    // 3. Named ES 3.00 UBOs, also backed by uvec4[N] in exact std140 layout
    let mut ubo_globals: Vec<(GlobalId, TyId, TyId)> = Vec::new();
    let mut ubo_blocks: HashMap<String, usize> = HashMap::new();
    for (ui, ubo) in checked.ubos.iter().enumerate() {
        let chunks = (ubo.byte_size / 16).max(1);
        let arr_ty = m.ty(IrTy::Array(uvec4, chunks));
        m.structs[ubo.struct_idx].fields = vec![IrField {
            name: shader_ident_id("_w"),
            ty: arr_ty,
        }];
        let sty = struct_tys[ubo.struct_idx];
        let g = m.global(
            IrGlobalKind::Io(IrIo::UniformBuffer),
            shader_ident_id(&binding_ident(&ubo.block_name)),
            sty,
        );
        m.globals[g as usize].binding = Some(next_binding);
        next_binding += 1;
        ubo_globals.push((g, sty, arr_ty));
        if ubo.array_elem.is_none_or(|(elem, _)| elem == 0) {
            // An element of a block array is named `Block[i]`; identifiers hold no `[`.
            let block = ubo.block_name.split('[').next().unwrap_or_default();
            ubo_blocks.insert(block.to_string(), ui);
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
            let tg = m.global(IrGlobalKind::Io(IrIo::Texture(tt)), shader_ident_id(&binding_ident(&tname)), tex_ty);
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

    let frag_data = checked.uses_frag_data.then(|| {
        let ty = m.ty(IrTy::Array(vec4f, frag_out_globals.len() as u32));
        (m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id("fs_frag_data"), ty), ty)
    });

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

    let raster = (raster_row.is_some() || checked.raster.uses_any()).then(||
        RasterGlobals::new(&mut m, &checked.raster, raster_row.unwrap_or(0), &varying_globals));
    let depth_range_ty = checked.struct_map.get("gl_DepthRangeParameters").map(|&i| struct_tys[i]);
    let env = SharedEnv {
        checked, struct_tys, depth_range_ty, mp_uni_g, mp_uni_ty, mp_arr_ty, rt_ir_idx,
        frag_y_ir_idx, draw_id_idx, texture_queries, loose_map, ubo_globals, ubo_blocks, sampler_map,
        sampler_elems, attrib_globals, varying_globals, frag_out_globals, frag_data, vtx_pos_g,
        frag_pos_g, front_facing_g, point_size_g, point_coord_g, frag_depth_g,
        vertex_id_g, instance_id_g, raster, vec2f, vec3f, vec4f, uvec4,
    };

    // 6. Lower vertex stage + vertex_main
    let vs = lower_stage(&mut m, &env, GlslStage::Vertex, &budget)?;
    build_vertex_entry(&mut m, &env, &vs, zero_to_one_idx, &budget)?;

    // 7. Lower fragment stage + fragment_main
    let fs = lower_stage(&mut m, &env, GlslStage::Fragment, &budget)?;
    build_fragment_entry(&mut m, &env, &fs, &budget)?;

    // A textureSize-only sampler reads the view uniform, so it needs no GPU image.
    // Keep its WebGL reflection and the original sampler slots for all other reads.
    if texture_queries.is_some() {
        let mut used = vec![false; m.globals.len()];
        for e in m.functions.iter().flat_map(|f| &f.exprs) {
            if let ExprKind::Global(g) = e.kind { used[g as usize] = true; }
        }
        m.retain_globals(|g, global| match global.kind {
            IrGlobalKind::Io(IrIo::Texture(_)) => used[g as usize],
            // Each sampler immediately follows its texture.
            IrGlobalKind::Sampler(_) => used[g as usize - 1],
            _ => true,
        });
    }
    Ok(m)
}

/// An identifier for a binding named by an access path (`u[1].s`, `Block[0]`).
fn binding_ident(path: &str) -> String {
    path.replace('.', "__").replace('[', "_").replace(']', "")
}

pub(super) struct SharedEnv<'a> {
    pub(super) checked: &'a CheckedGlslProgram,
    pub(super) struct_tys: Vec<TyId>,
    pub(super) depth_range_ty: Option<TyId>,
    pub(super) mp_uni_g: GlobalId,
    pub(super) mp_uni_ty: TyId,
    pub(super) mp_arr_ty: Option<TyId>,
    pub(super) texture_queries: Option<(u32, TyId)>,
    pub(super) rt_ir_idx: u32,
    pub(super) frag_y_ir_idx: u32,
    pub(super) draw_id_idx: u32,
    /// Loose uniform name -> (byte offset, type as the first stage declaring it has it).
    pub(super) loose_map: HashMap<String, (u32, GlslType)>,
    pub(super) ubo_globals: Vec<(GlobalId, TyId, TyId)>,
    /// Uniform block name -> index of the block (of a block array, its first element).
    pub(super) ubo_blocks: HashMap<String, usize>,
    /// Each sampler's first element, and every element of each sampler (arrays included).
    pub(super) sampler_map: HashMap<String, SamplerRef>,
    pub(super) sampler_elems: HashMap<String, Vec<SamplerRef>>,
    pub(super) attrib_globals: Vec<(String, GlobalId, TyId, u32)>,
    pub(super) varying_globals: Vec<(String, GlobalId, TyId, u32, IrInterp)>,
    pub(super) frag_data: Option<(GlobalId, TyId)>,
    pub(super) frag_out_globals: Vec<(String, GlobalId, TyId, u32)>,
    pub(super) vtx_pos_g: GlobalId,
    pub(super) frag_pos_g: GlobalId,
    pub(super) front_facing_g: Option<GlobalId>,
    pub(super) point_size_g: Option<GlobalId>,
    pub(super) point_coord_g: Option<GlobalId>,
    pub(super) frag_depth_g: Option<GlobalId>,
    pub(super) vertex_id_g: Option<GlobalId>,
    pub(super) instance_id_g: Option<GlobalId>,
    pub(super) raster: Option<RasterGlobals>,
    pub(super) vec2f: TyId,
    pub(super) vec3f: TyId,
    pub(super) vec4f: TyId,
    pub(super) uvec4: TyId,
}

#[derive(Clone)]
pub(super) struct FnSig {
    pub(super) id: FuncId,
    pub(super) name: String,
    pub(super) params: Vec<(TyId, bool)>,
    pub(super) ret: TyId,
}

impl GlslParam {
    pub(super) fn ir_param(&self, index: usize, ty: TyId) -> IrParam {
        let inout = matches!(self.dir, GlslParamDir::Out | GlslParamDir::InOut);
        let name = if self.name.is_empty() { shader_ident_id(&format!("arg{index}")) } else { shader_ident_id(&self.name) };
        IrParam { name, shadow: 0, ty, inout }
    }
}

/// What a name declared at global scope denotes in the stage declaring it. The two stages
/// compile separately and share only the uniforms and varyings both declare, so a global
/// name resolves through the table of the stage being lowered and never to a declaration
/// of the other stage.
#[derive(Clone)]
pub(super) enum StageGlobal {
    /// A private or const global, an attribute, a varying or a fragment output.
    Var(GlobalId, TyId),
    /// A loose uniform in `MpWebGlUniforms`: byte offset and type.
    Loose(u32, GlslType),
    /// A uniform block instance (of a block array, its first element).
    Block(usize),
    /// A member of a uniform block without instance name: block, byte offset, type, row-major.
    BlockField(usize, u32, GlslType, bool),
    /// A sampler uniform (array), or a sampler hoisted out of a struct uniform.
    Sampler,
}

struct StagePrivateInit {
    global: GlobalId,
    ty: TyId,
    init: GlslExpr,
}

/// A lowered stage: its `main`, its global names and the initializers of its private globals.
struct LoweredStage {
    main_fn: FuncId,
    globals: HashMap<String, StageGlobal>,
    inits: Vec<StagePrivateInit>,
}

fn lower_stage(
    m: &mut IrModule,
    env: &SharedEnv<'_>,
    stage: GlslStage,
    budget: &LowerBudget,
) -> Result<LoweredStage, GpuError> {
    let unit = match stage {
        GlslStage::Vertex => &env.checked.vertex,
        GlslStage::Fragment => &env.checked.fragment,
    };
    let consts = match stage {
        GlslStage::Vertex => &env.checked.vs_consts,
        GlslStage::Fragment => &env.checked.fs_consts,
    };
    let prefix = if stage == GlslStage::Vertex { "vs" } else { "fs" };
    let smap = if stage == GlslStage::Fragment { &env.checked.fs_struct_map } else { &env.checked.struct_map };

    // The names this stage declares at module scope; private/const globals get their storage.
    let mut globals: HashMap<String, StageGlobal> = HashMap::new();
    if stage == GlslStage::Fragment {
        if let Some((g, ty)) = env.frag_data { globals.insert("gl_FragData".into(), StageGlobal::Var(g, ty)); }
    }
    if let Some(raster) = &env.raster {
        globals.extend(raster.vars(stage).map(|(name, g, ty)| (name.to_string(), StageGlobal::Var(g, ty))));
    }
    let vertex = stage == GlslStage::Vertex;
    let io_var = |name: &str, io: &[(String, GlobalId, TyId, u32)]| {
        io.iter().find(|x| x.0 == name).map(|x| StageGlobal::Var(x.1, x.2))
    };
    let mut inits: Vec<StagePrivateInit> = Vec::new();
    for d in &unit.decls {
        match d {
            GlslDecl::GlobalVar(v) => {
                let global = match v.qualifiers.storage {
                    GlslStorage::None => {
                        let gty = resolve_type_spec(&v.ty, smap, consts)?;
                        let ty = glsl_to_ir_ty(m, &gty, &env.struct_tys);
                        let gname = format!("{prefix}_g_{}", v.name);
                        let g = m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id(&gname), ty);
                        if let Some(init) = &v.init {
                            inits.push(StagePrivateInit { global: g, ty, init: init.clone() });
                        }
                        Some(StageGlobal::Var(g, ty))
                    }
                    GlslStorage::Uniform if v.ty.base.is_sampler() => Some(StageGlobal::Sampler),
                    GlslStorage::Uniform => env.loose_map.get(&v.name).map(|(off, ty)| StageGlobal::Loose(*off, ty.clone())),
                    // Inactive attributes have no storage; nothing reads them.
                    GlslStorage::Attribute | GlslStorage::In if vertex => io_var(&v.name, &env.attrib_globals),
                    GlslStorage::Attribute => None,
                    GlslStorage::Out if !vertex => io_var(&v.name, &env.frag_out_globals),
                    GlslStorage::Varying | GlslStorage::In | GlslStorage::Out => env.varying_globals.iter()
                        .find(|x| x.0 == v.name)
                        .map(|x| StageGlobal::Var(x.1, x.2)),
                };
                // Built-in redeclarations (`gl_ClipDistance`, `gl_FragDepth`) keep their built-in storage.
                if let Some(global) = global {
                    globals.insert(v.name.clone(), global);
                }
            }
            GlslDecl::UniformBlock(ub) => {
                let Some(&ui) = env.ubo_blocks.get(&ub.block_name) else { continue };
                // Each stage names its instance, or leaves the members global, on its own.
                match &ub.instance_name {
                    Some(inst) => {
                        globals.insert(inst.clone(), StageGlobal::Block(ui));
                    }
                    None => {
                        for (fname, fty, off, rm) in &env.checked.ubos[ui].fields {
                            globals.insert(fname.clone(), StageGlobal::BlockField(ui, *off, fty.clone(), *rm));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Pre-register function signatures for overload resolution & recursion detection
    let mut fn_sigs: Vec<FnSig> = Vec::new();
    let mut fn_defs: Vec<(FuncId, &GlslFunction)> = Vec::new();
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    let mut main_fn: Option<FuncId> = None;
    // Helpers taking samplers are lowered per call site's samplers (glsl_lower_sampler).
    let mut sampler_fns = Vec::new();
    let spec_cache = SpecCache::default();

    for d in &unit.decls {
        if let GlslDecl::Function(func) = d {
            if func.body.is_none() {
                continue;
            }
            if func.params.iter().any(|p| p.ty.base.is_sampler()) {
                sampler_fns.push(func);
                continue;
            }
            let ret_g = resolve_type_spec(&func.ret, smap, consts)?;
            let ret = glsl_to_ir_ty(m, &ret_g, &env.struct_tys);
            let mut params = Vec::new();
            let mut ir_params = Vec::new();
            for (pi, p) in func.params.iter().enumerate() {
                let pt_g = resolve_type_spec(&p.ty, smap, consts)?;
                let pt = glsl_to_ir_ty(m, &pt_g, &env.struct_tys);
                let param = p.ir_param(pi, pt);
                params.push((pt, param.inout));
                ir_params.push(param);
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
        let mut stmts = Vec::new();
        for (pi, p) in func.params.iter().enumerate() {
            if !p.name.is_empty() {
                scopes[0].insert(p.name.clone(), VarRef::parameter(&mut ir_f, &mut stmts, pi, p.is_const));
            }
        }
        let mut lc = LowerCtx {
            m,
            f: &mut ir_f,
            env,
            stage,
            consts,
            globals: &globals,
            fn_sigs: &fn_sigs,
            scopes,
            stmts,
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

    Ok(LoweredStage { main_fn, globals, inits })
}

fn build_vertex_entry(
    m: &mut IrModule, env: &SharedEnv<'_>, stage: &LoweredStage, zero_to_one_idx: u32, budget: &LowerBudget,
) -> Result<(), GpuError> {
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
    emit_priv_inits(m, &mut f, env, GlslStage::Vertex, stage, budget)?;

    // Call user main()
    let call = f.expr(ExprKind::Call(stage.main_fn, Vec::new()), TY_VOID);
    f.body.push(Stmt::Expr(call));

    // Remap the selected GL clip volume to the backend's [0, w] depth interval.
    let rt = load_mp_rt(&mut f, env);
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
    let mapped = f.expr(ExprKind::Binary(BinOp::Add, z_half, w_half), TY_F32);
    let uni = f.expr(ExprKind::Global(env.mp_uni_g), env.mp_uni_ty);
    let mode = f.expr(ExprKind::Field(uni, zero_to_one_idx), TY_I32);
    let zero = f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
    let native_z = f.expr(ExprKind::Binary(BinOp::Ne, mode, zero), TY_BOOL);
    let new_z = f.expr(ExprKind::Select(native_z, pos_z, mapped), TY_F32);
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
        // Rasterized clamped to `ALIASED_POINT_SIZE_RANGE`: Metal drops points under a pixel.
        let src = f.expr(ExprKind::Global(psg), TY_F32);
        let [lo, hi] = makepad_web_types::WEBGL_POINT_SIZE_RANGE;
        let lo = f.expr(ExprKind::Lit(IrLit::F32(lo)), TY_F32);
        let hi = f.expr(ExprKind::Lit(IrLit::F32(hi)), TY_F32);
        let clamped = f.expr(ExprKind::Builtin(Builtin::Clamp, vec![src, lo, hi]), TY_F32);
        let dst = f.expr(ExprKind::EntryOut(idx), TY_F32);
        f.body.push(Stmt::Assign(dst, clamped));
    }
    for (name, g, ty, loc, interp) in &env.varying_globals {
        push_entry_outputs(m, &mut f, &mut outputs, "v", name, *g, *ty, *loc, Some(*interp));
    }
    crate::glsl_raster::write_clip_distances(m, &mut f, env, &mut outputs);
    f.body.push(Stmt::Return(NO_EXPR));
    f.entry = Some(IrEntry { stage: IrStage::Vertex, inputs, outputs });
    m.functions.push(f);
    Ok(())
}

fn push_entry_outputs(
    m: &mut IrModule,
    f: &mut IrFunction,
    outputs: &mut Vec<IrEntryIo>,
    prefix: &str,
    name: &str,
    g: GlobalId,
    ty: TyId,
    loc: u32,
    interp: Option<IrInterp>,
) {
    let push_one = |m: &mut IrModule, f: &mut IrFunction, outputs: &mut Vec<IrEntryIo>, out_name: String, out_ty: TyId, src: ExprId, out_loc: u32| {
        let idx = outputs.len() as u32;
        outputs.push(IrEntryIo { name: out_name, ty: out_ty, binding: IrIoBinding::Location(out_loc) });
        if let Some(ip) = interp { m.set_location_interp(out_loc, ip); }
        let dst = f.expr(ExprKind::EntryOut(idx), out_ty);
        f.body.push(Stmt::Assign(dst, src));
    };
    let src_base = f.expr(ExprKind::Global(g), ty);
    match m.get(ty).clone() {
        IrTy::Array(et, count) => for k in 0..count {
            let ki = f.expr(ExprKind::Lit(IrLit::U32(k)), TY_U32);
            let src = f.expr(ExprKind::Index(src_base, ki), et);
            push_one(m, f, outputs, format!("{prefix}_{name}_{k}"), et, src, loc + k);
        },
        IrTy::Mat(c, r) => {
            let col_ty = m.vec_ty(r, IrScalar::F32);
            for k in 0..c as u32 {
                let ki = f.expr(ExprKind::Lit(IrLit::U32(k)), TY_U32);
                let src = f.expr(ExprKind::Index(src_base, ki), col_ty);
                push_one(m, f, outputs, format!("{prefix}_{name}_{k}"), col_ty, src, loc + k);
            }
        }
        _ => push_one(m, f, outputs, format!("{prefix}_{name}"), ty, src_base, loc),
    }
}

fn build_fragment_entry(
    m: &mut IrModule, env: &SharedEnv<'_>, stage: &LoweredStage, budget: &LowerBudget,
) -> Result<(), GpuError> {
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
    let fy = load_mp_frag_y(&mut f, env);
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
        // The pipeline's front face already follows GL's winding on y-flipped targets.
        let raw_ff = f.expr(ExprKind::EntryIn(idx), TY_BOOL);
        let dst = f.expr(ExprKind::Global(ffg), TY_BOOL);
        f.body.push(Stmt::Assign(dst, raw_ff));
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

    let clipped = crate::glsl_raster::begin_fragment(m, &mut f, env, &mut inputs, raw_pos);

    emit_priv_inits(m, &mut f, env, GlslStage::Fragment, stage, budget)?;

    let call = f.expr(ExprKind::Call(stage.main_fn, Vec::new()), TY_VOID);
    f.body.push(Stmt::Expr(call));

    for (name, g, ty, loc) in &env.frag_out_globals {
        if let Some((array, array_ty)) = env.frag_data {
            let array = f.expr(ExprKind::Global(array), array_ty);
            let index = f.expr(ExprKind::Lit(IrLit::I32(*loc as i32)), TY_I32);
            let value = f.expr(ExprKind::Index(array, index), *ty);
            let out = f.expr(ExprKind::Global(*g), *ty);
            f.body.push(Stmt::Assign(out, value));
        }
        push_entry_outputs(m, &mut f, &mut outputs, "fb", name, *g, *ty, *loc, None);
    }
    if let Some(fdg) = env.frag_depth_g {
        let idx = outputs.len() as u32;
        outputs.push(IrEntryIo {
            name: "frag_depth".to_string(),
            ty: TY_F32,
            binding: IrIoBinding::Builtin(IrBuiltinIo::FragDepth),
        });
        let src = f.expr(ExprKind::Global(fdg), TY_F32);
        let src = match env.checked.depth_layout {
            Some(GlslDepthQual::Greater) => f.expr(ExprKind::Builtin(Builtin::Max, vec![src, rz]), TY_F32),
            Some(GlslDepthQual::Less) => f.expr(ExprKind::Builtin(Builtin::Min, vec![src, rz]), TY_F32),
            _ => src,
        };
        let dst = f.expr(ExprKind::EntryOut(idx), TY_F32);
        f.body.push(Stmt::Assign(dst, src));
    }
    crate::glsl_raster::finish_fragment(m, &mut f, env, &mut outputs, clipped);
    f.body.push(Stmt::Return(NO_EXPR));
    f.entry = Some(IrEntry { stage: IrStage::Fragment, inputs, outputs });
    m.functions.push(f);
    Ok(())
}

/// Initializes private globals in declaration order; validation already limited each
/// initializer to names declared before it.
fn emit_priv_inits(
    m: &mut IrModule, f: &mut IrFunction, env: &SharedEnv<'_>,
    stage: GlslStage, lowered: &LoweredStage, budget: &LowerBudget,
) -> Result<(), GpuError> {
    if lowered.inits.is_empty() { return Ok(()); }
    let consts = if stage == GlslStage::Vertex { &env.checked.vs_consts } else { &env.checked.fs_consts };
    let empty_sigs = Vec::new();
    let no_spec = RefCell::default();
    let mut stmts = Vec::new();
    for pi in &lowered.inits {
        let mut lc = LowerCtx {
            m, f, env, stage, consts, globals: &lowered.globals, fn_sigs: &empty_sigs,
            scopes: vec![HashMap::new()], stmts: Vec::new(), sampler_params: HashMap::new(),
            loop_consts: Vec::new(), sampler_fns: &[], spec_cache: &no_spec, budget,
        };
        let val = lc.lower_expr(&pi.init)?;
        let val = lc.coerce(val, pi.ty);
        let dst = lc.f.expr(ExprKind::Global(pi.global), pi.ty);
        lc.stmts.push(Stmt::Assign(dst, val));
        stmts.extend(lc.stmts);
    }
    f.body.extend(stmts);
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum VarRef {
    Local(LocalId, TyId),
    Param(u32, TyId, bool),
}

impl VarRef {
    /// GLSL non-const input parameters are writable copies. A by-value IR
    /// parameter has no storage of its own for stores or out-argument calls.
    pub(super) fn parameter(f: &mut IrFunction, stmts: &mut Vec<Stmt>, index: usize, is_const: bool) -> Self {
        let p = &f.params[index];
        if p.inout || is_const { return Self::Param(index as u32, p.ty, p.inout); }
        let (name, ty) = (p.name, p.ty);
        let local = f.local(name, 0, ty, true, LocalKind::Temp);
        let value = f.expr(ExprKind::Param(index as u32), ty);
        stmts.push(Stmt::Local(local, value));
        Self::Local(local, ty)
    }
}

pub(super) struct LowerCtx<'a, 'b> {
    pub(super) m: &'a mut IrModule,
    pub(super) f: &'a mut IrFunction,
    pub(super) env: &'a SharedEnv<'b>,
    pub(super) stage: GlslStage,
    pub(super) consts: &'a HashMap<String, i64>,
    /// The global names of `stage`.
    pub(super) globals: &'a HashMap<String, StageGlobal>,
    pub(super) fn_sigs: &'a [FnSig],
    pub(super) scopes: Vec<HashMap<String, VarRef>>,
    pub(super) stmts: Vec<Stmt>,
    /// The samplers bound to the sampler (array) parameters of the specialization being
    /// lowered: one element for a sampler, every element for a sampler array.
    pub(super) sampler_params: HashMap<String, Vec<SamplerRef>>,
    /// Indices of the loops being unrolled, with their values in this copy.
    pub(super) loop_consts: Vec<(String, i64)>,
    pub(super) sampler_fns: &'a [&'a GlslFunction],
    pub(super) spec_cache: &'a SpecCache,
    /// The program's IR and compile-time budget, charged while lowering expands.
    pub(super) budget: &'a LowerBudget,
}

impl<'a, 'b> LowerCtx<'a, 'b> {
    pub(super) fn struct_map(&self) -> &'b HashMap<String, usize> {
        if self.stage == GlslStage::Fragment { &self.env.checked.fs_struct_map } else { &self.env.checked.struct_map }
    }
    pub(super) fn lookup_var(&self, name: &str) -> Option<VarRef> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name)).copied()
    }

    /// `ty` with each struct replaced by this stage's struct of that name. A uniform both
    /// stages declare has the type of the stage declaring it first; linking checked that its
    /// structs match the other stage's by name and fields.
    pub(super) fn own_type(&self, ty: GlslType) -> GlslType {
        match ty {
            GlslType::Struct(i) => {
                GlslType::Struct(self.struct_map().get(&self.env.checked.structs[i].name).copied().unwrap_or(i))
            }
            GlslType::Array(elem, n) => GlslType::Array(Box::new(self.own_type(*elem)), n),
            ty => ty,
        }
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

    fn lower_loop(
        &mut self, cond: Option<&GlslExpr>, body: &GlslStmt, step: Option<&GlslExpr>,
    ) -> Result<(), GpuError> {
        let saved = std::mem::take(&mut self.stmts);
        if let Some(cond) = cond {
            let value = self.lower_expr(cond)?;
            let test = self.coerce(value, TY_BOOL);
            self.stmts.push(break_unless(self.f, test));
        }
        let body = self.lower_block_to_vec(body)?;
        let head = std::mem::take(&mut self.stmts);
        if let Some(step) = step {
            let value = self.lower_expr(step)?;
            self.discard_value(value);
        }
        let step = std::mem::replace(&mut self.stmts, saved);
        self.stmts.push(loop_stmt(head, body, step));
        Ok(())
    }

    pub(super) fn lower_stmt(&mut self, stmt: &GlslStmt) -> Result<(), GpuError> {
        self.charge()?;
        match stmt {
            GlslStmt::Empty | GlslStmt::Precision(..) => {}
            GlslStmt::Block(list) => {
                self.scopes.push(HashMap::new());
                for s in list {
                    self.lower_stmt(s)?;
                }
                self.scopes.pop();
            }
            GlslStmt::VarDecl(vars) => {
                for v in vars {
                    let gty = resolve_type_spec(&v.ty, self.struct_map(), self.consts)?;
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
                self.discard_value(id);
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
                self.lower_loop(cond.as_ref(), body, step.as_ref())?;
                self.scopes.pop();
            }
            GlslStmt::While { cond, body } => self.lower_loop(Some(cond), body, None)?,
            GlslStmt::DoWhile { body, cond } => {
                let first = self.f.local(shader_ident_id("dw_first"), 0, TY_BOOL, true, LocalKind::Temp);
                let tru = self.f.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL);
                let fls = self.f.expr(ExprKind::Lit(IrLit::Bool(false)), TY_BOOL);
                self.stmts.push(Stmt::Local(first, tru));
                let saved = std::mem::take(&mut self.stmts);
                let fv = self.f.expr(ExprKind::Local(first), TY_BOOL);
                let not_first = self.f.expr(ExprKind::Unary(UnOp::Not, fv), TY_BOOL);
                let ce = self.lower_expr(cond)?;
                let ce = self.coerce(ce, TY_BOOL);
                self.stmts.push(break_unless(self.f, ce));
                let chk = std::mem::take(&mut self.stmts);
                let fd = self.f.expr(ExprKind::Local(first), TY_BOOL);
                self.stmts.push(Stmt::If(not_first, chk, vec![Stmt::Assign(fd, fls)]));
                let b = self.lower_block_to_vec(body)?;
                self.stmts.extend(b);
                let full_loop = std::mem::replace(&mut self.stmts, saved);
                self.stmts.push(Stmt::Loop(full_loop));
            }
            GlslStmt::Switch { expr, cases } => {
                let val = self.lower_expr(expr)?;
                let ty = self.f.ty_of(val);
                let scr = self.f.local(shader_ident_id("sw"), 0, ty, false, LocalKind::Temp);
                self.stmts.push(Stmt::Local(scr, val));
                let mut label_eqs = Vec::with_capacity(cases.len());
                for c in cases {
                    if let Some(lbl) = &c.label {
                        let lv = self.lower_expr(lbl)?;
                        let lv = self.coerce(lv, ty);
                        let sv = self.f.expr(ExprKind::Local(scr), ty);
                        let eq = self.f.expr(ExprKind::Binary(BinOp::Eq, sv, lv), TY_BOOL);
                        label_eqs.push(Some(eq));
                    } else {
                        label_eqs.push(None);
                    }
                }
                let any_match = any_of(self.f, label_eqs.iter().copied().flatten().collect());
                let sw_run = self.f.local(shader_ident_id("sw_run"), 0, TY_BOOL, true, LocalKind::Temp);
                let fls = self.f.expr(ExprKind::Lit(IrLit::Bool(false)), TY_BOOL);
                self.stmts.push(Stmt::Local(sw_run, fls));
                self.scopes.push(HashMap::new());
                // Hoist switch-level variable declarations so cross-case fallthrough sees them in scope.
                for c in cases {
                    for s in &c.stmts {
                        if let GlslStmt::VarDecl(vars) = s {
                            for v in vars {
                                let gty = resolve_type_spec(&v.ty, self.struct_map(), self.consts)?;
                                let vty = glsl_to_ir_ty(self.m, &gty, &self.env.struct_tys);
                                let lid = self.f.local(shader_ident_id(&v.name), 0, vty, true, LocalKind::User);
                                self.scopes.last_mut().unwrap().insert(v.name.clone(), VarRef::Local(lid, vty));
                                self.stmts.push(Stmt::Local(lid, NO_EXPR));
                            }
                        }
                    }
                }
                let mut loop_body = Vec::new();
                let mut err = None;
                for (c, opt_eq) in cases.iter().zip(label_eqs) {
                    let cond = match opt_eq {
                        Some(eq) => eq,
                        None => match any_match {
                            Some(am) => self.f.expr(ExprKind::Unary(UnOp::Not, am), TY_BOOL),
                            None => self.f.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL),
                        },
                    };
                    let run_e = self.f.expr(ExprKind::Local(sw_run), TY_BOOL);
                    let not_run = self.f.expr(ExprKind::Unary(UnOp::Not, run_e), TY_BOOL);
                    let tru = self.f.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL);
                    let run_lhs = self.f.expr(ExprKind::Local(sw_run), TY_BOOL);
                    loop_body.push(Stmt::If(not_run, vec![Stmt::If(cond, vec![Stmt::Assign(run_lhs, tru)], Vec::new())], Vec::new()));
                    if !c.stmts.is_empty() {
                        let saved = std::mem::take(&mut self.stmts);
                        for s in &c.stmts {
                            let step_res = match s {
                                GlslStmt::VarDecl(vars) => vars.iter().try_for_each(|v| {
                                    if let (Some(ie), Some(VarRef::Local(lid, vty))) = (&v.init, self.lookup_var(&v.name)) {
                                        let e = self.lower_expr(ie)?;
                                        let e = self.coerce(e, vty);
                                        let dst = self.f.expr(ExprKind::Local(lid), vty);
                                        self.stmts.push(Stmt::Assign(dst, e));
                                    }
                                    Ok(())
                                }),
                                _ => self.lower_stmt(s),
                            };
                            if let Err(e) = step_res { err = Some(e); break; }
                        }
                        let stmts = std::mem::replace(&mut self.stmts, saved);
                        if err.is_some() { break; }
                        let run_now = self.f.expr(ExprKind::Local(sw_run), TY_BOOL);
                        loop_body.push(Stmt::If(run_now, stmts, Vec::new()));
                    }
                }
                self.scopes.pop();
                if let Some(e) = err { return Err(e); }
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
