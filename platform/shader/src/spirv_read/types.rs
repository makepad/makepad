#![forbid(unsafe_code)]
use super::*;

// Variables follow type declarations. On a layout failure, propagate the
// offending type through its users to report the actual SPIR-V variable.
pub(super) fn layout_owner(error: SpirvReadError, stream: &[Inst<'_>]) -> SpirvReadError {
    let SpirvReadError::Layout { global, what } = error else { return error };
    let mut affected = HashSet::from([global]);
    for i in stream {
        match (i.op, i.args) {
            (OP_TYPE_STRUCT, [id, fields @ ..]) if fields.iter().any(|f| affected.contains(f)) => {
                affected.insert(*id);
            }
            (OP_TYPE_ARRAY | OP_TYPE_RUNTIME_ARRAY, [id, ty, ..]) |
            (OP_TYPE_POINTER, [id, _, ty]) if affected.contains(ty) => { affected.insert(*id); }
            (OP_VARIABLE, [ty, id, ..]) if affected.contains(ty) => {
                return SpirvReadError::Layout { global: *id, what }
            }
            (OP_FUNCTION, _) => break,
            _ => {}
        }
    }
    SpirvReadError::Layout { global, what }
}

fn half(bits: u32) -> f32 {
    let sign = (bits & 0x8000) << 16;
    let exp = (bits >> 10) & 31;
    let mantissa = bits & 1023;
    let magnitude = match exp {
        0 => ((mantissa as f32) * (1.0 / 16777216.0)).to_bits(),
        31 => 0x7f80_0000 | mantissa << 13,
        _ => ((exp + 112) << 23) | mantissa << 13,
    };
    f32::from_bits(sign | magnitude)
}

fn align(value: u32, alignment: u32) -> Option<u32> {
    value.checked_add(alignment - 1).map(|v| v & !(alignment - 1))
}

impl Reader<'_> {
    // Declarations are in dependency order. Cache the checked equivalent of
    // ir_layout for aggregates so deeply nested and shared types cost one
    // visit per edge. Only leaf layouts call the recursive IR routine.
    pub(super) fn layout(&self, i: Inst<'_>, ty: TyId) -> Read<(u32, u32)> {
        if let Some(&v) = self.layouts.get(&ty) { return Ok(v) }
        if matches!(self.m.get(ty), IrTy::Struct(_) | IrTy::Array(..)) {
            return Err(i.malformed("missing aggregate layout"))
        }
        Ok(ir_layout(&self.m, ty))
    }

    // A nested call can make the writer encounter a local struct before
    // a uniform block or vice versa. Reserve the interface types first,
    // keeping children before parents for text backends.
    pub(super) fn reserve_structs(&mut self, stream: &[Inst<'_>]) -> Read<()> {
        let mut blocks = HashSet::new();
        for i in stream.iter().rev() {
            match (i.op, i.args) {
                (OP_VARIABLE, [ty, _, SC_UNIFORM | SC_STORAGE_BUFFER | SC_PUSH_CONSTANT, ..]) => {
                    blocks.insert(*ty);
                }
                (OP_TYPE_POINTER, [id, _, base]) |
                (OP_TYPE_ARRAY | OP_TYPE_RUNTIME_ARRAY, [id, base, ..]) if blocks.contains(id) => {
                    blocks.insert(*base);
                }
                (OP_TYPE_STRUCT, [id, fields @ ..]) if blocks.contains(id) => blocks.extend(fields),
                _ => {}
            }
        }
        for interface in [true, false] {
            for i in stream.iter().filter(|i| i.op == OP_TYPE_STRUCT) {
                let id = i.at(0)?;
                if blocks.contains(&id) != interface { continue }
                let index = self.m.structs.len() as u32;
                self.structs.insert(id, index);
                self.m.structs.push(IrStruct {
                    name: name(&format!("S{index}")), synth: None,
                    pod: crate::shader_ids::ShaderTypeId::VOID, fields: Vec::new(),
                });
            }
        }
        Ok(())
    }

    fn structure(&mut self, i: Inst<'_>, id: u32) -> Read<TyId> {
        let layout = |s: &str| SpirvReadError::Layout { global: id, what: s.into() };
        let mut fields = Vec::new();
        let mut offsets = Vec::new();
        let (mut offset, mut alignment) = (0u32, 1u32);
        for (k, &member) in i.rest(1)?.iter().enumerate() {
            let k = k as u32;
            let definition = self.def(i, member)?;
            if definition.word >= i.word { return Err(i.bad(member, "forward struct field")) }
            let ty = if definition.op == OP_TYPE_POINTER {
                if self.pointer(i, member)?.0 != SC_PHYSICAL_STORAGE_BUFFER {
                    return Err(i.unsupported("pointer member"))
                }
                TY_U64
            } else { self.ty(i, member)? };
            let (size, a) = self.layout(i, ty)?;
            alignment = alignment.max(a);
            let d = |kind| self.decoration(id, Some(k), kind);
            if d(DECO_ROW_MAJOR).is_some() { return Err(layout("row-major matrix")) }
            if let Some(stride) = d(DECO_MATRIX_STRIDE) {
                let mut elem = ty;
                while let IrTy::Array(t, _) = self.m.get(elem) { elem = *t; }
                let IrTy::Mat(_, rows) = self.m.get(elem) else { return Err(layout("matrix stride on non-matrix")) };
                if stride != (if *rows == 2 { 8 } else { 16 }) { return Err(layout("non-natural MatrixStride")) }
            }
            let natural = align(offset, a).ok_or(layout("member offset overflow"))?;
            let at = d(DECO_OFFSET).unwrap_or(natural);
            if at < natural || at % a != 0 { return Err(layout("unaligned or overlapping Offset")) }
            if at != natural {
                // Use one field even for a very large gap. Pick the widest
                // scalar that fits without increasing the struct alignment.
                let unit = [4, 2, 1].into_iter().find(|&w| w <= alignment && at % w == 0
                    && align(offset, w).is_some_and(|p| p < at)).ok_or(layout("padding"))?;
                let start = align(offset, unit).ok_or(layout("padding offset"))?;
                let count = (at - start) / unit;
                let scalar = match unit { 4 => TY_U32, 2 => TY_U16, _ => TY_U8 };
                let pad = if count == 1 { scalar } else {
                    let t = self.m.ty(IrTy::Array(scalar, count));
                    self.layouts.insert(t, (at-start, unit));
                    t
                };
                fields.push(IrField { name: name(&format!("_pad{k}")), ty: pad });
            }
            offsets.push(fields.len() as u32);
            fields.push(IrField { name: name(&format!("m{k}")), ty });
            offset = at.checked_add(size).ok_or(layout("struct size overflow"))?;
        }
        let size = align(offset.max(1), alignment).ok_or(layout("struct alignment overflow"))?;
        let &index = self.structs.get(&id).ok_or(i.bad(id, "struct id"))?;
        self.m.structs.get_mut(index as usize).ok_or(i.bad(id, "struct index"))?.fields = fields;
        let ty = self.m.ty(IrTy::Struct(index));
        for (k, n) in offsets.into_iter().enumerate() { self.members.insert((ty, k as u32), n); }
        self.layouts.insert(ty, (size, alignment));
        Ok(ty)
    }

    pub(super) fn declaration(&mut self, i: Inst<'_>) -> Read<()> {
        let id = i.at(0)?;
        let ty = match i.op {
            OP_TYPE_VOID => { i.exact(1)?; TY_VOID }
            OP_TYPE_BOOL => { i.exact(1)?; TY_BOOL }
            OP_TYPE_INT => {
                i.exact(3)?;
                match (i.at(1)?, i.at(2)?) {
                    (8, 0) => TY_U8, (8, 1) => TY_I8,
                    (16, 0) => TY_U16, (16, 1) => TY_I16,
                    (32, 0) => TY_U32, (32, 1) => TY_I32,
                    (64, 0) => TY_U64, (64, 1) => TY_I64,
                    _ => return Err(i.unsupported("integer width")),
                }
            }
            OP_TYPE_FLOAT => match i.rest(1)? {
                [32] => TY_F32, [16] => TY_F16, [16, FP_ENCODING_BFLOAT16_KHR] => TY_BF16,
                _ => return Err(i.unsupported("float format")),
            },
            OP_TYPE_VECTOR | OP_TYPE_MATRIX => {
                i.exact(3)?;
                let elem = self.ty(i, i.at(1)?)?;
                let n = i.at(2)?;
                if !(2..=4).contains(&n) { return Err(i.unsupported("vector or matrix width")) }
                match (i.op, self.m.get(elem)) {
                    (OP_TYPE_VECTOR, IrTy::Scalar(s)) => self.m.vec_ty(n as u8, *s),
                    (OP_TYPE_MATRIX, IrTy::Vec(r, IrScalar::F32)) => self.m.ty(IrTy::Mat(n as u8, *r)),
                    _ => return Err(i.unsupported("vector or matrix element")),
                }
            }
            OP_TYPE_STRUCT => self.structure(i, id)?,
            OP_TYPE_RUNTIME_ARRAY | OP_TYPE_ARRAY => {
                let elem = self.ty(i, i.at(1)?)?;
                let n = if i.op == OP_TYPE_ARRAY {
                    i.exact(3)?;
                    let n = self.constant(i, i.at(2)?)?;
                    if n == 0 { return Err(i.malformed("zero array length")) }
                    n
                } else { i.exact(2)?; 0 };
                let (size, a) = self.layout(i, elem)?;
                let stride = align(size, a).ok_or(i.malformed("array stride overflow"))?;
                if self.decoration(id, None, DECO_ARRAY_STRIDE).is_some_and(|s| s != stride) {
                    return Err(SpirvReadError::Layout { global: id, what: "non-natural ArrayStride".into() })
                }
                let bytes = stride.checked_mul(n.max(1)).ok_or(i.malformed("array size overflow"))?;
                let t = self.m.ty(IrTy::Array(elem, n));
                self.layouts.insert(t, (bytes, a));
                t
            }
            OP_TYPE_SAMPLER => { i.exact(1)?; self.m.ty(IrTy::Sampler(false)) }
            OP_TYPE_IMAGE => {
                use TextureType::*;
                if !matches!(self.ty(i, i.at(1)?)?, TY_I32 | TY_U32 | TY_F32) ||
                    i.at(5)? != 0 || !matches!(i.at(6)?, 1 | 2) {
                    return Err(i.unsupported("image scalar, sampling or multisampling"))
                }
                i.at(7)?;
                let tex = match (i.at(2)?, i.at(3)?, i.at(4)?) {
                    (DIM_2D, 1, 0) => TextureDepth,
                    (DIM_2D, 1, 1) => TextureDepthArray,
                    (DIM_2D, _, 0) => Texture2d,
                    (DIM_2D, _, 1) => Texture2dArray,
                    (DIM_3D, 0, 0) => Texture3d,
                    (DIM_CUBE, 0, 0) => TextureCube,
                    (DIM_CUBE, 0, 1) => TextureCubeArray,
                    _ => return Err(i.unsupported("image shape")),
                };
                self.m.ty(IrTy::Texture(tex))
            }
            OP_TYPE_SAMPLED_IMAGE => {
                i.exact(2)?;
                if self.def(i, i.at(1)?)?.op != OP_TYPE_IMAGE { return Err(i.bad(i.at(1)?, "expected image")) }
                self.ty(i, i.at(1)?)?
            }
            OP_TYPE_COOPERATIVE_MATRIX_KHR => {
                use CooperativeScalar::*;
                i.exact(6)?;
                let scalar = match self.ty(i, i.at(1)?)? {
                    TY_F16 => F16, TY_F32 => F32, TY_BF16 => BF16,
                    TY_I8 => I8, TY_U8 => U8, TY_I32 => I32, TY_U32 => U32,
                    _ => return Err(i.unsupported("matrix component")),
                };
                let rows = self.constant(i, i.at(3)?)?;
                let cols = self.constant(i, i.at(4)?)?;
                if self.constant(i, i.at(2)?)? != SCOPE_SUBGROUP || rows == 0 || cols == 0 ||
                    rows.checked_mul(cols).is_none() { return Err(i.unsupported("matrix scope or dimensions")) }
                let usage = match self.constant(i, i.at(5)?)? {
                    0 => CooperativeUse::A, 1 => CooperativeUse::B, 2 => CooperativeUse::Accumulator,
                    _ => return Err(i.unsupported("matrix use")),
                };
                self.m.ty(IrTy::CooperativeMatrix(CooperativeMatrix { rows, cols, usage, scalar }))
            }
            OP_TYPE_POINTER | OP_TYPE_FUNCTION => {
                if i.op == OP_TYPE_POINTER { i.exact(3)?; }
                i.at(1)?;
                for &t in i.rest(if i.op == OP_TYPE_POINTER { 2 } else { 1 })? {
                    let d = self.def(i, t)?;
                    if d.word >= i.word || !(self.types.contains_key(&t) || d.op == OP_TYPE_POINTER) {
                        return Err(i.bad(t, "invalid type reference"))
                    }
                }
                return Ok(())
            }
            OP_UNDEF | OP_CONSTANT_NULL | OP_CONSTANT_TRUE..=OP_CONSTANT_COMPOSITE |
            OP_SPEC_CONSTANT_TRUE..=OP_SPEC_CONSTANT_OP => return self.declare_constant(i),
            _ => return Err(i.unsupported(format!("declaration opcode {}", i.op))),
        };
        self.types.insert(id, ty);
        Ok(())
    }

    fn declare_constant(&mut self, i: Inst<'_>) -> Read<()> {
        use IrLit::*;
        let ty = self.ty(i, i.at(0)?)?;
        let id = i.at(1)?;
        let mut replacement = None;
        if let Some(spec_id) = self.decoration(id, None, DECO_SPEC_ID) {
            replacement = self.spec_overrides.get(&spec_id).copied();
            if replacement.is_some() && matches!(ty, TY_U64 | TY_I64) {
                return Err(SpirvReadError::Specialization { spec_id, what: "64-bit constant" })
            }
        }
        let lit = match i.op {
            OP_UNDEF | OP_CONSTANT_NULL => {
                i.exact(2)?;
                return Ok(())
            }
            OP_CONSTANT_TRUE | OP_CONSTANT_FALSE | OP_SPEC_CONSTANT_TRUE | OP_SPEC_CONSTANT_FALSE => {
                i.exact(2)?;
                if ty != TY_BOOL { return Err(i.malformed("boolean type")) }
                Bool(replacement.map_or(matches!(i.op, OP_CONSTANT_TRUE | OP_SPEC_CONSTANT_TRUE), |v| v != 0))
            }
            OP_CONSTANT_COMPOSITE | OP_SPEC_CONSTANT_COMPOSITE => {
                for &part in i.rest(2)? {
                    let d = self.def(i, part)?;
                    if d.word >= i.word || !d.is_constant() { return Err(i.bad(part, "constant constituent")) }
                }
                return Ok(())
            }
            OP_SPEC_CONSTANT_OP => {
                let op = i.at(2)?;
                let x = self.constant(i, i.at(3)?)?;
                let y = if matches!(op, OP_S_NEGATE | OP_NOT) { 0 } else { self.constant(i, i.at(4)?)? };
                let z = match op {
                    OP_I_ADD => x.wrapping_add(y), OP_I_SUB => x.wrapping_sub(y), OP_I_MUL => x.wrapping_mul(y),
                    OP_U_DIV if y != 0 => x / y, OP_U_MOD if y != 0 => x % y,
                    OP_S_DIV if y != 0 => (x as i32).wrapping_div(y as i32) as u32,
                    OP_S_REM if y != 0 => (x as i32).wrapping_rem(y as i32) as u32,
                    OP_S_NEGATE => x.wrapping_neg(), OP_NOT => !x,
                    OP_SHIFT_LEFT_LOGICAL if y < 32 => x << y, OP_SHIFT_RIGHT_LOGICAL if y < 32 => x >> y,
                    OP_SHIFT_RIGHT_ARITHMETIC if y < 32 => ((x as i32) >> y) as u32,
                    OP_BITWISE_OR => x | y, OP_BITWISE_AND => x & y, OP_BITWISE_XOR => x ^ y,
                    _ => return Err(i.unsupported("specialization operation")),
                };
                match ty { TY_U32 => U32(z), TY_I32 => I32(z as i32), _ => return Err(i.unsupported("specialization type")) }
            }
            _ => {
                let x = replacement.unwrap_or(i.at(2)?);
                i.exact(if matches!(ty, TY_U64 | TY_I64) { 4 } else { 3 })?;
                let wide = || -> Read<u64> { Ok(u64::from(x) | (u64::from(i.at(3)?) << 32)) };
                match ty {
                    TY_F32 => F32(f32::from_bits(x)), TY_F16 => F16(half(x)),
                    TY_BF16 => BF16(f32::from_bits(x << 16)),
                    TY_I32 => I32(x as i32), TY_U32 => U32(x),
                    TY_U64 => U64(wide()?), TY_I64 => I64(wide()? as i64),
                    TY_I8 => I8(x as i8), TY_U8 => U8(x as u8),
                    TY_I16 => I16(x as i16), TY_U16 => U16(x as u16),
                    _ => return Err(i.malformed("scalar constant type")),
                }
            }
        };
        self.literals.insert(id, lit);
        Ok(())
    }
}

impl Inst<'_> {
    pub(super) fn is_constant(self) -> bool {
        matches!(self.op, OP_UNDEF | OP_CONSTANT_TRUE..=OP_CONSTANT_COMPOSITE | OP_CONSTANT_NULL |
            OP_SPEC_CONSTANT_TRUE..=OP_SPEC_CONSTANT_OP)
    }
}
