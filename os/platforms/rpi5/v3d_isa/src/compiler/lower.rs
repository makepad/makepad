//! Adapter for the shared native draw entry points. Project vectors, arrays,
//! matrices and structures onto scalar words before assigning physical RFs.
use std::collections::{BTreeMap, BTreeSet};
use makepad_shader::{
    shader_ir::*,
    shader_ir_draw::{build_sass_entries, SassDrawInfo, SassInterp, SassLane,
        SASS_ATTR_GENERIC, SASS_ATTR_INSTANCE_ID, SASS_ATTR_POSITION, SASS_ATTR_VERTEX_ID},
    shader_output::{ShaderOutput, TextureType},
    shader_types::ShaderTypes,
};
use super::{math::lane, Attribute, ColorFormat, CompiledV3dProgram, ShaderBuilder,
    TextureBinding, UniformSource, Value};
use crate::isa::{Add, Cond};

impl CompiledV3dProgram {
    pub fn compile(output: &ShaderOutput, ir: &mut IrModule, types: &impl ShaderTypes)
        -> Result<Self, String>
    {
        let info = build_sass_entries(output, ir, types)?;
        compile_draw(ir, &info)
    }
}

pub fn compile_draw(ir: &IrModule, info: &SassDrawInfo) -> Result<CompiledV3dProgram, String> {
    compile_draw_with_format(ir, info, ColorFormat::Rgba8)
}

pub fn compile_draw_with_format(ir: &IrModule, info: &SassDrawInfo, format: ColorFormat)
    -> Result<CompiledV3dProgram, String>
{
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    for entry in [info.vertex, info.fragment] {
        makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, ExprId::MAX as usize)?;
        makepad_shader::shader_ir_opt::optimize_entry(&mut m, entry,
            makepad_shader::shader_ir_opt::IrOptOptions { fast_math: !ir.precise });
    }
    let varyings: Vec<_> = info.varyings.iter().filter(|v| v.addr >= SASS_ATTR_GENERIC).collect();
    if varyings.len() > u128::BITS as usize {
        return Err("varyings exceed the native draw interface".into());
    }
    let mut frag = Lower::new(&m, info, true)?;
    let coord = frag.b.frag_coord();
    for v in info.varyings.iter().filter(|v| v.addr < SASS_ATTR_GENERIC) {
        let i = v.addr.checked_sub(SASS_ATTR_POSITION).ok_or("fragment position address")? / 4;
        let mut value = *coord.get(i as usize).ok_or("fragment position component")?;
        if i == 3 { value = frag.b.unary(Add::Recip, value); }
        frag.bind(v, value)?;
    }
    for (i, v) in varyings.iter().enumerate() {
        let w = (v.interp == SassInterp::Perspective).then_some(coord[3]);
        let value = frag.b.varying(i as u8, w);
        frag.bind(v, value)?;
    }
    frag.block(&frag.f.body)?;
    let mut colors = BTreeMap::new();
    let one = frag.b.float(1.);
    for lane in &info.fs_out {
        if lane.addr >= 8 * 16 { return Err("invalid fragment target".into()); }
        let rgba = colors.entry((lane.addr / 16) as u8).or_insert([frag.zero, frag.zero, frag.zero, one]);
        rgba[(lane.addr as usize / 4) % 4] = frag.get(lane)?;
    }
    if colors.is_empty() { return Err("missing fragment color output".into()); }
    for (target, rgba) in colors { frag.b.color(target, format, rgba); }
    let live = frag.b.live_varyings()?;
    let fs = frag.b.finish().map_err(|e| format!("fragment stage: {e}"))?;

    let mut vert = Lower::new(&m, info, false)?;
    let geometry_words = u16::try_from(info.geometry_words).map_err(|_| "geometry stride")?;
    let instance_words = u16::try_from(info.instance_words).map_err(|_| "instance stride")?;
    let base = geometry_words.div_ceil(4) * 4;
    for lane in &info.vs_in {
        let value = match lane.addr {
            SASS_ATTR_INSTANCE_ID => vert.b.query(Add::Iid),
            SASS_ATTR_VERTEX_ID => return Err("vertex ID requires a configured VPM input".into()),
            addr => {
                let index = addr.checked_sub(SASS_ATTR_GENERIC).ok_or("attribute address")? / 4;
                let index = u16::try_from(index).map_err(|_| "attribute index")?;
                let row = if index < base { index } else { index - base + geometry_words };
                vert.b.attribute(row)
            }
        };
        vert.bind(lane, value)?;
    }
    vert.block(&vert.f.body)?;
    let mut clip = [vert.zero; 4];
    for (i, word) in clip.iter_mut().enumerate() {
        let lane = info.varyings.iter().find(|v| v.addr == SASS_ATTR_POSITION + 4 * i as u32)
            .ok_or("incomplete vertex position")?;
        *word = vert.get(lane)?;
    }
    let mut flat_shade_mask = 0;
    let mut values = Vec::new();
    for (i, &id) in live.iter().enumerate() {
        let lane = varyings[id as usize];
        if lane.interp == SassInterp::Flat { flat_shade_mask |= 1u128 << i; }
        values.push(vert.get(lane)?);
    }
    let mut coord = vert.b.clone();
    coord.vertex_outputs(true, clip, &[]);
    vert.b.vertex_outputs(false, clip, &values);
    let cs = coord.finish().map_err(|e| format!("coordinate stage: {e}"))?;
    let vs = vert.b.finish().map_err(|e| format!("vertex stage: {e}"))?;
    let mut attributes = Vec::new();
    for (instance, first, stride) in [(false, 0, geometry_words), (true, geometry_words, instance_words)] {
        for offset in (0..stride).step_by(4) {
            let words = (stride - offset).min(4);
            let used = |size: u16| size.saturating_sub(first + offset).min(words) as u8;
            let cs_words = used(cs.vpm_input_words);
            let vs_words = used(vs.vpm_input_words);
            if cs_words != 0 || vs_words != 0 {
                attributes.push(Attribute { instance, offset, words: words as u8, cs_words, vs_words });
            }
        }
    }
    if attributes.len() > 31 { return Err("GL Shader State exceeds 31 attributes".into()); }
    let textures = info.textures.iter().map(|t| TextureBinding { io: t.io, sampler: t.sampler, state: None }).collect();
    let program = CompiledV3dProgram {
        cs, vs, fs, geometry_words, instance_words, attributes, textures,
        varying_count: live.len() as u8, flat_shade_mask, point_size: false,
        uses_discard: frag.uses_discard, writes_z: false,
    };
    #[cfg(debug_assertions)]
    program.validate()?;
    Ok(program)
}

fn width(m: &IrModule, ty: TyId) -> usize {
    match m.get(ty) {
        IrTy::Void => 0,
        IrTy::Mat(c, r) => usize::from(*c) * usize::from(*r),
        IrTy::Array(elem, n) => *n as usize * width(m, *elem),
        IrTy::Struct(s) => m.structs[*s as usize].fields.iter().map(|f| width(m, f.ty)).sum(),
        _ => m.lanes(ty).max(1) as usize,
    }
}

fn literal(lit: &IrLit, sc: IrScalar) -> Result<u32, String> {
    Ok(match *lit {
        IrLit::F32(f) | IrLit::F16(f) | IrLit::BF16(f) => f.to_bits(),
        IrLit::AbstractFloat(f) => (f as f32).to_bits(),
        IrLit::AbstractInt(i) if sc.is_float() => (i as f32).to_bits(),
        IrLit::AbstractInt(i) => i as u32,
        IrLit::Bool(b) => if b { u32::MAX } else { 0 },
        IrLit::I8(i) => i as u32,
        IrLit::I16(i) => i as u32,
        IrLit::I32(i) => i as u32,
        IrLit::U8(i) => i as u32,
        IrLit::U16(i) => i as u32,
        IrLit::U32(i) => i,
        IrLit::I64(_) | IrLit::U64(_) => return Err("64-bit draws are unsupported".into()),
    })
}

struct Lower<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    info: &'a SassDrawInfo,
    b: ShaderBuilder,
    // The global rows precede the local rows. Each assignment replaces only
    // the selected lanes, preserving the previous version for other paths.
    rows: Vec<Vec<Value>>,
    all: Value,
    zero: Value,
    path: Value,
    repeat: Option<Value>,
    retired: Value,
    fragment: bool,
    uses_discard: bool,
}

impl<'a> Lower<'a> {
    fn new(m: &'a IrModule, info: &'a SassDrawInfo, fragment: bool) -> Result<Self, String> {
        let entry = if fragment { info.fragment } else { info.vertex };
        let f = m.functions.get(entry as usize).ok_or("missing shader entry")?;
        if !f.params.is_empty() || f.ret != TY_VOID { return Err("expected native draw entry".into()); }
        let mut b = ShaderBuilder::default();
        let zero = b.bits(0);
        let all = b.bits(u32::MAX);
        let rows = m.globals.iter().map(|g| g.ty).chain(f.locals.iter().map(|l| l.ty))
            .map(|ty| vec![zero; width(m, ty)]).collect();
        Ok(Self {
            m, f, info, b, rows, zero, all, path: all, repeat: None,
            retired: zero, fragment, uses_discard: false,
        })
    }

    fn bind(&mut self, lane: &SassLane, v: Value) -> Result<(), String> {
        *self.rows.get_mut(lane.global as usize).and_then(|r| r.get_mut(lane.comp as usize))
            .ok_or("input lane outside global")? = v;
        Ok(())
    }

    fn get(&self, lane: &SassLane) -> Result<Value, String> {
        self.rows.get(lane.global as usize).and_then(|r| r.get(lane.comp as usize))
            .copied().ok_or_else(|| "output lane outside global".into())
    }

    fn local(&self, l: LocalId) -> usize { self.m.globals.len() + l as usize }

    fn scalar(&self, ty: TyId) -> IrScalar {
        if ty == TY_AINT { IrScalar::I32 } else { self.m.scalar_of(ty).unwrap_or(IrScalar::F32) }
    }

    fn field(&self, base: ExprId, field: u32) -> Result<usize, String> {
        let IrTy::Struct(s) = self.m.get(self.f.ty_of(base)) else { return Err("field on non-struct".into()); };
        let fields = &self.m.structs[*s as usize].fields;
        if field as usize >= fields.len() { return Err("invalid field".into()); }
        Ok(fields[..field as usize].iter().map(|f| width(self.m, f.ty)).sum())
    }

    fn texture(&self, expr: ExprId, sampler: Option<u32>) -> Result<u32, String> {
        let ExprKind::Global(g) = self.f.exprs[expr as usize].kind else { return Err("expected texture global".into()); };
        self.info.textures.iter().position(|t| t.global == g && (sampler.is_none() || t.sampler == sampler))
            .map(|i| i as u32).ok_or_else(|| "missing texture or sampler binding".into())
    }

    fn constant_index(&self, id: ExprId) -> Option<usize> {
        match self.f.exprs[id as usize].kind {
            ExprKind::Lit(IrLit::I32(i)) => usize::try_from(i).ok(),
            ExprKind::Lit(IrLit::U32(i)) => Some(i as usize),
            ExprKind::Lit(IrLit::AbstractInt(i)) => usize::try_from(i).ok(),
            ExprKind::Convert(e) => self.constant_index(e),
            _ => None,
        }
    }

    // Keep uniform blocks as views until the last static projection. A
    // reference to one pass field need not materialize the other matrices.
    fn uniform_view(&self, id: ExprId) -> Result<Option<(usize, usize)>, String> {
        let expr = &self.f.exprs[id as usize];
        let (base, offset) = match expr.kind {
            ExprKind::Global(g) => return Ok(self.info.uniforms.iter()
                .find(|u| u.global == g).map(|u| (u.io, 0))),
            ExprKind::Field(base, k) => (base, self.field(base, k)?),
            ExprKind::Index(base, i) => {
                let Some(index) = self.constant_index(i) else { return Ok(None); };
                let n = width(self.m, expr.ty);
                if n == 0 || index >= width(self.m, self.f.ty_of(base)) / n {
                    return Err("index out of range".into());
                }
                (base, index * n)
            }
            _ => return Ok(None),
        };
        Ok(self.uniform_view(base)?.map(|(io, start)| (io, start + offset)))
    }

    fn eval(&mut self, id: ExprId) -> Result<Vec<Value>, String> {
        if id == NO_EXPR { return Ok(Vec::new()); }
        let Expr { ty, kind } = &self.f.exprs[id as usize];
        let ty = *ty;
        let n = width(self.m, ty);
        let sc = self.scalar(ty);
        if let Some((io, start)) = self.uniform_view(id)? {
            return (start..start+n).map(|index| {
                let word = u32::try_from(index).map_err(|_| "uniform offset overflow")?;
                Ok(self.b.load(UniformSource::User { io, word }))
            }).collect();
        }
        let value = match *kind {
            ExprKind::Lit(ref lit) => vec![self.b.bits(literal(lit, sc)?)],
            ExprKind::Local(l) => self.rows[self.local(l)].clone(),
            ExprKind::Global(g) => self.rows[g as usize].clone(),
            ExprKind::InstanceIndex => vec![self.b.query(Add::Iid)],
            ExprKind::Field(base, k) => {
                let offset = self.field(base, k)?;
                self.eval(base)?.get(offset..offset + n).ok_or("field out of range")?.to_vec()
            }
            ExprKind::Swizzle(base, comp, count) => {
                let v = self.eval(base)?;
                comp[..count as usize].iter().map(|&i| v[i as usize]).collect()
            }
            ExprKind::Index(base, index) => {
                let v = self.eval(base)?;
                if let Some(i) = self.constant_index(index) {
                    v.get(i*n..i*n+n).ok_or("index out of range")?.to_vec()
                } else {
                    let i = self.eval(index)?[0];
                    let mut out = vec![self.zero; n];
                    for (k, part) in v.chunks_exact(n).enumerate() {
                        let j = self.b.bits(k as u32);
                        let pred = self.b.compare(Add::Xor, Cond::PUSHZ, false, i, j);
                        for (dst, &x) in out.iter_mut().zip(part) {
                            *dst = self.b.select(pred, x, *dst);
                        }
                    }
                    out
                }
            }
            ExprKind::Deref(e) | ExprKind::AddrOf(e) | ExprKind::Bitcast(e) => self.eval(e)?,
            ExprKind::Convert(e) => {
                let from = self.scalar(self.f.ty_of(e));
                self.eval(e)?.into_iter().map(|v| self.b.cast(v, from, sc)).collect()
            }
            ExprKind::Construct(ref args) => {
                let mut v = Vec::new();
                for &e in args { v.extend(self.eval(e)?); }
                if v.is_empty() { v.resize(n, self.zero); }
                if v.len() == 1 && n > 1 {
                    if let IrTy::Mat(_, r) = self.m.get(ty) {
                        let diag = v[0];
                        v = (0..n).map(|i| if i % (*r as usize + 1) == 0 { diag } else { self.zero }).collect();
                    } else { v.resize(n, v[0]); }
                }
                v
            }
            ExprKind::Unary(op, e) => {
                let a = self.eval(e)?;
                a.into_iter().map(|x| match op {
                    UnOp::Neg if sc.is_float() => self.b.binary(Add::Fsub, self.zero, x),
                    UnOp::Neg => self.b.unary(Add::Neg, x),
                    UnOp::BitNot | UnOp::Not => self.b.unary(Add::Not, x),
                }).collect()
            }
            ExprKind::Binary(op, a, b) => self.binary(op, a, b)?,
            ExprKind::Builtin(op, ref args) => {
                let args = args.iter().map(|&e| self.eval(e)).collect::<Result<Vec<_>, _>>()?;
                self.b.builtin(op, sc, &args)?
            }
            ExprKind::Select(c, a, b) => {
                let (test, yes, no) = (self.eval(c)?, self.eval(a)?, self.eval(b)?);
                (0..n).map(|i| self.b.select(lane(&test, i), lane(&yes, i), lane(&no, i))).collect()
            }
            ExprKind::TexSize(tex) => {
                let slot = self.texture(tex, None)?;
                (0..2).map(|axis| self.b.load(UniformSource::TextureSize { slot, axis })).collect()
            }
            ExprKind::Sample(ref sample) => {
                if sample.tex_type != TextureType::Texture2d { return Err("expected 2D sampler".into()); }
                let slot = self.texture(sample.tex, Some(sample.sampler))?;
                let uv = self.eval(sample.coord)?.try_into().map_err(|_| "expected vec2 coordinates")?;
                let lod = match sample.kind {
                    SampleKind::Implicit => None,
                    SampleKind::Lod => Some(self.eval(sample.lod)?[0]),
                    _ => return Err(format!("unsupported sample mode {:?}", sample.kind)),
                };
                self.b.sample(slot, uv, lod)[..n].to_vec()
            }
            // In the single-view draw ABI there is no XR depth surface.
            ExprKind::DepthClip(_, color, _) => self.eval(color)?,
            ExprKind::Nop => Vec::new(),
            _ => return Err(format!("unsupported draw expression {kind:?}")),
        };
        if value.len() != n {
            return Err(format!("{kind:?} expected {n} words, got {}", value.len()));
        }
        Ok(value)
    }

    fn binary(&mut self, op: BinOp, a: ExprId, b: ExprId) -> Result<Vec<Value>, String> {
        let (ta, tb) = (self.f.ty_of(a), self.f.ty_of(b));
        let (lhs, rhs) = (self.eval(a)?, self.eval(b)?);
        self.b.arithmetic(op, self.scalar(ta), (self.m.get(ta), &lhs), (self.m.get(tb), &rhs))
    }

    fn root(&self, mut expr: ExprId) -> Result<usize, String> {
        loop {
            expr = match self.f.exprs[expr as usize].kind {
                ExprKind::Local(l) => return Ok(self.local(l)),
                ExprKind::Global(g) => return Ok(g as usize),
                ExprKind::Field(e, _) | ExprKind::Swizzle(e, ..) | ExprKind::Index(e, _)
                | ExprKind::AddrOf(e) | ExprKind::Deref(e) => e,
                _ => return Err("invalid assignment target".into()),
            };
        }
    }

    fn columns(&self, id: ExprId) -> Result<Vec<usize>, String> {
        let n = width(self.m, self.f.ty_of(id));
        let (base, offset) = match self.f.exprs[id as usize].kind {
            ExprKind::Local(_) | ExprKind::Global(_) => return Ok((0..n).collect()),
            ExprKind::AddrOf(e) | ExprKind::Deref(e) => return self.columns(e),
            ExprKind::Field(e, k) => (e, self.field(e, k)?),
            ExprKind::Swizzle(e, mask, count) => {
                let lanes = self.columns(e)?;
                return Ok(mask[..count as usize].iter().map(|&i| lanes[i as usize]).collect());
            }
            ExprKind::Index(e, i) => (e, n * self.constant_index(i).ok_or("nested dynamic store")?),
            _ => return Err("invalid assignment projection".into()),
        };
        Ok(self.columns(base)?.get(offset..offset + n).ok_or("store outside variable")?.to_vec())
    }

    fn write(&mut self, root: usize, columns: &[usize], values: &[Value], mask: Value) -> Result<(), String> {
        if columns.len() != values.len() { return Err("assignment width mismatch".into()); }
        for (&column, &src) in columns.iter().zip(values) {
            let slot = &mut self.rows[root][column];
            *slot = if mask == self.all { src } else { self.b.select(mask, src, *slot) };
        }
        Ok(())
    }

    fn store(&mut self, lhs: ExprId, values: &[Value]) -> Result<(), String> {
        let root = self.root(lhs)?;
        if let ExprKind::Index(base, i) = self.f.exprs[lhs as usize].kind {
            if self.constant_index(i).is_none() {
                let index = self.eval(i)?[0];
                for (j, columns) in self.columns(base)?.chunks_exact(values.len()).enumerate() {
                    let k = self.b.bits(j as u32);
                    let eq = self.b.compare(Add::Xor, Cond::PUSHZ, false, index, k);
                    let mask = self.b.binary(Add::And, self.path, eq);
                    self.write(root, columns, values, mask)?;
                }
                return Ok(());
            }
        }
        self.write(root, &self.columns(lhs)?, values, self.path)
    }

    fn written(&self, body: &[Stmt], roots: &mut BTreeSet<usize>) -> Result<(), String> {
        for stmt in body {
            match stmt {
                Stmt::Assign(lhs, _) | Stmt::CompoundAssign(lhs, ..) => { roots.insert(self.root(*lhs)?); }
                Stmt::If(_, yes, no) => {
                    self.written(yes, roots)?;
                    self.written(no, roots)?;
                }
                Stmt::Loop(inner) | Stmt::For(_, _, _, inner) => self.written(inner, roots)?,
                _ => {}
            }
        }
        Ok(())
    }

    // Only the loop latch branches. Each iteration computes values for the
    // whole SIMD group and commits writes under the current lane mask.
    fn repeat_block(&mut self, range: Option<(usize, Value)>, body: &[Stmt]) -> Result<(), String> {
        let parent = self.path;
        let outer = self.repeat;
        let mut roots = BTreeSet::new();
        self.written(body, &mut roots)?;
        if let Some((i, _)) = range { roots.insert(i); }
        let mut carried = Vec::new();
        for row in roots {
            for (col, value) in self.rows[row].iter_mut().enumerate() {
                let reg = self.b.unary(Add::Mov, *value);
                *value = reg;
                carried.push((row, col, reg));
            }
        }
        let retired = self.b.unary(Add::Mov, self.retired);
        self.retired = retired;
        let active = self.b.unary(Add::Mov, parent);
        self.b.start_loop();
        self.path = active;
        if let Some((var, end)) = range {
            let in_range = self.b.scalar(BinOp::Lt, IrScalar::U32, self.rows[var][0], end)?;
            self.path = self.b.binary(Add::And, active, in_range);
        }
        self.repeat = Some(self.path);
        self.block(body)?;
        let remaining = self.repeat.take().ok_or("missing loop mask")?;
        let running = self.b.unary(Add::Not, self.retired);
        let next = self.b.binary(Add::And, remaining, running);
        if let Some((var, _)) = range {
            let one = self.b.bits(1);
            let value = self.b.binary(Add::Add, self.rows[var][0], one);
            self.rows[var][0] = self.b.select(next, value, self.rows[var][0]);
        }

        // Snapshot the right-hand sides before overwriting any carried value.
        let mut updates = Vec::new();
        for (row, col, reg) in carried {
            let slot = &mut self.rows[row][col];
            if *slot != reg {
                updates.push((reg, self.b.unary(Add::Mov, *slot)));
                *slot = reg;
            }
        }
        for (reg, src) in updates { self.b.assign(reg, src); }
        if retired != self.retired { self.b.assign(retired, self.retired); }
        self.retired = retired;
        self.b.assign(active, next);
        self.b.repeat_while_any(active)?;
        self.repeat = outer;
        let running = self.b.unary(Add::Not, retired);
        self.path = self.b.binary(Add::And, parent, running);
        Ok(())
    }

    fn block(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        for stmt in stmts {
            if self.path == self.zero { break; }
            match *stmt {
                Stmt::Local(l, init) => {
                    let index = self.local(l);
                    if init != NO_EXPR {
                        let value = self.eval(init)?;
                        if value.len() != self.rows[index].len() { return Err("local width mismatch".into()); }
                        self.rows[index] = value;
                    } else { self.rows[index].fill(self.zero); }
                }
                Stmt::Assign(lhs, rhs) => {
                    let value = self.eval(rhs)?;
                    self.store(lhs, &value)?;
                }
                Stmt::CompoundAssign(lhs, op, rhs) => {
                    let value = self.binary(op, lhs, rhs)?;
                    self.store(lhs, &value)?;
                }
                Stmt::Expr(e) => { self.eval(e)?; }
                Stmt::If(e, ref yes, ref no) => {
                    let parent = self.path;
                    let pred = self.eval(e)?[0];
                    let inv = self.b.unary(Add::Not, pred);
                    let yes_mask = self.b.binary(Add::And, parent, pred);
                    let no_mask = self.b.binary(Add::And, parent, inv);
                    self.path = yes_mask;
                    self.block(yes)?;
                    let first = self.path;
                    self.path = no_mask;
                    self.block(no)?;
                    self.path = if first == yes_mask && self.path == no_mask {
                        parent
                    } else {
                        self.b.binary(Add::Or, first, self.path)
                    };
                }
                Stmt::Loop(ref body) => self.repeat_block(None, body)?,
                Stmt::For(l, a, b, ref body) => {
                    let var = self.local(l);
                    let (start, end) = (self.eval(a)?[0], self.eval(b)?[0]);
                    self.rows[var][0] = start;
                    self.repeat_block(Some((var, end)), body)?;
                }
                Stmt::Break | Stmt::Continue => {
                    let running = self.repeat.ok_or("loop control outside loop")?;
                    if matches!(stmt, Stmt::Break) {
                        let keep = self.b.unary(Add::Not, self.path);
                        self.repeat = Some(self.b.binary(Add::And, running, keep));
                    }
                    self.path = self.zero;
                }
                Stmt::Discard | Stmt::Return(_) => {
                    if matches!(stmt, Stmt::Discard) {
                        if !self.fragment { return Err("discard outside fragment stage".into()); }
                        self.uses_discard = true;
                        self.b.discard(self.path);
                    }
                    self.retired = self.b.binary(Add::Or, self.retired, self.path);
                    self.path = self.zero;
                }
            }
        }
        Ok(())
    }
}
