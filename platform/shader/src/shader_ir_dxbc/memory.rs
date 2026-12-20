use super::*;
use crate::shader_backend::ShaderBackend::Hlsl;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Declaration {
    Constant(u32, bool),
    Typed(u32, u32),
    Sampler(bool),
    Raw,
    Structured(u32),
    ThreadId(u8),
}

impl Declaration {
    pub fn needs_raw_flag(self) -> bool { matches!(self, Self::Raw | Self::Structured(_)) }
    pub fn emit(self, out: &mut Vec<u32>, kind: u32, slot: u32) {
        let reg = Operand::reg(kind, slot);
        match self {
            Self::Constant(size, dynamic) => instruction(out, op::DCL_CONSTANT_BUFFER | (dynamic as u32) << 11, &[Operand::indexed(8, slot, size, None).swizzle([0,1,2,3])], &[]),
            Self::Typed(dim, ty) => instruction(out, (if kind == 30 { op::DCL_UAV_TYPED } else { op::DCL_RESOURCE }) | dim << 11, &[reg], &[ty * 0x1111]),
            Self::Sampler(compare) => instruction(out, op::DCL_SAMPLER | (compare as u32) << 11, &[reg], &[]),
            Self::Raw => instruction(out, if kind == 30 { op::DCL_UAV_RAW } else { op::DCL_RESOURCE_RAW }, &[reg], &[]),
            Self::Structured(stride) => instruction(out, if kind == 30 { op::DCL_UAV_STRUCTURED } else { op::DCL_RESOURCE_STRUCTURED }, &[reg], &[stride]),
            Self::ThreadId(n) => instruction(out, op::DCL_INPUT, &[if n == 1 { Operand::special(kind, 1) }
                else { Operand::special(kind, 0).mask((1 << n)-1) }], &[]),
        }
    }
}

pub(super) fn widths(m: &IrModule, ty: TyId, dst: &mut Vec<u8>) -> Result<()> {
    match m.get(ty) {
        IrTy::Mat(c @ 2..=4, r @ 2..=4) => dst.extend(std::iter::repeat_n(*r, *c as usize)),
        IrTy::Struct(s) => for f in &m.structs[*s as usize].fields { widths(m, f.ty, dst)?; },
        IrTy::Array(elem, n @ 1..=4096) => for _ in 0..*n { widths(m, *elem, dst)?; },
        _ => dst.push(shape(m, ty)?.0),
    }
    if dst.len() > 4096 { return Err(DxbcError::Unsupported("SM5 register file size")); }
    Ok(())
}

pub(super) fn uniform_layout(m: &IrModule, ty: TyId) -> Result<IrUniformLayout> {
    widths(m, ty, &mut Vec::new())?;
    if matches!(m.get(ty), IrTy::AbstractFloat | IrTy::AbstractInt) { return Err(DxbcError::Unsupported("untyped uniform")); }
    Ok(ir_uniform_layout(m, ty, Hlsl))
}

#[derive(Clone, Copy)]
pub(super) enum Storage { Temp(u32), Array(u32) }

impl Storage {
    pub fn rows(self, m: &IrModule, ty: TyId) -> Result<Vec<Vector>> {
        let mut lanes = Vec::new();
        widths(m, ty, &mut lanes)?;
        Ok(lanes.into_iter().enumerate().map(|(i, n)| {
            let reg = match self {
                Self::Temp(r) => Operand::reg(0, r + i as u32),
                Self::Array(x) => Operand::indexed(3, x, i as u32, None),
            };
            Vector::new(reg, n)
        }).collect())
    }
}

impl Emitter<'_> {
    pub(super) fn storage(&mut self, ty: TyId) -> Result<Storage> {
        let mut lanes = Vec::new();
        widths(self.m, ty, &mut lanes)?;
        if matches!(self.m.get(ty), IrTy::Array(..)) {
            let x = self.arrays.len() as u32;
            self.arrays.push((lanes.len() as u32, u32::from(*lanes.iter().max().ok_or(DxbcError::Unsupported("empty array"))?)));
            Ok(Storage::Array(x))
        } else {
            let first = self.next;
            for n in lanes { self.temp(n)?; }
            Ok(Storage::Temp(first))
        }
    }

    fn declare(&mut self, kind: u32, slot: u32, decl: Declaration) -> Result<Operand> {
        let limit = match kind { 6 => 16, 7 => 128, 8 => 14, 30 => 8, _ => 1 };
        if slot >= limit { return Err(DxbcError::Unsupported("D3D11 resource slot limit")); }
        let stored = self.resources.entry((kind, slot)).or_insert(decl);
        if let (Declaration::Constant(a, dynamic), Declaration::Constant(b, rel)) = (&mut *stored, decl) {
            *a = (*a).max(b);
            *dynamic |= rel;
        } else if *stored != decl { return Err(DxbcError::Unsupported("conflicting resource declarations")); }
        Ok(Operand::reg(kind, slot))
    }

    pub(super) fn constants(&mut self, ty: TyId, slot: u32, lane: u32) -> Result<Vec<Vector>> {
        let layout = uniform_layout(self.m, ty)?;
        let end = lane.checked_add(layout.size as u32).ok_or(DxbcError::Unsupported("uniform offset overflow"))?;
        if end > 4096 * 4 { return Err(DxbcError::Unsupported("cbuffer exceeds 64 KiB")); }
        self.declare(8, slot, Declaration::Constant(end.div_ceil(4), false))?;
        let mut lanes = Vec::new();
        widths(self.m, ty, &mut lanes)?;
        let mut offset = 0;
        lanes.into_iter().map(|width| {
            let start = lane + layout.lanes[offset] as u32;
            if start % 4 + u32::from(width) > 4 { return Err(DxbcError::Unsupported("uniform crosses a register")); }
            offset += width as usize;
            let mut vec = Vector::new(Operand::indexed(8, slot, start / 4, None), width);
            for c in &mut vec.lanes { *c += (start % 4) as u8; }
            Ok(vec)
        }).collect()
    }

    // Keep an address through nested struct and array accesses. A cbuffer index
    // counts registers, while a field within the selected register counts lanes.
    fn uniform_address(&mut self, id: ExprId) -> Result<Option<(u32,u32,Option<u32>)>> {
        let f = self.f;
        match f.exprs[id as usize].kind {
            ExprKind::Global(g) => Ok(match self.layout.globals.get(&g) {
                Some(&DxbcBinding::Constant {slot,lane}) => Some((slot,lane,None)), _ => None,
            }),
            ExprKind::Field(base,field) => {
                let Some((slot,lane,relative)) = self.uniform_address(base)? else { return Ok(None); };
                let IrTy::Struct(s) = self.m.get(f.ty_of(base)) else { return Err(DxbcError::Unsupported("cbuffer field type")); };
                let mut offset = 0;
                for (i,fd) in self.m.structs[*s as usize].fields.iter().enumerate() {
                    let layout = uniform_layout(self.m,fd.ty)?;
                    offset = place_uniform(offset,&layout,Hlsl);
                    if i == field as usize {
                        let lane = lane.checked_add(offset as u32).ok_or(DxbcError::Unsupported("cbuffer field offset"))?;
                        return Ok(Some((slot,lane,relative)));
                    }
                    offset += layout.size;
                }
                Err(DxbcError::Unsupported("cbuffer field index"))
            }
            ExprKind::Index(base,i) => {
                let bt = f.ty_of(base);
                let count = match self.m.get(bt) { IrTy::Array(_,n) => *n, IrTy::Mat(c,_) => u32::from(*c), _ => return Ok(None) };
                let Some((slot,lane,relative)) = self.uniform_address(base)? else { return Ok(None); };
                let uniform = uniform_layout(self.m,bt)?;
                let end = lane.checked_add(uniform.size as u32).ok_or(DxbcError::Unsupported("cbuffer array offset"))?;
                if count == 0 || lane % 4 != 0 || end > 16384 { return Err(DxbcError::Unsupported("cbuffer array extent")); }
                let stride = uniform.size as u32 / count;
                let fixed = match f.exprs[i as usize].kind {
                    ExprKind::Lit(IrLit::I32(v)) => Some(v as u32), ExprKind::Lit(IrLit::U32(v)) => Some(v), _ => None,
                };
                if let Some(ix) = fixed {
                    if ix >= count { return Err(DxbcError::Unsupported("cbuffer index out of bounds")); }
                    return Ok(Some((slot,lane+ix*stride,relative)));
                }
                self.declare(8,slot,Declaration::Constant(end.div_ceil(4),true))?;
                let index = self.scalar(i)?;
                let rel = relative.map(|r| Operand::reg(0,r).select(0)).unwrap_or(Operand::literal(0));
                let at = self.next;
                self.calc(op::IMAD,1,&[index.src(),Operand::literal(stride/4),rel])?;
                Ok(Some((slot,lane,Some(at))))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn uniform_read(&mut self,id: ExprId) -> Result<Option<Vec<Vector>>> {
        let Some((slot,lane,relative)) = self.uniform_address(id)? else { return Ok(None); };
        let ty = self.f.ty_of(id);
        let mut rows = self.constants(ty,slot,lane)?;
        if let Some(r) = relative {
            let layout = uniform_layout(self.m,ty)?;
            let mut k = 0;
            for v in &mut rows {
                v.reg = Operand::indexed(8,slot,(lane + layout.lanes[k] as u32) / 4,Some(r));
                k += v.width as usize;
            }
        }
        Ok(Some(rows))
    }

    fn object(&self, id: ExprId) -> Result<(GlobalId, DxbcBinding)> {
        let ExprKind::Global(g) = self.f.exprs[id as usize].kind else { return Err(DxbcError::Unsupported("resource expression")); };
        Ok((g, *self.layout.globals.get(&g).ok_or(DxbcError::Unsupported("unassigned resource"))?))
    }

    fn buffer(&mut self, base: ExprId, idx: ExprId) -> Result<(Operand, Operand, bool, bool)> {
        let (_, binding) = self.object(base)?;
        let (slot, stride, writable, structured) = match binding {
            DxbcBinding::Raw {slot,stride,writable} => (slot,stride,writable,false),
            DxbcBinding::Structured {slot,stride,writable} => (slot,stride,writable,true),
            _ => return Err(DxbcError::Unsupported("expected a storage buffer")),
        };
        if writable && self.entry.stage != IrStage::Compute { return Err(DxbcError::Unsupported("draw UAV binding")); }
        let reg = self.declare(if writable { 30 } else { 7 }, slot, if structured { Declaration::Structured(stride) } else { Declaration::Raw })?;
        let index = self.scalar(idx)?;
        let address = if structured { index.src() } else {
            self.calc(op::IMAD, 1, &[index.src(), Operand::literal(stride), Operand::literal(0)])?.src()
        };
        Ok((reg, address, writable, structured))
    }

    pub(super) fn write_memory(&mut self, p: ExprId, stmt: &Stmt, rhs: ExprId) -> Result<bool> {
        let ExprKind::Index(base, idx) = self.f.exprs[p as usize].kind else { return Ok(false); };
        if !matches!(self.object(base), Ok((_, DxbcBinding::Raw {..} | DxbcBinding::Structured {..}))) { return Ok(false); }
        let (reg, addr, writable, structured) = self.buffer(base, idx)?;
        if !writable { return Err(DxbcError::Unsupported("store to read-only buffer")); }
        let n = shape(self.m, self.f.ty_of(p))?.0;
        let mut v = self.scalar(rhs)?;
        if let Stmt::CompoundAssign(_, op, _) = stmt {
            let old = self.load_buffer(n, reg, addr, structured)?;
            v = self.binary(*op, p, rhs, self.f.ty_of(p), &[old], &[v])?[0];
        }
        let dst = reg.mask((1 << n)-1);
        if structured { self.op(op::STORE_STRUCTURED, &[dst, addr, Operand::literal(0), v.src()]); }
        else { self.op(op::STORE_RAW, &[dst, addr, v.src()]); }
        Ok(true)
    }

    fn load_buffer(&mut self, n: u8, reg: Operand, addr: Operand, structured: bool) -> Result<Vector> {
        if structured { self.calc(op::LD_STRUCTURED, n, &[addr, Operand::literal(0), reg.swizzle([0,1,2,3])]) }
        else { self.calc(op::LD_RAW, n, &[addr, reg.swizzle([0,1,2,3])]) }
    }

    pub(super) fn index(&mut self, base: ExprId, idx: ExprId, ty: TyId, writable: bool) -> Result<Vec<Vector>> {
        if let Ok((_, b)) = self.object(base) {
            if writable { return Err(DxbcError::Unsupported("partial resource store")); }
            match b {
                DxbcBinding::Raw {..} | DxbcBinding::Structured {..} => {
                    let n = shape(self.m, ty)?.0;
                    let (r, addr, _, structured) = self.buffer(base, idx)?;
                    return Ok(vec![self.load_buffer(n, r, addr, structured)?]);
                }
                DxbcBinding::InstanceWords(slot) => {
                    let r = self.declare(7, slot, Declaration::Typed(1, 4))?;
                    let i = self.scalar(idx)?;
                    return Ok(vec![self.calc(op::LD, 1, &[i.src(), r.swizzle([0;4])])?]);
                }
                _ => {}
            }
        }
        let bt = self.f.ty_of(base);
        let count = match self.m.get(bt) {
            IrTy::Array(_, n) => *n, IrTy::Mat(c, _) => u32::from(*c), IrTy::Vec(n, _) => u32::from(*n),
            _ => return Err(DxbcError::Unsupported("index of nonaggregate")),
        };
        let constant = match self.f.exprs[idx as usize].kind {
            ExprKind::Lit(IrLit::U32(n)) => Some(n), ExprKind::Lit(IrLit::I32(n)) => Some(n as u32), _ => None,
        };
        if let Some(i) = constant {
            if i >= count { return Err(DxbcError::Unsupported("constant index out of bounds")); }
            let rows = self.base_rows(base,writable)?;
            if matches!(self.m.get(bt), IrTy::Vec(..)) { return Ok(vec![rows[0].lane(i as u8)]); }
            let stride = rows.len() / count as usize;
            return Ok(rows[i as usize * stride..(i as usize + 1) * stride].to_vec());
        }
        let x = match self.f.exprs[base as usize].kind {
            ExprKind::Local(l) => Some(self.locals[l as usize]),
            ExprKind::Global(g) => self.globals.get(&g).copied(),
            _ => None,
        };
        let mut sizes = Vec::new();
        widths(self.m, ty, &mut sizes)?;
        let index = self.scalar(idx)?;
        let addr = self.next;
        if let Some(Storage::Array(x)) = x {
            self.calc(op::IMAD, 1, &[index.src(), Operand::literal(sizes.len() as u32), Operand::literal(0)])?;
            return Ok(sizes.into_iter().enumerate().map(|(i,n)| Vector::new(Operand::indexed(3, x, i as u32, Some(addr)), n)).collect());
        }
        Err(DxbcError::Unsupported("dynamic index of this expression"))
    }

    pub(super) fn thread_id(&mut self, kind: u32, width: u8) -> Result<Vector> {
        if self.entry.stage != IrStage::Compute { return Err(DxbcError::Unsupported("thread ID outside compute")); }
        self.declare(kind, 0, Declaration::ThreadId(width))?;
        let op = if width == 1 { Operand::special(kind, 1) } else { Operand::special(kind, 0).src(width) };
        self.calc(op::MOV, width, &[op])
    }

    pub(super) fn storage_image(&mut self, op: Builtin, ids: &[ExprId], ty: TyId) -> Result<Vec<Vector>> {
        let Some((&id, operands)) = ids.split_first() else { return Err(DxbcError::Unsupported("missing image")); };
        let (g, DxbcBinding::StorageTexture(slot)) = self.object(id)? else { return Err(DxbcError::Unsupported("unbound UAV")); };
        let IrGlobalKind::StorageTexture(format) = self.m.globals[g as usize].kind else { return Err(DxbcError::Unsupported("UAV type")); };
        if self.entry.stage != IrStage::Compute { return Err(DxbcError::Unsupported("draw UAV access")); }
        use crate::shader_ir_compute::StorageTextureFormat::*;
        let ty_code = match format {
            R8unorm | Rgba8unorm | Bgra8unorm => 1,
            _ => match format.scalar() { IrScalar::U32 => 4, IrScalar::I32 => 3, _ => 5 },
        };
        let uav = self.declare(30,slot,Declaration::Typed(3,ty_code))?;
        match (op, operands) {
            (Builtin::StorageTextureRead,[coord]) => {
                let c = self.scalar(*coord)?;
                let n = shape(self.m,ty)?.0;
                Ok(vec![self.calc(op::LD_UAV_TYPED,n,&[c.src(),uav.swizzle([0,1,2,3])])?])
            }
            (Builtin::StorageTextureWrite,[coord,value]) => {
                let c = self.scalar(*coord)?;
                let v = self.scalar(*value)?;
                self.op(op::STORE_UAV_TYPED,&[uav.mask(15),c.src(),v.src()]);
                Ok(Vec::new())
            }
            _ => Err(DxbcError::Unsupported("storage image operands")),
        }
    }

    fn texture(&mut self, id: ExprId) -> Result<(Operand, TextureType)> {
        let (g, DxbcBinding::Texture(slot)) = self.object(id)? else { return Err(DxbcError::Unsupported("unbound texture")); };
        let IrGlobalKind::Io(IrIo::Texture(tt)) = self.m.globals[g as usize].kind else { return Err(DxbcError::Unsupported("texture type")); };
        use TextureType::*;
        let dim = match tt { Texture1d => 2, Texture2d | TextureDepth | TextureVideo => 3, Texture3d => 5, TextureCube => 6,
            Texture1dArray => 7, Texture2dArray | TextureDepthArray => 8, TextureCubeArray => 10, _ => return Err(DxbcError::Unsupported("texture dimension")) };
        let r = self.declare(7, slot, Declaration::Typed(dim, 5))?;
        Ok((r, tt))
    }

    pub(super) fn sample(&mut self, s: &IrSample, n: u8) -> Result<Vector> {
        let (r, tt) = self.texture(s.tex)?;
        let comparison = s.kind == SampleKind::CompareLevel0 || s.kind == SampleKind::Implicit && s.reference != NO_EXPR;
        let sampler = self.declare(6, s.sampler, Declaration::Sampler(comparison))?;
        let depth = matches!(tt, TextureType::TextureDepth | TextureType::TextureDepthArray);
        let coord = self.scalar(s.coord)?.src();
        let texture = r.swizzle(if depth || comparison { [0;4] } else { [0,1,2,3] });
        let args = [coord, texture, sampler];
        match s.kind {
            SampleKind::Implicit if comparison && self.entry.stage == IrStage::Fragment => {
                let reference = self.scalar(s.reference)?;
                self.calc(op::SAMPLE_C, n, &[coord, texture, sampler, reference.src()])
            }
            SampleKind::Implicit if comparison => Err(DxbcError::Unsupported("implicit comparison outside pixel stage")),
            SampleKind::Implicit | SampleKind::Video if self.layout.implicit_level_zero => self.calc(op::SAMPLE_L, n, &[coord, texture, sampler, Operand::literal(0)]),
            SampleKind::Implicit | SampleKind::Video if self.entry.stage == IrStage::Fragment => self.calc(op::SAMPLE, n, &args),
            SampleKind::Bias | SampleKind::Lod => {
                if s.kind == SampleKind::Bias && self.entry.stage != IrStage::Fragment { return Err(DxbcError::Unsupported("sample bias outside pixel stage")); }
                let lod = self.scalar(s.lod)?;
                self.calc(if s.kind == SampleKind::Bias { op::SAMPLE_B } else { op::SAMPLE_L }, n, &[coord, texture, sampler, lod.src()])
            }
            SampleKind::Grad => {
                let dx = self.scalar(s.dx)?;
                let dy = self.scalar(s.dy)?;
                self.calc(op::SAMPLE_D, n, &[coord, texture, sampler, dx.src(), dy.src()])
            }
            SampleKind::CompareLevel0 => {
                let reference = self.scalar(s.reference)?;
                self.calc(op::SAMPLE_C_LZ, n, &[coord, texture, sampler, reference.src()])
            }
            _ => Err(DxbcError::Unsupported("implicit derivatives outside pixel stage")),
        }
    }

    pub(super) fn tex_size(&mut self, id: ExprId, ty: TyId) -> Result<Vector> {
        let (texture, _) = self.texture(id)?;
        let (n, scalar) = shape(self.m, ty)?;
        self.calc(op::RESINFO | if scalar == IrScalar::U32 { 2 << 11 } else { 0 }, n, &[Operand::literal(0), texture.src(4)])
    }

    pub(super) fn tex_load(&mut self, id: ExprId, c: ExprId, layer: ExprId, lod: ExprId, n: u8) -> Result<Vector> {
        let (tex, tt) = self.texture(id)?;
        if matches!(tt, TextureType::TextureCube | TextureType::TextureCubeArray) { return Err(DxbcError::Unsupported("cube texel load")); }
        let xy = self.scalar(c)?;
        let addr = self.temp(4)?;
        self.zero(addr);
        self.store(Vector::new(addr.reg, xy.width), xy)?;
        let mut lane = xy.width;
        if layer != NO_EXPR {
            let layer = self.scalar(layer)?;
            if lane >= 3 { return Err(DxbcError::Unsupported("texture layer coordinate")); }
            self.store(addr.lane(lane), layer)?;
            lane += 1;
        }
        let lod = self.scalar(lod)?;
        if lane > 3 { return Err(DxbcError::Unsupported("texture mip coordinate")); }
        self.store(addr.lane(3), lod)?;
        self.calc(op::LD, n, &[addr.src(), tex.swizzle([0,1,2,3])])
    }
}
