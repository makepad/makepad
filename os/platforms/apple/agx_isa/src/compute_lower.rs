// SPDX-License-Identifier: MIT OR Apache-2.0
//! Apple9 direct compute. The returned layout is the single source of byte
//! offsets for both the launch roots and the optional read-only parameter block.
mod alu;
mod capabilities;
mod memory;

use crate::binary::{AgxDrawBinary, DrawOptions, DrawSource};
use crate::compute_emit::{Emitter, Result};
use crate::compute_regalloc::{last_uses, Reg};
use apple_agx::apple9::{
    compute_isa::{Access, ComputeCapability as Cap, ComputeError, ComputeId, DeviceAddress,
        DeviceBase, DeviceFormat, FloatOp, FloatType},
    desc::{APPLE9_COMPUTE_DIRECT_MAX_RESOURCES, APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE},
    isa::{Apple9Bitop as Bit, Apple9PredCond as Pred},
};
use makepad_os_gpu_exec::{DrawMeta, IsaBackend, KernelMeta, NativeDraw, NativeKernel};
use makepad_shader::{
    shader_ir::*,
    shader_ir_compute::{compute_target_layout, prune_const_ifs, ComputeLayout, ComputeSlotKind, ComputeTarget},
    shader_ir_draw::{SassDrawInfo, SASS_ATTR_GENERIC, SASS_MAX_ATTRIBUTES, SASS_MAX_VARYING_LANES},
    shader_ir_inline::inline_entry,
    shader_ir_opt::optimize_entry,
};

#[derive(Debug, PartialEq, Eq)]
pub enum CompileError {
    Encoding(ComputeError),
    Builtin { op: Builtin, error: ComputeError },
    Unsupported(String),
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encoding(error) => write!(f, "{error:?}"),
            Self::Builtin { op, error } => write!(f, "{op:?} requires {error:?}"),
            Self::Unsupported(message) => f.write_str(message),
        }
    }
}

impl From<ComputeError> for CompileError {
    fn from(e: ComputeError) -> Self { Self::Encoding(e) }
}
impl From<String> for CompileError {
    fn from(e: String) -> Self { Self::Unsupported(e) }
}
impl From<&str> for CompileError {
    fn from(e: &str) -> Self { Self::Unsupported(e.into()) }
}

pub struct AgxIsaBackend;

impl IsaBackend for AgxIsaBackend {
    fn compile_compute(&self, ir: &IrModule, entry: FuncId)
        -> std::result::Result<(NativeKernel, ComputeLayout), String>
    {
        compile_compute_ir(ir, entry).map_err(|e| format!("Apple9 compute: {e}"))
    }

    fn compile_draw(&self, ir: &IrModule, info: &SassDrawInfo) -> std::result::Result<NativeDraw, String> {
        // The linker already built the two stage roots. Its resource IDs refer
        // to the merged IR and its byte offsets to VkExec's packed argument bank.
        let valid = |g: GlobalId| (g as usize) < ir.globals.len();
        if info.vertex == info.fragment || info.vertex as usize >= ir.functions.len()
            || info.fragment as usize >= ir.functions.len()
            || info.geometry_words.div_ceil(4) + info.instance_words.div_ceil(4) > SASS_MAX_ATTRIBUTES
            || info.vs_in.iter().chain(&info.varyings).chain(&info.fs_out).any(|l| !valid(l.global))
            || info.varyings.iter().any(|l| l.addr >= SASS_ATTR_GENERIC + 4 * SASS_MAX_VARYING_LANES as u32)
        {
            return Err("invalid Apple9 draw interface".into());
        }
        let mut cursor = 0u32;
        let mut field = |offset, words: u32| {
            if offset != cursor || words == 0 || words > (info.cbuf0_bytes - cursor) / 4 { return false; }
            cursor += 4 * words;
            true
        };
        if info.uniforms.iter().any(|u| !valid(u.global) || !field(u.offset, u.words))
            || info.textures.iter().any(|t| !valid(t.global) || !field(t.offset, 1))
            || info.tex_sizes.iter().any(|&(i, at)| i as usize >= info.textures.len() || !field(at, 2))
            || cursor != info.cbuf0_bytes
        {
            return Err("invalid Apple9 draw constant bank".into());
        }
        let options = DrawOptions { blend: None, ..Default::default() };
        let bin = AgxDrawBinary::compile_entries(ir, info, options, DrawSource::Vulkan)?;
        Ok(NativeDraw { code: bin.encode()?.into(), meta: DrawMeta::AgxDraw })
    }
}

/// Compile a checked body through STOP. The launch arena owns prefetch padding,
/// the entry block and resource addresses. The caller must supply aligned
/// buffers and valid indices. Byte indices synthesized by IMAD must fit u32.
/// `layout.param_binding` is the optional final launch root, and all offsets
/// refer to the unmodified common parameter block, including its address slots.
pub fn compile_compute_ir(ir: &IrModule, entry: FuncId) -> Result<(NativeKernel, ComputeLayout)> {
    let f = ir.functions.get(entry as usize).ok_or("invalid compute entry")?;
    if f.entry.as_ref().map(|e| e.stage) != Some(IrStage::Compute) || f.ret != TY_VOID || !f.params.is_empty() {
        return Err("expected a parameterless void compute entry".into())
    }
    let mut m = ir.clone();
    // Normalize explicit entry returns (including nested early exits) with
    // the same one-shot loop transformation used for helper calls.
    let entry = makepad_shader::shader_ir_compute::build_compute_entry(&mut m, entry);
    inline_entry(&mut m, entry, crate::MAX_ENTRY_EXPRS)?;
    prune_const_ifs(&mut m, entry);
    let f = &m.functions[entry as usize];
    capabilities::check(&m, f)?;
    // Use the common physical-address ABI, including structured parameters
    // and uniform blocks. The MSL text layout excludes both of these forms.
    let mut layout = compute_target_layout(&m, ComputeTarget::Spirv)?;
    if !layout.textures.is_empty() || !layout.storage_textures.is_empty() || !layout.samplers.is_empty() {
        return Err("Apple9 direct compute only supports buffer resources".into())
    }
    let params = layout.slots.iter().any(|s| matches!(s.kind, ComputeSlotKind::Param { .. })
        || s.length_offset.is_some());
    let count = layout.buffers.len() + usize::from(params);
    if count > APPLE9_COMPUTE_DIRECT_MAX_RESOURCES {
        return Err(format!("Apple9 direct launch needs {count} resources, maximum {APPLE9_COMPUTE_DIRECT_MAX_RESOURCES}").into())
    }
    layout.param_binding = params.then_some(count as u32);
    layout.param_binding_size = if params { layout.push_size } else { 0 };
    if !matches!(layout.workgroup.into_iter().try_fold(1u32, u32::checked_mul), Some(1..=1024)) {
        return Err("Apple9 workgroup must have 1..=1024 threads".into())
    }

    optimize_entry(&mut m, entry, Default::default());
    let f = &m.functions[entry as usize];
    let mut lower = Lower {
        m: &m, f, layout: &layout, out: Emitter::new()?,
        locals: vec![Vec::new(); f.locals.len()], last: last_uses(f),
    };
    lower.block(&f.body, None)?;
    if layout.shared_bytes != 0 || layout.dynamic_shared_bytes != 0 {
        return Err("unverified Apple9 threadgroup allocation".into())
    }
    if count == 0 { return Err("Apple9 direct launch requires at least one resource".into()) }
    let (bytes, registers) = lower.out.finish(count)?;
    let meta = KernelMeta::AgxLaunch {
        registers, resource_count: count as u8, uniform_bytes: layout.param_binding_size,
        shared_bytes: layout.shared_bytes, scratch_bytes: 0, workgroup: layout.workgroup,
    };
    Ok((NativeKernel { code: bytes.into(), meta }, layout))
}

// Defer selectors through swizzles and immutable bindings. Reading group_id().x
// must never request the unverified Z selector. Each materialized lane occupies
// one GPR, including a narrow scalar held in its low bits.
#[derive(Clone)]
enum Word {
    Gpr(Reg),
    Id(ComputeId),
    Const(u32),
}

type Value = Vec<Word>;

struct Lower<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    layout: &'a ComputeLayout,
    out: Emitter,
    locals: Vec<Value>,
    last: Vec<usize>,
}

fn words(regs: Vec<Reg>) -> Value { regs.into_iter().map(Word::Gpr).collect() }

fn lane<T>(v: &[T], i: usize) -> Result<&T> {
    v.get(if v.len() == 1 { 0 } else { i }).ok_or_else(|| "invalid vector width".into())
}

impl Lower<'_> {
    fn scalar(&self, ty: TyId) -> Result<IrScalar> {
        match self.m.get(ty) {
            IrTy::Scalar(s) | IrTy::Vec(_, s) if s.width() <= 4 => Ok(*s),
            t => Err(format!("unsupported Apple9 scalar or vector {t:?}").into()),
        }
    }

    fn reg(&mut self, w: &Word) -> Result<Reg> {
        match *w {
            Word::Id(id) => self.out.read_id(id),
            Word::Const(0) => Ok(self.out.zero.clone()),
            Word::Const(bits) => self.out.literal(bits),
            Word::Gpr(ref r) => Ok(r.clone()),
        }
    }

    fn eval(&mut self, id: ExprId) -> Result<Vec<Reg>> {
        self.expr(id)?.iter().map(|w| self.reg(w)).collect()
    }

    fn one(&mut self, id: ExprId) -> Result<Reg> {
        let v = self.eval(id)?;
        if v.len() != 1 { return Err("expected scalar expression".into()) }
        Ok(v[0].clone())
    }

    fn constant(&self, id: ExprId) -> Option<u32> {
        match self.f.exprs[id as usize].kind {
            ExprKind::Lit(IrLit::U32(n)) => Some(n),
            ExprKind::Lit(IrLit::I32(n)) => n.try_into().ok(),
            ExprKind::Local(l) => match &self.locals[l as usize][..] {
                [Word::Const(n)] => Some(*n),
                _ => None,
            },
            ExprKind::Convert(e) => self.constant(e),
            _ => None,
        }
    }

    fn expr(&mut self, id: ExprId) -> Result<Value> {
        let Expr { ty, kind } = &self.f.exprs[id as usize];
        let ty = *ty;
        match kind {
            ExprKind::Nop => Ok(vec![]),
            ExprKind::Lit(lit) => self.literal(*lit),
            ExprKind::Local(l) => {
                let v = &self.locals[*l as usize];
                if v.is_empty() { return Err("unbound Apple9 local".into()) }
                Ok(v.clone())
            }
            ExprKind::Swizzle(e, lanes, n) => {
                let v = self.expr(*e)?;
                lanes[..*n as usize].iter().map(|&i|
                    v.get(i as usize).cloned().ok_or_else(|| "invalid swizzle".into())).collect()
            }
            ExprKind::Index(base, i) if matches!(self.m.get(self.f.ty_of(*base)), IrTy::Vec(..)) => {
                let v = self.expr(*base)?;
                let k = self.constant(*i).ok_or("dynamic vector index")?;
                Ok(vec![v.get(k as usize).ok_or("vector index out of bounds")?.clone()])
            }
            ExprKind::Global(_) | ExprKind::Index(..) | ExprKind::Field(..) => {
                let addr = self.address(id, Access::Load)?;
                Ok(words(self.load(&addr, ty)?))
            }
            ExprKind::Construct(args) => {
                self.scalar(ty)?;
                let mut v = Vec::new();
                for &e in args { v.extend(self.expr(e)?); }
                let n = self.m.lanes(ty) as usize;
                if v.len() == 1 { v.resize(n, v[0].clone()); }
                if v.len() != n { return Err("invalid vector constructor".into()) }
                Ok(v)
            }
            ExprKind::Bitcast(e) => {
                let from = self.scalar(self.f.ty_of(*e))?;
                let to = self.scalar(ty)?;
                if from.width() != to.width() || self.m.lanes(ty) != self.m.lanes(self.f.ty_of(*e)) {
                    return Err("unsupported reshaping bitcast".into())
                }
                if from.width() < 4 && to.is_int() {
                    return self.eval(*e)?.iter().map(|r| self.narrow(r, to).map(Word::Gpr)).collect()
                }
                self.expr(*e)
            }
            ExprKind::Convert(e) => {
                let from = self.scalar(self.f.ty_of(*e))?;
                let to = self.scalar(ty)?;
                self.eval(*e)?.iter().map(|r| self.convert(r, from, to).map(Word::Gpr)).collect()
            }
            ExprKind::Unary(op, e) => {
                let s = self.scalar(ty)?;
                self.eval(*e)?.iter().map(|a| self.unary(*op, s, a).map(Word::Gpr)).collect()
            }
            ExprKind::Binary(op, a, b) => {
                if *op == BinOp::Add && matches!(ty, TY_U32 | TY_I32) {
                    if let ExprKind::Binary(BinOp::Mul, x, y) = self.f.exprs[*a as usize].kind {
                        let (x, y, z) = (self.one(x)?, self.one(y)?, self.one(*b)?);
                        return Ok(vec![Word::Gpr(self.out.imad(&x, &y, &z)?)])
                    }
                }
                let left = self.eval(*a)?;
                self.binary(*op, self.f.ty_of(*a), &left, *b).map(words)
            }
            ExprKind::Builtin(op, args) => self.builtin(*op, args, ty),
            ExprKind::Select(c, t, f) => {
                let cond = self.eval(*c)?;
                let yes = self.eval(*t)?;
                let no = self.eval(*f)?;
                no.iter().enumerate().map(|(i, b)| {
                    let dst = self.out.snapshot(b)?;
                    let at = self.out.when(lane(&cond, i)?, false)?;
                    self.out.copy(&dst, lane(&yes, i)?)?;
                    self.out.end(at)?;
                    Ok(Word::Gpr(dst))
                }).collect()
            }
            _ => Err(format!("unsupported Apple9 expression {kind:?}").into()),
        }
    }

    fn local(&mut self, l: LocalId, init: ExprId) -> Result<()> {
        let local = &self.f.locals[l as usize];
        self.scalar(local.ty)?;
        let value = if init == NO_EXPR {
            (0..self.m.lanes(local.ty)).map(|_| self.out.literal(0).map(Word::Gpr)).collect::<Result<_>>()?
        } else {
            let v = self.expr(init)?;
            v.into_iter().map(|w| {
                // Writable bindings must not alias their initializer, and a
                // read of a mutable local captures its value at this point.
                match w {
                    Word::Gpr(r) if r.shared() => Ok(Word::Gpr(self.out.snapshot(&r)?)),
                    Word::Const(v) if local.mutable => Ok(Word::Gpr(self.out.literal(v)?)),
                    Word::Id(id) if local.mutable => {
                        let r = self.out.read_id(id)?;
                        Ok(Word::Gpr(self.out.snapshot(&r)?))
                    }
                    _ => Ok(w),
                }
            }).collect::<Result<_>>()?
        };
        self.locals[l as usize] = value;
        Ok(())
    }

    fn assign(&mut self, dst: ExprId, op: Option<BinOp>, src: ExprId) -> Result<()> {
        let ty = self.f.ty_of(dst);
        let addr = if capabilities::root(self.f, dst).is_some() {
            Some(self.address(dst, Access::Store)?)
        } else { None };
        let value = if let Some(op) = op {
            let current = if let Some(addr) = &addr { self.load(addr, ty)? } else { self.eval(dst)? };
            self.binary(op, ty, &current, src)?
        } else { self.eval(src)? };
        if let Some(addr) = addr { return self.store(&addr, ty, &value) }
        let targets = self.eval(dst)?;
        if targets.len() != value.len() { return Err("assignment shape mismatch".into()) }
        // Capture every source before a swizzle assignment overwrites a lane.
        let overlap = value.iter().any(|r| targets.iter().any(|t| t.id() == r.id()));
        let value = if overlap && value.len() > 1 {
            value.iter().map(|r| self.out.snapshot(r)).collect::<Result<Vec<_>>>()?
        } else { value };
        for (t, r) in targets.iter().zip(value) { self.out.copy(t, &r)?; }
        Ok(())
    }

    fn block(&mut self, body: &[Stmt], control: Option<&LoopState>) -> Result<bool> {
        let mut release = body.iter().filter_map(|s| match s {
            Stmt::Local(l, _) => Some(*l as usize),
            _ => None,
        }).collect::<Vec<_>>();
        release.sort_unstable_by_key(|&l| std::cmp::Reverse(self.last[l]));
        let mut guards = Vec::new();
        let mut escaped = false;
        for (i, stmt) in body.iter().enumerate() {
            match stmt {
                Stmt::Local(l, init) => self.local(*l, *init)?,
                Stmt::Assign(dst, src) => self.assign(*dst, None, *src)?,
                Stmt::CompoundAssign(dst, op, src) => self.assign(*dst, Some(*op), *src)?,
                Stmt::Expr(e) => { self.eval(*e)?; }
                Stmt::If(c, yes, no) => {
                    let test = self.one(*c)?;
                    // Both arms test the original value even if the first arm
                    // assigns the local used as the condition.
                    let test = if no.is_empty() { test } else { self.out.snapshot(&test)? };
                    let mut exit = false;
                    for (arm, invert) in [(yes, false), (no, true)] {
                        if arm.is_empty() { continue }
                        let at = self.out.when(&test, invert)?;
                        exit |= self.block(arm, control)?;
                        self.out.end(at)?;
                    }
                    if exit {
                        escaped = true;
                        if i + 1 < body.len() {
                            let state = control.ok_or("conditional return needs an exit mask")?;
                            guards.push(self.out.when(&state.skip, true)?);
                        }
                    }
                }
                Stmt::For(l, start, end, inner) => {
                    let (Some(start), Some(end)) = (self.constant(*start), self.constant(*end)) else {
                        return Err("Apple9 runtime loop needs an unverified backward branch".into())
                    };
                    if !inner.is_empty() && start < end {
                        self.counted(*l, start, end, inner)?;
                    }
                }
                Stmt::Loop(inner) => {
                    if !matches!(inner.last(), Some(Stmt::Break)) || has_exit(inner, false) {
                        return Err("Apple9 loop needs an unverified backward branch".into())
                    }
                    let state = LoopState { done: self.out.literal(0)?, skip: self.out.literal(0)? };
                    self.block(inner, Some(&state))?;
                }
                Stmt::Break | Stmt::Continue => {
                    let state = control.ok_or("break or continue outside loop")?;
                    if matches!(stmt, Stmt::Break) { self.out.set(&state.done, 1)?; }
                    self.out.set(&state.skip, 1)?;
                    escaped = true;
                    break
                }
                _ => return Err(format!("unsupported Apple9 statement {stmt:?}").into()),
            }
            while let Some(&l) = release.last() {
                if self.last[l] > i { break }
                self.locals[l].clear();
                release.pop();
            }
        }
        for at in guards.into_iter().rev() { self.out.end(at)?; }
        for l in release { self.locals[l].clear(); }
        Ok(escaped)
    }

    fn counted(&mut self, l: LocalId, start: u32, end: u32, inner: &[Stmt]) -> Result<()> {
        // The validator only permits forward jumps to a matching POP.
        // Unroll literal ranges with lane-local flags for break and continue.
        self.out.check_range(end - start)?;
        let state = if has_exit(inner, true) {
            Some(LoopState { done: self.out.literal(0)?, skip: self.out.literal(0)? })
        } else { None };
        for i in start..end {
            self.locals[l as usize] = vec![Word::Const(i)];
            if let Some(state) = &state {
                let at = self.out.when(&state.done, true)?;
                self.out.set(&state.skip, 0)?;
                self.block(inner, Some(state))?;
                self.out.end(at)?;
            } else {
                self.block(inner, None)?;
            }
        }
        self.locals[l as usize].clear();
        Ok(())
    }
}

struct LoopState {
    done: Reg,
    skip: Reg,
}

fn has_exit(body: &[Stmt], include_break: bool) -> bool {
    body.iter().any(|s| match s {
        Stmt::Break => include_break,
        Stmt::Continue => true,
        Stmt::If(_, a, b) => has_exit(a, include_break) || has_exit(b, include_break),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{binary::{block, AgxArch, Interpolation}, draw_bridge::{draw, Case}};
    use apple_agx::apple9::isa::{encode_get_sr32_lo, sr};
    use makepad_shader::shader_ir_draw::{SASS_ATTR_INSTANCE_ID, SASS_ATTR_VERTEX_ID};

    fn compile(ir: &IrModule, info: &SassDrawInfo) -> AgxDrawBinary {
        let native = AgxIsaBackend.compile_draw(ir, info).unwrap();
        assert!(matches!(native.meta, DrawMeta::AgxDraw));
        let bin = AgxDrawBinary::decode(&native.code).unwrap();
        assert_eq!(bin.options.arch, AgxArch::Apple9);
        assert_eq!(bin.options.blend, None);
        assert_eq!(bin.fragment.exports.len(), 1);
        assert_eq!(bin.fragment.exports[0].target, 0);
        assert_eq!(bin.uniform_words * 4, info.cbuf0_bytes);
        bin
    }

    #[test]
    fn spirv_draw_preserves_vertex_layout_and_packed_uniform_bank() {
        let (ir, mut info) = draw(Case::Tint);
        let bin = compile(&ir, &info);
        assert_eq!((bin.geometry_words, bin.instance_words), (8, 0));
        assert_eq!(bin.geometry.iter().map(|f| (f.offset, f.words)).collect::<Vec<_>>(), [(0, 4), (4, 4)]);
        assert_eq!(bin.coefficients[1].interpolation, Interpolation::Perspective);
        assert_eq!((bin.vertex_output_words(), bin.coefficient_registers()), (8, 5));
        let [u] = bin.uniforms[..] else { panic!("expected the fragment UBO") };
        assert_eq!((u.block, u.source, u.field.offset, u.field.words), (block::DYN, 0, 0, 4));
        assert_eq!(u.field.name, ir.globals[info.uniforms[0].global as usize].name);
        info.uniforms[0].offset = 1;
        assert!(AgxIsaBackend.compile_draw(&ir, &info).is_err());
    }

    #[test]
    fn spirv_draw_maps_texture_binding_to_dense_slot_and_size_words() {
        let (ir, mut info) = draw(Case::Textured);
        let bin = compile(&ir, &info);
        let [t] = bin.textures[..] else { panic!("expected one combined image sampler") };
        let g = &ir.globals[info.textures[0].global as usize];
        assert_eq!((g.binding, t.name, t.slot, t.size_offset), (Some(3), g.name, 0, Some(1)));
        assert!(bin.fragment.uses_derivatives);
        let mut bank = [0; 3];
        bin.pack_uniforms(&[], &[[64, 32]], &mut bank).unwrap();
        assert_eq!(bank, [0, 64f32.to_bits(), 32f32.to_bits()]);
        info.tex_sizes[0].1 = 0;
        assert!(AgxIsaBackend.compile_draw(&ir, &info).is_err());
    }

    #[test]
    fn spirv_draw_rejects_mrt_and_reads_both_system_indices() {
        let (ir, mut info) = draw(Case::Instanced);
        assert!(AgxIsaBackend.compile_draw(&ir, &info).unwrap_err().contains("single color"));
        // Link just target zero. The flat varying carries VertexIndex + InstanceIndex.
        info.fs_out.retain(|l| l.addr < 16);
        let bin = compile(&ir, &info);
        assert_eq!((bin.geometry_words, bin.instance_words, bin.instances[0].offset), (4, 4, 0));
        assert_eq!(bin.coefficients[0].interpolation, Interpolation::Flat);
        assert!(bin.fragment.uses_discard);
        // Isolate the builtins from the implicit indices required by attribute loads.
        info.vs_in.retain(|l| matches!(l.addr, SASS_ATTR_VERTEX_ID | SASS_ATTR_INSTANCE_ID));
        let ids = compile(&ir, &info);
        for (reg, selector) in [(5, sr::VERTEX_ID), (6, sr::INSTANCE_ID)] {
            let read = encode_get_sr32_lo(reg, selector, 1).unwrap();
            assert!(ids.vertex.code.windows(read.len()).any(|word| word == read));
        }
    }
}
