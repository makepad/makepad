#![forbid(unsafe_code)]

//! Separate sampled-image handles into a texture expression and a sampler slot.

use super::*;

impl Func<'_, '_> {
    fn texture(&self, i: Inst<'_>, tex: ExprId) -> Read<TextureType> {
        let t = self.f.exprs.get(tex as usize).ok_or(i.malformed("image value"))?.ty;
        match self.r.m.types.get(t as usize) {
            Some(IrTy::Texture(tt)) => Ok(*tt),
            _ => Err(i.malformed("expected texture")),
        }
    }

    fn image_global(&self, i: Inst<'_>, e: ExprId) -> Read<GlobalId> {
        match self.f.exprs.get(e as usize).map(|v| &v.kind) {
            Some(ExprKind::Global(g)) => Ok(*g),
            _ => Err(i.unsupported("indirect sampler or storage image")),
        }
    }

    fn image_type(&self, i: Inst<'_>, id: u32, op: u32) -> Read<u32> {
        let ty = self.r.def(i, id)?.at(0)?;
        let d = self.r.def(i, ty)?;
        if d.op != op { return Err(i.bad(id, "image or sampler type")) }
        Ok(ty)
    }

    fn image_arg(&mut self, i: Inst<'_>, id: u32, n: u8, float: bool) -> Read<ExprId> {
        let value = self.numeric_value(i, id)?;
        let ty = self.f.exprs.get(value as usize).ok_or(i.bad(id, "image operand"))?.ty;
        if self.r.m.lanes(ty) != u32::from(n) || !matches!((float, self.r.m.scalar_of(ty)),
            (true, Some(IrScalar::F32)) | (false, Some(IrScalar::I32 | IrScalar::U32))) {
            return Err(i.bad(id, "image operand type"));
        }
        Ok(value)
    }

    pub(super) fn image(&mut self, i: Inst<'_>, ty: TyId) -> Read<ExprId> {
        if i.op == OP_IMAGE_WRITE || i.op == OP_IMAGE_READ {
            let store = i.op == OP_IMAGE_WRITE;
            let at = if store { 0 } else { 2 };
            let id = i.at(at)?;
            self.image_type(i, id, OP_TYPE_IMAGE)?;
            let image = self.val(i, id)?;
            let g = self.image_global(i, image)?;
            let Some(IrGlobalKind::StorageTexture(format)) = self.r.m.globals.get(g as usize).map(|g| g.kind) else {
                return Err(i.malformed("expected storage image"));
            };
            let lanes = if self.texture(i, image)? == TextureType::Texture2d { 2 } else { 3 };
            let coord = self.image_arg(i, i.at(at + 1)?, lanes, false)?;
            let mut args = vec![image, coord];
            let op = if store {
                let value = self.numeric_value(i, i.at(2)?)?;
                let t = self.f.exprs.get(value as usize).ok_or(i.malformed("storage texel"))?.ty;
                if self.r.m.scalar_of(t) != Some(format.scalar()) || self.r.m.lanes(t) == 0 {
                    return Err(i.malformed("storage write type"));
                }
                args.push(value);
                Builtin::StorageTextureWrite
            } else {
                if ty != self.r.m.vec_ty(4, format.scalar()) { return Err(i.malformed("storage read type")) }
                Builtin::StorageTextureRead
            };
            if !matches!(i.rest(at + args.len())?, [] | [0]) {
                return Err(i.unsupported("storage image operands"));
            }
            return Ok(self.f.expr(ExprKind::Builtin(op, args), ty));
        }
        let id = i.at(2)?;
        let sampled = matches!(i.op, OP_IMAGE | OP_IMAGE_SAMPLE_IMPLICIT_LOD..=OP_IMAGE_SAMPLE_PROJ_DREF_EXPLICIT_LOD);
        let compare = matches!(i.op, OP_IMAGE_SAMPLE_DREF_IMPLICIT_LOD | OP_IMAGE_SAMPLE_DREF_EXPLICIT_LOD |
            OP_IMAGE_SAMPLE_PROJ_DREF_IMPLICIT_LOD | OP_IMAGE_SAMPLE_PROJ_DREF_EXPLICIT_LOD);
        let source = self.image_type(i, id, if sampled { OP_TYPE_SAMPLED_IMAGE } else { OP_TYPE_IMAGE })?;
        if matches!(i.op, OP_IMAGE_SAMPLE_IMPLICIT_LOD..=OP_IMAGE_FETCH) {
            let image = if sampled { self.r.def(i, source)?.at(1)? } else { source };
            let scalar = self.r.ty(i, self.r.def(i, image)?.at(1)?)?;
            if compare {
                if ty != TY_F32 || scalar != TY_F32 { return Err(i.malformed("depth comparison type")) }
            } else if !matches!(self.r.m.types.get(ty as usize), Some(IrTy::Vec(4, s)) if s.ty_id() == scalar) {
                return Err(i.malformed("texel type"));
            }
        }
        match i.op {
            OP_SAMPLED_IMAGE => {
                i.exact(4)?;
                let result = self.r.def(i, i.at(0)?)?;
                if result.op != OP_TYPE_SAMPLED_IMAGE || result.at(1)? != source {
                    return Err(i.bad(id, "sampled image type"));
                }
                let tex = self.val(i, id)?;
                self.texture(i, tex)?;
                self.image_type(i, i.at(3)?, OP_TYPE_SAMPLER)?;
                let sampler = self.val(i, i.at(3)?)?;
                let g = self.image_global(i, sampler)?;
                let &(slot, sg) = self.r.samplers.get(&g).ok_or(i.malformed("unknown sampler"))?;
                if sg != g { return Err(i.malformed("expected separate sampler")) }
                self.sampled.insert(i.at(1)?, (tex, slot, sg));
                Ok(tex)
            }
            OP_IMAGE_QUERY_LEVELS => {
                i.exact(3)?;
                let tex = self.val(i, id)?;
                self.texture(i, tex)?;
                if self.r.def(i, source)?.at(6)? != 1 { return Err(i.malformed("level count of a storage image")) }
                let levels = self.f.expr(ExprKind::Builtin(Builtin::TextureNumLevels, vec![tex]), TY_U32);
                match ty {
                    TY_U32 => Ok(levels),
                    TY_I32 => Ok(self.f.expr(ExprKind::Bitcast(levels), ty)),
                    _ => Err(i.malformed("texture level count type")),
                }
            }
            OP_IMAGE_QUERY_SIZE_LOD | OP_IMAGE_QUERY_SIZE => {
                let has_lod = i.op == OP_IMAGE_QUERY_SIZE_LOD;
                i.exact(if has_lod { 4 } else { 3 })?;
                let tex = self.val(i, id)?;
                let tt = self.texture(i, tex)?;
                if has_lod != (self.r.def(i, source)?.at(6)? == 1) { return Err(i.malformed("image size operands")) }
                if has_lod {
                    let lod = i.at(3)?;
                    self.image_arg(i, lod, 1, false)?;
                    if !matches!(self.r.literals.get(&lod), Some(IrLit::I32(0) | IrLit::U32(0))) &&
                        self.r.def(i, lod)?.op != OP_CONSTANT_NULL {
                        return Err(i.unsupported("texture size at nonzero or dynamic lod"));
                    }
                }
                let n = match tt {
                    TextureType::Texture3d | TextureType::Texture2dArray |
                    TextureType::TextureDepthArray | TextureType::TextureCubeArray => 3,
                    _ => 2,
                };
                let size_ty = self.r.m.vec_ty(n, IrScalar::U32);
                let size = self.f.expr(ExprKind::TexSize(tex), size_ty);
                if ty == size_ty { Ok(size) }
                else if ty == self.r.m.vec_ty(n, IrScalar::I32) { Ok(self.f.expr(ExprKind::Bitcast(size), ty)) }
                else { Err(i.malformed("texture size result type")) }
            }
            OP_IMAGE_FETCH => {
                let tex = self.val(i, id)?;
                let tt = self.texture(i, tex)?;
                let coord_id = i.at(3)?;
                let n = match tt {
                    TextureType::Texture2d | TextureType::TextureDepth => 2,
                    TextureType::Texture2dArray | TextureType::TextureDepthArray | TextureType::Texture3d => 3,
                    _ => return Err(i.unsupported("image fetch shape")),
                };
                let mut coord = self.image_arg(i, coord_id, n, false)?;
                let lod = match i.rest(4)? {
                    [] | [0] => self.f.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32),
                    &[IMAGE_OPERAND_LOD, lod] => self.image_arg(i, lod, 1, false)?,
                    [IMAGE_OPERAND_LOD] => return Err(i.malformed("missing fetch lod")),
                    _ => return Err(i.unsupported("image fetch operands")),
                };
                let mut layer = NO_EXPR;
                if matches!(tt, TextureType::Texture2dArray | TextureType::TextureDepthArray) {
                    (coord, layer) = self.fetch_layer(i, coord_id, coord)?;
                }
                Ok(self.f.expr(ExprKind::TexLoad(tex, coord, layer, lod), ty))
            }
            OP_IMAGE => {
                i.exact(3)?;
                if self.r.def(i, source)?.at(1)? != i.at(0)? { return Err(i.bad(id, "image result type")) }
                self.sampled.get(&id).map(|v| v.0).ok_or(i.bad(id, "expected sampled image"))
            }
            OP_IMAGE_SAMPLE_IMPLICIT_LOD..=OP_IMAGE_SAMPLE_PROJ_DREF_EXPLICIT_LOD => self.sample(i, ty, id, compare),
            _ => Err(i.unsupported("image operation")),
        }
    }

    fn fetch_layer(&mut self, i: Inst<'_>, id: u32, coord: ExprId) -> Read<(ExprId, ExprId)> {
        let t = self.f.exprs.get(coord as usize).ok_or(i.malformed("missing coordinate"))?.ty;
        let scalar = match self.r.m.types.get(t as usize) {
            Some(IrTy::Vec(3, s @ (IrScalar::I32 | IrScalar::U32))) => *s,
            _ => return Err(i.malformed("array fetch coordinate")),
        };
        // tex_load packs the layer as vec3(xy.x, xy.y, layer). Recover xy
        // directly, so repeated emission doesn't keep packing and unpacking.
        let d = self.r.def(i, id)?;
        if let (OP_COMPOSITE_CONSTRUCT, &[_, _, x, y, l]) = (d.op, d.args) {
            let a = self.r.def(i, x)?;
            let b = self.r.def(i, y)?;
            if let (OP_COMPOSITE_EXTRACT, &[_, _, p, 0], OP_COMPOSITE_EXTRACT, &[_, _, q, 1]) =
                (a.op, a.args, b.op, b.args) {
                if p == q {
                    let xy = self.val(i, p)?;
                    let t = self.f.exprs.get(xy as usize).ok_or(i.malformed("missing coordinate"))?.ty;
                    if matches!(self.r.m.types.get(t as usize), Some(IrTy::Vec(2, IrScalar::I32 | IrScalar::U32))) {
                        return Ok((xy, self.val(i, l)?))
                    }
                }
            }
        }
        let xy = self.r.m.vec_ty(2, scalar);
        let coord2 = self.f.expr(ExprKind::Swizzle(coord, [0, 1, 0, 0], 2), xy);
        let layer = self.f.expr(ExprKind::Swizzle(coord, [2, 0, 0, 0], 1), scalar.ty_id());
        Ok((coord2, layer))
    }

    fn sample(&mut self, i: Inst<'_>, ty: TyId, id: u32, compare: bool) -> Read<ExprId> {
        let &(tex, sampler, sg) = self.sampled.get(&id).ok_or(i.bad(id, "expected sampled image"))?;
        let tex_type = self.texture(i, tex)?;
        let explicit = matches!(i.op, OP_IMAGE_SAMPLE_EXPLICIT_LOD | OP_IMAGE_SAMPLE_DREF_EXPLICIT_LOD |
            OP_IMAGE_SAMPLE_PROJ_EXPLICIT_LOD | OP_IMAGE_SAMPLE_PROJ_DREF_EXPLICIT_LOD);
        let projective = i.op >= OP_IMAGE_SAMPLE_PROJ_IMPLICIT_LOD;
        let dims = match tex_type {
            TextureType::Texture3d | TextureType::TextureCube | TextureType::TextureCubeArray => 3,
            _ => 2,
        };
        let array = matches!(tex_type, TextureType::Texture2dArray | TextureType::TextureDepthArray |
            TextureType::TextureCubeArray);
        let mut coord = if projective { self.numeric_value(i, i.at(3)?)? }
            else { self.image_arg(i, i.at(3)?, dims + u8::from(array), true)? };
        let mut reference = if compare { self.image_arg(i, i.at(4)?, 1, true)? } else { NO_EXPR };
        if projective {
            if !matches!(tex_type, TextureType::Texture2d | TextureType::TextureDepth) {
                return Err(i.unsupported("projective sampling outside 2D"));
            }
            let t = self.f.exprs.get(coord as usize).ok_or(i.malformed("missing coordinate"))?.ty;
            if !matches!(self.r.m.types.get(t as usize), Some(IrTy::Vec(3 | 4, IrScalar::F32))) {
                return Err(i.malformed("projective coordinate"));
            }
            let v2 = self.r.m.vec_ty(2, IrScalar::F32);
            let xy = self.f.expr(ExprKind::Swizzle(coord, [0, 1, 0, 0], 2), v2);
            let q = self.f.expr(ExprKind::Swizzle(coord, [2, 0, 0, 0], 1), TY_F32);
            let qq = self.f.expr(ExprKind::Construct(vec![q]), v2);
            coord = self.f.expr(ExprKind::Binary(BinOp::Div, xy, qq), v2);
            if compare { reference = self.f.expr(ExprKind::Binary(BinOp::Div, reference, q), TY_F32); }
        }
        let mut s = IrSample {
            tex, tex_type, sampler, kind: SampleKind::Implicit, method: name("sample"), coord,
            lod: NO_EXPR, dx: NO_EXPR, dy: NO_EXPR, reference,
        };
        match i.rest(if compare { 5 } else { 4 })? {
            [] | [0] if !explicit => {}
            &[IMAGE_OPERAND_LOD, lod] if explicit => {
                s.kind = SampleKind::Lod;
                s.lod = self.image_arg(i, lod, 1, true)?;
                if compare && !matches!(self.r.literals.get(&lod), Some(IrLit::F32(v)) if *v == 0.0) &&
                    self.r.def(i, lod)?.op != OP_CONSTANT_NULL {
                    return Err(i.unsupported("depth comparison at nonzero or dynamic lod"));
                }
            }
            &[IMAGE_OPERAND_BIAS, bias] if !explicit && !compare => {
                s.kind = SampleKind::Bias;
                s.lod = self.image_arg(i, bias, 1, true)?;
            }
            &[IMAGE_OPERAND_GRAD, dx, dy] if explicit && !compare => {
                s.kind = SampleKind::Grad;
                s.dx = self.image_arg(i, dx, dims, true)?;
                s.dy = self.image_arg(i, dy, dims, true)?;
            }
            [] | [IMAGE_OPERAND_LOD | IMAGE_OPERAND_BIAS | IMAGE_OPERAND_GRAD] |
            [IMAGE_OPERAND_GRAD, _] => return Err(i.malformed("missing sample operands")),
            _ => return Err(i.unsupported("image sample operands")),
        }
        if compare {
            let comparison = self.r.m.ty(IrTy::Sampler(true));
            self.r.m.globals.get_mut(sg as usize).ok_or(i.malformed("comparison sampler"))?.ty = comparison;
            s.kind = SampleKind::CompareLevel0;
            s.lod = NO_EXPR;
        }
        Ok(self.f.expr(ExprKind::Sample(Box::new(s)), ty))
    }
}
