#![forbid(unsafe_code)]

//! WGSL expression, raw `array<u32>` storage buffer access, constructor, and
//! type-coercion lowering for `WgslCtx`.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::shader_ident_id;
use crate::wgsl_ast::*;
use crate::wgsl_check::{resolve_wgsl_type, wgsl_array_stride, CheckedWgslStruct, ConstVal, WgslType};
use crate::wgsl_lower::{StorageBufBinding, StoragePath, WVar, WgslCtx};

impl<'a, 'b> WgslCtx<'a, 'b> {
    pub(super) fn lower_expr(&mut self, expr: &WgslExpr) -> Result<ExprId, GpuError> {
        if let Some(sp) = self.try_storage_path(expr)? {
            return self.load_storage_value(&sp);
        }
        if let Some(folded) = self.try_fold(expr)? {
            return Ok(folded);
        }
        match &expr.kind {
            WgslExprKind::BoolLit(b) => Ok(self.f.expr(ExprKind::Lit(IrLit::Bool(*b)), TY_BOOL)),
            WgslExprKind::AbstractInt(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::AbstractInt(*v)), TY_AINT)),
            WgslExprKind::I32Lit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::I32(*v)), TY_I32)),
            WgslExprKind::U32Lit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::U32(*v)), TY_U32)),
            WgslExprKind::AbstractFloat(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::AbstractFloat(*v)), TY_AFLOAT)),
            WgslExprKind::F32Lit(v) => Ok(self.f.expr(ExprKind::Lit(IrLit::F32(*v)), TY_F32)),
            WgslExprKind::F16Lit(v) => {
                if self.env.allow_f16 {
                    Ok(self.f.expr(ExprKind::Lit(IrLit::F16(*v)), TY_F16))
                } else {
                    Ok(self.f.expr(ExprKind::Lit(IrLit::F32(*v)), TY_F32))
                }
            }
            WgslExprKind::Ident(name) => self.lower_ident(name),
            WgslExprKind::Unary(op, inner) => {
                let e = self.lower_expr(inner)?;
                let ty = self.f.ty_of(e);
                match op {
                    WgslUnaryOp::Neg => Ok(self.f.expr(ExprKind::Unary(UnOp::Neg, e), ty)),
                    WgslUnaryOp::Not => Ok(self.f.expr(ExprKind::Unary(UnOp::Not, e), ty)),
                    WgslUnaryOp::BitNot => Ok(self.f.expr(ExprKind::Unary(UnOp::BitNot, e), ty)),
                    WgslUnaryOp::AddrOf => Ok(self.f.expr(ExprKind::AddrOf(e), ty)),
                    WgslUnaryOp::Deref => Ok(self.f.expr(ExprKind::Deref(e), ty)),
                }
            }
            WgslExprKind::Binary(op, l, r) => self.lower_binary(*op, l, r),
            WgslExprKind::Bitcast { ty, arg } => {
                let wt = resolve_wgsl_type(ty, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                let target = wgsl_to_ir_ty(self.m, &wt, &self.env.struct_tys, self.env.allow_f16);
                let a = self.lower_expr(arg)?;
                let a_ty = self.concretize_ty(self.f.ty_of(a));
                let a = self.coerce(a, a_ty);
                Ok(self.f.expr(ExprKind::Bitcast(a), target))
            }
            WgslExprKind::TypeCall { ty, args } => {
                let wt = resolve_wgsl_type(ty, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                let ir_ty = wgsl_to_ir_ty(self.m, &wt, &self.env.struct_tys, self.env.allow_f16);
                self.lower_ctor(ir_ty, args)
            }
            WgslExprKind::Call { callee, args } => self.lower_call(callee, args),
            WgslExprKind::Index(base, idx) => {
                let b = self.lower_expr(base)?;
                let i = self.lower_expr(idx)?;
                let i = self.coerce_index(i);
                let bty = self.f.ty_of(b);
                let et = match self.m.get(bty).clone() {
                    IrTy::Array(et, _) => et,
                    IrTy::Vec(_, s) => s.ty_id(),
                    IrTy::Mat(_, r) => self.m.vec_ty(r, IrScalar::F32),
                    _ => return Err(GpuError::ShaderCompile("WGSL cannot index non-indexable type".into())),
                };
                Ok(self.f.expr(ExprKind::Index(b, i), et))
            }
            WgslExprKind::Field(base, field) => {
                let b = self.lower_expr(base)?;
                let bty = self.f.ty_of(b);
                match self.m.get(bty).clone() {
                    IrTy::Vec(_, s) => {
                        let (lanes, n) = parse_wgsl_swizzle(field).ok_or_else(|| {
                            GpuError::ShaderCompile(format!("invalid WGSL swizzle '.{field}'"))
                        })?;
                        let ty = self.m.vec_ty(n, s);
                        Ok(self.f.expr(ExprKind::Swizzle(b, lanes, n), ty))
                    }
                    IrTy::Struct(si) => {
                        let fid = shader_ident_id(field);
                        let fields = &self.m.structs[si as usize].fields;
                        let idx = fields.iter().position(|f| f.name == fid).ok_or_else(|| {
                            GpuError::ShaderCompile(format!("unknown WGSL struct field '.{field}'"))
                        })?;
                        let fty = fields[idx].ty;
                        Ok(self.f.expr(ExprKind::Field(b, idx as u32), fty))
                    }
                    _ => Err(GpuError::ShaderCompile(format!("cannot access '.{field}' on non-struct/vec"))),
                }
            }
        }
    }

    fn lower_ident(&mut self, name: &str) -> Result<ExprId, GpuError> {
        if let Some(v) = self.lookup_var(name) {
            return Ok(match v {
                WVar::Const(i) => {
                    let v = self.const_vals[i as usize].clone();
                    return self.const_expr(&v)?.ok_or_else(|| {
                        GpuError::ShaderCompile(format!("WGSL const '{name}' cannot be used as a runtime value"))
                    });
                }
                WVar::Local(id, ty) => self.f.expr(ExprKind::Local(id), ty),
                WVar::Param(idx, ty, false) => self.f.expr(ExprKind::Param(idx), ty),
                WVar::Param(idx, ty, true) => {
                    let p = self.f.expr(ExprKind::Param(idx), ty);
                    self.f.expr(ExprKind::Deref(p), ty)
                }
            });
        }
        if let Some(e) = self.module_const_expr(name)? {
            return Ok(e);
        }
        if let Some((cval, wty)) = self.env.checked.consts.get(name) {
            let ir_ty = wgsl_to_ir_ty(self.m, wty, &self.env.struct_tys, self.env.allow_f16);
            return Ok(match (*cval, ir_ty) {
                (ConstVal::Bool(b), _) => self.f.expr(ExprKind::Lit(IrLit::Bool(b)), TY_BOOL),
                (ConstVal::Int(i), TY_U32) => self.f.expr(ExprKind::Lit(IrLit::U32(i as u32)), TY_U32),
                (ConstVal::Int(i), TY_I32) => self.f.expr(ExprKind::Lit(IrLit::I32(i as i32)), TY_I32),
                (v, TY_F16) => self.f.expr(ExprKind::Lit(IrLit::F16(v.as_f64() as f32)), TY_F16),
                (v, _) => self.f.expr(ExprKind::Lit(IrLit::F32(v.as_f64() as f32)), TY_F32),
            });
        }
        if let Some(&(g, ty, _)) = self.env.uniform_bufs.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        if let Some(&(g, ty, scalar_wrapped)) = self.env.workgroup_vars.get(name) {
            let base = self.f.expr(ExprKind::Global(g), ty);
            if scalar_wrapped {
                let IrTy::Array(et, _) = *self.m.get(ty) else { unreachable!() };
                let z = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                return Ok(self.f.expr(ExprKind::Index(base, z), et));
            }
            return Ok(base);
        }
        if let Some(&(g, ty)) = self.env.private_vars.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        if let Some(&(g, ty, _, _)) = self.env.textures.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        Err(GpuError::ShaderCompile(format!("WGSL undeclared identifier '{name}'")))
    }

    pub(super) fn try_storage_path(&mut self, expr: &WgslExpr) -> Result<Option<StoragePath>, GpuError> {
        match &expr.kind {
            WgslExprKind::Ident(name) => {
                if let Some((b, wty)) = self.env.storage_bufs.get(name) {
                    let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                    return Ok(Some(StoragePath { binding: *b, byte_off: zero, ty: wty.clone() }));
                }
                Ok(None)
            }
            WgslExprKind::Unary(WgslUnaryOp::AddrOf | WgslUnaryOp::Deref, inner) => self.try_storage_path(inner),
            WgslExprKind::Index(base, idx) => {
                let Some(sp) = self.try_storage_path(base)? else { return Ok(None) };
                let iv = self.lower_expr(idx)?;
                let iv = self.coerce_index(iv);
                match sp.ty {
                    WgslType::Array(elem, _) => {
                        let stride = wgsl_array_stride(&elem, &self.env.checked.structs);
                        let sc = self.f.expr(ExprKind::Lit(IrLit::U32(stride)), TY_U32);
                        let delta = self.f.expr(ExprKind::Binary(BinOp::Mul, iv, sc), TY_U32);
                        let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, delta), TY_U32);
                        Ok(Some(StoragePath { binding: sp.binding, byte_off: off, ty: *elem }))
                    }
                    WgslType::Vec(_, s) => {
                        let sc = self.f.expr(ExprKind::Lit(IrLit::U32(s.width())), TY_U32);
                        let delta = self.f.expr(ExprKind::Binary(BinOp::Mul, iv, sc), TY_U32);
                        let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, delta), TY_U32);
                        Ok(Some(StoragePath { binding: sp.binding, byte_off: off, ty: WgslType::Scalar(s) }))
                    }
                    WgslType::Mat(_, r, s) => {
                        let col_bytes = if r == 2 { 2 * s.width() } else { 4 * s.width() };
                        let sc = self.f.expr(ExprKind::Lit(IrLit::U32(col_bytes)), TY_U32);
                        let delta = self.f.expr(ExprKind::Binary(BinOp::Mul, iv, sc), TY_U32);
                        let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, delta), TY_U32);
                        Ok(Some(StoragePath { binding: sp.binding, byte_off: off, ty: WgslType::Vec(r, s) }))
                    }
                    _ => Ok(None),
                }
            }
            WgslExprKind::Field(base, field) => {
                let Some(sp) = self.try_storage_path(base)? else { return Ok(None) };
                match sp.ty {
                    WgslType::Struct(si) => {
                        let fld = self.env.checked.structs[si]
                            .fields
                            .iter()
                            .find(|f| f.name == *field)
                            .ok_or_else(|| GpuError::ShaderCompile(format!("unknown storage struct field '.{field}'")))?;
                        let fo = self.f.expr(ExprKind::Lit(IrLit::U32(fld.byte_offset)), TY_U32);
                        let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, fo), TY_U32);
                        Ok(Some(StoragePath { binding: sp.binding, byte_off: off, ty: fld.ty.clone() }))
                    }
                    WgslType::Vec(_, s) => {
                        let (lanes, n) = parse_wgsl_swizzle(field).ok_or_else(|| {
                            GpuError::ShaderCompile(format!("invalid swizzle '.{field}' on storage vec"))
                        })?;
                        if n == 1 {
                            let fo = self.f.expr(ExprKind::Lit(IrLit::U32(lanes[0] as u32 * s.width())), TY_U32);
                            let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, fo), TY_U32);
                            Ok(Some(StoragePath { binding: sp.binding, byte_off: off, ty: WgslType::Scalar(s) }))
                        } else {
                            Ok(None)
                        }
                    }
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    pub(super) fn buf_words_expr(&mut self, b: StorageBufBinding) -> ExprId {
        if let Some(wg) = b.words_global {
            return self.f.expr(ExprKind::Global(wg), TY_U32);
        }
        if let (Some(fi), Some((bg, bty))) = (b.words_ubo_field, self.env.bounds_ubo) {
            let u = self.f.expr(ExprKind::Global(bg), bty);
            return self.f.expr(ExprKind::Field(u, fi), TY_U32);
        }
        self.f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32)
    }

    pub(super) fn clamped_word_place(&mut self, b: StorageBufBinding, word_idx: ExprId) -> ExprId {
        let words = self.buf_words_expr(b);
        let one = self.f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
        let safe_len = self.f.expr(ExprKind::Builtin(Builtin::Max, vec![words, one]), TY_U32);
        let last = self.f.expr(ExprKind::Binary(BinOp::Sub, safe_len, one), TY_U32);
        let clamped = self.f.expr(ExprKind::Builtin(Builtin::Min, vec![word_idx, last]), TY_U32);
        let arr_ty = self.m.globals[b.global as usize].ty;
        let arr = self.f.expr(ExprKind::Global(b.global), arr_ty);
        self.f.expr(ExprKind::Index(arr, clamped), TY_U32)
    }

    fn load_storage_word(&mut self, b: StorageBufBinding, byte_off: ExprId, add_words: u32) -> ExprId {
        let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
        let base_word = self.f.expr(ExprKind::Binary(BinOp::Shr, byte_off, two), TY_U32);
        let word_idx = if add_words == 0 {
            base_word
        } else {
            let k = self.f.expr(ExprKind::Lit(IrLit::U32(add_words)), TY_U32);
            self.f.expr(ExprKind::Binary(BinOp::Add, base_word, k), TY_U32)
        };
        self.clamped_word_place(b, word_idx)
    }

    /// Lane `lane` (0 low, 1 high half-word) of the two halves packed in `word`, as f32.
    fn half_lane(&mut self, word: ExprId, lane: u8) -> ExprId {
        let pair = self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Float, vec![word]), self.env.vec2f);
        self.f.expr(ExprKind::Swizzle(pair, [lane, 0, 0, 0], 1), TY_F32)
    }

    pub(super) fn load_storage_value(&mut self, sp: &StoragePath) -> Result<ExprId, GpuError> {
        match &sp.ty {
            WgslType::Scalar(IrScalar::F16) if self.env.allow_f16 => {
                // A half sits in the low or high half-word of its word (byte offset bit 1).
                let w = self.load_storage_word(sp.binding, sp.byte_off, 0);
                let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
                let bit = self.f.expr(ExprKind::Binary(BinOp::BitAnd, sp.byte_off, two), TY_U32);
                let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                let high = self.f.expr(ExprKind::Binary(BinOp::Ne, bit, zero), TY_BOOL);
                let (lo, hi) = (self.half_lane(w, 0), self.half_lane(w, 1));
                let f = self.f.expr(ExprKind::Select(high, hi, lo), TY_F32);
                Ok(self.f.expr(ExprKind::Convert(f), TY_F16))
            }
            WgslType::Vec(n, IrScalar::F16) if self.env.allow_f16 => {
                // Two halves per word, lane k in word k / 2 (vec<f16> is 4- or 8-byte aligned).
                let vt = self.m.vec_ty(*n, IrScalar::F16);
                let mut lanes = Vec::with_capacity(*n as usize);
                for k in 0..*n {
                    let w = self.load_storage_word(sp.binding, sp.byte_off, k as u32 / 2);
                    let f = self.half_lane(w, k % 2);
                    lanes.push(self.f.expr(ExprKind::Convert(f), TY_F16));
                }
                Ok(self.f.expr(ExprKind::Construct(lanes), vt))
            }
            WgslType::Scalar(s) | WgslType::Atomic(s) => {
                let w = self.load_storage_word(sp.binding, sp.byte_off, 0);
                Ok(match s {
                    IrScalar::U32 => w,
                    IrScalar::I32 => self.f.expr(ExprKind::Bitcast(w), TY_I32),
                    IrScalar::F32 | IrScalar::F16 => {
                        let f = self.f.expr(ExprKind::Bitcast(w), TY_F32);
                        if *s == IrScalar::F16 && self.env.allow_f16 { self.f.expr(ExprKind::Convert(f), TY_F16) } else { f }
                    }
                    IrScalar::Bool => {
                        let z = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                        self.f.expr(ExprKind::Binary(BinOp::Ne, w, z), TY_BOOL)
                    }
                    _ => w,
                })
            }
            WgslType::Vec(n, s) => {
                let eff_s = if *s == IrScalar::F16 && !self.env.allow_f16 { IrScalar::F32 } else { *s };
                let vt = self.m.vec_ty(*n, eff_s);
                let mut lanes = Vec::with_capacity(*n as usize);
                for k in 0..*n {
                    let w = self.load_storage_word(sp.binding, sp.byte_off, k as u32);
                    let lane = match eff_s {
                        IrScalar::U32 => w,
                        IrScalar::I32 => self.f.expr(ExprKind::Bitcast(w), TY_I32),
                        IrScalar::F32 => self.f.expr(ExprKind::Bitcast(w), TY_F32),
                        IrScalar::F16 => {
                            let f = self.f.expr(ExprKind::Bitcast(w), TY_F32);
                            self.f.expr(ExprKind::Convert(f), TY_F16)
                        }
                        _ => w,
                    };
                    lanes.push(lane);
                }
                Ok(self.f.expr(ExprKind::Construct(lanes), vt))
            }
            WgslType::Mat(c, r, s) => {
                let mt = self.m.ty(IrTy::Mat(*c, *r));
                let col_bytes = if *r == 2 { 8u32 } else { 16u32 };
                let mut cols = Vec::with_capacity(*c as usize);
                for ci in 0..*c {
                    let off_k = self.f.expr(ExprKind::Lit(IrLit::U32(ci as u32 * col_bytes)), TY_U32);
                    let col_off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, off_k), TY_U32);
                    let col_sp = StoragePath { binding: sp.binding, byte_off: col_off, ty: WgslType::Vec(*r, *s) };
                    cols.push(self.load_storage_value(&col_sp)?);
                }
                Ok(self.f.expr(ExprKind::Construct(cols), mt))
            }
            WgslType::Struct(si) => {
                let sty = self.env.struct_tys[*si];
                let fields = self.env.checked.structs[*si].fields.clone();
                let mut vals = Vec::with_capacity(fields.len());
                for f in fields {
                    let fo = self.f.expr(ExprKind::Lit(IrLit::U32(f.byte_offset)), TY_U32);
                    let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, fo), TY_U32);
                    let fsp = StoragePath { binding: sp.binding, byte_off: off, ty: f.ty };
                    vals.push(self.load_storage_value(&fsp)?);
                }
                let vals = self.env.ir_struct_args(self.m, self.f, sty, vals);
                Ok(self.f.expr(ExprKind::Construct(vals), sty))
            }
            _ => Err(GpuError::ShaderCompile("unsupported storage buffer load type".into())),
        }
    }

    fn store_storage_word(&mut self, b: StorageBufBinding, byte_off: ExprId, add_words: u32, word_val: ExprId) {
        let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
        let base_word = self.f.expr(ExprKind::Binary(BinOp::Shr, byte_off, two), TY_U32);
        let word_idx = if add_words == 0 {
            base_word
        } else {
            let k = self.f.expr(ExprKind::Lit(IrLit::U32(add_words)), TY_U32);
            self.f.expr(ExprKind::Binary(BinOp::Add, base_word, k), TY_U32)
        };
        let words = self.buf_words_expr(b);
        let in_bounds = self.f.expr(ExprKind::Binary(BinOp::Lt, word_idx, words), TY_BOOL);
        let place = self.clamped_word_place(b, word_idx);
        self.stmts.push(Stmt::If(in_bounds, vec![Stmt::Assign(place, word_val)], Vec::new()));
    }

    pub(super) fn store_storage_value(&mut self, sp: &StoragePath, val: ExprId) -> Result<(), GpuError> {
        if !sp.binding.writable {
            return Err(GpuError::ShaderCompile("cannot write to read-only storage buffer".into()));
        }
        match &sp.ty {
            WgslType::Scalar(s) | WgslType::Atomic(s) => {
                let w = match s {
                    IrScalar::U32 => val,
                    IrScalar::I32 | IrScalar::F32 => self.f.expr(ExprKind::Bitcast(val), TY_U32),
                    IrScalar::F16 => {
                        let f = self.coerce(val, TY_F32);
                        self.f.expr(ExprKind::Bitcast(f), TY_U32)
                    }
                    IrScalar::Bool => self.f.expr(ExprKind::Convert(val), TY_U32),
                    _ => val,
                };
                self.store_storage_word(sp.binding, sp.byte_off, 0, w);
                Ok(())
            }
            WgslType::Vec(n, s) => {
                let st = if *s == IrScalar::F16 && !self.env.allow_f16 { TY_F32 } else { s.ty_id() };
                for k in 0..*n {
                    let lane = self.f.expr(ExprKind::Swizzle(val, [k, 0, 0, 0], 1), st);
                    let w = match *s {
                        IrScalar::U32 => lane,
                        IrScalar::F16 => {
                            let f = self.coerce(lane, TY_F32);
                            self.f.expr(ExprKind::Bitcast(f), TY_U32)
                        }
                        _ => self.f.expr(ExprKind::Bitcast(lane), TY_U32),
                    };
                    self.store_storage_word(sp.binding, sp.byte_off, k as u32, w);
                }
                Ok(())
            }
            WgslType::Struct(si) => {
                let fields = self.env.checked.structs[*si].fields.clone();
                let sty = self.f.ty_of(val);
                for (fi, f) in fields.into_iter().enumerate() {
                    let fty = wgsl_to_ir_ty(self.m, &f.ty, &self.env.struct_tys, self.env.allow_f16);
                    let fv = self.f.expr(ExprKind::Field(val, self.env.ir_field(self.m, sty, fi)), fty);
                    let fo = self.f.expr(ExprKind::Lit(IrLit::U32(f.byte_offset)), TY_U32);
                    let off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, fo), TY_U32);
                    let fsp = StoragePath { binding: sp.binding, byte_off: off, ty: f.ty };
                    self.store_storage_value(&fsp, fv)?;
                }
                Ok(())
            }
            _ => Err(GpuError::ShaderCompile("unsupported storage buffer store type".into())),
        }
    }

    fn lower_binary(&mut self, op: WgslBinOp, lhs: &WgslExpr, rhs: &WgslExpr) -> Result<ExprId, GpuError> {
        let a = self.lower_expr(lhs)?;
        let b = self.lower_expr(rhs)?;
        let at = self.f.ty_of(a);
        let bt = self.f.ty_of(b);
        let ir_op = match op {
            WgslBinOp::Add => BinOp::Add,
            WgslBinOp::Sub => BinOp::Sub,
            WgslBinOp::Mul => BinOp::Mul,
            WgslBinOp::Div => BinOp::Div,
            WgslBinOp::Rem => BinOp::Rem,
            WgslBinOp::Shl => BinOp::Shl,
            WgslBinOp::Shr => BinOp::Shr,
            WgslBinOp::BitAnd => BinOp::BitAnd,
            WgslBinOp::BitXor => BinOp::BitXor,
            WgslBinOp::BitOr => BinOp::BitOr,
            WgslBinOp::Lt => BinOp::Lt,
            WgslBinOp::Le => BinOp::Le,
            WgslBinOp::Gt => BinOp::Gt,
            WgslBinOp::Ge => BinOp::Ge,
            WgslBinOp::Eq => BinOp::Eq,
            WgslBinOp::Ne => BinOp::Ne,
            WgslBinOp::And => BinOp::LogicAnd,
            WgslBinOp::Or => BinOp::LogicOr,
        };
        if ir_op == BinOp::Mul {
            match (self.m.get(at).clone(), self.m.get(bt).clone()) {
                (IrTy::Mat(c, r), IrTy::Vec(_, _)) => {
                    let rt = self.m.vec_ty(r, IrScalar::F32);
                    let vt = self.m.vec_ty(c, IrScalar::F32);
                    let b = self.coerce(b, vt);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), rt));
                }
                (IrTy::Vec(_, _), IrTy::Mat(c, r)) => {
                    let rt = self.m.vec_ty(c, IrScalar::F32);
                    let vt = self.m.vec_ty(r, IrScalar::F32);
                    let a = self.coerce(a, vt);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), rt));
                }
                (IrTy::Mat(_, r1), IrTy::Mat(c2, _)) => {
                    let rt = self.m.ty(IrTy::Mat(c2, r1));
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), rt));
                }
                (IrTy::Mat(..), IrTy::Scalar(_) | IrTy::AbstractFloat | IrTy::AbstractInt) => {
                    let b = self.coerce(b, TY_F32);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), at));
                }
                (IrTy::Scalar(_) | IrTy::AbstractFloat | IrTy::AbstractInt, IrTy::Mat(..)) => {
                    let a = self.coerce(a, TY_F32);
                    return Ok(self.f.expr(ExprKind::Binary(BinOp::Mul, a, b), bt));
                }
                _ => {}
            }
        }
        let target = self.common_type(at, bt);
        let (a, b) = if matches!(ir_op, BinOp::Shl | BinOp::Shr) {
            let ct = self.concretize_ty(at);
            (self.coerce(a, ct), self.coerce_index(b))
        } else {
            (self.coerce(a, target), self.coerce(b, target))
        };
        let res_ty = if ir_op.is_compare() {
            if self.m.lanes(target) > 1 { self.m.with_scalar(target, IrScalar::Bool) } else { TY_BOOL }
        } else if matches!(ir_op, BinOp::LogicAnd | BinOp::LogicOr) {
            TY_BOOL
        } else {
            target
        };
        Ok(self.f.expr(ExprKind::Binary(ir_op, a, b), res_ty))
    }

    fn lower_call(&mut self, callee: &str, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        if let Some(ty) = self.resolve_ctor_name(callee) {
            return self.lower_ctor(ty, args);
        }
        if callee == "array" && !self.env.fn_map.contains_key(callee) {
            return self.lower_inferred_array(args);
        }
        if let Some((fid, params, ret)) = self.env.fn_map.get(callee).cloned() {
            let mut call_args = Vec::with_capacity(args.len());
            for (a, (pt, inout)) in args.iter().zip(params) {
                let ae = self.lower_expr(a)?;
                if inout {
                    call_args.push(if matches!(self.f.exprs[ae as usize].kind, ExprKind::AddrOf(_)) {
                        ae
                    } else {
                        self.f.expr(ExprKind::AddrOf(ae), pt)
                    });
                } else {
                    call_args.push(self.coerce(ae, pt));
                }
            }
            return Ok(self.f.expr(ExprKind::Call(fid, call_args), ret));
        }
        self.lower_builtin(callee, args)
    }

    fn resolve_ctor_name(&mut self, name: &str) -> Option<TyId> {
        let f16_s = if self.env.allow_f16 { IrScalar::F16 } else { IrScalar::F32 };
        Some(match name {
            "bool" => TY_BOOL,
            "i32" => TY_I32,
            "u32" => TY_U32,
            "f32" => TY_F32,
            "f16" => f16_s.ty_id(),
            "vec2f" | "vec2" => self.m.vec_ty(2, IrScalar::F32),
            "vec3f" | "vec3" => self.m.vec_ty(3, IrScalar::F32),
            "vec4f" | "vec4" => self.m.vec_ty(4, IrScalar::F32),
            "vec2h" => self.m.vec_ty(2, f16_s),
            "vec3h" => self.m.vec_ty(3, f16_s),
            "vec4h" => self.m.vec_ty(4, f16_s),
            "vec2i" => self.m.vec_ty(2, IrScalar::I32),
            "vec3i" => self.m.vec_ty(3, IrScalar::I32),
            "vec4i" => self.m.vec_ty(4, IrScalar::I32),
            "vec2u" => self.m.vec_ty(2, IrScalar::U32),
            "vec3u" => self.m.vec_ty(3, IrScalar::U32),
            "vec4u" => self.m.vec_ty(4, IrScalar::U32),
            "mat2x2f" => self.m.ty(IrTy::Mat(2, 2)),
            "mat3x3f" => self.m.ty(IrTy::Mat(3, 3)),
            "mat4x4f" => self.m.ty(IrTy::Mat(4, 4)),
            _ => {
                if let Some(&si) = self.env.checked.struct_map.get(name) {
                    let st = self.env.struct_tys[si];
                    if st != TY_VOID { return Some(st); }
                }
                if let Some(wt) = self.env.checked.aliases.get(name) {
                    return Some(wgsl_to_ir_ty(self.m, wt, &self.env.struct_tys, self.env.allow_f16));
                }
                return None;
            }
        })
    }

    fn lower_ctor(&mut self, ty: TyId, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let mut ir_args = Vec::with_capacity(args.len());
        for a in args {
            ir_args.push(self.lower_expr(a)?);
        }
        if ir_args.is_empty() {
            return Ok(self.f.expr(ExprKind::Construct(Vec::new()), ty));
        }
        match self.m.get(ty).clone() {
            IrTy::Scalar(_) => Ok(self.coerce(ir_args[0], ty)),
            IrTy::Vec(n, s) => {
                let st = s.ty_id();
                if ir_args.len() == 1 && self.m.lanes(self.f.ty_of(ir_args[0])) <= 1 {
                    let a = self.coerce(ir_args[0], st);
                    return Ok(self.f.expr(ExprKind::Construct(vec![a]), ty));
                }
                let mut flat = Vec::new();
                for a in ir_args {
                    let at = self.f.ty_of(a);
                    let lanes = self.m.lanes(at);
                    if lanes <= 1 {
                        flat.push(self.coerce(a, st));
                    } else {
                        let as_s = self.m.scalar_of(at).unwrap_or(s);
                        for k in 0..lanes {
                            let c = self.f.expr(ExprKind::Swizzle(a, [k as u8, 0, 0, 0], 1), as_s.ty_id());
                            flat.push(self.coerce(c, st));
                        }
                    }
                }
                flat.truncate(n as usize);
                Ok(self.f.expr(ExprKind::Construct(flat), ty))
            }
            IrTy::Struct(si) => {
                let f_tys: Vec<TyId> = self.m.structs[si as usize].fields.iter().map(|f| f.ty).collect();
                let coerced: Vec<ExprId> = ir_args
                    .into_iter()
                    .enumerate()
                    .map(|(k, a)| {
                        let fi = self.env.ir_field(self.m, ty, k) as usize;
                        self.coerce(a, f_tys.get(fi).copied().unwrap_or_else(|| self.f.ty_of(a)))
                    })
                    .collect();
                let args = self.env.ir_struct_args(self.m, self.f, ty, coerced);
                Ok(self.f.expr(ExprKind::Construct(args), ty))
            }
            IrTy::Array(et, _) => {
                let coerced: Vec<ExprId> = ir_args.into_iter().map(|a| self.coerce(a, et)).collect();
                Ok(self.f.expr(ExprKind::Construct(coerced), ty))
            }
            IrTy::Mat(c, r) => {
                let col_ty = self.m.vec_ty(r, IrScalar::F32);
                if ir_args.len() == c as usize && self.m.lanes(self.f.ty_of(ir_args[0])) == r as u32 {
                    let cols = ir_args.into_iter().map(|a| self.coerce(a, col_ty)).collect();
                    return Ok(self.f.expr(ExprKind::Construct(cols), ty));
                }
                let mut flat = Vec::new();
                for a in ir_args {
                    flat.push(self.coerce(a, TY_F32));
                }
                let mut cols = Vec::with_capacity(c as usize);
                for ci in 0..c as usize {
                    let elems: Vec<ExprId> = (0..r as usize)
                        .map(|ri| flat.get(ci * r as usize + ri).copied().unwrap_or_else(|| self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32)))
                        .collect();
                    cols.push(self.f.expr(ExprKind::Construct(elems), col_ty));
                }
                Ok(self.f.expr(ExprKind::Construct(cols), ty))
            }
            _ => Ok(self.f.expr(ExprKind::Construct(ir_args), ty)),
        }
    }

    pub(super) fn concretize_ty(&self, ty: TyId) -> TyId {
        match ty {
            TY_AINT => TY_I32,
            TY_AFLOAT => TY_F32,
            other => other,
        }
    }

    pub(super) fn common_type(&mut self, a: TyId, b: TyId) -> TyId {
        if a == b { return self.concretize_ty(a); }
        if a == TY_AINT { return self.concretize_ty(b); }
        if b == TY_AINT { return self.concretize_ty(a); }
        if a == TY_AFLOAT { return self.concretize_ty(b); }
        if b == TY_AFLOAT { return self.concretize_ty(a); }
        let la = self.m.lanes(a);
        let lb = self.m.lanes(b);
        if la >= 1 && lb >= 1 {
            let lanes = la.max(lb) as u8;
            let s = self.m.scalar_of(if la >= lb { a } else { b }).unwrap_or(IrScalar::F32);
            return self.m.vec_ty(lanes, s);
        }
        a
    }

    pub(super) fn coerce_index(&mut self, e: ExprId) -> ExprId {
        let ty = self.f.ty_of(e);
        if ty == TY_AINT {
            if let ExprKind::Lit(IrLit::AbstractInt(v)) = self.f.exprs[e as usize].kind {
                return self.f.expr(ExprKind::Lit(IrLit::U32(v.max(0) as u32)), TY_U32);
            }
        }
        self.coerce(e, TY_U32)
    }

    /// Records a shader-creation error found where lowering cannot return it (`finish`).
    fn defer(&mut self, msg: String) {
        self.deferred.get_or_insert(GpuError::ShaderCompile(format!("WGSL const-expression: {msg}")));
    }

    pub(super) fn coerce(&mut self, e: ExprId, target: TyId) -> ExprId {
        let cur = self.f.ty_of(e);
        if cur == target || target == TY_VOID {
            return e;
        }
        match (self.f.exprs[e as usize].kind.clone(), self.m.get(target).clone()) {
            // An abstract literal that does not fit the type is a shader-creation error.
            (ExprKind::Lit(IrLit::AbstractInt(v)), IrTy::Scalar(s @ (IrScalar::I32 | IrScalar::U32)))
                if (s == IrScalar::I32 && i32::try_from(v).is_err()) || (s == IrScalar::U32 && u32::try_from(v).is_err()) =>
            {
                self.defer(format!("AbstractInt {v} does not fit {}", if s == IrScalar::I32 { "i32" } else { "u32" }));
            }
            (ExprKind::Lit(IrLit::AbstractFloat(v)), IrTy::Scalar(s @ (IrScalar::F32 | IrScalar::F16)))
                if !(if s == IrScalar::F32 { (v as f32).is_finite() } else { v.abs() <= 65504.0 }) =>
            {
                self.defer(format!("AbstractFloat {v} does not fit {}", if s == IrScalar::F32 { "f32" } else { "f16" }));
            }
            _ => {}
        }
        match (self.f.exprs[e as usize].kind.clone(), self.m.get(target).clone()) {
            (ExprKind::Lit(IrLit::AbstractInt(v)), IrTy::Scalar(IrScalar::I32)) => {
                return self.f.expr(ExprKind::Lit(IrLit::I32(v as i32)), TY_I32);
            }
            (ExprKind::Lit(IrLit::AbstractInt(v)), IrTy::Scalar(IrScalar::U32)) => {
                return self.f.expr(ExprKind::Lit(IrLit::U32(v as u32)), TY_U32);
            }
            (ExprKind::Lit(IrLit::AbstractInt(v)), IrTy::Scalar(IrScalar::F32)) => {
                return self.f.expr(ExprKind::Lit(IrLit::F32(v as f32)), TY_F32);
            }
            (ExprKind::Lit(IrLit::AbstractInt(v)), IrTy::Scalar(IrScalar::F16)) => {
                return self.f.expr(ExprKind::Lit(IrLit::F16(v as f32)), TY_F16);
            }
            (ExprKind::Lit(IrLit::AbstractFloat(v)), IrTy::Scalar(IrScalar::F32)) => {
                return self.f.expr(ExprKind::Lit(IrLit::F32(v as f32)), TY_F32);
            }
            (ExprKind::Lit(IrLit::AbstractFloat(v)), IrTy::Scalar(IrScalar::F16)) => {
                return self.f.expr(ExprKind::Lit(IrLit::F16(v as f32)), TY_F16);
            }
            _ => {}
        }
        let cl = self.m.lanes(cur);
        let tl = self.m.lanes(target);
        if (cl == 1 || self.m.is_abstract(cur)) && tl > 1 {
            let ts = self.m.scalar_of(target).unwrap_or(IrScalar::F32);
            let s = self.coerce(e, ts.ty_id());
            return self.f.expr(ExprKind::Construct(vec![s]), target);
        }
        if cl == tl && cl >= 1 {
            return self.f.expr(ExprKind::Convert(e), target);
        }
        e
    }
}

pub(super) fn assign_to_binop(op: WgslAssignOp) -> BinOp {
    match op {
        WgslAssignOp::Add => BinOp::Add,
        WgslAssignOp::Sub => BinOp::Sub,
        WgslAssignOp::Mul => BinOp::Mul,
        WgslAssignOp::Div => BinOp::Div,
        WgslAssignOp::Rem => BinOp::Rem,
        WgslAssignOp::BitAnd => BinOp::BitAnd,
        WgslAssignOp::BitOr => BinOp::BitOr,
        WgslAssignOp::BitXor => BinOp::BitXor,
        WgslAssignOp::Shl => BinOp::Shl,
        WgslAssignOp::Shr => BinOp::Shr,
        WgslAssignOp::Assign => unreachable!(),
    }
}

pub(super) fn has_runtime_array_or_atomic(ty: &WgslType, structs: &[CheckedWgslStruct]) -> bool {
    match ty {
        WgslType::Atomic(_) | WgslType::Array(_, None) => true,
        WgslType::Array(e, Some(_)) => has_runtime_array_or_atomic(e, structs),
        WgslType::Struct(i) => structs[*i].fields.iter().any(|f| has_runtime_array_or_atomic(&f.ty, structs)),
        _ => false,
    }
}

pub(super) fn wgsl_to_ir_ty(m: &mut IrModule, ty: &WgslType, struct_tys: &[TyId], allow_f16: bool) -> TyId {
    let map_s = |s: IrScalar| if s == IrScalar::F16 && !allow_f16 { IrScalar::F32 } else { s };
    match ty {
        WgslType::Void => TY_VOID,
        WgslType::Scalar(s) | WgslType::Atomic(s) => map_s(*s).ty_id(),
        WgslType::Vec(n, s) => m.vec_ty(*n, map_s(*s)),
        WgslType::Mat(c, r, _) => m.ty(IrTy::Mat(*c, *r)),
        WgslType::Array(elem, len) => {
            let et = wgsl_to_ir_ty(m, elem, struct_tys, allow_f16);
            m.ty(IrTy::Array(et, len.unwrap_or(0)))
        }
        WgslType::Ptr(_, inner) => wgsl_to_ir_ty(m, inner, struct_tys, allow_f16),
        WgslType::Struct(idx) => struct_tys[*idx],
        WgslType::Sampler(cmp) => m.ty(IrTy::Sampler(*cmp)),
        WgslType::Texture { tex_type, .. } => m.ty(IrTy::Texture(*tex_type)),
        WgslType::StorageTexture { .. } => m.ty(IrTy::Texture(TextureType::Texture2d)),
    }
}

fn parse_wgsl_swizzle(s: &str) -> Option<([u8; 4], u8)> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 4 {
        return None;
    }
    let mut lanes = [0u8; 4];
    for (i, &c) in b.iter().enumerate() {
        lanes[i] = match c {
            b'x' | b'r' => 0,
            b'y' | b'g' => 1,
            b'z' | b'b' => 2,
            b'w' | b'a' => 3,
            _ => return None,
        };
    }
    Some((lanes, b.len() as u8))
}
