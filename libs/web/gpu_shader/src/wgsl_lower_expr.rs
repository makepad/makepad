#![forbid(unsafe_code)]

//! WGSL expression, raw `array<u32>` storage buffer access, constructor, and
//! type-coercion lowering for `WgslCtx`.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::GpuError;

use crate::shader_ident_id;
use crate::wgsl_ast::*;
use crate::wgsl_check::{resolve_wgsl_type, wgsl_array_stride, CheckedWgslStruct, ConstVal, WgslType, HAS_ATOMIC, HAS_RUNTIME_ARRAY};
use crate::wgsl_const::{convert_to, f32_integer_bounds, Fault};
use crate::wgsl_lower::{PrivateVar, StorageBufBinding, StoragePath, WVar, WgslCtx};

impl<'a, 'b> WgslCtx<'a, 'b> {
    /// `v` as it is now, whatever runs before its use.
    pub(super) fn hold(&mut self, v: ExprId) -> ExprId {
        let ty = self.f.ty_of(v);
        let fixed = match self.f.exprs[v as usize].kind {
            ExprKind::Lit(_) | ExprKind::AddrOf(_) | ExprKind::Nop => true,
            ExprKind::Local(l) => !self.f.locals[l as usize].mutable,
            _ if self.abstracts.contains_key(&v) => true,
            _ => ty == TY_VOID || self.m.is_abstract(ty) || matches!(self.m.get(ty), IrTy::Texture(_) | IrTy::Sampler(_)),
        };
        if fixed { v } else { self.capture_value(v) }
    }

    /// The place `p` with its indices as they are now (`p` as it is now when it is a value).
    pub(super) fn hold_place(&mut self, p: ExprId) -> ExprId {
        let ex = self.f.exprs[p as usize].clone();
        let kind = match ex.kind {
            ExprKind::AddrOf(a) => ExprKind::AddrOf(self.hold_place(a)),
            ExprKind::Field(a, n) => ExprKind::Field(self.hold_place(a), n),
            ExprKind::Swizzle(a, lanes, n) => ExprKind::Swizzle(self.hold_place(a), lanes, n),
            ExprKind::Index(a, i) => {
                let a = self.hold_place(a);
                ExprKind::Index(a, self.hold(i))
            }
            ExprKind::Local(_) | ExprKind::Global(_) | ExprKind::Param(_) | ExprKind::Deref(_) => return p,
            _ => return self.hold(p),
        };
        self.f.expr(kind, ex.ty)
    }

    /// Runs `before` ahead of the statements from `at` on.
    pub(super) fn ahead<T>(&mut self, at: usize, before: impl FnOnce(&mut Self) -> T) -> T {
        let later = self.stmts.split_off(at);
        let result = before(self);
        self.stmts.extend(later);
        result
    }

    /// Lowers `exprs` in order: each value is taken before the effects of a later one, and one
    /// with effects beside others is evaluated here, for a backend orders no operands.
    /// `split`: a vector's lanes will be read one by one, so one with effects is evaluated here.
    pub(super) fn lower_operands(&mut self, exprs: &[WgslExpr], split: bool) -> Result<Vec<ExprId>, GpuError> {
        self.lower_arguments(exprs, split, &|_| false)
    }

    /// `lower_operands`, where those `by_place` holds for are passed as places.
    fn lower_arguments(&mut self, exprs: &[WgslExpr], split: bool, by_place: &dyn Fn(usize) -> bool) -> Result<Vec<ExprId>, GpuError> {
        let mut vals: Vec<ExprId> = Vec::with_capacity(exprs.len());
        for (i, e) in exprs.iter().enumerate() {
            let at = self.stmts.len();
            let mut v = self.lower_expr(e)?;
            let once = !self.effect_free(e) && (exprs.len() > 1 || split && self.m.lanes(self.f.ty_of(v)) > 1);
            let hold = |me: &mut Self, i: usize, v: ExprId| if by_place(i) { me.hold_place(v) } else { me.hold(v) };
            if once || self.stmts.len() > at {
                vals = self.ahead(at, |me| vals.into_iter().enumerate().map(|(i, v)| hold(me, i, v)).collect());
            }
            if once { v = hold(self, i, v); }
            vals.push(v);
        }
        Ok(vals)
    }

    pub(super) fn lower_expr(&mut self, expr: &WgslExpr) -> Result<ExprId, GpuError> {
        if let Some(sp) = self.try_storage_path(expr)? {
            return self.load_storage_value(sp.binding, sp.byte_off, &sp.ty);
        }
        if let Some(folded) = self.try_fold(expr)? {
            return Ok(folded);
        }
        if !matches!(expr.kind, WgslExprKind::Unary(WgslUnaryOp::AddrOf, _)) {
            if let Some(array) = self.workgroup_array(expr) { return Ok(self.array_copy(array)); }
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
                let target = wgsl_to_ir_ty(self.m, &wt, self.env.struct_tys, self.env.allow_f16);
                let a = self.lower_expr(arg)?;
                let a_ty = self.concretize_ty(self.f.ty_of(a));
                let a = self.coerce(a, a_ty);
                Ok(self.f.expr(ExprKind::Bitcast(a), target))
            }
            WgslExprKind::TypeCall { ty, args } => {
                let wt = resolve_wgsl_type(ty, &self.env.checked.aliases, &self.env.checked.struct_map, &self.env.checked.consts)?;
                let ir_ty = wgsl_to_ir_ty(self.m, &wt, self.env.struct_tys, self.env.allow_f16);
                self.lower_ctor(ir_ty, args)
            }
            WgslExprKind::Call { callee, args } => self.lower_call(callee, args),
            WgslExprKind::Index(base, idx) => {
                let mut b = match self.workgroup_array(base) {
                    Some(array) => array,
                    None => self.lower_expr(base)?,
                };
                b = self.coerce(b, self.f.ty_of(b));
                let at = self.stmts.len();
                let i = self.lower_expr(idx)?;
                if self.stmts.len() > at || !self.effect_free(idx) {
                    b = self.ahead(at, |me| me.hold_place(b));
                }
                let i = self.coerce_index(i);
                let bty = self.f.ty_of(b);
                let (et, len) = crate::lower::indexed_type(self.m, bty)
                    .ok_or_else(|| GpuError::ShaderCompile("WGSL cannot index non-indexable type".into()))?;
                self.check_index(idx, len)?;
                Ok(self.f.expr(ExprKind::Index(b, i), et))
            }
            WgslExprKind::Field(base, field) => {
                let b = self.lower_expr(base)?;
                crate::lower::field::<false>(self.m, self.f, b, field)
            }
        }
    }

    /// The workgroup variable that `expr` names when it is an array of scalars or vectors. The
    /// backends take such an array by its elements only.
    pub(super) fn workgroup_array(&mut self, expr: &WgslExpr) -> Option<ExprId> {
        match &expr.kind {
            WgslExprKind::Unary(WgslUnaryOp::AddrOf | WgslUnaryOp::Deref, inner) => self.workgroup_array(inner),
            WgslExprKind::Ident(name) if self.lookup_var(name).is_none() => {
                let &(global, ty, scalar_wrapped) = self.env.vars.workgroup_vars.get(name.as_str())?;
                (!scalar_wrapped).then(|| self.f.expr(ExprKind::Global(global), ty))
            }
            _ => None,
        }
    }

    /// The value of the array at `place`.
    fn array_copy(&mut self, place: ExprId) -> ExprId {
        let ty = self.f.ty_of(place);
        let copy = self.f.local(shader_ident_id("wa"), 0, ty, true, LocalKind::Temp);
        self.stmts.push(Stmt::Local(copy, NO_EXPR));
        let copy = self.f.expr(ExprKind::Local(copy), ty);
        self.copy_elements(copy, place);
        copy
    }

    /// Assigns each element of the array at `from` to the one at `to`.
    pub(super) fn copy_elements(&mut self, to: ExprId, from: ExprId) {
        let IrTy::Array(elem, len) = *self.m.get(self.f.ty_of(to)) else { unreachable!() };
        let k = self.f.local(shader_ident_id("wa_k"), 0, TY_U32, true, LocalKind::Guard);
        let k_e = self.f.expr(ExprKind::Local(k), TY_U32);
        let [to, from] = [to, from].map(|array| self.f.expr(ExprKind::Index(array, k_e), elem));
        let [start, end] = [0, len].map(|n| self.f.expr(ExprKind::Lit(IrLit::U32(n)), TY_U32));
        self.stmts.push(Stmt::For(k, start, end, vec![Stmt::Assign(to, from)]));
    }

    /// The variable or parameter `v` (a constant has no place).
    fn var_expr(&mut self, v: WVar) -> ExprId {
        match v {
            WVar::Const(_) => NO_EXPR,
            WVar::Local(id, ty) => self.f.expr(ExprKind::Local(id), ty),
            WVar::Param(idx, ty, false) => self.f.expr(ExprKind::Param(idx), ty),
            WVar::Param(idx, ty, true) => {
                let p = self.f.expr(ExprKind::Param(idx), ty);
                self.f.expr(ExprKind::Deref(p), ty)
            }
        }
    }

    fn lower_ident(&mut self, name: &str) -> Result<ExprId, GpuError> {
        if let Some(v) = self.lookup_var(name) {
            let WVar::Const(i) = v else { return Ok(self.var_expr(v)) };
            let v = self.const_vals[i as usize].clone();
            return self.const_expr(&v)?.ok_or_else(|| {
                GpuError::ShaderCompile(format!("WGSL const '{name}' cannot be used as a runtime value"))
            });
        }
        if let Some(&v) = self.privates.get(name) {
            return Ok(self.var_expr(v));
        }
        if let Some(e) = self.module_const_expr(name)? {
            return Ok(e);
        }
        if let Some((cval, wty)) = self.env.checked.consts.get(name) {
            let ir_ty = wgsl_to_ir_ty(self.m, wty, self.env.struct_tys, self.env.allow_f16);
            return Ok(match (*cval, ir_ty) {
                (ConstVal::Bool(b), _) => self.f.expr(ExprKind::Lit(IrLit::Bool(b)), TY_BOOL),
                (ConstVal::Int(i), TY_U32) => self.f.expr(ExprKind::Lit(IrLit::U32(i as u32)), TY_U32),
                (ConstVal::Int(i), TY_I32) => self.f.expr(ExprKind::Lit(IrLit::I32(i as i32)), TY_I32),
                (v, TY_F16) => self.f.expr(ExprKind::Lit(IrLit::F16(v.as_f64() as f32)), TY_F16),
                (v, _) => self.f.expr(ExprKind::Lit(IrLit::F32(v.as_f64() as f32)), TY_F32),
            });
        }
        if let Some(&(g, ty)) = self.env.vars.uniform_bufs.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        if let Some(&(g, ty, scalar_wrapped)) = self.env.vars.workgroup_vars.get(name) {
            let base = self.f.expr(ExprKind::Global(g), ty);
            if scalar_wrapped {
                let IrTy::Array(et, _) = *self.m.get(ty) else { unreachable!() };
                let z = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                return Ok(self.f.expr(ExprKind::Index(base, z), et));
            }
            return Ok(base);
        }
        if let Some(&(PrivateVar::Global(g), ty)) = self.env.vars.private_vars.get(name) {
            return Ok(self.f.expr(ExprKind::Global(g), ty));
        }
        if let Some(t) = self.env.vars.textures.get(name) {
            return Ok(self.f.expr(ExprKind::Global(t.global), t.ty));
        }
        Err(GpuError::ShaderCompile(format!("WGSL undeclared identifier '{name}'")))
    }

    /// The bytes of a buffer `expr` names, its indices with effects evaluated here.
    pub(super) fn try_storage_path(&mut self, expr: &WgslExpr) -> Result<Option<StoragePath>, GpuError> {
        let at = self.stmts.len();
        let path = self.storage_path(expr)?;
        if path.is_none() { self.stmts.truncate(at); }
        Ok(path)
    }

    fn storage_path(&mut self, expr: &WgslExpr) -> Result<Option<StoragePath>, GpuError> {
        match &expr.kind {
            WgslExprKind::Ident(name) => {
                if let Some(&(binding, wty)) = self.env.vars.storage_bufs.get(name.as_str()) {
                    let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                    return Ok(Some(StoragePath { binding, byte_off: zero, ty: wty.clone() }));
                }
                Ok(None)
            }
            WgslExprKind::Unary(WgslUnaryOp::AddrOf | WgslUnaryOp::Deref, inner) => self.storage_path(inner),
            WgslExprKind::Index(base, idx) => {
                let Some(mut sp) = self.storage_path(base)? else { return Ok(None) };
                let len = match sp.ty {
                    WgslType::Array(_, n) => n,
                    WgslType::Vec(n, _) | WgslType::Mat(n, ..) => Some(n.into()),
                    _ => None,
                };
                self.check_index(idx, len)?;
                let at = self.stmts.len();
                let iv = self.lower_expr(idx)?;
                let mut iv = self.coerce_index(iv);
                // An index past the end reads or writes the last element, not what lies beyond.
                if let (Some(n), false) = (len, matches!(self.f.exprs[iv as usize].kind, ExprKind::Lit(_))) {
                    let last = self.f.expr(ExprKind::Lit(IrLit::U32(n.saturating_sub(1))), TY_U32);
                    iv = self.f.expr(ExprKind::Builtin(Builtin::Min, vec![iv, last]), TY_U32);
                }
                if !self.effect_free(idx) {
                    sp.byte_off = self.ahead(at, |me| me.hold(sp.byte_off));
                    iv = self.hold(iv);
                }
                let (ty, stride) = match sp.ty {
                    WgslType::Array(elem, _) => {
                        let stride = wgsl_array_stride(&elem, &self.env.checked.structs);
                        (*elem, stride)
                    }
                    WgslType::Vec(_, s) => (WgslType::Scalar(s), s.width()),
                    WgslType::Mat(_, rows, s) => {
                        let padded = if rows == 2 { 2 } else { 4 };
                        (WgslType::Vec(rows, s), padded * s.width())
                    }
                    _ => return Ok(None),
                };
                let stride = self.f.expr(ExprKind::Lit(IrLit::U32(stride)), TY_U32);
                let delta = self.f.expr(ExprKind::Binary(BinOp::Mul, iv, stride), TY_U32);
                let byte_off = self.f.expr(ExprKind::Binary(BinOp::Add, sp.byte_off, delta), TY_U32);
                Ok(Some(StoragePath { binding: sp.binding, byte_off, ty }))
            }
            WgslExprKind::Field(base, field) => {
                let Some(sp) = self.storage_path(base)? else { return Ok(None) };
                let (ty, offset) = match sp.ty {
                    WgslType::Struct(si) => {
                        let fld = self.env.checked.structs[si].fields.iter().find(|f| f.name == *field)
                            .ok_or_else(|| GpuError::ShaderCompile(format!("unknown storage struct field '.{field}'")))?;
                        (fld.ty.clone(), fld.byte_offset)
                    }
                    WgslType::Vec(_, s) => {
                        let (lanes, n) = crate::lower::swizzle::<false>(field).ok_or_else(|| {
                            GpuError::ShaderCompile(format!("invalid swizzle '.{field}' on storage vec"))
                        })?;
                        if n != 1 { return Ok(None); }
                        (WgslType::Scalar(s), lanes[0] as u32 * s.width())
                    }
                    _ => return Ok(None),
                };
                let byte_off = self.storage_offset(sp.byte_off, offset);
                Ok(Some(StoragePath { binding: sp.binding, byte_off, ty }))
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
        let words = match *self.m.get(self.m.globals[b.global as usize].ty) {
            IrTy::Array(_, n) if n > 0 => n,
            _ => 1,
        };
        self.f.expr(ExprKind::Lit(IrLit::U32(words)), TY_U32)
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

    /// The index of the word `add_words` past the one holding byte `byte_off`.
    fn word_index(&mut self, byte_off: ExprId, add_words: u32) -> ExprId {
        let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
        let base_word = self.f.expr(ExprKind::Binary(BinOp::Shr, byte_off, two), TY_U32);
        if add_words == 0 {
            return base_word;
        }
        let k = self.f.expr(ExprKind::Lit(IrLit::U32(add_words)), TY_U32);
        self.f.expr(ExprKind::Binary(BinOp::Add, base_word, k), TY_U32)
    }

    fn load_storage_word(&mut self, b: StorageBufBinding, byte_off: ExprId, add_words: u32) -> ExprId {
        let word_idx = self.word_index(byte_off, add_words);
        self.clamped_word_place(b, word_idx)
    }

    /// Lane `lane` (0 low, 1 high half-word) of the two halves packed in `word`, as f32.
    fn half_lane(&mut self, word: ExprId, lane: u8) -> ExprId {
        let pair = self.f.expr(ExprKind::Builtin(Builtin::Unpack2x16Float, vec![word]), self.env.vec2f);
        self.f.expr(ExprKind::Swizzle(pair, [lane, 0, 0, 0], 1), TY_F32)
    }

    /// Decode one whole storage word. Packed half words are handled before this step.
    fn storage_scalar(&mut self, word: ExprId, scalar: IrScalar) -> ExprId {
        match scalar {
            IrScalar::I32 => self.f.expr(ExprKind::Bitcast(word), TY_I32),
            IrScalar::F32 | IrScalar::F16 => {
                let f = self.f.expr(ExprKind::Bitcast(word), TY_F32);
                if scalar == IrScalar::F16 && self.env.allow_f16 { self.f.expr(ExprKind::Convert(f), TY_F16) } else { f }
            }
            IrScalar::Bool => {
                let zero = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                self.f.expr(ExprKind::Binary(BinOp::Ne, word, zero), TY_BOOL)
            }
            _ => word,
        }
    }

    pub(super) fn load_storage_value(
        &mut self, binding: StorageBufBinding, byte_off: ExprId, ty: &WgslType,
    ) -> Result<ExprId, GpuError> {
        match ty {
            WgslType::Scalar(IrScalar::F16) if self.env.allow_f16 => {
                // A half sits in the low or high half-word of its word (byte offset bit 1). Its
                // neighbour's stores are atomic (`store_half_word`), so a writable word is read so too.
                let w = self.load_storage_word(binding, byte_off, 0);
                let w = if binding.writable { self.f.expr(ExprKind::Builtin(Builtin::AtomicLoad, vec![w]), TY_U32) } else { w };
                let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
                let bit = self.f.expr(ExprKind::Binary(BinOp::BitAnd, byte_off, two), TY_U32);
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
                    let w = self.load_storage_word(binding, byte_off, k as u32 / 2);
                    let f = self.half_lane(w, k % 2);
                    lanes.push(self.f.expr(ExprKind::Convert(f), TY_F16));
                }
                Ok(self.f.expr(ExprKind::Construct(lanes), vt))
            }
            WgslType::Scalar(s) | WgslType::Atomic(s) => {
                let w = self.load_storage_word(binding, byte_off, 0);
                Ok(self.storage_scalar(w, *s))
            }
            WgslType::Vec(n, s) => {
                let eff_s = if *s == IrScalar::F16 && !self.env.allow_f16 { IrScalar::F32 } else { *s };
                let vt = self.m.vec_ty(*n, eff_s);
                let mut lanes = Vec::with_capacity(*n as usize);
                for k in 0..*n {
                    let w = self.load_storage_word(binding, byte_off, k as u32);
                    lanes.push(self.storage_scalar(w, eff_s));
                }
                Ok(self.f.expr(ExprKind::Construct(lanes), vt))
            }
            WgslType::Mat(c, r, s) => {
                // IR matrices are f32: an f16 matrix's columns convert.
                let mt = self.m.ty(IrTy::Mat(*c, *r));
                let (col, col_ty) = (WgslType::Vec(*r, *s), self.m.vec_ty(*r, IrScalar::F32));
                let mut cols = Vec::with_capacity(*c as usize);
                for (_, delta) in self.storage_offsets(&col, u32::from(*c)) {
                    let offset = self.storage_offset(byte_off, delta);
                    let v = self.load_storage_value(binding, offset, &col)?;
                    cols.push(self.coerce(v, col_ty));
                }
                Ok(self.f.expr(ExprKind::Construct(cols), mt))
            }
            WgslType::Struct(si) => {
                let sty = self.env.struct_tys[*si];
                let fields = &self.env.checked.structs[*si].fields;
                let mut vals = Vec::with_capacity(fields.len());
                for f in fields {
                    self.check_expansion()?;
                    let offset = self.storage_offset(byte_off, f.byte_offset);
                    vals.push(self.load_storage_value(binding, offset, &f.ty)?);
                }
                let vals = self.env.ir_struct_args(self.m, self.f, sty, vals);
                Ok(self.f.expr(ExprKind::Construct(vals), sty))
            }
            WgslType::Array(elem, Some(n)) => {
                let aty = wgsl_to_ir_ty(self.m, ty, self.env.struct_tys, self.env.allow_f16);
                let mut vals = Vec::new();
                for (_, delta) in self.storage_offsets(elem, *n) {
                    self.check_expansion()?;
                    let offset = self.storage_offset(byte_off, delta);
                    vals.push(self.load_storage_value(binding, offset, elem)?);
                }
                Ok(self.f.expr(ExprKind::Construct(vals), aty))
            }
            _ => Err(GpuError::ShaderCompile("unsupported storage buffer load type".into())),
        }
    }

    /// A composite storage access expands per member: before each, the function's IR must still
    /// be within the module's expression limit, so a huge composite fails before it is built.
    fn check_expansion(&self) -> Result<(), GpuError> {
        if self.f.exprs.len() > self.env.max_ir_exprs {
            return Err(GpuError::ShaderCompile(format!(
                "WGSL composite storage access expands past {} IR expressions",
                self.env.max_ir_exprs
            )));
        }
        Ok(())
    }

    /// Compute the stride once for an array or matrix, even for nested arrays.
    fn storage_offsets(&self, elem: &WgslType, count: u32) -> impl Iterator<Item = (u32, u32)> {
        let stride = wgsl_array_stride(elem, &self.env.checked.structs);
        (0..count).map(move |i| (i, i.saturating_mul(stride)))
    }

    fn storage_offset(&mut self, base: ExprId, delta: u32) -> ExprId {
        let offset = self.f.expr(ExprKind::Lit(IrLit::U32(delta)), TY_U32);
        self.f.expr(ExprKind::Binary(BinOp::Add, base, offset), TY_U32)
    }

    fn store_storage_word(&mut self, b: StorageBufBinding, byte_off: ExprId, add_words: u32, word_val: ExprId) {
        let word_idx = self.word_index(byte_off, add_words);
        let words = self.buf_words_expr(b);
        let in_bounds = self.f.expr(ExprKind::Binary(BinOp::Lt, word_idx, words), TY_BOOL);
        let place = self.clamped_word_place(b, word_idx);
        self.stmts.push(Stmt::If(in_bounds, vec![Stmt::Assign(place, word_val)], Vec::new()));
    }

    /// The f16 bits of `lo` (low half-word) and `hi` (high, else zero) as a word.
    fn half_bits(&mut self, lo: ExprId, hi: Option<ExprId>) -> ExprId {
        let lo = self.coerce(lo, TY_F32);
        let hi = match hi {
            Some(h) => self.coerce(h, TY_F32),
            None => self.f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32),
        };
        let pair = self.f.expr(ExprKind::Construct(vec![lo, hi]), self.env.vec2f);
        self.f.expr(ExprKind::Builtin(Builtin::PackHalf2, vec![pair]), TY_U32)
    }

    /// Stores `bits` (a half in the low half-word, zero above) into the half of a word `shift`
    /// (0 or 16) bits up, leaving the other half to the invocations that write it: an atomic
    /// clear, then set.
    fn store_half_word(&mut self, b: StorageBufBinding, byte_off: ExprId, add_words: u32, bits: ExprId, shift: ExprId) {
        let word_idx = self.word_index(byte_off, add_words);
        let words = self.buf_words_expr(b);
        let in_bounds = self.f.expr(ExprKind::Binary(BinOp::Lt, word_idx, words), TY_BOOL);
        let half = self.f.expr(ExprKind::Lit(IrLit::U32(0xffff)), TY_U32);
        let mask = self.f.expr(ExprKind::Binary(BinOp::Shl, half, shift), TY_U32);
        let all = self.f.expr(ExprKind::Lit(IrLit::U32(u32::MAX)), TY_U32);
        let keep = self.f.expr(ExprKind::Binary(BinOp::BitXor, mask, all), TY_U32);
        // The value is taken before the clear: it may read this word (a compound assignment).
        let held = self.f.local(shader_ident_id("hw"), 0, TY_U32, false, LocalKind::Temp);
        self.stmts.push(Stmt::Local(held, bits));
        let bits = self.f.expr(ExprKind::Local(held), TY_U32);
        let set = self.f.expr(ExprKind::Binary(BinOp::Shl, bits, shift), TY_U32);
        let (p0, p1) = (self.clamped_word_place(b, word_idx), self.clamped_word_place(b, word_idx));
        let clear = self.f.expr(ExprKind::Builtin(Builtin::AtomicAnd, vec![p0, keep]), TY_U32);
        let write = self.f.expr(ExprKind::Builtin(Builtin::AtomicOr, vec![p1, set]), TY_U32);
        self.stmts.push(Stmt::If(in_bounds, vec![Stmt::Expr(clear), Stmt::Expr(write)], Vec::new()));
    }

    fn storage_bits<const VECTOR: bool>(&mut self, value: ExprId, scalar: IrScalar) -> ExprId {
        match scalar {
            IrScalar::U32 => value,
            IrScalar::F16 => {
                let f = self.coerce(value, TY_F32);
                self.f.expr(ExprKind::Bitcast(f), TY_U32)
            }
            IrScalar::Bool => self.f.expr(ExprKind::Convert(value), TY_U32),
            IrScalar::I32 | IrScalar::F32 => self.f.expr(ExprKind::Bitcast(value), TY_U32),
            _ if VECTOR => self.f.expr(ExprKind::Bitcast(value), TY_U32),
            _ => value,
        }
    }

    pub(super) fn store_storage_value(
        &mut self, binding: StorageBufBinding, byte_off: ExprId, ty: &WgslType, val: ExprId,
    ) -> Result<(), GpuError> {
        if !binding.writable {
            return Err(GpuError::ShaderCompile("cannot write to read-only storage buffer".into()));
        }
        match ty {
            WgslType::Scalar(IrScalar::F16) if self.env.allow_f16 => {
                // The low or high half-word of its word (byte offset bit 1).
                let two = self.f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
                let bit = self.f.expr(ExprKind::Binary(BinOp::BitAnd, byte_off, two), TY_U32);
                let eight = self.f.expr(ExprKind::Lit(IrLit::U32(8)), TY_U32);
                let shift = self.f.expr(ExprKind::Binary(BinOp::Mul, bit, eight), TY_U32);
                let bits = self.half_bits(val, None);
                self.store_half_word(binding, byte_off, 0, bits, shift);
                Ok(())
            }
            WgslType::Vec(n, IrScalar::F16) if self.env.allow_f16 => {
                // Two halves per word, lane k in word k / 2 (vec<f16> is 4- or 8-byte aligned).
                let lane = |me: &mut Self, k: u8| me.f.expr(ExprKind::Swizzle(val, [k, 0, 0, 0], 1), TY_F16);
                for j in 0..n.div_ceil(2) {
                    let lo = lane(self, 2 * j);
                    if 2 * j + 1 < *n {
                        let hi = lane(self, 2 * j + 1);
                        let w = self.half_bits(lo, Some(hi));
                        self.store_storage_word(binding, byte_off, u32::from(j), w);
                    } else {
                        let bits = self.half_bits(lo, None);
                        let shift = self.f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
                        self.store_half_word(binding, byte_off, u32::from(j), bits, shift);
                    }
                }
                Ok(())
            }
            WgslType::Scalar(s) | WgslType::Atomic(s) => {
                let w = self.storage_bits::<false>(val, *s);
                self.store_storage_word(binding, byte_off, 0, w);
                Ok(())
            }
            WgslType::Vec(n, s) => {
                let st = if *s == IrScalar::F16 && !self.env.allow_f16 { TY_F32 } else { s.ty_id() };
                for k in 0..*n {
                    let lane = self.f.expr(ExprKind::Swizzle(val, [k, 0, 0, 0], 1), st);
                    let w = self.storage_bits::<true>(lane, *s);
                    self.store_storage_word(binding, byte_off, k as u32, w);
                }
                Ok(())
            }
            WgslType::Struct(si) => {
                let fields = &self.env.checked.structs[*si].fields;
                let sty = self.f.ty_of(val);
                for (fi, f) in fields.iter().enumerate() {
                    self.check_expansion()?;
                    let fty = wgsl_to_ir_ty(self.m, &f.ty, self.env.struct_tys, self.env.allow_f16);
                    let fv = self.f.expr(ExprKind::Field(val, self.env.ir_field(self.m, sty, fi)), fty);
                    let offset = self.storage_offset(byte_off, f.byte_offset);
                    self.store_storage_value(binding, offset, &f.ty, fv)?;
                }
                Ok(())
            }
            WgslType::Mat(c, r, s) => {
                // IR matrices are f32: an f16 matrix's columns convert.
                let col = WgslType::Vec(*r, *s);
                let cty = wgsl_to_ir_ty(self.m, &col, self.env.struct_tys, self.env.allow_f16);
                let f32_col = self.m.vec_ty(*r, IrScalar::F32);
                for (ci, delta) in self.storage_offsets(&col, u32::from(*c)) {
                    let offset = self.storage_offset(byte_off, delta);
                    let k = self.f.expr(ExprKind::Lit(IrLit::U32(ci)), TY_U32);
                    let cv = self.f.expr(ExprKind::Index(val, k), f32_col);
                    let cv = self.coerce(cv, cty);
                    self.store_storage_value(binding, offset, &col, cv)?;
                }
                Ok(())
            }
            WgslType::Array(elem, Some(n)) => {
                let ety = wgsl_to_ir_ty(self.m, elem, self.env.struct_tys, self.env.allow_f16);
                for (i, delta) in self.storage_offsets(elem, *n) {
                    self.check_expansion()?;
                    let offset = self.storage_offset(byte_off, delta);
                    let k = self.f.expr(ExprKind::Lit(IrLit::U32(i)), TY_U32);
                    let ev = self.f.expr(ExprKind::Index(val, k), ety);
                    self.store_storage_value(binding, offset, elem, ev)?;
                }
                Ok(())
            }
            _ => Err(GpuError::ShaderCompile("unsupported storage buffer store type".into())),
        }
    }

    fn lower_binary(&mut self, op: WgslBinOp, lhs: &WgslExpr, rhs: &WgslExpr) -> Result<ExprId, GpuError> {
        let mut a = self.lower_expr(lhs)?;
        let at = self.stmts.len();
        let mut b = self.lower_expr(rhs)?;
        if matches!(op, WgslBinOp::And | WgslBinOp::Or) {
            if self.stmts.len() > at {
                // The right operand, and what it needs, runs only when the left one does not decide.
                let mut decided = self.stmts.split_off(at);
                let result = self.f.local(shader_ident_id("sc"), 0, TY_BOOL, true, LocalKind::Temp);
                self.stmts.push(Stmt::Local(result, a));
                let result = self.f.expr(ExprKind::Local(result), TY_BOOL);
                decided.push(Stmt::Assign(result, b));
                let (yes, no) = if op == WgslBinOp::And { (decided, Vec::new()) } else { (Vec::new(), decided) };
                self.stmts.push(Stmt::If(result, yes, no));
                return Ok(result);
            }
        } else if self.stmts.len() > at || !self.effect_free(lhs) || !self.effect_free(rhs) {
            a = self.ahead(at, |me| me.hold(a));
            // On bools the backends evaluate the right operand of `&` and `|` only when it counts.
            if matches!(op, WgslBinOp::BitAnd | WgslBinOp::BitOr) && !self.effect_free(rhs) { b = self.hold(b); }
        }
        let ir_op = op.ir();
        self.check_right(ir_op, self.f.ty_of(a), rhs)?;
        let mut v = [a, b];
        if !matches!(ir_op, BinOp::Shl | BinOp::Shr | BinOp::LogicAnd | BinOp::LogicOr) && self.f.ty_of(a) != self.f.ty_of(b)
            && v.iter().any(|&v| self.m.lanes(self.f.ty_of(v)) > 1)
        {
            self.share_type(&mut v, IrScalar::I32)?;
        }
        Ok(self.binary(ir_op, v[0], v[1]))
    }

    /// `a op b` of lowered operands with WGSL's operand types: a matrix's operands are f32.
    pub(super) fn binary(&mut self, ir_op: BinOp, a: ExprId, b: ExprId) -> ExprId {
        let at = self.f.ty_of(a);
        let bt = self.f.ty_of(b);
        if ir_op == BinOp::Mul {
            if let Some((result, left, right)) = crate::matrix::product_types::<false>(self.m, at, bt) {
                let a = left.map_or(a, |ty| self.coerce(a, ty));
                let b = right.map_or(b, |ty| self.coerce(b, ty));
                return self.f.expr(ExprKind::Binary(ir_op, a, b), result);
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
        self.f.expr(ExprKind::Binary(ir_op, a, b), res_ty)
    }

    fn lower_call(&mut self, callee: &str, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        if let Some(ty) = self.resolve_ctor_name(callee) {
            return self.lower_ctor(ty, args);
        }
        let helper = self.env.fn_map.get(callee);
        if let (Some(n @ 2..=4), None) = (callee.strip_prefix("vec").and_then(|n| n.parse::<u8>().ok()), helper) {
            // `vecN(..)` takes a concrete argument's element type; abstract arguments stay f32,
            // which a float operand or the destination converts as the abstract value would.
            let ir_args = self.lower_operands(args, true)?;
            let s = ir_args.iter().find_map(|&a| {
                let t = self.f.ty_of(a);
                if self.m.is_abstract(t) { None } else { self.m.scalar_of(t) }
            });
            let ty = self.m.vec_ty(n, s.unwrap_or(IrScalar::F32));
            return self.construct(ty, ir_args);
        }
        if callee == "array" && helper.is_none() {
            return self.lower_inferred_array(args);
        }
        if let Some(&(fid, ref params, ret)) = helper {
            if args.len() != params.len() {
                return Err(GpuError::ShaderCompile(format!("'{callee}' takes {} arguments, not {}", params.len(), args.len())));
            }
            let mut call_args = self.lower_arguments(args, false, &|i| params[i].1)?;
            for (arg, &(pt, inout)) in call_args.iter_mut().zip(params) {
                if !inout {
                    *arg = self.coerce(*arg, pt);
                } else if !matches!(self.f.exprs[*arg as usize].kind, ExprKind::AddrOf(_)) {
                    *arg = self.f.expr(ExprKind::AddrOf(*arg), pt);
                }
            }
            let env = self.env;
            for &name in env.fn_privates.get(callee).into_iter().flatten() {
                let Some(&v) = self.privates.get(name) else { continue };
                let place = self.var_expr(v);
                let ty = self.f.ty_of(place);
                call_args.push(self.f.expr(ExprKind::AddrOf(place), ty));
            }
            return Ok(self.f.expr(ExprKind::Call(fid, call_args), ret));
        }
        self.lower_builtin(callee, args)
    }

    fn resolve_ctor_name(&mut self, name: &str) -> Option<TyId> {
        if let Some(ty) = scalar_type(name).or_else(|| predeclared_alias(name)) {
            return Some(wgsl_to_ir_ty(self.m, &ty, self.env.struct_tys, self.env.allow_f16));
        }
        // Inferred matrices use the same f32 IR representation as both aliases.
        if let Some((c, r)) = matrix_shape(name.as_bytes()) {
            return Some(self.m.ty(IrTy::Mat(c, r)));
        }
        if let Some(&si) = self.env.checked.struct_map.get(name) {
            let st = self.env.struct_tys[si];
            if st != TY_VOID { return Some(st); }
        }
        let ty = self.env.checked.aliases.get(name)?;
        Some(wgsl_to_ir_ty(self.m, ty, self.env.struct_tys, self.env.allow_f16))
    }

    fn lower_ctor(&mut self, ty: TyId, args: &[WgslExpr]) -> Result<ExprId, GpuError> {
        let split = matches!(self.m.get(ty), IrTy::Vec(..));
        let ir_args = self.lower_operands(args, split)?;
        self.construct(ty, ir_args)
    }

    /// A value of `ty` from the lowered constructor arguments.
    fn construct(&mut self, ty: TyId, ir_args: Vec<ExprId>) -> Result<ExprId, GpuError> {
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
                for mut a in ir_args {
                    let lanes = self.m.lanes(self.f.ty_of(a));
                    if self.abstracts.contains_key(&a) {
                        let of = self.m.vec_ty(lanes as u8, s);
                        a = self.coerce(a, of);
                    }
                    let at = self.f.ty_of(a);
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
                // A matrix argument converts as a whole.
                if let [a] = ir_args[..] {
                    if matches!(self.m.get(self.f.ty_of(a)), IrTy::Mat(..)) {
                        return Ok(self.coerce(a, ty));
                    }
                }
                let col_ty = self.m.vec_ty(r, IrScalar::F32);
                if ir_args.len() == c as usize && self.m.lanes(self.f.ty_of(ir_args[0])) == r as u32 {
                    let cols = ir_args.into_iter().map(|a| self.coerce(a, col_ty)).collect();
                    return Ok(self.f.expr(ExprKind::Construct(cols), ty));
                }
                let flat: Vec<_> = ir_args.into_iter().map(|a| self.coerce(a, TY_F32)).collect();
                Ok(crate::matrix::from_scalars(self.f, ty, col_ty, c, r, &flat))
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
        if target == TY_VOID { return e; }
        if let Some(v) = self.abstracts.get(&e) {
            match self.wgsl_ty(target).map(|ty| convert_to(v, &ty)) {
                Some(Ok(v)) => if let Some(e) = self.const_ir(&v) { return e; },
                Some(Err(Fault::Error(msg))) => self.defer(msg),
                _ => {}
            }
        }
        if cur == target { return e; }
        // An abstract literal that does not fit the type is a shader-creation error.
        if let (&ExprKind::Lit(value), &IrTy::Scalar(s)) = (&self.f.exprs[e as usize].kind, self.m.get(target)) {
            let concrete = match (value, s) {
                (IrLit::AbstractInt(v), IrScalar::I32) => {
                    if i32::try_from(v).is_err() { self.defer(format!("AbstractInt {v} does not fit i32")); }
                    Some(IrLit::I32(v as i32))
                }
                (IrLit::AbstractInt(v), IrScalar::U32) => {
                    if u32::try_from(v).is_err() { self.defer(format!("AbstractInt {v} does not fit u32")); }
                    Some(IrLit::U32(v as u32))
                }
                (IrLit::AbstractInt(v), IrScalar::F32) => Some(IrLit::F32(v as f32)),
                (IrLit::AbstractInt(v), IrScalar::F16) => Some(IrLit::F16(v as f32)),
                (IrLit::AbstractFloat(v), IrScalar::F32) => {
                    if !(v as f32).is_finite() { self.defer(format!("AbstractFloat {v} does not fit f32")); }
                    Some(IrLit::F32(v as f32))
                }
                (IrLit::AbstractFloat(v), IrScalar::F16) => {
                    if !v.is_finite() || v.abs() > 65504.0 { self.defer(format!("AbstractFloat {v} does not fit f16")); }
                    Some(IrLit::F16(v as f32))
                }
                _ => None,
            };
            if let Some(lit) = concrete {
                return self.f.expr(ExprKind::Lit(lit), s.ty_id());
            }
        }
        let cl = self.m.lanes(cur);
        let tl = self.m.lanes(target);
        if (cl == 1 || self.m.is_abstract(cur)) && tl > 1 {
            let ts = self.m.scalar_of(target).unwrap_or(IrScalar::F32);
            let s = self.coerce(e, ts.ty_id());
            return self.f.expr(ExprKind::Construct(vec![s]), target);
        }
        if cl == tl && cl >= 1 {
            // A value past the type's range becomes the nearest float within it.
            let e = match (self.m.scalar_of(cur), self.m.scalar_of(target)) {
                (Some(IrScalar::F32), Some(s @ (IrScalar::I32 | IrScalar::U32))) => {
                    let [low, high] = f32_integer_bounds(s == IrScalar::I32).map(|n| {
                        let n = self.f.expr(ExprKind::Lit(IrLit::F32(n)), TY_F32);
                        self.coerce(n, cur)
                    });
                    self.f.expr(ExprKind::Builtin(Builtin::Clamp, vec![e, low, high]), cur)
                }
                _ => e,
            };
            return self.f.expr(ExprKind::Convert(e), target);
        }
        e
    }

    /// The WGSL type of the IR's numbers, vectors, matrices and arrays of them.
    fn wgsl_ty(&self, ty: TyId) -> Option<WgslType> {
        Some(match *self.m.get(ty) {
            IrTy::Scalar(s) => WgslType::Scalar(s),
            IrTy::Vec(n, s) => WgslType::Vec(n, s),
            IrTy::Mat(c, r) => WgslType::Mat(c, r, IrScalar::F32),
            IrTy::Array(elem, n) if n > 0 => WgslType::Array(Box::new(self.wgsl_ty(elem)?), Some(n)),
            _ => return None,
        })
    }
}

pub(super) fn has_runtime_array_or_atomic(ty: &WgslType, structs: &[CheckedWgslStruct]) -> bool {
    ty.flags(structs) & (HAS_RUNTIME_ARRAY | HAS_ATOMIC) != 0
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
