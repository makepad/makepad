#![forbid(unsafe_code)]

//! Rasterization built-ins the shared IR does not have: the sample variables of
//! `OES_sample_variables`, `interpolateAt*` of `OES_shader_multisample_interpolation` and
//! `gl_ClipDistance` of `ANGLE_clip_cull_distance`. A program using any of them has one more
//! row of draw state after its other uniforms, a `uvec4` of
//! - the samples that sample coverage lets through,
//! - the sample count of the target,
//! - where its samples are, in eighths of a pixel: x in the low half, four bits each, then y,
//! - the enabled clip planes.

use std::collections::HashSet;

use makepad_shader::shader_ir::*;
use makepad_web_types::{GpuError, WEBGL_MAX_CLIP_DISTANCES, WEBGL_MAX_SAMPLES};

use crate::emit::{Sampling, SAMPLE_INDEX_LOCATION, SAMPLE_MASK_LOCATION};
use crate::glsl_ast::*;
use crate::glsl_check::eval_const_i64;
use crate::glsl_check_reflect::visit_unit_exprs;
use crate::glsl_lower::{LowerCtx, SharedEnv};
use crate::glsl_lower_ubo::load_mp_frag_y;
use crate::shader_ident_id;

pub(crate) const CLIP_DISTANCE: &str = "gl_ClipDistance";

/// The `uvec4` lanes of the row of draw state.
#[derive(Clone, Copy)]
enum Row { Coverage, Samples, Positions, ClipPlanes }

/// What a linked program uses of these built-ins.
#[derive(Clone, Debug, Default)]
pub struct RasterUse {
    sample_id: bool,
    sample_position: bool,
    sample_mask_in: bool,
    sample_mask: bool,
    num_samples: bool,
    /// The fragment inputs evaluated at points of the shader's choice.
    interpolants: HashSet<String>,
    /// The fragment shader runs once for each sample.
    per_sample: bool,
    /// The clip distances each stage declares or indexes.
    vertex_clip: u32,
    fragment_clip: u32,
    /// Where the clip distances travel between the stages, four to a location.
    pub clip_location: u32,
}

impl RasterUse {
    pub fn new(vertex: &GlslUnit, fragment: &GlslUnit, vs_consts: &Consts, fs_consts: &Consts) -> Self {
        let mut used = Self {
            vertex_clip: clip_distances(vertex, vs_consts),
            fragment_clip: clip_distances(fragment, fs_consts),
            ..Self::default()
        };
        let defined = |name: &str| fragment.decls.iter().any(|d| matches!(d, GlslDecl::Function(f) if f.name == name));
        let mut names = HashSet::new();
        visit_unit_exprs(fragment, &mut |e| match &e.kind {
            GlslExprKind::Ident(name) => { names.insert(name.as_str()); }
            GlslExprKind::Call { callee, args } if is_interpolate_at(callee) && !defined(callee) => {
                if let Some(name) = args.first().and_then(interpolant) { used.interpolants.insert(name.to_string()); }
            }
            _ => {}
        });
        used.sample_id = names.contains("gl_SampleID");
        used.sample_position = names.contains("gl_SamplePosition");
        used.sample_mask_in = names.contains("gl_SampleMaskIn");
        used.sample_mask = names.contains("gl_SampleMask");
        used.num_samples = names.contains("gl_NumSamples");
        let sampled = fragment.decls.iter().any(|d| matches!(d, GlslDecl::GlobalVar(v) if v.qualifiers.is_sample && names.contains(v.name.as_str())));
        used.per_sample = used.sample_id || used.sample_position || sampled;
        used
    }

    pub fn needs_row(&self) -> bool {
        self.sample_position || self.sample_mask_in || self.sample_mask || self.num_samples
            || !self.interpolants.is_empty() || self.vertex_clip != 0
    }

    pub fn uses_any(&self) -> bool { self.needs_row() || self.sample_id || self.fragment_clip != 0 }

    /// The locations the clip distances take.
    pub fn clip_slots(&self) -> u32 { self.vertex_clip.div_ceil(4) }

    /// Where the pipeline evaluates fragment input `v`. The entry point moves the value of an
    /// interpolant itself, from the pixel's centre.
    pub fn sampling(&self, v: &GlslVarDecl) -> Sampling {
        match v.qualifiers {
            _ if self.interpolants.contains(&v.name) => Sampling::Center,
            GlslQualifiers { is_sample: true, .. } => Sampling::Sample,
            GlslQualifiers { is_centroid: true, .. } => Sampling::Centroid,
            _ => Sampling::Center,
        }
    }
}

type Consts = std::collections::HashMap<String, i64>;

pub(crate) fn is_interpolate_at(name: &str) -> bool {
    matches!(name, "interpolateAtCentroid" | "interpolateAtSample" | "interpolateAtOffset")
}

/// The variable an `interpolateAt*` argument names, itself or an element of it.
pub(crate) fn interpolant(arg: &GlslExpr) -> Option<&str> {
    match &arg.kind {
        GlslExprKind::Ident(name) => Some(name),
        GlslExprKind::Index(base, _) => match &base.kind {
            GlslExprKind::Ident(name) => Some(name),
            _ => None,
        },
        _ => None,
    }
}

/// The size of `gl_ClipDistance` in `unit`: as redeclared, else what its constant indices need.
fn clip_distances(unit: &GlslUnit, consts: &Consts) -> u32 {
    let declared = unit.decls.iter().find_map(|d| match d {
        GlslDecl::GlobalVar(v) if v.name == CLIP_DISTANCE => v.ty.array_len.as_deref().and_then(|len| eval_const_i64(len, consts)),
        _ => None,
    });
    let (mut indexed, mut whole) = (0, false);
    visit_unit_exprs(unit, &mut |e| match &e.kind {
        GlslExprKind::Index(_, at) if interpolant(e) == Some(CLIP_DISTANCE) => {
            indexed = indexed.max(eval_const_i64(at, consts).map_or(0, |at| at + 1));
        }
        GlslExprKind::Ident(name) if name == CLIP_DISTANCE => whole = true,
        _ => {}
    });
    // (a declaration alone writes nothing)
    if !whole { return 0; }
    declared.unwrap_or(indexed).clamp(1, i64::from(WEBGL_MAX_CLIP_DISTANCES)) as u32
}

/// A fragment input and how it changes over the pixel: times 1/w when it is perspective, which
/// makes it linear over the target.
struct Interpolant {
    name: String,
    ty: TyId,
    /// The value at the pixel's centre, and its steps along the target's x and y.
    parts: Option<[GlobalId; 3]>,
    perspective: bool,
}

/// The private variables these built-ins live in.
pub(crate) struct RasterGlobals {
    row: u32,
    uvec4: TyId,
    /// The variables a shader reads or writes by name.
    vars: Vec<(&'static str, GlslStage, GlobalId, TyId)>,
    interpolants: Vec<Interpolant>,
    /// 1/w at the pixel's centre and its steps, and the offset of the pixel's centroid.
    w: GlobalId,
    centroid: GlobalId,
}

impl RasterGlobals {
    pub(crate) fn new(m: &mut IrModule, used: &RasterUse, row: u32, varyings: &[(String, GlobalId, TyId, u32, IrInterp)]) -> Self {
        let private = |m: &mut IrModule, name: &str, ty| m.global(IrGlobalKind::Io(IrIo::Varying), shader_ident_id(name), ty);
        let vec2f = m.vec_ty(2, IrScalar::F32);
        let vec3f = m.vec_ty(3, IrScalar::F32);
        let uvec4 = m.vec_ty(4, IrScalar::U32);
        let word = m.ty(IrTy::Array(TY_I32, 1));
        let mut vars = Vec::new();
        for (on, name, ident, ty) in [
            (used.sample_id, "gl_SampleID", "wgl_sample_id", TY_I32),
            (used.sample_position, "gl_SamplePosition", "wgl_sample_position", vec2f),
            (used.sample_mask_in, "gl_SampleMaskIn", "wgl_sample_mask_in", word),
            (used.sample_mask, "gl_SampleMask", "wgl_sample_mask", word),
            (used.num_samples, "gl_NumSamples", "wgl_num_samples", TY_I32),
        ] {
            if on { vars.push((name, GlslStage::Fragment, private(m, ident, ty), ty)); }
        }
        for (stage, ident, count) in [(GlslStage::Vertex, "vs_clip_distance", used.vertex_clip), (GlslStage::Fragment, "fs_clip_distance", used.fragment_clip)] {
            if count == 0 { continue; }
            let ty = m.ty(IrTy::Array(TY_F32, count));
            vars.push((CLIP_DISTANCE, stage, private(m, ident, ty), ty));
        }
        let interpolants = varyings.iter().filter(|v| used.interpolants.contains(&v.0)).map(|(name, _, ty, _, interp)| Interpolant {
            name: name.clone(),
            ty: *ty,
            parts: (*interp != IrInterp::Flat).then(|| ["at", "dx", "dy"].map(|part| private(m, &format!("fs_{part}_{name}"), *ty))),
            perspective: *interp == IrInterp::Perspective,
        }).collect();
        Self { row, uvec4, vars, interpolants, w: private(m, "fs_centre_w", vec3f), centroid: private(m, "fs_centroid", vec2f) }
    }

    pub(crate) fn vars(&self, stage: GlslStage) -> impl Iterator<Item = (&'static str, GlobalId, TyId)> + '_ {
        self.vars.iter().filter(move |v| v.1 == stage).map(|v| (v.0, v.2, v.3))
    }

    fn var(&self, stage: GlslStage, name: &str) -> Option<(GlobalId, TyId)> {
        self.vars(stage).find(|v| v.0 == name).map(|v| (v.1, v.2))
    }
}

/// Builds the statements of one function.
struct Code<'a> { m: &'a mut IrModule, f: &'a mut IrFunction, stmts: &'a mut Vec<Stmt> }

impl Code<'_> {
    fn uint(&mut self, v: u32) -> ExprId { self.f.expr(ExprKind::Lit(IrLit::U32(v)), TY_U32) }
    fn float(&mut self, v: f32) -> ExprId { self.f.expr(ExprKind::Lit(IrLit::F32(v)), TY_F32) }
    fn global(&mut self, g: GlobalId, ty: TyId) -> ExprId { self.f.expr(ExprKind::Global(g), ty) }
    fn convert(&mut self, v: ExprId, ty: TyId) -> ExprId { self.f.expr(ExprKind::Convert(v), ty) }
    fn select(&mut self, on: ExprId, yes: ExprId, no: ExprId) -> ExprId {
        let ty = self.f.ty_of(yes);
        self.f.expr(ExprKind::Select(on, yes, no), ty)
    }
    fn set(&mut self, to: ExprId, value: ExprId) { self.stmts.push(Stmt::Assign(to, value)); }

    /// `a op b`, of `a`'s type, the scalar `b` for every component of `a`.
    fn op(&mut self, op: BinOp, a: ExprId, b: ExprId) -> ExprId {
        let ty = self.f.ty_of(a);
        let b = if self.f.ty_of(b) == ty { b } else { self.f.expr(ExprKind::Construct(vec![b]), ty) };
        self.f.expr(ExprKind::Binary(op, a, b), ty)
    }

    fn is(&mut self, op: BinOp, a: ExprId, b: ExprId) -> ExprId { self.f.expr(ExprKind::Binary(op, a, b), TY_BOOL) }

    /// A value evaluated once, here.
    fn hold(&mut self, v: ExprId) -> ExprId {
        let ty = self.f.ty_of(v);
        let local = self.f.local(shader_ident_id("raster"), 0, ty, false, LocalKind::Temp);
        self.stmts.push(Stmt::Local(local, v));
        self.f.expr(ExprKind::Local(local), ty)
    }

    fn lane(&mut self, v: ExprId, at: usize) -> ExprId {
        let ty = self.m.scalar_of(self.f.ty_of(v)).unwrap_or(IrScalar::F32).ty_id();
        self.f.expr(ExprKind::Swizzle(v, [at as u8, 0, 0, 0], 1), ty)
    }

    fn vec2(&mut self, x: ExprId, y: ExprId) -> ExprId {
        let ty = self.m.vec_ty(2, IrScalar::F32);
        self.f.expr(ExprKind::Construct(vec![x, y]), ty)
    }

    fn element(&mut self, v: ExprId, at: Option<ExprId>) -> ExprId {
        let (Some(at), IrTy::Array(ty, _)) = (at, self.m.get(self.f.ty_of(v)).clone()) else { return v };
        self.f.expr(ExprKind::Index(v, at), ty)
    }

    fn row(&mut self, env: &SharedEnv<'_>, raster: &RasterGlobals, lane: Row) -> ExprId {
        let uniforms = self.global(env.mp_uni_g, env.mp_uni_ty);
        let row = self.f.expr(ExprKind::Field(uniforms, raster.row), raster.uvec4);
        self.lane(row, lane as usize)
    }

    /// Where sample `s` of the target is from the pixel's centre, along the target's own axes.
    fn sample_offset(&mut self, env: &SharedEnv<'_>, raster: &RasterGlobals, s: ExprId) -> ExprId {
        let packed = self.row(env, raster, Row::Positions);
        let (last, four, half) = (self.uint(WEBGL_MAX_SAMPLES - 1), self.uint(4), self.uint(16));
        let at = self.op(BinOp::BitAnd, s, last);
        let at = self.op(BinOp::Mul, at, four);
        let at_x = self.hold(at);
        let at_y = self.op(BinOp::Add, at_x, half);
        let [x, y] = [at_x, at_y].map(|at| {
            let bits = self.op(BinOp::Shr, packed, at);
            let mask = self.uint(15);
            let eighths = self.op(BinOp::BitAnd, bits, mask);
            let (eighths, scale, centre) = (self.convert(eighths, TY_F32), self.float(0.125), self.float(0.5));
            let at = self.op(BinOp::Mul, eighths, scale);
            self.op(BinOp::Sub, at, centre)
        });
        let offset = self.vec2(x, y);
        self.hold(offset)
    }

    /// `[at, dx, dy]` moved by `offset`.
    fn moved(&mut self, [at, dx, dy]: [ExprId; 3], offset: ExprId) -> ExprId {
        let (x, y) = (self.lane(offset, 0), self.lane(offset, 1));
        let (x, y) = (self.op(BinOp::Mul, dx, x), self.op(BinOp::Mul, dy, y));
        let sum = self.op(BinOp::Add, at, x);
        self.op(BinOp::Add, sum, y)
    }

    /// Interpolant `it`, or its element `at`, at `offset` from the pixel's centre.
    fn interpolate(&mut self, raster: &RasterGlobals, it: &Interpolant, parts: [GlobalId; 3], at: Option<ExprId>, offset: ExprId) -> ExprId {
        let parts = parts.map(|g| { let part = self.global(g, it.ty); self.element(part, at) });
        let value = self.moved(parts, offset);
        if !it.perspective { return value; }
        let vec3f = self.m.vec_ty(3, IrScalar::F32);
        let w = self.global(raster.w, vec3f);
        let w = [0, 1, 2].map(|k| self.lane(w, k));
        let w = self.moved(w, offset);
        self.op(BinOp::Div, value, w)
    }

    /// A linear function `v` of the target as its value and steps along x and y.
    fn steps(&mut self, v: ExprId) -> [ExprId; 3] {
        let ty = self.f.ty_of(v);
        let v = self.hold(v);
        let [dx, dy] = [Builtin::Dpdx, Builtin::Dpdy].map(|step| {
            let step = self.f.expr(ExprKind::Builtin(step, vec![v]), ty);
            self.hold(step)
        });
        [v, dx, dy]
    }

    /// 1/w at the pixel's centre with its steps: `gl_FragCoord` is where this invocation shades.
    fn centre_w(&mut self, position: ExprId) -> [ExprId; 3] {
        let w = self.lane(position, 3);
        let [w, dx, dy] = self.steps(w);
        let [x, y] = [0, 1].map(|axis| {
            let at = self.lane(position, axis);
            let cell = self.f.expr(ExprKind::Builtin(Builtin::Floor, vec![at]), TY_F32);
            let half = self.float(0.5);
            let centre = self.op(BinOp::Add, cell, half);
            self.op(BinOp::Sub, centre, at)
        });
        let back = self.vec2(x, y);
        let back = self.hold(back);
        let w = self.moved([w, dx, dy], back);
        [self.hold(w), dx, dy]
    }
}

/// Copies what the vertex shader wrote to `gl_ClipDistance` to its outputs.
pub(crate) fn write_clip_distances(m: &mut IrModule, f: &mut IrFunction, env: &SharedEnv<'_>, outputs: &mut Vec<IrEntryIo>) {
    let used = &env.checked.raster;
    let Some((g, ty)) = env.raster.as_ref().and_then(|r| r.var(GlslStage::Vertex, CLIP_DISTANCE)) else { return };
    let mut stmts = std::mem::take(&mut f.body);
    let mut c = Code { m, f, stmts: &mut stmts };
    for slot in 0..used.clip_slots() {
        let lanes = (0..4).map(|lane| {
            let at = slot * 4 + lane;
            if at >= used.vertex_clip { return c.float(0.0); }
            let (all, at) = (c.global(g, ty), c.uint(at));
            c.element(all, Some(at))
        }).collect();
        let value = c.f.expr(ExprKind::Construct(lanes), env.vec4f);
        let to = c.f.expr(ExprKind::EntryOut(outputs.len() as u32), env.vec4f);
        c.set(to, value);
        let location = used.clip_location + slot;
        c.m.set_location_interp(location, IrInterp::Perspective);
        outputs.push(IrEntryIo { name: format!("clip_distance_{slot}"), ty: env.vec4f, binding: IrIoBinding::Location(location) });
    }
    f.body = stmts;
}

/// Fills the variables of these built-ins at the start of the fragment entry point, whose
/// varyings are loaded. Returns the samples the clip planes leave, for [`finish_fragment`].
pub(crate) fn begin_fragment(m: &mut IrModule, f: &mut IrFunction, env: &SharedEnv<'_>, inputs: &mut Vec<IrEntryIo>, position: ExprId) -> Option<ExprId> {
    let (used, raster) = (&env.checked.raster, env.raster.as_ref()?);
    let mut stmts = std::mem::take(&mut f.body);
    let mut c = Code { m, f, stmts: &mut stmts };
    let input = |c: &mut Code<'_>, inputs: &mut Vec<IrEntryIo>, name: String, ty, location| {
        inputs.push(IrEntryIo { name, ty, binding: IrIoBinding::Location(location) });
        c.f.expr(ExprKind::EntryIn(inputs.len() as u32 - 1), ty)
    };
    let var = |name| raster.var(GlslStage::Fragment, name);

    let samples = c.row(env, raster, Row::Samples);
    let sample = used.per_sample.then(|| input(&mut c, inputs, "sample_index".into(), TY_U32, SAMPLE_INDEX_LOCATION));
    let centroid = raster.interpolants.iter().any(|it| it.parts.is_some());
    let covered = (used.sample_mask_in || centroid).then(|| input(&mut c, inputs, "sample_mask_in".into(), TY_U32, SAMPLE_MASK_LOCATION));

    let centre_w = (centroid || used.vertex_clip != 0).then(|| c.centre_w(position));
    let mut clipped = None;
    if let Some(centre_w) = centre_w.filter(|_| used.vertex_clip != 0) {
        let mut distances = Vec::new();
        for slot in 0..used.clip_slots() {
            let v = input(&mut c, inputs, format!("clip_distance_{slot}"), env.vec4f, used.clip_location + slot);
            let v = c.hold(v);
            if let Some((g, ty)) = var(CLIP_DISTANCE) {
                for at in slot * 4..(slot * 4 + 4).min(used.fragment_clip) {
                    let (all, index, value) = (c.global(g, ty), c.uint(at), c.lane(v, at as usize % 4));
                    let to = c.element(all, Some(index));
                    c.set(to, value);
                }
            }
            let linear = c.op(BinOp::Mul, v, centre_w[0]);
            distances.push(c.steps(linear));
        }
        let planes = c.row(env, raster, Row::ClipPlanes);
        let mut mask = c.uint(0);
        for s in 0..WEBGL_MAX_SAMPLES {
            let at = c.uint(s);
            let mut inside = c.is(BinOp::Lt, at, samples);
            let offset = c.sample_offset(env, raster, at);
            for (slot, parts) in distances.iter().enumerate() {
                let at_sample = c.moved(*parts, offset);
                let at_sample = c.hold(at_sample);
                for plane in slot * 4..(slot * 4 + 4).min(used.vertex_clip as usize) {
                    let (bit, zero, none) = (c.uint(1 << plane), c.float(0.0), c.uint(0));
                    let enabled = c.op(BinOp::BitAnd, planes, bit);
                    let off = c.is(BinOp::Eq, enabled, none);
                    let distance = c.lane(at_sample, plane % 4);
                    let within = c.is(BinOp::Ge, distance, zero);
                    let passes = c.is(BinOp::LogicOr, off, within);
                    inside = c.is(BinOp::LogicAnd, inside, passes);
                }
            }
            let (bit, none) = (c.uint(1 << s), c.uint(0));
            let bit = c.select(inside, bit, none);
            mask = c.op(BinOp::BitOr, mask, bit);
        }
        let (none, all) = (c.uint(0), c.uint(u32::MAX));
        let unclipped = c.is(BinOp::Eq, planes, none);
        let mask = c.select(unclipped, all, mask);
        clipped = Some(c.hold(mask));
    }

    if let (Some((g, _)), Some(sample)) = (var("gl_SampleID"), sample) {
        let (to, value) = (c.global(g, TY_I32), c.convert(sample, TY_I32));
        c.set(to, value);
    }
    if let Some((g, _)) = var("gl_NumSamples") {
        let (to, value) = (c.global(g, TY_I32), c.convert(samples, TY_I32));
        c.set(to, value);
    }
    if let (Some((g, ty)), Some(sample)) = (var("gl_SamplePosition"), sample) {
        let offset = c.sample_offset(env, raster, sample);
        let axes = c.window_axes(env);
        let (offset, half) = (c.op(BinOp::Mul, offset, axes), c.float(0.5));
        let (to, value) = (c.global(g, ty), c.op(BinOp::Add, offset, half));
        c.set(to, value);
    }
    if let (Some((g, ty)), Some(covered)) = (var("gl_SampleMaskIn"), covered) {
        let coverage = c.row(env, raster, Row::Coverage);
        let mut mask = c.op(BinOp::BitAnd, covered, coverage);
        if let Some(clipped) = clipped { mask = c.op(BinOp::BitAnd, mask, clipped); }
        if let Some(sample) = sample {
            let one = c.uint(1);
            let own = c.op(BinOp::Shl, one, sample);
            mask = c.op(BinOp::BitAnd, mask, own);
        }
        let mask = c.convert(mask, TY_I32);
        let (to, value) = (c.global(g, ty), c.f.expr(ExprKind::Construct(vec![mask]), ty));
        c.set(to, value);
    }
    if let Some((g, ty)) = var("gl_SampleMask") {
        let all = c.f.expr(ExprKind::Lit(IrLit::I32(-1)), TY_I32);
        let (to, value) = (c.global(g, ty), c.f.expr(ExprKind::Construct(vec![all]), ty));
        c.set(to, value);
    }

    if let (Some(covered), Some(centre_w), true) = (covered, centre_w, centroid) {
        let vec3f = env.vec3f;
        let (to, value) = (c.global(raster.w, vec3f), c.f.expr(ExprKind::Construct(centre_w.to_vec()), vec3f));
        c.set(to, value);
        // The centre of a whole pixel, else the first sample the primitive covers.
        let mut first = c.uint(0);
        for s in (0..WEBGL_MAX_SAMPLES).rev() {
            let (bit, none, at) = (c.uint(1 << s), c.uint(0), c.uint(s));
            let bit = c.op(BinOp::BitAnd, covered, bit);
            let set = c.is(BinOp::Ne, bit, none);
            first = c.select(set, at, first);
        }
        let (one, none) = (c.uint(1), c.uint(0));
        let past = c.op(BinOp::Shl, one, samples);
        let all = c.op(BinOp::Sub, past, one);
        let seen = c.op(BinOp::BitAnd, covered, all);
        let (whole, helper) = (c.is(BinOp::Eq, seen, all), c.is(BinOp::Eq, seen, none));
        let central = c.is(BinOp::LogicOr, whole, helper);
        let first = c.hold(first);
        let offset = c.sample_offset(env, raster, first);
        let zero = c.float(0.0);
        let centre = c.vec2(zero, zero);
        let (to, value) = (c.global(raster.centroid, env.vec2f), c.select(central, centre, offset));
        c.set(to, value);

        let own = sample.map(|s| c.sample_offset(env, raster, s));
        for it in &raster.interpolants {
            let Some(parts) = it.parts else { continue };
            let Some(v) = env.varying_globals.iter().find(|v| v.0 == it.name) else { continue };
            let count = match c.m.get(it.ty) { IrTy::Array(_, n) => Some(*n), _ => None };
            let decl = env.checked.fragment.decls.iter().find_map(|d| match d {
                GlslDecl::GlobalVar(v) if v.name == it.name => Some(v.qualifiers),
                _ => None,
            }).unwrap_or_default();
            for at in 0..count.unwrap_or(1) {
                let at = count.map(|_| c.uint(at));
                let v = c.global(v.1, it.ty);
                let v = c.element(v, at);
                let linear = if it.perspective { c.op(BinOp::Mul, v, centre_w[0]) } else { v };
                for (g, part) in parts.into_iter().zip(c.steps(linear)) {
                    let to = c.global(g, it.ty);
                    let to = c.element(to, at);
                    c.set(to, part);
                }
                let offset = match own {
                    Some(own) if decl.is_sample => own,
                    _ if decl.is_centroid => c.global(raster.centroid, env.vec2f),
                    _ => continue,
                };
                let value = c.interpolate(raster, it, parts, at, offset);
                c.set(v, value);
            }
        }
    }
    f.body = stmts;
    clipped
}

/// Writes the sample mask: what the shader wrote to `gl_SampleMask` on a multisampled target,
/// without the samples outside of the clip planes.
pub(crate) fn finish_fragment(m: &mut IrModule, f: &mut IrFunction, env: &SharedEnv<'_>, outputs: &mut Vec<IrEntryIo>, clipped: Option<ExprId>) {
    let Some(raster) = &env.raster else { return };
    let mut stmts = std::mem::take(&mut f.body);
    let mut c = Code { m, f, stmts: &mut stmts };
    let written = raster.var(GlslStage::Fragment, "gl_SampleMask").map(|(g, ty)| {
        let (word, at) = (c.global(g, ty), c.uint(0));
        let word = c.element(word, Some(at));
        let (word, one, all) = (c.convert(word, TY_U32), c.uint(1), c.uint(u32::MAX));
        let samples = c.row(env, raster, Row::Samples);
        let multisampled = c.is(BinOp::Gt, samples, one);
        c.select(multisampled, word, all)
    });
    if let Some(clipped) = clipped {
        let none = c.uint(0);
        let outside = c.is(BinOp::Eq, clipped, none);
        c.stmts.push(Stmt::If(outside, vec![Stmt::Discard], Vec::new()));
    }
    let mask = match (written, clipped) {
        (Some(written), Some(clipped)) => Some(c.op(BinOp::BitAnd, written, clipped)),
        (written, clipped) => written.or(clipped),
    };
    if let Some(mask) = mask {
        let to = c.f.expr(ExprKind::EntryOut(outputs.len() as u32), TY_U32);
        c.set(to, mask);
        outputs.push(IrEntryIo { name: "sample_mask".into(), ty: TY_U32, binding: IrIoBinding::Location(SAMPLE_MASK_LOCATION) });
    }
    f.body = stmts;
}

impl Code<'_> {
    /// The target's axes along GL's window: y may point the other way.
    fn window_axes(&mut self, env: &SharedEnv<'_>) -> ExprId {
        let y = load_mp_frag_y(self.f, env);
        let (x, y) = (self.float(1.0), self.lane(y, 1));
        self.vec2(x, y)
    }
}

impl LowerCtx<'_, '_> {
    pub(super) fn lower_interpolate_at(&mut self, name: &str, args: &[GlslExpr]) -> Result<ExprId, GpuError> {
        let unknown = || GpuError::ShaderCompile(format!("'{name}' takes a fragment input"));
        let raster = self.env.raster.as_ref().ok_or_else(unknown)?;
        let it = raster.interpolants.iter().find(|it| Some(it.name.as_str()) == args.first().and_then(interpolant)).ok_or_else(unknown)?;
        let at = match &args[0].kind {
            GlslExprKind::Index(_, at) => {
                let at = self.lower_expr(at)?;
                Some(at)
            }
            _ => None,
        };
        let point = match args.get(1) {
            Some(arg) => {
                let point = self.lower_expr(arg)?;
                Some(self.coerce(point, if name == "interpolateAtSample" { TY_U32 } else { self.env.vec2f }))
            }
            None => None,
        };
        let Some(parts) = it.parts else { return self.lower_expr(&args[0]) };
        let env = self.env;
        let mut c = Code { m: self.m, f: self.f, stmts: &mut self.stmts };
        let at = at.map(|at| c.hold(at));
        let offset = match (name, point) {
            ("interpolateAtSample", Some(sample)) => c.sample_offset(env, raster, sample),
            (_, Some(offset)) => {
                let axes = c.window_axes(env);
                c.op(BinOp::Mul, offset, axes)
            }
            _ => c.global(raster.centroid, env.vec2f),
        };
        let offset = c.hold(offset);
        Ok(c.interpolate(raster, it, parts, at, offset))
    }
}
