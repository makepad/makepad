use super::*;

impl Emitter<'_> {
    fn field(&self, rows: &[Vector], ty: TyId, field: u32) -> Result<Vec<Vector>> {
        let IrTy::Struct(s) = self.m.get(ty) else { return Err(DxbcError::Unsupported("field of nonstruct")); };
        let mut widths = Vec::new();
        for (i, f) in self.m.structs[*s as usize].fields.iter().enumerate() {
            let at = widths.len();
            memory::widths(self.m, f.ty, &mut widths)?;
            if i == field as usize { return Ok(rows[at..widths.len()].to_vec()); }
        }
        Err(DxbcError::Unsupported("missing struct field"))
    }

    pub(super) fn base_rows(&mut self, id: ExprId, writable: bool) -> Result<Vec<Vector>> {
        if writable { self.place(id, true) } else { self.value(id) }
    }

    pub(super) fn place(&mut self, id: ExprId, writable: bool) -> Result<Vec<Vector>> {
        let expr = &self.f.exprs[id as usize];
        match &expr.kind {
            ExprKind::Local(l) => self.locals[*l as usize].rows(self.m, expr.ty),
            ExprKind::Global(g) => {
                if let Some(s) = self.globals.get(g) { return s.rows(self.m, expr.ty); }
                if writable { return Err(DxbcError::Unsupported("write to an immutable global")); }
                match self.layout.globals.get(g) {
                    Some(DxbcBinding::Constant {slot, lane}) => self.constants(expr.ty, *slot, *lane),
                    _ if self.m.globals[*g as usize].kind == IrGlobalKind::ViewId => Ok(vec![self.literal(0)?]),
                    _ => Err(DxbcError::Unsupported("unsupported global")),
                }
            }
            ExprKind::Field(base, f) => {
                let v = self.base_rows(*base, writable)?;
                self.field(&v, self.f.ty_of(*base), *f)
            }
            ExprKind::Index(base, idx) => self.index(*base, *idx, expr.ty, writable),
            ExprKind::Swizzle(base, lanes, n @ 1..=4) => {
                let rows = self.base_rows(*base, writable)?;
                let [v] = rows.as_slice() else { return Err(DxbcError::Unsupported("swizzle of aggregate")); };
                let mut out = Vector::new(v.reg, *n);
                for i in 0..4 {
                    let k = lanes[i.min(*n as usize-1)];
                    if k >= v.width { return Err(DxbcError::Unsupported("swizzle out of bounds")); }
                    out.lanes[i] = v.lanes[k as usize];
                }
                Ok(vec![out])
            }
            ExprKind::EntryIn(i) if !writable => Ok(vec![Vector::new(self.inputs.regs[*i as usize], shape(self.m, expr.ty)?.0)]),
            ExprKind::EntryOut(i) => Ok(vec![self.out_values[*i as usize]]),
            _ => Err(DxbcError::Unsupported("unsupported place")),
        }
    }

    pub(super) fn value(&mut self, id: ExprId) -> Result<Vec<Vector>> {
        if let Some(value) = self.values.get(&id) { return Ok(value.clone()); }
        let value = self.expression(id)?;
        if !value.is_empty() { self.values.insert(id, value.clone()); }
        Ok(value)
    }

    fn expression(&mut self, id: ExprId) -> Result<Vec<Vector>> {
        use ExprKind::*;
        let f = self.f;
        let Expr { ty, kind } = &f.exprs[id as usize];
        let ty = *ty;
        let v = match kind {
            Local(_) | Global(_) | Field(..) | Index(..) | Swizzle(..) | EntryIn(_) | EntryOut(_) => {
                let mut rows = if matches!(kind,Field(..) | Index(..)) {
                    match self.uniform_read(id)? { Some(rows) => rows, None => self.place(id, false)? }
                } else { self.place(id, false)? };
                if self.m.scalar_of(ty) == Some(IrScalar::Bool) {
                    for r in &mut rows { *r = self.calc(op::INE,r.width,&[r.src(),Operand::literal(0)])?; }
                }
                return Ok(rows);
            }
            Lit(lit) => {
                let bits = match *lit {
                    IrLit::F32(f) => f.to_bits(), IrLit::I32(v) => v as u32, IrLit::U32(v) => v,
                    IrLit::Bool(b) => if b { u32::MAX } else { 0 },
                    IrLit::AbstractFloat(f) => (f as f32).to_bits(),
                    IrLit::AbstractInt(i) if shape(self.m, ty)?.1 == IrScalar::F32 => (i as f32).to_bits(),
                    IrLit::AbstractInt(i) => i as u32,
                    _ => return Err(DxbcError::Unsupported("unsupported literal")),
                };
                self.literal(bits)?
            }
            Convert(a) | Bitcast(a) => {
                let v = self.scalar(*a)?;
                let (n, to) = shape(self.m, ty)?;
                let from = shape(self.m, f.ty_of(*a))?.1;
                if v.width != n && v.width != 1 { return Err(DxbcError::Unsupported("conversion width")); }
                if matches!(kind, Bitcast(_)) && !matches!(to, IrScalar::Bool) { self.calc(op::MOV, n, &[v.src()])? }
                else { self.convert(v, n, from, to)? }
            }
            Unary(op, a) => {
                let v = self.scalar(*a)?;
                let (n,s) = shape(self.m, ty)?;
                match op {
                    UnOp::Neg if s.is_float() => self.calc(op::XOR, n, &[v.src(), Operand::literal(1 << 31)])?,
                    UnOp::Neg => self.calc(op::INEG, n, &[v.src()])?,
                    UnOp::Not => self.calc(op::IEQ, n, &[v.src(), Operand::literal(0)])?,
                    UnOp::BitNot => self.calc(op::NOT, n, &[v.src()])?,
                }
            }
            Binary(op, a, b) => {
                let left = self.value(*a)?;
                if f.needs_short_circuit(id) {
                    let result = self.calc(op::MOV,1,&[left[0].src()])?;
                    self.op(op::IF | if *op == BinOp::LogicAnd { 1 << 18 } else { 0 }, &[result.src()]);
                    let rhs = self.scalar(*b)?;
                    self.store(result,rhs)?;
                    self.op(op::ENDIF,&[]);
                    self.values.clear(); // RHS temporaries only exist on the taken path.
                    return Ok(vec![result]);
                }
                let right = self.value(*b)?;
                return self.binary(*op, *a, *b, ty, &left, &right);
            }
            Construct(args) => return self.construct(ty, args),
            Select(c, a, b) => {
                let cond = self.scalar(*c)?;
                let a = self.value(*a)?;
                let b = self.value(*b)?;
                if a.len() != b.len() { return Err(DxbcError::Unsupported("select shape")); }
                return a.iter().zip(b).map(|(a,b)| self.calc(op::MOVC, a.width.max(b.width), &[cond.src(), a.src(), b.src()])).collect();
            }
            Builtin(op, args) => return self.builtin(*op, args, ty),
            Sample(s) => self.sample(s, shape(self.m, ty)?.0)?,
            TexSize(t) => self.tex_size(*t, ty)?,
            TexLoad(t,c,layer,lod) => self.tex_load(*t,*c,*layer,*lod,shape(self.m, ty)?.0)?,
            InstanceIndex => {
                let (&g, _) = self.globals.iter().find(|(g,_)| self.m.globals[**g as usize].kind == IrGlobalKind::InstanceIndex)
                    .ok_or(DxbcError::Unsupported("missing instance index"))?;
                return self.globals[&g].rows(self.m, ty);
            }
            PassMatrix(which) => {
                let g = self.m.find_global(IrGlobalKind::Io(IrIo::UniformBuffer), makepad_live_id::LiveId::from_str("draw_pass"))
                    .ok_or(DxbcError::Unsupported("missing draw pass buffer"))?;
                let gty = self.m.globals[g as usize].ty;
                let IrTy::Struct(s) = self.m.get(gty) else { return Err(DxbcError::Unsupported("draw pass buffer type")); };
                let name = makepad_live_id::LiveId::from_str(crate::shader_ir_text::pass_matrix_name(*which));
                let i = self.m.structs[*s as usize].fields.iter().position(|f| f.name == name).ok_or(DxbcError::Unsupported("missing pass matrix"))?;
                let Some(&DxbcBinding::Constant {slot, lane}) = self.layout.globals.get(&g) else { return Err(DxbcError::Unsupported("missing pass binding")); };
                let v = self.constants(gty, slot, lane)?;
                return self.field(&v, gty, i as u32);
            }
            DepthClip(_,c,_) => return self.value(*c),
            Nop => return Ok(Vec::new()),
            _ => return Err(DxbcError::Unsupported("unsupported expression")),
        };
        Ok(vec![v])
    }

    fn construct(&mut self, ty: TyId, args: &[ExprId]) -> Result<Vec<Vector>> {
        let mut sizes = Vec::new();
        memory::widths(self.m, ty, &mut sizes)?;
        if args.is_empty() {
            return sizes.into_iter().map(|n| { let v = self.temp(n)?; self.zero(v); Ok(v) }).collect();
        }
        if matches!(self.m.get(ty), IrTy::Struct(_) | IrTy::Array(..)) {
            let mut rows = Vec::new();
            for a in args { rows.extend(self.value(*a)?); }
            if !rows.iter().map(|v| v.width).eq(sizes) { return Err(DxbcError::Unsupported("aggregate constructor shape")); }
            return Ok(rows);
        }
        let to = self.m.scalar_of(ty).ok_or(DxbcError::Unsupported("constructor type"))?;
        let mut parts = Vec::new();
        for a in args {
            let rows = self.value(*a)?;
            let from = match self.m.get(self.f.ty_of(*a)) {
                IrTy::Mat(..) => IrScalar::F32, _ => shape(self.m, self.f.ty_of(*a))?.1,
            };
            for v in rows {
                let v = self.convert(v, v.width, from, to)?;
                for k in 0..v.width { parts.push(v.lane(k)); }
            }
        }
        if parts.len() == 1 && sizes.len() == 1 {
            return Ok(vec![self.calc(op::MOV, sizes[0], &[parts[0].src()])?]);
        }
        let diagonal = parts.len() == 1 && matches!(self.m.get(ty), IrTy::Mat(..));
        if !diagonal && sizes.iter().map(|n| *n as usize).sum::<usize>() != parts.len() {
            return Err(DxbcError::Unsupported("constructor component count"));
        }
        let mut out = Vec::new();
        let mut at = 0;
        for (row, n) in sizes.into_iter().enumerate() {
            let v = self.temp(n)?;
            if diagonal { self.zero(v); if row < n as usize { self.store(v.lane(row as u8), parts[0])?; } }
            else { for k in 0..n { self.store(v.lane(k), parts[at])?; at += 1; } }
            out.push(v);
        }
        Ok(out)
    }

    fn convert(&mut self, v: Vector, n: u8, from: IrScalar, to: IrScalar) -> Result<Vector> {
        use IrScalar::*;
        if from == to && n == v.width { return Ok(v); }
        let args = [v.src(), Operand::literal(0)];
        let op = match (from, to) {
            (Bool, F32 | I32 | U32) => return self.calc(op::MOVC, n, &[v.src(), Operand::literal(if to == F32 { 1f32.to_bits() } else { 1 }), args[1]]),
            (F32, Bool) => return self.calc(op::NE, n, &args),
            (_, Bool) => return self.calc(op::INE, n, &args),
            (F32,I32) => op::FTOI, (F32,U32) => op::FTOU, (I32,F32) => op::ITOF, (U32,F32) => op::UTOF,
            _ => op::MOV,
        };
        self.calc(op, n, &[v.src()])
    }

    pub(super) fn binary(&mut self, op: BinOp, a: ExprId, b: ExprId, ty: TyId, left: &[Vector], right: &[Vector]) -> Result<Vec<Vector>> {
        use BinOp::*;
        let at = self.f.ty_of(a);
        let bt = self.f.ty_of(b);
        if matches!(self.m.get(at), IrTy::Mat(..)) || matches!(self.m.get(bt), IrTy::Mat(..)) {
            if op != Mul { return Err(DxbcError::Unsupported("matrix arithmetic")); }
            if let IrTy::Mat(c,r) = *self.m.get(at) {
                if matches!(self.m.get(bt), IrTy::Scalar(_)) { return Err(DxbcError::Unsupported("matrix times scalar")); }
                return right.iter().map(|v| {
                    if v.width != c { return Err(DxbcError::Unsupported("matrix inner dimension")); }
                    let mut sum = self.calc(op::MUL, r, &[left[0].src(), v.lane(0).src()])?;
                    for i in 1..c { sum = self.calc(op::MAD, r, &[left[i as usize].src(), v.lane(i).src(), sum.src()])?; }
                    Ok(sum)
                }).collect();
            }
            let v = left[0];
            let out = self.temp(right.len() as u8)?;
            for (i, col) in right.iter().enumerate() {
                let dot = self.dot(v, *col)?;
                self.store(out.lane(i as u8), dot)?;
            }
            return Ok(vec![out]);
        }
        let n = shape(self.m, ty)?.0;
        let sa = shape(self.m, at)?.1;
        let sb = shape(self.m, bt)?.1;
        let scalar = if sa == sb { sa } else if sa.is_float() || sb.is_float() { IrScalar::F32 }
            else if sa == IrScalar::U32 || sb == IrScalar::U32 { IrScalar::U32 } else { sa };
        let a = self.convert(left[0], left[0].width, sa, if matches!(op, Shl|Shr) { sa } else { scalar })?;
        let b = self.convert(right[0], right[0].width, sb, if matches!(op, Shl|Shr) { sb } else { scalar })?;
        let float = scalar.is_float();
        let signed = scalar == IrScalar::I32;
        let (x, y) = if matches!(op, Gt | Le) { (b.src(), a.src()) } else { (a.src(), b.src()) };
        let opcode = match op {
            Add => if float { op::ADD } else { op::IADD },
            Sub => {
                let neg = self.neg(b, float)?;
                return Ok(vec![self.calc(if float { op::ADD } else { op::IADD }, n, &[x, neg.src()])?]);
            }
            Mul if float => op::MUL,
            Mul => return Ok(vec![self.calc(op::IMAD, n, &[x, y, Operand::literal(0)])?]),
            Div if float => op::DIV,
            Rem if float => return Err(DxbcError::Unsupported("floating remainder")),
            Div | Rem => return Ok(vec![self.int_div(a,b,n,signed,op == Rem)?]),
            Shl => op::ISHL, Shr => if sa.is_signed() { op::ISHR } else { op::USHR },
            BitAnd | LogicAnd => op::AND, BitOr | LogicOr => op::OR, BitXor => op::XOR,
            Eq => if float { op::EQ } else { op::IEQ }, Ne => if float { op::NE } else { op::INE },
            Lt | Gt => if float { op::LT } else if signed { op::ILT } else { op::ULT },
            Ge | Le => if float { op::GE } else if signed { op::IGE } else { op::UGE },
        };
        Ok(vec![self.calc(opcode, n, &[x,y])?])
    }

    fn neg(&mut self, v: Vector, float: bool) -> Result<Vector> {
        if float { self.calc(op::XOR, v.width, &[v.src(), Operand::literal(0x80000000)]) } else { self.calc(op::INEG, v.width, &[v.src()]) }
    }
    fn int_div(&mut self, a: Vector, b: Vector, n: u8, signed: bool, rem: bool) -> Result<Vector> {
        let magnitude = |e: &mut Self, v: Vector| -> Result<Vector> {
            if !signed { return Ok(v); }
            let neg = e.neg(v,false)?;
            e.calc(op::IMAX, v.width, &[v.src(), neg.src()])
        };
        let x = magnitude(self,a)?;
        let y = magnitude(self,b)?;
        let dst = self.temp(n)?;
        let null = Operand::special(13,0);
        let (q,r) = if rem { (null, dst.dst()) } else { (dst.dst(), null) };
        self.op(op::UDIV, &[q,r,x.src(),y.src()]);
        if !signed { return Ok(dst); }
        let sign = if rem { a } else { self.calc(op::XOR, n, &[a.src(), b.src()])? };
        let neg = self.neg(dst,false)?;
        let cond = self.calc(op::ILT,n,&[sign.src(),Operand::literal(0)])?;
        self.calc(op::MOVC,n,&[cond.src(),neg.src(),dst.src()])
    }
    fn dot(&mut self, a: Vector, b: Vector) -> Result<Vector> {
        if a.width != b.width { return Err(DxbcError::Unsupported("dot width")); }
        self.calc(match a.width { 1 => op::MUL, 2 => op::DP2, 3 => op::DP3, _ => op::DP4 }, 1, &[a.src(), b.src()])
    }

    fn builtin(&mut self, op: Builtin, ids: &[ExprId], ty: TyId) -> Result<Vec<Vector>> {
        use Builtin::*;
        if matches!(op, StorageTextureRead | StorageTextureWrite) { return self.storage_image(op, ids, ty); }
        let (n, s) = shape(self.m, ty)?;
        let mut args = Vec::with_capacity(ids.len());
        for id in ids { args.push(self.scalar(*id)?); }
        let lit = Operand::literal;
        let min = if s == IrScalar::I32 { op::IMIN } else if s == IrScalar::U32 { op::UMIN } else { op::MIN };
        let max = if s == IrScalar::I32 { op::IMAX } else if s == IrScalar::U32 { op::UMAX } else { op::MAX };
        let v = match (op, args.as_slice()) {
            (GlobalId | LocalId | GroupId | LocalIndex, []) => self.thread_id(match op { GlobalId => 32, LocalId => 34, GroupId => 33, _ => 36 }, n)?,
            (GroupCount, []) => {
                let lane = self.layout.group_count_lane.ok_or(DxbcError::Unsupported("missing dispatch group counts"))?;
                return self.constants(ty,0,lane);
            }
            (Abs, [a]) if s.is_float() => self.calc(op::AND,n,&[a.src(),lit(0x7fffffff)])?,
            (Abs, [a]) if s.is_signed() => { let neg = self.neg(*a,false)?; self.calc(op::IMAX,n,&[a.src(),neg.src()])? }
            (Min | Max, [a,b]) => self.calc(if op == Min { min } else { max },n,&[a.src(),b.src()])?,
            (Clamp, [a,b,c]) => { let lo = self.calc(max,n,&[a.src(),b.src()])?; self.calc(min,n,&[lo.src(),c.src()])? }
            (Fma, [a,b,c]) => self.calc(op::MAD,n,&[a.src(),b.src(),c.src()])?,
            (Mix, [a,b,t]) => {
                let neg = self.neg(*a,true)?;
                let diff = self.calc(op::ADD,n,&[b.src(),neg.src()])?;
                self.calc(op::MAD,n,&[diff.src(),t.src(),a.src()])?
            }
            (Step, [edge,x]) => {
                let mask = self.calc(op::GE,n,&[x.src(),edge.src()])?;
                self.calc(op::AND,n,&[mask.src(),lit(1f32.to_bits())])?
            }
            (Smoothstep,[a,b,x]) => {
                let neg = self.neg(*a,true)?;
                let range = self.calc(op::ADD,n,&[b.src(),neg.src()])?;
                let dist = self.calc(op::ADD,n,&[x.src(),neg.src()])?;
                let t = self.calc(op::DIV | 1<<13,n,&[dist.src(),range.src()])?;
                let f = self.calc(op::MAD,n,&[lit((-2f32).to_bits()),t.src(),lit(3f32.to_bits())])?;
                let sq = self.calc(op::MUL,n,&[t.src(),t.src()])?;
                self.calc(op::MUL,n,&[sq.src(),f.src()])?
            }
            (Dot, [a,b]) if shape(self.m,self.f.ty_of(ids[0]))?.1.is_float() => self.dot(*a,*b)?,
            (Length | Normalize,[a]) => {
                let dp = self.dot(*a,*a)?;
                if op == Length { self.calc(op::SQRT,1,&[dp.src()])? } else {
                    let inv = self.calc(op::RSQ,1,&[dp.src()])?;
                    self.calc(op::MUL,n,&[a.src(),inv.src()])?
                }
            }
            (Distance,[a,b]) => {
                let neg = self.neg(*b,true)?;
                let diff = self.calc(op::ADD,a.width,&[a.src(),neg.src()])?;
                let dp = self.dot(diff,diff)?;
                self.calc(op::SQRT,1,&[dp.src()])?
            }
            (Cross, [a,b]) if n == 3 => {
                let cross = self.temp(3)?;
                for i in 0..3 {
                    let (j,k) = ((i+1)%3,(i+2)%3);
                    let prod = self.calc(op::MUL,1,&[a.lane(k).src(), b.lane(j).src()])?;
                    let neg = self.neg(prod,true)?;
                    let v = self.calc(op::MAD,1,&[a.lane(j).src(), b.lane(k).src(),neg.src()])?;
                    self.store(cross.lane(i),v)?;
                }
                cross
            }
            (Dpdx | Dpdy, [a]) if self.entry.stage == IrStage::Fragment => {
                let code = match (op,self.layout.derivatives) {
                    (Dpdx,Derivatives::Default) => op::DERIV_RTX, (_,Derivatives::Default) => op::DERIV_RTY,
                    (Dpdx,Derivatives::Coarse) => op::DERIV_RTX_COARSE, (_,Derivatives::Coarse) => op::DERIV_RTY_COARSE,
                    (Dpdx,Derivatives::Fine) => op::DERIV_RTX_FINE, (_,Derivatives::Fine) => op::DERIV_RTY_FINE,
                };
                self.calc(code,n,&[a.src()])?
            },
            (Round | Floor | Ceil | Trunc | InverseSqrt | Sqrt | Fract | Exp2 | Log2 | PopCount | BitReverse, [a]) => {
                let code = match op { Round => op::ROUND_NE, Floor => op::ROUND_NI, Ceil => op::ROUND_PI, Trunc => op::ROUND_Z, InverseSqrt => op::RSQ,
                    Sqrt => op::SQRT, Fract => op::FRC, Exp2 => op::EXP, Log2 => op::LOG, PopCount => op::COUNTBITS, _ => op::BFREV };
                self.calc(code,n,&[a.src()])?
            }
            (Exp | Log, [a]) => {
                if op == Exp {
                    let x = self.calc(op::MUL,n,&[a.src(),lit(std::f32::consts::LOG2_E.to_bits())])?;
                    self.calc(op::EXP,n,&[x.src()])?
                } else {
                    let x = self.calc(op::LOG,n,&[a.src()])?;
                    self.calc(op::MUL,n,&[x.src(),lit(std::f32::consts::LN_2.to_bits())])?
                }
            }
            (Pow,[a,b]) => {
                let x = self.calc(op::LOG,n,&[a.src()])?;
                let p = self.calc(op::MUL,n,&[x.src(),b.src()])?;
                self.calc(op::EXP,n,&[p.src()])?
            }
            (Sign,[a]) => {
                let (less, greater) = if s.is_float() {
                    (self.calc(op::LT,n,&[a.src(),lit(0)])?, self.calc(op::LT,n,&[lit(0),a.src()])?)
                } else if s.is_signed() {
                    (self.calc(op::ILT,n,&[a.src(),lit(0)])?, self.calc(op::ILT,n,&[lit(0),a.src()])?)
                } else {
                    let nonzero = self.calc(op::INE,n,&[a.src(),lit(0)])?;
                    return Ok(vec![self.calc(op::AND,n,&[nonzero.src(),lit(1)])?]);
                };
                let pos = self.calc(op::AND,n,&[greater.src(),lit(1)])?;
                let sign = self.calc(op::IADD,n,&[pos.src(),less.src()])?;
                self.convert(sign,n,IrScalar::I32,s)?
            }
            (Sin | Cos,[a]) => {
                let v = self.temp(n)?;
                let null = Operand::special(13,0);
                let (sin,cos) = if op == Sin { (v.dst(),null) } else { (null,v.dst()) };
                self.op(op::SINCOS,&[sin,cos,a.src()]);
                v
            }
            (MulHi,[a,b]) => {
                let hi = self.temp(n)?;
                let null = Operand::special(13,0);
                self.op(if s.is_signed() { op::IMUL } else { op::UMUL }, &[hi.dst(),null,a.src(),b.src()]);
                hi
            }
            (PackHalf2,[a]) => {
                let packed = self.calc(op::F32TOF16,2,&[a.src()])?;
                self.calc(op::BFI,1,&[lit(16),lit(16),packed.lane(1).src(),packed.lane(0).src()])?
            }
            (Unpack2x16Float | Unpack2f16 | Unpack4x8Unorm | Unpack4u8 | Unpack2x16Unorm | Unpack4x8Snorm | Unpack2x16Snorm, [a]) => {
                let out = self.temp(n)?;
                let bits = if n == 4 {8} else {16};
                for k in 0..n {
                    let signed = matches!(op,Unpack4x8Snorm | Unpack2x16Snorm);
                    let i = self.calc(if signed { op::IBFE } else { op::UBFE },1,&[lit(bits),lit(u32::from(k)*bits),a.src()])?;
                    let v = if matches!(op,Unpack2f16 | Unpack2x16Float) {
                        self.calc(op::F16TOF32, 1, &[i.src()])?
                    } else if signed {
                        let f = self.calc(op::ITOF, 1, &[i.src()])?;
                        let scale = ((1u32 << (bits-1))-1) as f32;
                        let scaled = self.calc(op::DIV, 1, &[f.src(), lit(scale.to_bits())])?;
                        self.calc(op::MAX, 1, &[scaled.src(), lit((-1f32).to_bits())])?
                    } else {
                        let f = self.calc(op::UTOF, 1, &[i.src()])?;
                        let scale = 1.0 / ((1u32 << bits)-1) as f32;
                        self.calc(op::MUL, 1, &[f.src(), lit(scale.to_bits())])?
                    };
                    self.store(out.lane(k),v)?;
                }
                out
            }
            (ExtractBits,[x,off,count]) => {
                // ubfe masks the count to five bits. A full-width extract returns x.
                let neg = self.neg(*off,false)?;
                let remaining = self.calc(op::IADD,n,&[lit(32),neg.src()])?;
                let width = self.calc(op::UMIN,n,&[count.src(),remaining.src()])?;
                let field = self.calc(op::UBFE,n,&[width.src(),off.src(),x.src()])?;
                let full = self.calc(op::IEQ,n,&[width.src(),lit(32)])?;
                let bits = self.calc(op::MOVC,n,&[full.src(),x.src(),field.src()])?;
                let valid = self.calc(op::ULT,n,&[off.src(),lit(32)])?;
                self.calc(op::AND,n,&[valid.src(),bits.src()])?
            }
            _ => return Err(DxbcError::Intrinsic(op)),
        };
        Ok(vec![v])
    }
}
