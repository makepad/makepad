#![forbid(unsafe_code)]

//! Lower checked WGSL 1.0 modules to `makepad_shader::shader_ir::IrModule` with
//! unified raw `array<u32>` bounds-clamped storage buffers, runtime `arrayLength`,
//! `override` specialization, atomics, barriers, and native WebGPU `[0, 1]` clip Z.

use std::cell::Cell;
use std::collections::HashMap;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{GpuError, GpuShaderStage};

use crate::shader_ident_id;
use crate::wgsl_ast::*;
use crate::wgsl_check::*;
use crate::wgsl_link::{link_wgsl, LinkPart};
use crate::wgsl_lower_expr::{assign_to_binop, wgsl_to_ir_ty};
use crate::ShaderCompileLimits;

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
    /// Per IR struct with padding fields, the IR field of each WGSL field (see `wgsl_link`).
    pub(super) field_ix: HashMap<u32, Vec<u32>>,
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
) -> Result<IrModule, GpuError> {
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
        if vs_ep.is_none() && fs_ep.is_none() {
            return Err(GpuError::ShaderCompile(
                "WGSL module has no matching @vertex, @fragment, or @compute entry point".into(),
            ));
        }
        entries.extend(vs_ep.map(|f| (IrStage::Vertex, f)));
        entries.extend(fs_ep.map(|f| (IrStage::Fragment, f)));
    }
    let part = LinkPart { checked, entries, prefix: "", workgroup: cs_wg };
    Ok(link_wgsl(&[part], allow_f16, false, limits)?.0)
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
    let mut lc = WgslCtx::new(m, &mut ir_f, env, scopes, Vec::new(), None);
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
            let vals = env.ir_struct_args(m, &mut ir_f, ty, vals);
            ir_f.expr(ExprKind::Construct(vals), ty)
        } else {
            NO_EXPR
        };
        stmts.push(Stmt::Local(lid, init));
        scopes[0].insert(p.name.clone(), WVar::Local(lid, ty));
    }

    let mut lc = WgslCtx::new(m, &mut ir_f, env, scopes, stmts, None);
    for s in &func.body {
        lc.lower_stmt(s)?;
    }
    ir_f.body = lc.finish()?;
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

pub(super) fn lower_render_entry(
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
            let vals = env.ir_struct_args(m, &mut ir_f, ty, vals);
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
    let ret = if !out_tys.is_empty() { Some(EntryRetMap { field_to_out, out_tys }) } else { None };
    let mut lc = WgslCtx::new(m, &mut ir_f, env, scopes, stmts, ret);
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
            stmts,
            entry_ret_outputs,
            const_vals: Vec::new(),
            const_leaves: 0,
            inline_consts: Vec::new(),
            deferred: None,
        }
    }

    /// The lowered body, or the shader-creation error `coerce` deferred.
    fn finish(self) -> Result<Vec<Stmt>, GpuError> {
        match self.deferred {
            Some(e) => Err(e),
            None => Ok(self.stmts),
        }
    }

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
            WgslStmt::Const { name, ty, init } if self.try_const_decl(name, ty.as_ref(), init)? => {}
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
                            let vty = self.f.ty_of(val);
                            for (fi, &out_idx) in field_map.iter().enumerate() {
                                let oty = ret_map.out_tys[out_idx as usize];
                                let fv = self.f.expr(ExprKind::Field(val, self.env.ir_field(self.m, vty, fi)), oty);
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
