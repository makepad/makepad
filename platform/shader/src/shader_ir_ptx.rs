//! NVIDIA PTX from an inlined Splash compute entry. Registers represent
//! values and local variables. Shared addresses use 32 bits, global and local addresses 64.

relax_api::option_layouts! {
    (ExprId, u64),
}

use crate::shader_ir::*;
use crate::shader_ir_compute::*;
use std::fmt::{self, Display, Write};

type Result<T> = std::result::Result<T, String>;
use IrScalar::{BF16, Bool, F16, F32, I8, I16, I32, I64, U8, U16, U32, U64};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Pred,
    Bits,
    Wide,
    Float,
    Half,
    Byte,
}
impl Class {
    fn name(self) -> (&'static str, &'static str) {
        match self {
            Self::Pred => ("p", "pred"),
            Self::Bits => ("r", "b32"),
            Self::Wide => ("rd", "b64"),
            Self::Float => ("f", "f32"),
            Self::Half => ("h", "b16"),
            Self::Byte => ("b", "b8"),
        }
    }
}
fn class(s: IrScalar) -> Class {
    match s {
        Bool => Class::Pred,
        F16 | BF16 | I16 | U16 => Class::Half,
        I64 | U64 => Class::Wide,
        F32 => Class::Float,
        _ => Class::Bits,
    }
}
fn suffix(s: IrScalar) -> &'static str {
    match s {
        Bool => "pred",
        F16 => "f16",
        F32 => "f32",
        BF16 => "bf16",
        I8 | I32 => "s32",
        U8 | U32 => "u32",
        I16 => "s16",
        U16 => "u16",
        I64 => "s64",
        U64 => "u64",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Reg(Class, usize);
impl Display for Reg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "%{}{}", self.0.name().0, self.1)
    }
}
type Value = Vec<Reg>;
#[derive(Clone)]
enum Place {
    Regs(Value),
    Mem(&'static str, Reg, u32, TyId), // base + nonnegative signed-32-bit byte displacement
    // A runtime index into a register vector. For an array with variable
    // subscripts the declaration is memory-backed instead.
    Indexed(Value, Reg),
    Parts(Vec<Place>),
}

struct Ptx<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    layout: &'a ComputeLayout,
    arch: PtxArch,
    counts: [usize; 6],
    locals: Vec<Place>,
    globals: Vec<Place>,
    declarations: String,
    body: String,
    labels: usize,
    loops: Vec<(usize, usize)>,
    // Warp convergence (WarpFlow): with workgroup.x a multiple of 32 every warp
    // is 32 lanes sharing tid.y and tid.z, and code no lane has left divergently
    // runs subgroup operations on the full mask.
    uniform_locals: Vec<bool>,
    local_x: Vec<bool>,
    loop_entry: std::collections::HashMap<*const Stmt, bool>,
    full_warp: bool,
}

/// Any `return`, or a `break`/`continue` leaving the loop `depth` levels out.
fn has_escape(stmts: &[Stmt], depth: usize) -> bool {
    stmts.iter().any(|s| match s {
        Stmt::Return(_) | Stmt::Discard => true,
        Stmt::Break | Stmt::Continue => depth == 0,
        Stmt::If(_, a, b) => has_escape(a, depth) || has_escape(b, depth),
        Stmt::For(_, _, _, body) | Stmt::Loop(body) => has_escape(body, depth + 1),
        _ => false,
    })
}

fn has_return(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|s| match s {
        Stmt::Return(_) | Stmt::Discard => true,
        Stmt::If(_, a, b) => has_return(a) || has_return(b),
        Stmt::For(_, _, _, body) | Stmt::Loop(body) => has_return(body),
        _ => false,
    })
}

fn literal_index(f: &IrFunction, id: ExprId) -> Option<usize> {
    match f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::U32(x)) => Some(x as usize),
        ExprKind::Lit(IrLit::I32(x)) => usize::try_from(x).ok(),
        ExprKind::Lit(IrLit::AbstractInt(x)) => usize::try_from(x).ok(),
        ExprKind::Lit(IrLit::U64(x)) => usize::try_from(x).ok(),
        ExprKind::Convert(e) => {
            // Fold only value-preserving integer conversions.
            let i = literal_index(f, e)?;
            let fits = match f.ty_of(id) {
                TY_U8 => u8::try_from(i).is_ok(), TY_I8 => i8::try_from(i).is_ok(),
                TY_U16 => u16::try_from(i).is_ok(), TY_I16 => i16::try_from(i).is_ok(),
                TY_U32 => u32::try_from(i).is_ok(), TY_I32 => i32::try_from(i).is_ok(),
                TY_U64 => true, TY_I64 => i64::try_from(i).is_ok(),
                _ => false,
            };
            fits.then_some(i)
        }
        _ => None,
    }
}

/// A nonnegative integer constant, truncated at each conversion.
fn const_uint_scalar(m: &IrModule, f: &IrFunction, id: ExprId) -> Option<u64> {
    let width_bits = match m.get(f.ty_of(id)) {
        IrTy::AbstractInt => 64,
        IrTy::Scalar(s) if s.is_int() => s.width() * 8,
        _ => return None,
    };
    let mask = if width_bits >= 64 { u64::MAX } else { (1u64 << width_bits) - 1 };
    let v = match &f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::U8(x)) => u64::from(*x),
        ExprKind::Lit(IrLit::U16(x)) => u64::from(*x),
        ExprKind::Lit(IrLit::U32(x)) => u64::from(*x),
        ExprKind::Lit(IrLit::U64(x)) => *x,
        ExprKind::Lit(IrLit::I8(x)) => u64::try_from(*x).ok()?,
        ExprKind::Lit(IrLit::I16(x)) => u64::try_from(*x).ok()?,
        ExprKind::Lit(IrLit::I32(x)) => u64::try_from(*x).ok()?,
        ExprKind::Lit(IrLit::I64(x) | IrLit::AbstractInt(x)) => u64::try_from(*x).ok()?,
        ExprKind::Convert(e) => const_uint_scalar(m, f, *e)?,
        ExprKind::Construct(args) if args.len() == 1 => const_uint_scalar(m, f, args[0])?,
        _ => return None,
    };
    let value = v & mask;
    // A narrowing signed cast may turn a positive literal negative. A later
    // widening must sign-extend it; keep that conversion in the emitted code.
    if matches!(m.get(f.ty_of(id)), IrTy::Scalar(s) if s.is_signed() && value > mask >> 1) {
        return None;
    }
    Some(value)
}

/// A power-of-two divisor of a shared-array index proves its low bits are zero.
fn expr_const_divisible_by(f: &IrFunction, id: ExprId, d: u64) -> bool {
    fn integer(f: &IrFunction, id: ExprId) -> Option<u64> {
        match f.exprs[id as usize].kind {
            ExprKind::Lit(IrLit::U32(v)) => Some(v.into()),
            ExprKind::Lit(IrLit::U64(v)) => Some(v),
            ExprKind::Lit(IrLit::I32(v)) => u64::try_from(v).ok(),
            ExprKind::Lit(IrLit::I64(v) | IrLit::AbstractInt(v)) => u64::try_from(v).ok(),
            _ => None,
        }
    }
    fn integer_ty(ty: TyId) -> bool {
        matches!(ty, TY_AINT | TY_U8 | TY_I8 | TY_U16 | TY_I16 | TY_U32 | TY_I32 | TY_U64 | TY_I64)
    }
    fn low_zeros(f: &IrFunction, id: ExprId) -> u32 {
        match f.exprs[id as usize].kind {
            ExprKind::Binary(BinOp::Mul, a, b) => (low_zeros(f, a) + low_zeros(f, b)).min(64),
            ExprKind::Binary(BinOp::Shl, _, b) => integer(f, b).filter(|&s| s < 64).unwrap_or(0) as u32,
            ExprKind::Binary(BinOp::Add | BinOp::Sub, a, b) => low_zeros(f, a).min(low_zeros(f, b)),
            ExprKind::Convert(e) if integer_ty(f.ty_of(e)) && integer_ty(f.ty_of(id)) => low_zeros(f, e),
            _ => integer(f, id).map_or(0, u64::trailing_zeros),
        }
    }
    debug_assert!(d.is_power_of_two());
    d == 1 || low_zeros(f, id) >= d.trailing_zeros()
}

/// Fold index arithmetic in the same 32-bit word that PTX uses for shared addresses.
fn const_u32_expr(f: &IrFunction, id: ExprId) -> Option<u32> {
    if !matches!(f.ty_of(id), TY_U32 | TY_I32 | TY_AINT) { return None; }
    match f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::U32(v)) => Some(v),
        ExprKind::Lit(IrLit::I32(v)) => Some(v as u32),
        ExprKind::Lit(IrLit::AbstractInt(v)) => u32::try_from(v).ok(),
        ExprKind::Convert(e) => const_u32_expr(f, e),
        ExprKind::Binary(op, a, b) => {
            let (x, y) = (const_u32_expr(f, a)?, const_u32_expr(f, b)?);
            match op {
                BinOp::Add => Some(x.wrapping_add(y)),
                BinOp::Sub => Some(x.wrapping_sub(y)),
                BinOp::Mul => Some(x.wrapping_mul(y)),
                BinOp::Shl if y < 32 => Some(x << y),
                BinOp::Shr if y < 32 && f.ty_of(a) == TY_U32 => Some(x >> y),
                BinOp::Shr if y < 32 && f.ty_of(a) == TY_AINT => Some(((x as i32) >> y) as u32),
                BinOp::BitAnd => Some(x & y),
                _ => None,
            }
        }
        _ => None,
    }
}

#[derive(Default)]
struct Swizzle32Parts {
    hi_dyn: Vec<(ExprId, u32)>,
    lo_dyn: Vec<(ExprId, u32)>,
    hi_const: u32,
    lo_const: u32,
}

fn collect_swizzle32_terms(f: &IrFunction, id: ExprId, mul_bytes: u32, out: &mut Swizzle32Parts) {
    if let Some(k) = const_u32_expr(f, id) {
        let bytes = k.wrapping_mul(mul_bytes);
        out.hi_const = out.hi_const.wrapping_add(bytes & !255);
        out.lo_const = out.lo_const.wrapping_add(bytes & 255);
        return;
    }
    if matches!(f.ty_of(id), TY_U32 | TY_I32 | TY_AINT) {
        match f.exprs[id as usize].kind {
            ExprKind::Convert(e) if matches!(f.ty_of(e), TY_U32 | TY_I32 | TY_AINT) => {
                return collect_swizzle32_terms(f, e, mul_bytes, out);
            }
            // Grouping high and low terms may reorder them. Keep two
            // effectful operands (e.g. atomics) together in source order.
            ExprKind::Binary(BinOp::Add, a, b) if f.trivially_pure(a) || f.trivially_pure(b) => {
                collect_swizzle32_terms(f, a, mul_bytes, out);
                return collect_swizzle32_terms(f, b, mul_bytes, out);
            }
            ExprKind::Binary(BinOp::Mul, a, b) => {
                for (term, factor) in [(a, b), (b, a)] {
                    if let Some(k) = const_u32_expr(f, factor) {
                        return collect_swizzle32_terms(f, term, mul_bytes.wrapping_mul(k), out);
                    }
                }
            }
            ExprKind::Binary(BinOp::Shl, a, b) => {
                if let Some(s) = const_u32_expr(f, b).filter(|&s| s < 32) {
                    return collect_swizzle32_terms(f, a, mul_bytes << s, out);
                }
            }
            _ => {}
        }
    }
    let required = 256u64 >> mul_bytes.trailing_zeros().min(8);
    if expr_const_divisible_by(f, id, required) {
        out.hi_dyn.push((id, mul_bytes));
    } else {
        out.lo_dyn.push((id, mul_bytes));
    }
}

fn half_bits(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = (bits >> 16) as u16 & 0x8000;
    let exp = ((bits >> 23) & 255) as i32;
    let mantissa = bits & 0x7fffff;
    if exp == 255 {
        return sign | if mantissa == 0 { 0x7c00 } else { 0x7e00 };
    }
    if exp > 142 {
        return sign | 0x7c00;
    }
    if exp < 102 {
        return sign;
    }
    let (mant, shift, base) = if exp < 113 {
        (mantissa | 0x800000, 126 - exp, 0)
    } else {
        (mantissa, 13, ((exp - 112) as u16) << 10)
    };
    let mid = 1u32 << (shift - 1);
    let rounded = (mant + mid - 1 + ((mant >> shift) & 1)) >> shift;
    sign | (base + rounded as u16)
}

/// Register fragments for one logical tile. A and B use packed words ordered
/// by MMA atom, while FP32 and integer accumulators own four scalars per atom.
#[derive(Clone, Copy)]
struct Tile {
    cm: CooperativeMatrix,
    atom_k: u32,
    block_rows: u32,
    block_cols: u32,
    words: u32,
    class: Class,
}

impl Tile {
    fn new(cm: CooperativeMatrix) -> Result<Self> {
        use CooperativeScalar as S;
        use CooperativeUse::*;
        let (r, c) = (cm.rows, cm.cols);
        if r == 0 || c == 0 || (r != 8 && r % 16 != 0) || c % 8 != 0 {
            return Err(format!("PTX matrices require 8 rows or a multiple of 16 rows and a multiple of 8 columns: {cm:?}"));
        }
        let k = if cm.usage == A { c } else { r };
        let atom_k = match (cm.usage, cm.scalar) {
            (Accumulator, S::F32 | S::I32 | S::U32 | S::F16 | S::BF16) => 1,
            (Accumulator, _) => return Err(format!("unsupported PTX accumulator {cm:?}")),
            (_, S::F32) => return Err("PTX Tensor Core MMA does not support f32 matrix_a/matrix_b operands; use shader.tf32, f16, or bf16".into()),
            (_, S::F16) if k == 8 => 8,
            (_, S::F16 | S::BF16) => 16,
            (_, S::TF32) => 8,
            (_, S::I8 | S::U8) if k == 16 => 16,
            (_, S::I8 | S::U8 | S::F8E4M3 | S::F8E5M2) => 32,
            (_, S::F4E2M1) => 64,
            _ => return Err(format!("unsupported PTX multiplicand {cm:?}")),
        };
        if k % atom_k != 0 { return Err(format!("unsupported PTX matrix K={k} for {:?}", cm.scalar)); }
        let (block_rows, block_cols) = match cm.usage {
            A => (r.min(16), atom_k),
            B => (atom_k, 8),
            Accumulator => (r.min(16), 8),
        };
        let words = block_rows * block_cols * cm.scalar.bits() / (32 * 32);
        let class = if cm.usage == Accumulator && cm.scalar == S::F32 { Class::Float } else { Class::Bits };
        Ok(Self { cm, atom_k, block_rows, block_cols, words, class })
    }

    fn count(self) -> usize {
        (self.cm.rows / self.block_rows * (self.cm.cols / self.block_cols) * self.words) as usize
    }
    fn start(self, rb: u32, cb: u32) -> usize {
        ((rb * (self.cm.cols / self.block_cols) + cb) * self.words) as usize
    }
}

fn tuple(regs: &[Reg]) -> String {
    format!("{{{}}}", regs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))
}

impl Ptx<'_> {
    fn reg(&mut self, c: Class) -> Reg {
        let n = &mut self.counts[c as usize];
        let r = Reg(c, *n);
        *n += 1;
        r
    }
    fn inst(&mut self, op: &str, operands: impl Display) {
        writeln!(self.body, "    {op} {operands};").unwrap();
    }
    fn op(&mut self, c: Class, op: &str, src: impl Display) -> Reg {
        let dst = self.reg(c);
        self.inst(op, format_args!("{dst}, {src}"));
        dst
    }
    fn label(&mut self) -> usize {
        self.labels += 1;
        self.labels
    }
    fn mark(&mut self, l: usize) {
        writeln!(self.body, "$L_{l}:").unwrap();
    }
    fn jump(&mut self, l: usize) {
        self.inst("bra", format_args!("$L_{l}"));
    }
    fn branch(&mut self, p: Reg, yes: bool, l: usize) {
        writeln!(self.body, "    @{}{p} bra $L_{l};", if yes { "" } else { "!" }).unwrap();
    }
    fn copy(&mut self, dst: Reg, src: Reg) {
        if dst != src {
            self.inst(&format!("mov.{}", dst.0.name().1), format_args!("{dst}, {src}"));
        }
    }
    fn scalar(&self, ty: TyId) -> Result<IrScalar> {
        match self.m.get(ty) {
            IrTy::AbstractFloat => Ok(F32),
            IrTy::AbstractInt => Ok(I32),
            _ => self
                .m
                .scalar_of(ty)
                .ok_or_else(|| format!("unsupported PTX numeric type {:?}", self.m.get(ty))),
        }
    }
    fn registers(&mut self, ty: TyId) -> Result<Value> {
        match self.m.get(ty) {
            IrTy::CooperativeMatrix(cm) => {
                let t = Tile::new(*cm)?;
                Ok((0..t.count()).map(|_| self.reg(t.class)).collect())
            }
            IrTy::Void => Ok(vec![]),
            IrTy::Array(elem, n) => {
                let mut v = Vec::new();
                for _ in 0..*n {
                    v.extend(self.registers(*elem)?);
                }
                Ok(v)
            }
            IrTy::Struct(s) => {
                let mut v = Vec::new();
                for f in &self.m.structs[*s as usize].fields {
                    v.extend(self.registers(f.ty)?);
                }
                Ok(v)
            }
            _ => {
                let c = class(self.scalar(ty)?);
                Ok((0..self.m.lanes(ty).max(1)).map(|_| self.reg(c)).collect())
            }
        }
    }

    fn prologue(&mut self) -> Result<()> {
        let mut shared_end = 0;
        for (i, g) in self.m.globals.iter().enumerate() {
            let p = match g.kind {
                IrGlobalKind::Io(IrIo::Storage(_) | IrIo::Uniform) => {
                    let slot = self
                        .layout
                        .slots
                        .iter()
                        .find(|s| s.global as usize == i)
                        .ok_or("missing PTX parameter slot")?;
                    if matches!(slot.kind, ComputeSlotKind::Buffer { .. }) {
                        let addr = self.op(
                            Class::Wide,
                            "ld.param.u64",
                            format_args!("[_mp_params+{}]", slot.offset),
                        );
                        Place::Mem("global", addr, 0, g.ty)
                    } else {
                        let regs = self.registers(g.ty)?;
                        let s = self.scalar(g.ty)?;
                        for (k, r) in regs.iter().enumerate() {
                            let off = slot.offset + k as u32 * s.width();
                            self.inst(
                                &format!("ld.param.{}", r.0.name().1),
                                format_args!("{r}, [_mp_params+{off}]"),
                            );
                        }
                        Place::Regs(regs)
                    }
                }
                IrGlobalKind::Io(IrIo::Workgroup) => {
                    let (size, align) = ir_layout(self.m, g.ty);
                    let align = align.max(16);
                    let (addr, disp) = if self.layout.dynamic_shared_bytes == 0 {
                        writeln!(self.declarations, "    .shared .align {align} .b8 _smem_{i}[{size}];")
                            .unwrap();
                        (self.op(Class::Bits, "mov.u32", format_args!("_smem_{i}")), 0)
                    } else {
                        let offset = round_up(shared_end, align);
                        shared_end = offset + size;
                        let base = self.op(Class::Bits, "mov.u32", "_mp_dyn_smem");
                        self.advance_mem(base, 0, u64::from(offset))
                    };
                    Place::Mem("shared", addr, disp, g.ty)
                }
                IrGlobalKind::IterCounter => Place::Regs(vec![self.op(Class::Bits, "mov.u32", 0)]),
                IrGlobalKind::Io(IrIo::Varying) if g.ty == TY_U32 => Place::Regs(vec![self.op(Class::Bits, "mov.u32", 0)]),
                _ => return Err(format!("unsupported PTX resource {:?}", g.kind)),
            };
            self.globals.push(p);
        }
        let mut dynamic = vec![false; self.f.locals.len()];
        for e in &self.f.exprs {
            if let ExprKind::Index(base, idx) = e.kind {
                if literal_index(self.f, idx).is_none() {
                    let mut root = base;
                    while let ExprKind::Index(parent, _) | ExprKind::Field(parent, _) =
                        self.f.exprs[root as usize].kind
                    {
                        root = parent;
                    }
                    if let ExprKind::Local(l) = self.f.exprs[root as usize].kind {
                        dynamic[l as usize] = true;
                    }
                }
            }
        }
        for (i, l) in self.f.locals.iter().enumerate() {
            let p = if dynamic[i] && matches!(self.m.get(l.ty), IrTy::Array(..) | IrTy::Struct(_)) {
                let (size, align) = ir_layout(self.m, l.ty);
                writeln!(self.declarations, "    .local .align {align} .b8 _loc_{i}[{size}];").unwrap();
                Place::Mem("local", self.op(Class::Wide, "mov.u64", format_args!("_loc_{i}")), 0, l.ty)
            } else {
                Place::Regs(self.registers(l.ty)?)
            };
            self.locals.push(p);
        }
        Ok(())
    }

    fn add_bytes(&mut self, base: Reg, off: u32) -> Reg {
        if off == 0 {
            base
        } else if base.0 == Class::Bits {
            self.word_op("add.u32", base, off)
        } else {
            self.op(Class::Wide, "add.u64", format_args!("{base}, {off}"))
        }
    }

    fn advance_mem(&mut self, base: Reg, disp: u32, delta: u64) -> (Reg, u32) {
        if let Some(sum) = u64::from(disp).checked_add(delta).filter(|&n| n <= i32::MAX as u64) {
            return (base, sum as u32);
        }
        let base = self.add_bytes(base, disp);
        let base = if base.0 == Class::Bits {
            self.word_op("add.u32", base, delta as u32)
        } else {
            self.op(Class::Wide, "add.u64", format_args!("{base}, {delta}"))
        };
        (base, 0)
    }

    fn materialize_mem(&mut self, base: Reg, disp: u32) -> Reg {
        self.add_bytes(base, disp)
    }

    fn split_const_add(&self, id: ExprId, expected: IrScalar) -> Option<(ExprId, u64)> {
        let ExprKind::Binary(BinOp::Add, a, b) = self.f.exprs[id as usize].kind else { return None };
        if [id, a, b].iter().any(|&e| self.f.ty_of(e) != expected.ty_id()) { return None }
        const_uint_scalar(self.m, self.f, b).map(|k| (a, k))
            .or_else(|| const_uint_scalar(self.m, self.f, a).map(|k| (b, k)))
    }

    fn scale_shared(&mut self, index: Reg, stride: u32) -> Reg {
        if stride == 1 { index }
        else if stride.is_power_of_two() { self.word_op("shl.b32", index, stride.trailing_zeros()) }
        else { self.word_op("mul.lo.u32", index, stride) }
    }

    fn scaled_index(&mut self, id: ExprId, stride: u32, shared: bool) -> Result<Reg> {
        let index = self.value(id)?[0];
        let s = self.scalar(self.f.ty_of(id))?;
        if shared {
            let index = self.convert(index, s, U32);
            return Ok(self.scale_shared(index, stride));
        }
        if s.width() == 8 {
            return Ok(if stride == 1 { index }
                else if stride.is_power_of_two() {
                    self.op(Class::Wide, "shl.b64", format_args!("{index}, {}", stride.trailing_zeros()))
                } else {
                    self.op(Class::Wide, &format!("mul.lo.{}", suffix(s)), format_args!("{index}, {stride}"))
                });
        }
        let word = if s.is_signed() { I32 } else { U32 };
        let index = self.convert(index, s, word);
        Ok(if stride == 1 { self.convert(index, word, if s.is_signed() { I64 } else { U64 }) }
            else { self.op(Class::Wide, &format!("mul.wide.{}", suffix(word)), format_args!("{index}, {stride}")) })
    }
    fn flat_len(&self, ty: TyId) -> usize {
        match self.m.get(ty) {
            IrTy::Array(elem, n) => *n as usize * self.flat_len(*elem),
            IrTy::Struct(s) => self.m.structs[*s as usize].fields.iter().map(|f| self.flat_len(f.ty)).sum(),
            _ => self.m.lanes(ty).max(1) as usize,
        }
    }
    fn component(&mut self, p: Place, idx: usize, ty: TyId, stride: u32) -> Result<Place> {
        Ok(match p {
            Place::Regs(regs) => {
                let n = self.flat_len(ty);
                let at = idx.checked_mul(n).ok_or("PTX register index overflow")?;
                Place::Regs(
                    regs.get(at..at.checked_add(n).ok_or("PTX register range overflow")?)
                        .ok_or("PTX register index out of bounds")?
                        .to_vec(),
                )
            }
            Place::Mem(space, base, disp, _) => {
                let delta = u64::try_from(idx).ok().and_then(|i| i.checked_mul(u64::from(stride)))
                    .ok_or("PTX byte offset overflow")?;
                let (base, disp) = self.advance_mem(base, disp, delta);
                Place::Mem(space, base, disp, ty)
            }
            Place::Parts(v) => v.get(idx).ok_or("invalid PTX component")?.clone(),
            Place::Indexed(..) => return Err("cannot select a component of a scalar".into()),
        })
    }

    fn place(&mut self, id: ExprId) -> Result<Place> {
        let ex = &self.f.exprs[id as usize];
        match &ex.kind {
            ExprKind::Global(g) => Ok(self.globals[*g as usize].clone()),
            ExprKind::Local(l) => Ok(self.locals[*l as usize].clone()),
            ExprKind::Index(a, b) => {
                let p = self.place(*a)?;
                let ty = ex.ty;
                let stride = ir_array_stride(self.m, ty);
                if let Some(i) = literal_index(self.f, *b) {
                    return self.component(p, i, ty, stride);
                }
                if let Place::Mem(space, mut base, mut disp, _) = p {
                    let shared = space == "shared";
                    // A u32 sum can wrap before it is widened to a global address.
                    let expected = if shared { U32 } else { U64 };
                    let mut idx_expr = *b;
                    while let Some((next, k)) = self.split_const_add(idx_expr, expected) {
                        let Some(delta) = k.checked_mul(u64::from(stride)).filter(|&n| n <= i32::MAX as u64) else { break };
                        (base, disp) = self.advance_mem(base, disp, delta);
                        idx_expr = next;
                    }
                    let off = self.scaled_index(idx_expr, stride, shared)?;
                    let addr = self.op(base.0, if shared { "add.u32" } else { "add.u64" }, format_args!("{base}, {off}"));
                    Ok(Place::Mem(space, addr, disp, ty))
                } else {
                    let index = self.value(*b)?[0];
                    let s = self.scalar(self.f.ty_of(*b))?;
                    let index = self.convert(index, s, U32);
                    Ok(Place::Indexed(self.load(&p)?, index))
                }
            }
            ExprKind::Swizzle(a, lanes, n) => {
                let p = self.place(*a)?;
                let s = self.scalar(self.f.ty_of(*a))?;
                let ty = s.ty_id();
                let mut parts = Vec::new();
                for &i in &lanes[..*n as usize] {
                    parts.push(self.component(p.clone(), i as usize, ty, s.width())?);
                }
                Ok(Place::Parts(parts))
            }
            ExprKind::Field(a, idx) => {
                let p = self.place(*a)?;
                let IrTy::Struct(s) = self.m.get(self.f.ty_of(*a)) else {
                    return Err("field of non-struct in PTX".into());
                };
                let fields = &self.m.structs[*s as usize].fields;
                match p {
                    Place::Regs(v) => {
                        let at: usize = fields[..*idx as usize].iter().map(|f| self.flat_len(f.ty)).sum();
                        Ok(Place::Regs(v[at..at + self.flat_len(ex.ty)].to_vec()))
                    }
                    Place::Mem(space, base, disp, _) => {
                        let offset = ir_struct_offsets(self.m, *s)[*idx as usize];
                        let (base, disp) = self.advance_mem(base, disp, u64::from(offset));
                        Ok(Place::Mem(space, base, disp, ex.ty))
                    }
                    _ => Err("invalid PTX struct place".into()),
                }
            }
            _ => Ok(Place::Regs(self.value(id)?)),
        }
    }

    fn transfer(&mut self, space: &str, addr: Reg, disp: u32, ty: TyId, regs: &[Reg], store: bool) -> Result<()> {
        if let IrTy::Array(elem, n) = self.m.get(ty) {
            let width = self.flat_len(*elem);
            for i in 0..*n {
                let (base, off) = self.advance_mem(addr, disp, u64::from(i) * u64::from(ir_array_stride(self.m, *elem)));
                self.transfer(
                    space,
                    base,
                    off,
                    *elem,
                    &regs[i as usize * width..(i as usize + 1) * width],
                    store,
                )?;
            }
            return Ok(());
        }
        if let IrTy::Struct(s) = self.m.get(ty) {
            let fields = &self.m.structs[*s as usize].fields;
            let mut first = 0;
            for (field, offset) in fields.iter().zip(ir_struct_offsets(self.m, *s)) {
                let end = first + self.flat_len(field.ty);
                let (base, off) = self.advance_mem(addr, disp, u64::from(offset));
                self.transfer(space, base, off, field.ty, &regs[first..end], store)?;
                first = end;
            }
            return Ok(());
        }
        let s = self.scalar(ty)?;
        if s == Bool {
            return Err("PTX predicate memory is unsupported".into());
        }
        let ty = match s {
            I8 => "s8",
            U8 => "u8",
            _ => class(s).name().1,
        };
        let max_lanes = (16 / s.width()).min(4) as usize;
        let mut i = 0;
        while i < regs.len() {
            let n = match (regs.len() - i).min(max_lanes) {
                4 => 4,
                2 | 3 => 2,
                _ => 1,
            };
            let tuple = if n == 1 {
                regs[i].to_string()
            } else {
                format!(
                    "{{{}}}",
                    regs[i..i + n].iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
                )
            };
            let vector = if n == 1 { String::new() } else { format!(".v{n}") };
            let opcode = format!("{}.{space}{vector}.{ty}", if store { "st" } else { "ld" });
            let (addr, offset) = self.advance_mem(addr, disp, i as u64 * u64::from(s.width()));
            if store {
                self.inst(&opcode, format_args!("[{addr}+{offset}], {tuple}"));
            } else {
                self.inst(&opcode, format_args!("{tuple}, [{addr}+{offset}]"));
            }
            i += n;
        }
        Ok(())
    }

    fn load(&mut self, p: &Place) -> Result<Value> {
        match p {
            Place::Regs(v) => Ok(v.clone()),
            Place::Mem(space, addr, disp, ty) => {
                let regs = self.registers(*ty)?;
                self.transfer(space, *addr, *disp, *ty, &regs, false)?;
                Ok(regs)
            }
            Place::Parts(parts) => {
                let mut regs = Vec::new();
                for p in parts {
                    regs.extend(self.load(p)?);
                }
                Ok(regs)
            }
            Place::Indexed(regs, idx) => {
                let mut val = *regs.first().ok_or("empty PTX vector")?;
                for (i, &r) in regs.iter().enumerate().skip(1) {
                    let p = self.op(Class::Pred, "setp.eq.u32", format_args!("{idx}, {i}"));
                    val = self.select(p, r, val);
                }
                Ok(vec![val])
            }
        }
    }
    fn store(&mut self, p: &Place, value: &[Reg]) -> Result<()> {
        match p {
            Place::Regs(dst) => {
                if dst.len() != value.len() {
                    return Err(format!(
                        "PTX assignment has {} components for {} destinations",
                        value.len(),
                        dst.len()
                    ));
                }
                // A swizzle assignment can overlap its source.
                let src: Vec<_> = value
                    .iter()
                    .map(|&r| {
                        if dst.contains(&r) && dst.len() > 1 {
                            self.op(r.0, &format!("mov.{}", r.0.name().1), r)
                        } else {
                            r
                        }
                    })
                    .collect();
                for (&d, r) in dst.iter().zip(src) {
                    self.copy(d, r);
                }
            }
            Place::Mem(space, addr, disp, ty) => self.transfer(space, *addr, *disp, *ty, value, true)?,
            Place::Parts(parts) => {
                let saved: Vec<_> =
                    value.iter().map(|r| self.op(r.0, &format!("mov.{}", r.0.name().1), r)).collect();
                for (i, p) in parts.iter().enumerate() {
                    self.store(p, &saved[i..i + 1])?;
                }
            }
            Place::Indexed(regs, idx) => {
                for (i, &r) in regs.iter().enumerate() {
                    let p = self.op(Class::Pred, "setp.eq.u32", format_args!("{idx}, {i}"));
                    self.inst(&format!("@{p} mov.{}", r.0.name().1), format_args!("{r}, {}", value[0]));
                }
            }
        }
        Ok(())
    }
    fn select(&mut self, p: Reg, t: Reg, f: Reg) -> Reg {
        if t.0 == Class::Pred {
            let yes = self.op(Class::Pred, "and.pred", format_args!("{p}, {t}"));
            let no = self.op(Class::Pred, "not.pred", p);
            let no = self.op(Class::Pred, "and.pred", format_args!("{no}, {f}"));
            self.op(Class::Pred, "or.pred", format_args!("{yes}, {no}"))
        } else {
            self.op(t.0, &format!("selp.{}", t.0.name().1), format_args!("{t}, {f}, {p}"))
        }
    }

    fn lit(&mut self, l: IrLit) -> Reg {
        match l {
            IrLit::F32(v) => self.op(Class::Float, "mov.f32", format_args!("0f{:08X}", v.to_bits())),
            IrLit::F16(v) => self.op(Class::Half, "mov.b16", format_args!("0x{:04X}", half_bits(v))),
            IrLit::U32(v) => self.op(Class::Bits, "mov.u32", v),
            IrLit::I32(v) => self.op(Class::Bits, "mov.s32", v),
            IrLit::BF16(v) => self.op(Class::Half, "mov.b16", bf16_bits(v)),
            IrLit::I8(v) => self.lit(IrLit::I32(v.into())),
            IrLit::U8(v) => self.lit(IrLit::U32(v.into())),
            IrLit::I16(v) => self.op(Class::Half, "mov.s16", v),
            IrLit::U16(v) => self.op(Class::Half, "mov.u16", v),
            IrLit::I64(i64::MIN) => self.op(Class::Wide, "mov.b64", "0x8000000000000000"),
            IrLit::I64(v) => self.op(Class::Wide, "mov.s64", v),
            IrLit::U64(v) => self.op(Class::Wide, "mov.u64", v),
            IrLit::Bool(v) => {
                let zero = self.op(Class::Bits, "mov.u32", 0);
                self.op(Class::Pred, if v { "setp.eq.u32" } else { "setp.ne.u32" }, format_args!("{zero}, 0"))
            }
            IrLit::AbstractInt(v) => self.lit(IrLit::I32(v as i32)),
            IrLit::AbstractFloat(v) => self.lit(IrLit::F32(v as f32)),
        }
    }
    fn number(&mut self, s: IrScalar, n: f32) -> Reg {
        self.lit(match s {
            Bool => IrLit::Bool(n != 0.0),
            F16 => IrLit::F16(n),
            BF16 => IrLit::BF16(n),
            I8 => IrLit::I8(n as i8),
            U8 => IrLit::U8(n as u8),
            I16 => IrLit::I16(n as i16),
            U16 => IrLit::U16(n as u16),
            I64 => IrLit::I64(n as i64),
            U64 => IrLit::U64(n as u64),
            F32 => IrLit::F32(n),
            I32 => IrLit::I32(n as i32),
            U32 => IrLit::U32(n as u32),
        })
    }
    fn zero(&mut self, ty: TyId) -> Result<Value> {
        match self.m.get(ty) {
            IrTy::CooperativeMatrix(cm) => {
                let t = Tile::new(*cm)?;
                Ok(vec![self.op(t.class, "mov.b32", 0); t.count()])
            }
            IrTy::Void => Ok(vec![]),
            IrTy::Array(elem, n) => {
                if *n == 0 {
                    return Ok(vec![]);
                }
                let one = self.zero(*elem)?;
                let mut v = Vec::with_capacity(one.len() * *n as usize);
                for _ in 0..*n {
                    v.extend_from_slice(&one);
                }
                Ok(v)
            }
            IrTy::Struct(s) => {
                let mut v = Vec::new();
                for f in &self.m.structs[*s as usize].fields {
                    v.extend(self.zero(f.ty)?);
                }
                Ok(v)
            }
            _ => {
                let z = self.number(self.scalar(ty)?, 0.0);
                Ok(vec![z; self.m.lanes(ty).max(1) as usize])
            }
        }
    }
    fn convert(&mut self, r: Reg, from: IrScalar, to: IrScalar) -> Reg {
        if from == to || (from.is_int() && to.is_int() && from.width() == to.width() && from.width() != 1) {
            return r;
        }
        if from == BF16 {
            let bits = self.op(Class::Bits, "cvt.u32.u16", r);
            let bits = self.op(Class::Bits, "shl.b32", format_args!("{bits}, 16"));
            let f = self.op(Class::Float, "mov.b32", bits);
            return self.convert(f, F32, to);
        }
        if to == BF16 {
            let f = self.convert(r, from, F32);
            let rounded = self.op(Class::Half, "cvt.rn.bf16.f32", f);
            return self.bf16_nan_payload(f, rounded);
        }
        if from == F16 && to == Bool {
            let f = self.convert(r, F16, F32);
            return self.convert(f, F32, Bool);
        }
        if from == Bool {
            let a = self.number(to, 1.0);
            let b = self.number(to, 0.0);
            return self.select(r, a, b);
        }
        if to == Bool {
            let zero = self.number(from, 0.0);
            let cmp = if from.is_float() { "neu" } else { "ne" };
            return self.op(Class::Pred, &format!("setp.{cmp}.{}", suffix(from)), format_args!("{r}, {zero}"));
        }
        let rounding = if from.is_float() && to.is_int() {
            ".rzi"
        } else if (from == F16 && to == F32) || (from.is_int() && to.is_int()) {
            ""
        } else {
            ".rn"
        };
        let dest = match to { I8 => "s8", U8 => "u8", _ => suffix(to) };
        self.op(class(to), &format!("cvt{rounding}.{dest}.{}", suffix(from)), r)
    }
    fn fp(&self, op: &str, s: IrScalar) -> String {
        let rn = if self.m.precise { ".rn" } else { "" };
        format!("{op}{rn}.{}", suffix(s))
    }
    fn arith(&mut self, op: BinOp, s: IrScalar, a: Reg, b: Reg) -> Result<Reg> {
        use BinOp::*;
        let b = if matches!(op, Shl | Shr) && b.0 != Class::Bits {
            let from = if b.0 == Class::Wide { U64 } else { U16 };
            self.convert(b, from, U32)
        } else { b };
        if s == BF16 || (s == F16 && op.is_compare()) || (s.is_int() && s.width() < 4) {
            let wide = if s.is_float() { F32 } else if s.is_signed() { I32 } else { U32 };
            let x = self.convert(a, s, wide);
            let y = if matches!(op, Shl | Shr) { b } else { self.convert(b, s, wide) };
            let r = self.arith(op, wide, x, y)?;
            return Ok(if op.is_compare() { r } else { self.convert(r, wide, s) });
        }
        let ab = format!("{a}, {b}");
        if op.is_compare() {
            if s == Bool {
                let xor = self.op(Class::Pred, "xor.pred", ab);
                return Ok(if op == Eq { self.op(Class::Pred, "not.pred", xor) } else { xor });
            }
            let cmp = match op {
                Eq => "eq",
                Ne if s.is_float() => "neu",
                Ne => "ne",
                Lt => "lt",
                Le => "le",
                Gt => "gt",
                Ge => "ge",
                _ => unreachable!(),
            };
            return Ok(self.op(Class::Pred, &format!("setp.{cmp}.{}", suffix(s)), ab));
        }
        if s.is_int() && matches!(op, Div | Rem) {
            let suffix = suffix(s);
            let zero = self.op(Class::Pred, &format!("setp.eq.{suffix}"), format_args!("{b}, 0"));
            let bad = if s.is_signed() {
                let limit = if s == I32 { i32::MIN as i64 } else { i64::MIN };
                let min = self.op(Class::Pred, &format!("setp.eq.{suffix}"), format_args!("{a}, {limit}"));
                let ov = self.op(Class::Pred, &format!("setp.eq.and.{suffix}"), format_args!("{b}, -1, {min}"));
                self.op(Class::Pred, "or.pred", format_args!("{zero}, {ov}"))
            } else {
                zero
            };
            let safe = self.op(class(s), &format!("selp.{}", class(s).name().1), format_args!("1, {b}, {bad}"));
            return Ok(self.op(
                class(s),
                &format!("{}.{suffix}", if op == Div { "div" } else { "rem" }),
                format_args!("{a}, {safe}"),
            ));
        }
        if s.is_float() && matches!(op, Div | Rem) {
            let (x, y) = (self.convert(a, s, F32), self.convert(b, s, F32));
            let q = self.op(Class::Float, "div.rn.f32", format_args!("{x}, {y}"));
            let v = if op == Div {
                q
            } else {
                let q = self.op(Class::Float, "cvt.rzi.f32.f32", q);
                let product = self.op(Class::Float, "mul.rn.f32", format_args!("{y}, {q}"));
                self.op(Class::Float, "sub.rn.f32", format_args!("{x}, {product}"))
            };
            return Ok(self.convert(v, F32, s));
        }
        let op = match op {
            Add | Sub | Mul if s.is_float() => self.fp(
                match op {
                    Add => "add",
                    Sub => "sub",
                    _ => "mul",
                },
                s,
            ),
            Add | Sub | Mul => format!(
                "{}.{}",
                match op {
                    Add => "add",
                    Sub => "sub",
                    _ => "mul.lo",
                },
                suffix(s)
            ),
            BitAnd | LogicAnd => format!("and.{}", class(s).name().1),
            BitOr | LogicOr => format!("or.{}", class(s).name().1),
            BitXor => format!("xor.{}", class(s).name().1),
            Shl => format!("shl.{}", class(s).name().1),
            Shr => format!("shr.{}", suffix(s)),
            _ => return Err(format!("unsupported PTX operator {op:?}")),
        };
        Ok(self.op(class(s), &op, ab))
    }

    fn dot_args(&self, id: ExprId) -> Option<(Builtin, [ExprId; 2])> {
        let id = match self.f.exprs[id as usize].kind {
            ExprKind::Convert(e) if matches!(self.f.ty_of(id), TY_I32 | TY_U32)
                && matches!(self.f.ty_of(e), TY_I32 | TY_U32) => e,
            _ => id,
        };
        let ExprKind::Builtin(op @ (Builtin::Dot4U8 | Builtin::Dot4I8 | Builtin::Dot4U8I8), args) =
            &self.f.exprs[id as usize].kind else { return None };
        Some((*op, args.as_slice().try_into().ok()?))
    }

    fn dp4a(&mut self, op: Builtin, a: Reg, b: Reg, acc: impl Display) -> Reg {
        let op = match op {
            Builtin::Dot4I8 => "dp4a.s32.s32",
            Builtin::Dot4U8I8 => "dp4a.u32.s32",
            _ => "dp4a.u32.u32",
        };
        self.op(Class::Bits, op, format_args!("{a}, {b}, {acc}"))
    }

    fn value(&mut self, id: ExprId) -> Result<Value> {
        let ex = &self.f.exprs[id as usize];
        let ty = ex.ty;
        use ExprKind::*;
        Ok(match &ex.kind {
            Lit(l) => vec![self.lit(*l)],
            Local(_) | Global(_) | Field(..) | Index(..) | Swizzle(..) => {
                let p = self.place(id)?;
                self.load(&p)?
            }
            Unary(op, a) => {
                let s = self.scalar(ty)?;
                let a = self.value(*a)?;
                let promoted = match s {
                    BF16 => F32,
                    I8 | I16 => I32,
                    U8 | U16 => U32,
                    _ => s,
                };
                let name = match op {
                    UnOp::Neg => format!("neg.{}", suffix(promoted)),
                    UnOp::Not => "not.pred".into(),
                    UnOp::BitNot => format!("not.{}", class(promoted).name().1),
                };
                a.into_iter().map(|r| {
                    let r = self.convert(r, s, promoted);
                    let r = self.op(class(promoted), &name, r);
                    self.convert(r, promoted, s)
                }).collect()
            }
            Binary(op, a, b) => {
                let s = self.scalar(self.f.ty_of(*a))?;
                if *op == BinOp::Add && self.m.lanes(self.f.ty_of(*b)) == 1 {
                    if let Some((dot, [x, y])) = self.dot_args(*a) {
                        let x = self.value(x)?[0];
                        let y = self.value(y)?[0];
                        let acc = self.value(*b)?[0];
                        return Ok(vec![self.dp4a(dot, x, y, acc)]);
                    }
                }
                let x = self.value(*a)?;
                // Unsigned division by a power of two is a shift and its
                // remainder a mask: no divide, no zero guard.
                if matches!(op, BinOp::Div | BinOp::Rem)
                    && s.is_int()
                    && !s.is_signed()
                    && matches!(self.m.get(self.f.ty_of(*b)), IrTy::Scalar(_) | IrTy::AbstractInt)
                {
                    let s_mask = if s.width() >= 8 { u64::MAX } else { (1u64 << (s.width() * 8)) - 1 };
                    if let Some(d) = const_uint_scalar(self.m, self.f, *b).map(|d| d & s_mask) {
                        if d.is_power_of_two() {
                            let wide = if s.width() < 4 { U32 } else { s };
                            let c = class(wide);
                            let u = suffix(wide);
                            let bits = c.name().1;
                            return Ok(x.into_iter().map(|r| {
                                let r = self.convert(r, s, wide);
                                let res = match (*op, d) {
                                    (BinOp::Div, 1) => r,
                                    (BinOp::Rem, 1) => self.op(c, &format!("mov.{bits}"), 0),
                                    (BinOp::Div, _) => self.op(c, &format!("shr.{u}"), format_args!("{r}, {}", d.trailing_zeros())),
                                    _ => self.op(c, &format!("and.{bits}"), format_args!("{r}, {}", d - 1)),
                                };
                                self.convert(res, wide, s)
                            }).collect());
                        }
                    }
                }
                if self.f.needs_short_circuit(id) {
                    let end = self.label();
                    let dst = self.op(Class::Pred, "mov.pred", x[0]);
                    self.branch(dst, *op == BinOp::LogicOr, end);
                    let prior = self.full_warp;
                    self.full_warp = prior && self.uniform(*a);
                    let rhs = self.value(*b)?;
                    self.full_warp = prior;
                    self.copy(dst, rhs[0]);
                    self.mark(end);
                    vec![dst]
                } else if let (BinOp::Add, 1, Some((dot, [a, b]))) = (op, x.len(), self.dot_args(*b)) {
                    let a = self.value(a)?[0];
                    let b = self.value(b)?[0];
                    vec![self.dp4a(dot, a, b, x[0])]
                } else {
                    let y = self.value(*b)?;
                    (0..x.len().max(y.len()))
                        .map(|i| self.arith(*op, s, lane(&x, i), lane(&y, i)))
                        .collect::<Result<_>>()?
                }
            }
            Convert(a) if matches!(self.m.get(ty), IrTy::CooperativeMatrix(_)) => {
                let cm = self.matrix(ty)?;
                let src = self.matrix(self.f.ty_of(*a))?;
                let v = self.value(*a)?;
                self.convert_tile(src, cm, v)?
            }
            Convert(a) => {
                let from = self.scalar(self.f.ty_of(*a))?;
                let to = self.scalar(ty)?;
                let x = self.value(*a)?;
                (0..self.m.lanes(ty).max(1) as usize).map(|i| self.convert(lane(&x, i), from, to)).collect()
            }
            Bitcast(a) => {
                let from = self.scalar(self.f.ty_of(*a))?;
                let to = self.scalar(ty)?;
                let c = class(to);
                self.value(*a)?.into_iter().map(|r| match (from.width(), to.width()) {
                    (2, 4) => Ok(self.op(c, "cvt.u32.u16", r)),
                    (a, b) if a == b && r.0 == c => Ok(r),
                    (n, m) if n == m => Ok(self.op(c, &format!("mov.b{}", 8 * n.max(2)), r)),
                    _ => Err(format!("unsupported PTX bitcast {from:?} to {to:?}")),
                }).collect::<Result<_>>()?
            }
            Construct(args) if args.is_empty() => self.zero(ty)?,
            Construct(args) if matches!(self.m.get(ty), IrTy::CooperativeMatrix(_)) => {
                let cm = self.matrix(ty)?;
                let t = Tile::new(cm)?;
                let arg = self.value(args[0])?[0];
                let s = cm.scalar.ir_scalar().ok_or("fill of packed low-precision matrix needs an explicit representation")?;
                let arg = self.convert(arg, self.scalar(self.f.ty_of(args[0]))?, s);
                let packed = match cm.scalar.bits() {
                    16 => self.op(Class::Bits, "mov.b32", format_args!("{{{arg}, {arg}}}")),
                    8 => self.op(Class::Bits, "prmt.b32", format_args!("{arg}, 0, 0x0000")),
                    _ => arg,
                };
                vec![packed; t.count()]
            }
            Construct(args) => {
                let mut vals = vec![];
                let numeric = self.m.scalar_of(ty);
                for a in args {
                    let v = self.value(*a)?;
                    if let Some(to) = numeric {
                        let from = self.scalar(self.f.ty_of(*a))?;
                        vals.extend(v.into_iter().map(|r| self.convert(r, from, to)));
                    } else {
                        vals.extend(v);
                    }
                }
                let n = self.flat_len(ty);
                if vals.len() == 1 && n > 1 {
                    vals.resize(n, vals[0]);
                }
                if vals.len() != n {
                    return Err(format!(
                        "invalid PTX constructor for {:?}: {} values",
                        self.m.get(ty),
                        vals.len()
                    ));
                }
                vals
            }
            Select(c, a, b) => {
                let c = self.value(*c)?;
                let a = self.value(*a)?;
                let b = self.value(*b)?;
                (0..a.len()).map(|i| self.select(lane(&c, i), a[i], b[i])).collect()
            }
            Builtin(op, args) => self.builtin(*op, ty, args)?,
            Nop => vec![],
            kind => return Err(format!("unsupported PTX expression {kind:?}")),
        })
    }

    fn matrix(&self, ty: TyId) -> Result<CooperativeMatrix> {
        match self.m.get(ty) { IrTy::CooperativeMatrix(cm) => Ok(*cm), _ => Err("expected cooperative matrix".into()) }
    }

    fn split_halfwords(&mut self, r: Reg) -> [Reg; 2] {
        let pair = [self.reg(Class::Half), self.reg(Class::Half)];
        self.inst("mov.b32", format_args!("{}, {r}", tuple(&pair)));
        pair
    }

    fn convert_tile(&mut self, src: CooperativeMatrix, dst: CooperativeMatrix, v: Value) -> Result<Value> {
        let from = src.scalar.ir_scalar().ok_or("unsupported matrix conversion")?;
        let to = dst.scalar.ir_scalar().ok_or("unsupported matrix conversion")?;
        if (from.width() == 1 || to.width() == 1) && from.width() != to.width() {
            return Err("PTX coopmat_convert between 8-bit and 16/32-bit tiles is not yet supported".into());
        }
        if from == to || from.is_int() && to.is_int() && from.width() == to.width() { return Ok(v) }
        let vals = if from.width() == 2 { v.into_iter().flat_map(|r| self.split_halfwords(r)).collect() } else { v };
        if to.width() == 2 {
            let code = if to == BF16 { "cvt.rn.bf16x2.f32" } else { "cvt.rn.f16x2.f32" };
            Ok(vals.chunks_exact(2).map(|p| {
                let lo = self.convert(p[0], from, F32);
                let hi = self.convert(p[1], from, F32);
                self.op(Class::Bits, code, format_args!("{hi}, {lo}"))
            }).collect())
        } else {
            Ok(vals.into_iter().map(|r| self.convert(r, from, to)).collect())
        }
    }

    fn word_op(&mut self, op: &str, a: Reg, b: impl Display) -> Reg {
        self.op(Class::Bits, op, format_args!("{a}, {b}"))
    }

    fn matrix_coord(&mut self, cm: CooperativeMatrix, idx: ExprId, row: bool) -> Result<Reg> {
        let lane = self.op(Class::Bits, "mov.u32", "%laneid");
        let base = if row { self.word_op("shr.u32", lane, 2) } else {
            let q = self.word_op("and.b32", lane, 3);
            self.word_op("shl.b32", q, 1)
        };
        let cb = cm.cols / 8;
        if let Some(i) = literal_index(self.f, idx) {
            let i = i as u32;
            let off = match (cm.rows == 8, row) {
                (true, true) => 0, (true, false) => (i / 2) * 8 + (i & 1),
                (false, true) => (i / 4 / cb) * 16 + (i & 2) * 4,
                (false, false) => (i / 4 % cb) * 8 + (i & 1),
            };
            return Ok(if off == 0 { base } else { self.word_op("add.u32", base, off) });
        }
        let i = self.value(idx)?[0];
        if cm.rows == 8 && row { return Ok(base) }
        let tile = self.word_op("shr.u32", i, if cm.rows == 8 { 1 } else { 2 });
        let (block, sub) = if row {
            let rb = self.word_op("div.u32", tile, cb);
            let block = self.word_op("shl.b32", rb, 4);
            let half = self.word_op("and.b32", i, 2);
            (block, self.word_op("shl.b32", half, 2))
        } else {
            let col = self.word_op("rem.u32", tile, cb);
            (self.word_op("shl.b32", col, 3), self.word_op("and.b32", i, 1))
        };
        let off = self.word_op("add.u32", block, sub);
        Ok(self.word_op("add.u32", base, off))
    }

    fn cooperative(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> Result<Value> {
        use Builtin::*;
        if matches!(op, CooperativeLoad | CooperativeStore) { return self.matrix_memory(op, ty, args) }
        let first = self.matrix(self.f.ty_of(args[0]))?;
        let len = (first.rows * first.cols / 32) as usize;
        match op {
            CooperativeLen => return Ok(vec![self.op(Class::Bits, "mov.u32", len)]),
            CooperativeRowOf | CooperativeColOf =>
                return Ok(vec![self.matrix_coord(first, args[1], op == CooperativeRowOf)?]),
            _ => {}
        }
        let mut v = self.value(args[0])?;
        match op {
            CooperativeMulAdd | CooperativeMulAddScaled => self.matrix_mma(op, args, v),
            CooperativeRepackCToA => self.convert_tile(first, self.matrix(ty)?, v),
            CooperativeScale => {
                let s = first.scalar.ir_scalar().ok_or("unsupported matrix scale")?;
                let factor = self.value(args[1])?[0];
                let scaled = self.convert(factor, self.scalar(self.f.ty_of(args[1]))?, s);
                match s {
                    F16 => {
                        let packed = self.op(Class::Bits, "mov.b32", format_args!("{{{scaled}, {scaled}}}"));
                        Ok(v.into_iter().map(|r| self.word_op("mul.f16x2", r, packed)).collect())
                    }
                    BF16 => {
                        let f = self.convert(scaled, BF16, F32);
                        Ok(v.into_iter().map(|r| {
                            let [lo, hi] = self.split_halfwords(r).map(|h| self.convert(h, BF16, F32));
                            let prod = |this: &mut Self, h| this.op(Class::Float, "mul.f32", format_args!("{h}, {f}"));
                            let (lo, hi) = (prod(self, lo), prod(self, hi));
                            self.op(Class::Bits, "cvt.rn.bf16x2.f32", format_args!("{hi}, {lo}"))
                        }).collect())
                    }
                    I8 | U8 => Ok(v.into_iter().map(|r| {
                        let mut packed = self.op(Class::Bits, "mov.b32", 0);
                        for byte in 0..4 {
                            let x = self.op(Class::Bits, if s == I8 { "bfe.s32" } else { "bfe.u32" }, format_args!("{r}, {}, 8", byte*8));
                            let x = self.word_op("mul.lo.u32", x, scaled);
                            packed = self.op(Class::Bits, "bfi.b32", format_args!("{x}, {packed}, {}, 8", byte*8));
                        }
                        packed
                    }).collect()),
                    _ => v.into_iter().map(|r| self.arith(BinOp::Mul, s, r, scaled)).collect(),
                }
            }
            CooperativeGet | CooperativeSet => {
                let half = first.scalar.bits() == 16;
                let literal = literal_index(self.f, args[1]);
                if literal.is_some_and(|i| i >= len) { return Err("matrix element index out of bounds".into()); }
                let index = if literal.is_none() { Some(self.value(args[1])?[0]) } else { None };
                let replacement = if op == CooperativeSet { Some(self.value(args[2])?[0]) } else { None };
                let mut selected = None;
                for i in 0..len {
                    if literal.is_some_and(|k| k != i) { continue }
                    let word = if half { i/2 } else { i };
                    let pair = if half { Some(self.split_halfwords(v[word])) } else { None };
                    let old = pair.map_or(v[word], |p| p[i%2]);
                    let pred = index.map(|idx| self.op(Class::Pred, "setp.eq.u32", format_args!("{idx}, {i}")));
                    if let Some(new) = replacement {
                        let new = pred.map_or(new, |p| self.select(p, new, old));
                        v[word] = if let Some(mut halves) = pair {
                            halves[i%2] = new;
                            self.op(Class::Bits, "mov.b32", tuple(&halves))
                        } else { new };
                    } else {
                        selected = Some(match (pred, selected) { (Some(p), Some(prev)) => self.select(p, old, prev), _ => old });
                    }
                }
                Ok(if let Some(val) = selected { vec![val] } else { v })
            }
            CooperativeRowScale => {
                let scale = self.value(args[1])?;
                if first.scalar == CooperativeScalar::F16 {
                    let pair = [scale[0], scale[1]].map(|r| self.op(Class::Bits, "cvt.rn.f16x2.f32", format_args!("{r}, {r}")));
                    return Ok(v.into_iter().enumerate().map(|(i, r)| self.word_op("mul.f16x2", r, pair[i % 2])).collect());
                }
                Ok(v.into_iter().enumerate().map(|(i,r)| self.op(Class::Float, "mul.f32", format_args!("{r}, {}", scale[(i/2)%2]))).collect())
            }
            CooperativeRowMax | CooperativeRowSum => {
                let reduce = if op == CooperativeRowMax { "max.f32" } else { "add.f32" };
                let mut pair = if op == CooperativeRowMax { self.value(args[1])? } else { vec![self.number(F32, 0.0); 2] };
                for (i, r) in v.into_iter().enumerate() {
                    let row = &mut pair[i/2%2];
                    *row = self.op(Class::Float, reduce, format_args!("{row}, {r}"));
                }
                for d in [1, 2] {
                    for row in &mut pair {
                        let peer = self.op(Class::Float, "shfl.sync.bfly.b32", format_args!("{row}, {d}, 31, 0xffffffff"));
                        *row = self.op(Class::Float, reduce, format_args!("{row}, {peer}"));
                    }
                }
                Ok(pair)
            }
            _ => Err(format!("invalid PTX matrix builtin {op:?}")),
        }
    }

    fn matrix_mma(&mut self, op: Builtin, args: &[ExprId], av: Value) -> Result<Value> {
        use CooperativeScalar as S;
        let a = Tile::new(self.matrix(self.f.ty_of(args[0]))?)?;
        let b = Tile::new(self.matrix(self.f.ty_of(args[1]))?)?;
        let c = Tile::new(self.matrix(self.f.ty_of(args[2]))?)?;
        let bv = self.value(args[1])?;
        let mut result = self.value(args[2])?;
        let name = |s| match s {
            S::F16 => "f16", S::BF16 => "bf16", S::TF32 => "tf32", S::F32 => "f32",
            S::I8 => "s8", S::U8 => "u8", S::I32 | S::U32 => "s32",
            S::F8E4M3 => "e4m3", S::F8E5M2 => "e5m2", S::F4E2M1 => "e2m1",
        };
        let (sa,sb,sc) = (a.cm.scalar,b.cm.scalar,c.cm.scalar);
        let scale = if op == Builtin::CooperativeMulAddScaled {
            match literal_index(self.f, args[5]) {
                Some(0) => BlockScaleKind::Ue8m0,
                Some(1) => BlockScaleKind::Ue4m3,
                _ => return Err("unknown FP4 block scale format".into()),
            }
        } else { BlockScaleKind::Unscaled };
        if !self.arch.supports_mma(sa, sb, sc, scale) {
            let requirement = match sa {
                S::F8E4M3 | S::F8E5M2 => " (FP8 requires Sm89 or later and PTX 8.4+)",
                S::F4E2M1 => " (block scaling requires Sm120 and PTX 8.7)",
                _ => "",
            };
            return Err(format!("unsupported PTX cooperative MMA {sa:?} x {sb:?} -> {sc:?} {scale:?} on {:?}{requirement}", self.arch));
        }
        let (kind, suffix) = match scale {
            BlockScaleKind::Unscaled => ("", ""),
            BlockScaleKind::Ue8m0 => ("kind::mxf4.block_scale.scale_vec::2X.", ".ue8m0"),
            BlockScaleKind::Ue4m3 => ("kind::mxf4nvf4.block_scale.scale_vec::4X.", ".ue4m3"),
        };
        let scales = if op == Builtin::CooperativeMulAddScaled {
            Some((self.value(args[3])?[0], self.value(args[4])?[0]))
        } else { None };
        let code = format!("mma.sync.aligned.m16n8k{}.row.col.{kind}{}.{}.{}.{}{suffix}", a.atom_k, name(sc), name(sa), name(sb), name(sc));
        // Ada aligns C with the FP8 products at reduced precision. Accumulate
        // the K32 partials separately so a large C cannot erase small products.
        let fp8_zero = (self.arch == PtxArch::Sm89 && matches!(sa, S::F8E4M3 | S::F8E5M2))
            .then(|| [self.number(F32, 0.0); 4]);
        for rb in 0..a.cm.rows.div_ceil(16) {
            for cb in 0..b.cm.cols/8 {
                let ci = c.start(rb,cb);
                let extra = if let Some((x, y)) = scales {
                    // Selector zero reads A rows q and q+8 from lanes 4q and 4q+1.
                    // B reads lane 4q, so exchange adjacent lanes for columns 8..16.
                    let y = if cb == 1 { self.op(Class::Bits, "shfl.sync.bfly.b32", format_args!("{y}, 1, 31, 0xffffffff")) } else { y };
                    format!(", {x}, {{0, 0}}, {y}, {{0, 0}}")
                } else { String::new() };
                for kb in 0..a.cm.cols/a.atom_k {
                    let ai = a.start(rb,kb);
                    let bi = b.start(kb,cb);
                    let mut aa = av[ai..ai+a.words as usize].to_vec();
                    let bb = &bv[bi..bi+b.words as usize];
                    let mut cc = result[ci..ci+c.words as usize].to_vec();
                    if a.cm.rows == 8 {
                        let zero = self.op(Class::Bits, "mov.b32", 0);
                        aa = aa.into_iter().flat_map(|r| [r,zero]).collect();
                        cc.resize(2*cc.len(), self.op(c.class, "mov.b32", 0));
                    }
                    let mut dd: Value = (0..cc.len()).map(|_| self.reg(c.class)).collect();
                    let addend = fp8_zero.as_ref().map_or(cc.as_slice(), |z| z.as_slice());
                    self.inst(&code, format_args!("{}, {}, {}, {}{extra}", tuple(&dd), tuple(&aa), tuple(bb), tuple(addend)));
                    if fp8_zero.is_some() {
                        for (d, prev) in dd.iter_mut().zip(cc).take(c.words as usize) {
                            *d = self.op(Class::Float, "add.rn.f32", format_args!("{d}, {prev}"));
                        }
                    }
                    result[ci..ci+c.words as usize].copy_from_slice(&dd[..c.words as usize]);
                }
            }
        }
        Ok(result)
    }

    /// Address a tile coordinate in the base pointer's state-space width.
    fn matrix_address(&mut self, base: Reg, stride: Reg, outer: Reg, inner: Reg, bits: u32) -> Reg {
        if base.0 == Class::Bits {
            let row = self.op(Class::Bits, "mad.lo.u32", format_args!("{outer}, {stride}, {base}"));
            let off = if bits == 4 { self.word_op("shr.u32", inner, 1) }
                else { self.scale_shared(inner, bits / 8) };
            return self.word_op("add.u32", row, off);
        }
        let outer = self.convert(outer, U32, U64);
        let row = self.op(Class::Wide, "mad.lo.u64", format_args!("{outer}, {stride}, {base}"));
        let inner = self.convert(inner, U32, U64);
        let off = if bits == 4 { self.op(Class::Wide, "shr.u64", format_args!("{inner}, 1")) }
            else { self.op(Class::Wide, "mul.lo.u64", format_args!("{inner}, {}", bits/8)) };
        self.op(Class::Wide, "add.u64", format_args!("{row}, {off}"))
    }

    fn sum_shared_terms(&mut self, terms: &[(ExprId, u32)]) -> Result<Option<Reg>> {
        let mut sum = None;
        for &(id, scale) in terms {
            let term = self.scaled_index(id, scale, true)?;
            sum = Some(match sum {
                Some(prev) => self.word_op("add.u32", prev, term),
                None => term,
            });
        }
        Ok(sum)
    }

    fn matrix_memory(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> Result<Value> {
        let store = op == Builtin::CooperativeStore;
        let cm = self.matrix(if store { self.f.ty_of(args[1]) } else { ty })?;
        let tile = Tile::new(cm)?;
        let layout_code = literal_index(self.f, args[2 + usize::from(store)]).unwrap_or(0);
        let col_major = (layout_code & 1) == 1;
        let swizzle32 = (layout_code & 2) != 0;
        let elem_bytes = ir_array_stride(self.m, self.f.ty_of(args[0]));
        let (space, base, swizzle) = if swizzle32 {
            if store || cm.usage == CooperativeUse::Accumulator || cm.scalar.bits() != 16 {
                return Err("swizzle32 requires a 16-bit cooperative A or B load".into());
            }
            let ExprKind::Index(array, offset) = self.f.exprs[args[0] as usize].kind else {
                return Err("swizzle32 requires a workgroup array element".into());
            };
            let Place::Mem("shared", base, disp, _) = self.place(array)? else {
                return Err("swizzle32 requires a workgroup array".into());
            };
            let root = self.materialize_mem(base, disp);
            let mut parts = Swizzle32Parts::default();
            collect_swizzle32_terms(self.f, offset, elem_bytes, &mut parts);
            parts.hi_const = parts.hi_const.wrapping_add(parts.lo_const & !255);
            parts.lo_const &= 255;
            let hi = self.sum_shared_terms(&parts.hi_dyn)?;
            let lo = match self.sum_shared_terms(&parts.lo_dyn)? {
                Some(reg) => self.add_bytes(reg, parts.lo_const),
                None => self.op(Class::Bits, "mov.u32", parts.lo_const),
            };
            ("shared", lo, Some((root, hi, parts.hi_const)))
        } else {
            let Place::Mem(space, base, disp, _) = self.place(args[0])? else {
                return Err("matrix memory requires a buffer or shared array".into());
            };
            (space, self.materialize_mem(base, disp), None)
        };
        let shared = base.0 == Class::Bits;
        let stride_arg = args[1 + usize::from(store)];
        let stride = self.value(stride_arg)?[0];
        let stride = self.convert(stride, self.scalar(self.f.ty_of(stride_arg))?, if shared { U32 } else { U64 });
        let stride = if shared { self.scale_shared(stride, elem_bytes) }
            else { self.op(Class::Wide, "mul.lo.u64", format_args!("{stride}, {elem_bytes}")) };
        let t = self.op(Class::Bits, "mov.u32", "%laneid");
        let mut v = if store { self.value(args[1])? } else { (0..tile.count()).map(|_| self.reg(tile.class)).collect() };
        let transpose = (cm.usage == CooperativeUse::A) == col_major;
        let ldmatrix = !store && space == "shared" && cm.usage != CooperativeUse::Accumulator
            && (!transpose || cm.scalar.bits() == 16);
        let aligned_direct = cm.usage == CooperativeUse::Accumulator && !col_major || cm.usage != CooperativeUse::Accumulator && !transpose;
        let static_alignment = match self.f.exprs[args[0] as usize].kind {
            ExprKind::Index(array, offset) if space == "shared" &&
                matches!(self.f.exprs[array as usize].kind, ExprKind::Global(g)
                    if self.m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Workgroup)) => {
                // Both quantities count backing-array elements. 16 / gcd(16, elem_bytes)
                // is the number of elements that advances by a multiple of 16 bytes.
                let elem_need = 16u64 >> elem_bytes.trailing_zeros().min(4);
                expr_const_divisible_by(self.f, offset, elem_need)
                    && expr_const_divisible_by(self.f, stride_arg, elem_need)
            }
            _ => false,
        };
        if swizzle32 && !static_alignment {
            return Err("swizzle32 requires a statically 16-byte aligned base offset and stride".into());
        }
        if ldmatrix || aligned_direct {
            let fallback = if static_alignment { None } else {
                let slow = self.label();
                let check = self.op(base.0, if shared { "or.b32" } else { "or.b64" }, format_args!("{base}, {stride}"));
                let bits = self.op(base.0, if shared { "and.b32" } else { "and.b64" }, format_args!("{check}, 15"));
                let p = self.op(Class::Pred, if shared { "setp.ne.u32" } else { "setp.ne.u64" }, format_args!("{bits}, 0"));
                self.branch(p, true, slow);
                Some(slow)
            };
            if ldmatrix {
                self.ldmatrix(tile, col_major, base, stride, t, &v, swizzle);
            } else {
                self.direct_tile(tile, col_major, base, stride, t, space, store, true, &v);
            }
            if let Some(slow) = fallback {
                let done = self.label();
                self.jump(done);
                self.mark(slow);
                self.direct_tile(tile, col_major, base, stride, t, space, store, false, &v);
                self.mark(done);
            }
        } else {
            self.direct_tile(tile, col_major, base, stride, t, space, store, false, &v);
        }
        if !store && cm.scalar == CooperativeScalar::TF32 {
            for r in &mut v { *r = self.op(Class::Bits, "cvt.rna.tf32.f32", *r); }
        }
        Ok(if store { vec![] } else { v })
    }

    fn ldmatrix(&mut self, tile: Tile, col_major: bool, base: Reg, stride: Reg, t: Reg, v: &[Reg], swizzle: Option<(Reg, Option<Reg>, u32)>) {
        let a = tile.cm.usage == CooperativeUse::A;
        let trans = a == col_major;
        let bits = tile.cm.scalar.bits();
        let r8 = tile.block_rows / 8;
        let k16 = tile.atom_k * bits / 128;
        for rb in 0..tile.cm.rows/tile.block_rows {
            let mut cb = 0;
            let col_blocks = tile.cm.cols/tile.block_cols;
            while cb < col_blocks {
                let pair = !a && cb+1 < col_blocks;
                let count = tile.words * if pair { 2 } else { 1 };
                let idx = self.word_op("and.b32", t, count*8-1);
                let sel = self.word_op("shr.u32", idx, 3);
                let lane8 = self.word_op("and.b32", idx, 7);
                let segments = if a { r8 } else { k16 };
                let lo = self.word_op("and.b32", sel, segments-1);
                let hi = self.word_op("shr.u32", sel, segments.trailing_zeros());
                let (outer, inner) = if col_major { (hi,lo) } else { (lo,hi) };
                let row0 = rb * tile.block_rows;
                let col0 = cb * tile.block_cols;
                let (o0, i0) = if col_major { (col0,row0) } else { (row0,col0) };
                let outer = self.op(Class::Bits, "mad.lo.u32", format_args!("{outer}, 8, {lane8}"));
                let outer = self.word_op("add.u32", outer, o0);
                let inner = self.op(Class::Bits, "mad.lo.u32", format_args!("{inner}, 16, {}", i0*bits/8));
                let at = self.matrix_address(base,stride,outer,inner,8);
                // A 256-byte delta leaves bits 7 and 4 unchanged. Add it after
                // the swizzle, keeping the constant last for the load displacement.
                let at = if let Some((root, hi_dyn, hi_const)) = swizzle {
                    let bit7 = self.word_op("and.b32", at, 128);
                    let flip = self.word_op("shr.u32", bit7, 3);
                    let swiz = self.word_op("xor.b32", at, flip);
                    let mut addr = self.word_op("add.u32", root, swiz);
                    if let Some(hi) = hi_dyn {
                        addr = self.word_op("add.u32", addr, hi);
                    }
                    self.add_bytes(addr, hi_const)
                } else { at };
                let start = tile.start(rb,cb);
                let tr = if trans { ".trans" } else { "" };
                self.inst(&format!("ldmatrix.sync.aligned.m8n8.x{count}{tr}.shared.b16"),
                    format_args!("{}, [{at}]", tuple(&v[start..start+count as usize])));
                cb += if pair {2} else {1};
            }
        }
    }

    /// The lane's scalar coordinates inside each register. A is packed across
    /// K, B down K. Accumulator words follow pairs of adjacent columns.
    fn direct_tile(&mut self, tile: Tile, col_major: bool, base: Reg, stride: Reg, t: Reg,
        space: &str, store: bool, aligned: bool, regs: &[Reg]) {
        let cm = tile.cm;
        let bits = cm.scalar.bits();
        let pack = 32/bits;
        let r0 = self.word_op("shr.u32", t, 2);
        let q = self.word_op("and.b32", t, 3);
        for rb in 0..cm.rows/tile.block_rows {
            for cb in 0..cm.cols/tile.block_cols {
                let mut w = 0;
                while w < tile.words {
                    let ri = tile.start(rb,cb) + w as usize;
                    let r = regs[ri];
                    let (row_lane, row_scale, row_offset, col_lane, col_scale, col_offset) = match cm.usage {
                        CooperativeUse::A => {
                            let halves = tile.block_rows/8;
                            (r0,1, (w % halves)*8, q,pack,(w / halves)*4*pack)
                        }
                        CooperativeUse::B => (q,pack,w*4*pack,r0,1,0),
                        CooperativeUse::Accumulator => (r0,1,(w*pack/2)*8,q,2,w*pack%2),
                    };
                    let row = self.op(Class::Bits, "mad.lo.u32", format_args!("{row_lane}, {row_scale}, {}", rb*tile.block_rows+row_offset));
                    let col = self.op(Class::Bits, "mad.lo.u32", format_args!("{col_lane}, {col_scale}, {}", cb*tile.block_cols+col_offset));
                    let (outer,inner) = if col_major { (col,row) } else { (row,col) };
                    if aligned {
                        let at = self.matrix_address(base,stride,outer,inner,bits);
                        let pair = cm.usage == CooperativeUse::Accumulator && bits == 32;
                        let suffix = if pair {
                            match cm.scalar { CooperativeScalar::F32 => "v2.f32", CooperativeScalar::I32 => "v2.s32", _ => "v2.u32" }
                        } else { "b32" };
                        let value = if pair { tuple(&regs[ri..ri+2]) } else { r.to_string() };
                        if store { self.inst(&format!("st.{space}.{suffix}"), format_args!("[{at}], {value}")); }
                        else { self.inst(&format!("ld.{space}.{suffix}"), format_args!("{value}, [{at}]")); }
                        w += if pair { 2 } else { 1 };
                        continue
                    }
                    let mut word = None;
                    for p in 0..pack {
                        let (mut ro, mut co) = (row,col);
                        if p > 0 {
                            if cm.usage == CooperativeUse::B { ro = self.word_op("add.u32",ro,p); }
                            else { co = self.word_op("add.u32",co,p); }
                        }
                        let (outer, inner) = if col_major { (co,ro) } else { (ro,co) };
                        let at = self.matrix_address(base,stride,outer,inner,bits);
                        let suffix = match bits { 4|8 => "u8", 16 => "u16", _ => "b32" };
                        if store {
                            let x = if p == 0 { r } else { self.word_op("shr.u32",r,p*bits) };
                            if bits == 4 { self.store_nibble(space,at,inner,x); }
                            else { self.inst(&format!("st.{space}.{suffix}"), format_args!("[{at}], {x}")); }
                        } else if bits == 32 {
                            self.inst(&format!("ld.{space}.b32"), format_args!("{r}, [{at}]"));
                        } else {
                            let mut x = self.op(Class::Bits,&format!("ld.{space}.{suffix}"), format_args!("[{at}]"));
                            if bits == 4 {
                                let low = self.word_op("and.b32",inner,1);
                                let shift = self.word_op("shl.b32",low,2);
                                x = self.word_op("shr.u32",x,shift);
                                x = self.word_op("and.b32",x,15);
                            }
                            word = Some(if let Some(prev) = word {
                                self.op(Class::Bits,"bfi.b32",format_args!("{x}, {prev}, {}, {bits}",p*bits))
                            } else { x });
                        }
                    }
                    if let Some(word) = word { self.copy(r,word); }
                    w += 1;
                }
            }
        }
    }

    fn store_nibble(&mut self, space: &str, at: Reg, inner: Reg, value: Reg) {
        let (addr, byte) = if at.0 == Class::Bits {
            (self.word_op("and.b32", at, "0xfffffffc"), at)
        } else {
            (self.op(Class::Wide, "and.b64", format_args!("{at}, 0xfffffffffffffffc")),
             self.op(Class::Bits, "cvt.u32.u64", at))
        };
        let byte = self.word_op("and.b32",byte,3);
        let bit = self.word_op("and.b32",inner,1);
        let bit = self.op(Class::Bits, "mad.lo.u32", format_args!("{byte}, 2, {bit}"));
        let bit = self.word_op("shl.b32",bit,2);
        let observed = self.op(Class::Bits,&format!("ld.{space}.b32"),format_args!("[{addr}]"));
        let retry = self.label();
        self.mark(retry);
        let expected = self.op(Class::Bits,"mov.b32",observed);
        let next = self.op(Class::Bits,"bfi.b32",format_args!("{value}, {expected}, {bit}, 4"));
        self.inst(&format!("atom.{space}.cas.b32"),format_args!("{observed}, [{addr}], {expected}, {next}"));
        let again = self.op(Class::Pred,"setp.ne.u32",format_args!("{observed}, {expected}"));
        self.branch(again,true,retry);
    }

    fn local_index(&mut self) -> Reg {
        let [bx, by, bz] = self.layout.workgroup;
        let x = self.op(Class::Bits, "mov.u32", "%tid.x");
        if by == 1 && bz == 1 {
            return x;
        }
        let y = self.op(Class::Bits, "mov.u32", "%tid.y");
        let row = if bz == 1 {
            y
        } else {
            let z = self.op(Class::Bits, "mov.u32", "%tid.z");
            self.op(Class::Bits, "mad.lo.u32", format_args!("{z}, {by}, {y}"))
        };
        self.op(Class::Bits, "mad.lo.u32", format_args!("{row}, {bx}, {x}"))
    }

    fn shuffle(&mut self, kind: &str, r: Reg, peer: impl Display, mask: impl Display) -> Reg {
        let clamp = if kind == "up" { 0 } else { 31 };
        let op = format!("shfl.sync.{kind}.b32");
        if r.0 == Class::Wide {
            let lo = self.reg(Class::Bits);
            let hi = self.reg(Class::Bits);
            self.inst("mov.b64", format_args!("{{{lo}, {hi}}}, {r}"));
            let lo = self.op(Class::Bits, &op, format_args!("{lo}, {peer}, {clamp}, {mask}"));
            let hi = self.op(Class::Bits, &op, format_args!("{hi}, {peer}, {clamp}, {mask}"));
            return self.op(Class::Wide, "mov.b64", format_args!("{{{lo}, {hi}}}"));
        }
        let src = match r.0 {
            Class::Half => self.op(Class::Bits, "cvt.u32.u16", r),
            Class::Pred => self.op(Class::Bits, "selp.u32", format_args!("1, 0, {r}")),
            _ => r,
        };
        let out = self.op(src.0, &op, format_args!("{src}, {peer}, {clamp}, {mask}"));
        match r.0 {
            Class::Half => self.op(Class::Half, "cvt.u16.u32", out),
            Class::Pred => self.op(Class::Pred, "setp.ne.u32", format_args!("{out}, 0")),
            _ => out,
        }
    }

    fn first_lane(&mut self, mask: Reg) -> Reg {
        let rev = self.op(Class::Bits, "brev.b32", mask);
        self.op(Class::Bits, "clz.b32", rev)
    }

    fn shuffle_reduce(&mut self, op: Builtin, s: IrScalar, val: Reg, mask: Reg) -> Reg {
        let op = match op {
            Builtin::SubgroupAdd if s.is_float() => self.fp("add", s),
            Builtin::SubgroupAdd => format!("add.{}", suffix(s)),
            Builtin::SubgroupMin => format!("min.{}", suffix(s)),
            _ => format!("max.{}", suffix(s)),
        };
        let acc = self.op(class(s), &format!("mov.{}", class(s).name().1), val);
        if self.full_warp {
            for shift in [16, 8, 4, 2, 1] {
                let r = self.shuffle("bfly", acc, shift, "0xffffffff");
                self.inst(&op, format_args!("{acc}, {acc}, {r}"));
            }
            return acc;
        }
        let done = self.label();
        if self.layout.workgroup.iter().map(|&x| x as u64).product::<u64>() >= 32 {
            let partial = self.label();
            let pred = self.op(Class::Pred, "setp.ne.u32", format_args!("{mask}, 0xffffffff"));
            self.branch(pred, true, partial);
            for shift in [16, 8, 4, 2, 1] {
                let r = self.shuffle("bfly", acc, shift, mask);
                self.inst(&op, format_args!("{acc}, {acc}, {r}"));
            }
            self.jump(done);
            self.mark(partial);
        }
        let me = self.op(Class::Bits, "mov.u32", "%laneid");
        let lt = self.op(Class::Bits, "mov.u32", "%lanemask_lt");
        let below = self.op(Class::Bits, "and.b32", format_args!("{mask}, {lt}"));
        let rank = self.op(Class::Bits, "popc.b32", below);
        let count = self.op(Class::Bits, "popc.b32", mask);
        let step = self.op(Class::Bits, "mov.u32", 16);
        let head = self.label();
        self.mark(head);
        let low = self.op(Class::Pred, "setp.lt.u32", format_args!("{rank}, {step}"));
        let other = self.op(Class::Bits, "add.u32", format_args!("{rank}, {step}"));
        let valid = self.op(Class::Pred, "setp.lt.and.u32", format_args!("{other}, {count}, {low}"));
        let nth = self.op(Class::Bits, "add.u32", format_args!("{other}, 1"));
        let peer = self.op(Class::Bits, "fns.b32", format_args!("{mask}, 0, {nth}"));
        let src = self.select(valid, peer, me);
        let tmp = self.shuffle("idx", acc, src, mask);
        self.inst(&format!("@{valid} {op}"), format_args!("{acc}, {acc}, {tmp}"));
        self.inst("shr.u32", format_args!("{step}, {step}, 1"));
        let more = self.op(Class::Pred, "setp.ne.u32", format_args!("{step}, 0"));
        self.branch(more, true, head);
        let first = self.first_lane(mask);
        let r = self.shuffle("idx", acc, first, mask);
        self.copy(acc, r);
        self.mark(done);
        acc
    }

    fn byte_lanes(&mut self, word: Reg) -> [Reg; 4] {
        let bytes = std::array::from_fn(|_| self.reg(Class::Byte));
        let [a, b, c, d] = bytes;
        self.inst("mov.b32", format_args!("{{{a}, {b}, {c}, {d}}}, {word}"));
        bytes
    }

    // Native conversion canonicalizes NaNs. Retain the input sign and top
    // payload bits so scalar and packed conversions agree with truncation.
    fn bf16_nan_payload(&mut self, f: Reg, rounded: Reg) -> Reg {
        let bits = self.op(Class::Bits, "mov.b32", f);
        let hi = self.op(Class::Bits, "shr.u32", format_args!("{bits}, 16"));
        let hi = self.op(Class::Half, "cvt.u16.u32", hi);
        let payload = self.op(Class::Half, "or.b16", format_args!("{hi}, 64"));
        let nan = self.op(Class::Pred, "testp.notanumber.f32", f);
        self.select(nan, payload, rounded)
    }

    fn half_pair(&mut self, word: Reg) -> Value {
        let [lo, hi] = self.split_halfwords(word);
        vec![self.convert(lo, F16, F32), self.convert(hi, F16, F32)]
    }

    fn pack_quant(&mut self, x: Reg, y: Reg, fp4: bool) -> Reg {
        if fp4 && self.arch >= PtxArch::Sm100 {
            let zero = self.op(Class::Bits, "mov.u32", 0);
            let [_, b, c, d] = self.byte_lanes(zero);
            let a = self.op(Class::Byte, "cvt.rn.satfinite.e2m1x2.f32", format_args!("{y}, {x}"));
            return self.op(Class::Bits, "mov.b32", format_args!("{{{a}, {b}, {c}, {d}}}"));
        }
        if !fp4 && self.arch >= PtxArch::Sm89 {
            let pair = self.op(Class::Half, "cvt.rn.satfinite.e4m3x2.f32", format_args!("{y}, {x}"));
            return self.op(Class::Bits, "cvt.u32.u16", pair);
        }
        let lo = self.pack_quant_lane(x, fp4);
        let hi = self.pack_quant_lane(y, fp4);
        let hi = self.op(Class::Bits, "shl.b32", format_args!("{hi}, {}", if fp4 { 4 } else { 8 }));
        self.op(Class::Bits, "or.b32", format_args!("{hi}, {lo}"))
    }

    fn pack_quant_lane(&mut self, x: Reg, fp4: bool) -> Reg {
        let bits = self.op(Class::Bits, "mov.b32", x);
        let abs = self.op(Class::Bits, "and.b32", format_args!("{bits}, 0x7fffffff"));
        let sign = self.op(Class::Bits, "bfe.u32", format_args!("{bits}, 31, 1"));
        let sign = self.op(Class::Bits, "shl.b32", format_args!("{sign}, {}", if fp4 { 3 } else { 7 }));
        let mag = if fp4 {
            let mut mag = self.op(Class::Bits, "mov.u32", 0);
            for (i, threshold) in [0.25f32, 0.75, 1.25, 1.75, 2.5, 3.5, 5.0].into_iter().enumerate() {
                let op = if i % 2 == 0 { "setp.gt.u32" } else { "setp.ge.u32" };
                let greater = self.op(Class::Pred, op, format_args!("{abs}, {}", threshold.to_bits()));
                let step = self.op(Class::Bits, "selp.u32", format_args!("1, 0, {greater}"));
                mag = self.op(Class::Bits, "add.u32", format_args!("{mag}, {step}"));
            }
            mag
        } else {
            // Normal mantissas lose 20 bits. Adding half an ULP minus one plus the
            // retained LSB implements ties-to-even. Below 2^-6 use an f32 whose ULP
            // equals the FP8 subnormal step, 2^-9, to round once at that spacing.
            let odd = self.op(Class::Bits, "bfe.u32", format_args!("{abs}, 20, 1"));
            let bias = self.op(Class::Bits, "add.u32", format_args!("{odd}, 0x7ffff"));
            let sum = self.op(Class::Bits, "add.u32", format_args!("{abs}, {bias}"));
            let top = self.op(Class::Bits, "shr.u32", format_args!("{sum}, 20"));
            let normal = self.op(Class::Bits, "sub.u32", format_args!("{top}, 960"));
            let normal = self.op(Class::Bits, "min.u32", format_args!("{normal}, 126"));
            let abs_f = self.op(Class::Float, "mov.b32", abs);
            let rounded = self.op(Class::Float, "add.rn.f32", format_args!("{abs_f}, 0f46800000"));
            let raw = self.op(Class::Bits, "mov.b32", rounded);
            let sub = self.op(Class::Bits, "sub.u32", format_args!("{raw}, 0x46800000"));
            let small = self.op(Class::Pred, "setp.lt.u32", format_args!("{abs}, 0x3c800000"));
            let mag = self.select(small, sub, normal);
            let nan = self.op(Class::Pred, "setp.gt.u32", format_args!("{abs}, 0x7f800000"));
            self.op(Class::Bits, "selp.u32", format_args!("127, {mag}, {nan}"))
        };
        self.op(Class::Bits, "or.b32", format_args!("{sign}, {mag}"))
    }

    fn unpack_quant(&mut self, word: Reg, fp4: bool) -> Value {
        if fp4 && self.arch >= PtxArch::Sm100 {
            let [byte, ..] = self.byte_lanes(word);
            let halves = self.op(Class::Bits, "cvt.rn.f16x2.e2m1x2", byte);
            return self.half_pair(halves);
        }
        if !fp4 && self.arch >= PtxArch::Sm89 {
            let pair = self.op(Class::Half, "cvt.u16.u32", word);
            let halves = self.op(Class::Bits, "cvt.rn.f16x2.e4m3x2", pair);
            return self.half_pair(halves);
        }
        let width = if fp4 { 4 } else { 8 };
        (0..2).map(|i| {
            let mag = self.op(Class::Bits, "bfe.u32", format_args!("{word}, {}, {}", i * width, width - 1));
            let sign = self.op(Class::Bits, "bfe.u32", format_args!("{word}, {}, 1", (i + 1) * width - 1));
            let sign = self.op(Class::Bits, "shl.b32", format_args!("{sign}, 31"));
            let bits = if fp4 {
                let base = self.op(Class::Bits, "add.u32", format_args!("{mag}, 252"));
                let normal = self.op(Class::Bits, "shl.b32", format_args!("{base}, 22"));
                let tiny = self.op(Class::Pred, "setp.lt.u32", format_args!("{mag}, 2"));
                let sub = self.op(Class::Bits, "mul.lo.u32", format_args!("{mag}, 0x3f000000"));
                self.select(tiny, sub, normal)
            } else {
                let base = self.op(Class::Bits, "add.u32", format_args!("{mag}, 960"));
                let normal = self.op(Class::Bits, "shl.b32", format_args!("{base}, 20"));
                let nan = self.op(Class::Pred, "setp.eq.u32", format_args!("{mag}, 127"));
                let normal = self.op(Class::Bits, "selp.b32", format_args!("0x7fc00000, {normal}, {nan}"));
                let small = self.op(Class::Pred, "setp.lt.u32", format_args!("{mag}, 8"));
                let f = self.op(Class::Float, "cvt.rn.f32.u32", mag);
                let sub = self.op(Class::Float, "mul.rn.f32", format_args!("{f}, 0f3b000000"));
                let sub = self.op(Class::Bits, "mov.b32", sub);
                self.select(small, sub, normal)
            };
            let signed = self.op(Class::Bits, "or.b32", format_args!("{sign}, {bits}"));
            self.op(Class::Float, "mov.b32", signed)
        }).collect()
    }

    fn erf_polynomial(&mut self, t: Reg, coeffs: &[f32]) -> Reg {
        let mut rev = coeffs.iter().rev();
        let mut p = self.number(F32, *rev.next().unwrap());
        for &c in rev {
            let c = self.number(F32, c);
            p = self.op(Class::Float, "fma.rn.f32", format_args!("{p}, {t}, {c}"));
        }
        p
    }

    fn erf(&mut self, x: Reg) -> Reg {
        let a = self.op(Class::Float, "abs.f32", x);
        let u = self.op(Class::Float, "fma.rn.f32", format_args!("{a}, {a}, 0fbf000000"));
        let small = self.erf_polynomial(u, &ERF_SMALL);
        let small = self.op(Class::Float, "fma.rn.f32", format_args!("{a}, {small}, {a}"));
        let d = self.op(Class::Float, "add.rn.f32", format_args!("{a}, 0f3f800000"));
        let inv = self.op(Class::Float, "div.rn.f32", format_args!("0f3f800000, {d}"));
        let t = self.op(Class::Float, "sub.rn.f32", format_args!("{inv}, 0f3eb33333"));
        let tail = self.erf_polynomial(t, &ERF_TAIL);
        let aa = self.op(Class::Float, "mul.rn.f32", format_args!("{a}, {a}"));
        let z = self.op(Class::Float, "mul.rn.f32", format_args!("{aa}, 0fbfb8aa3b"));
        let exp = self.op(Class::Float, "ex2.approx.f32", z);
        let neg = self.op(Class::Float, "neg.f32", exp);
        let tail = self.op(Class::Float, "fma.rn.f32", format_args!("{neg}, {tail}, 0f3f800000"));
        let large = self.op(Class::Pred, "setp.ge.f32", format_args!("{a}, 0f40800000"));
        let tail = self.op(Class::Float, "selp.f32", format_args!("0f3f800000, {tail}, {large}"));
        let near = self.op(Class::Pred, "setp.lt.f32", format_args!("{a}, 0f3f800000"));
        let abs = self.select(near, small, tail);
        let signed = self.op(Class::Float, "copysign.f32", format_args!("{x}, {abs}"));
        let nan = self.op(Class::Pred, "testp.notanumber.f32", x);
        self.select(nan, x, signed)
    }

    fn builtin(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> Result<Value> {
        use Builtin::*;
        if op == ArrayLength {
            let g = self.m.array_length_global(self.f, args).ok_or("expected a runtime storage array")?;
            let offset = self.layout.array_length_offset(g).ok_or("missing PTX array length slot")?;
            return Ok(vec![self.op(Class::Bits, "ld.param.u32", format_args!("[_mp_params+{offset}]"))]);
        }
        if matches!(op, CooperativeLoad | CooperativeStore | CooperativeMulAdd | CooperativeMulAddScaled |
            CooperativeScale | CooperativeLen | CooperativeRowOf | CooperativeColOf | CooperativeGet | CooperativeSet |
            CooperativeRowMax | CooperativeRowSum | CooperativeRowScale | CooperativeRepackCToA) {
            return self.cooperative(op, ty, args);
        }
        if matches!(op, GlobalId | LocalId | GroupCount | GroupId) {
            let mut out = vec![];
            for (dim, axis) in self.layout.workgroup.into_iter().zip(["x", "y", "z"]) {
                let r = match op {
                    LocalId if dim == 1 => self.op(Class::Bits, "mov.u32", 0),
                    LocalId => self.op(Class::Bits, "mov.u32", format_args!("%tid.{axis}")),
                    GroupCount => self.op(Class::Bits, "mov.u32", format_args!("%nctaid.{axis}")),
                    _ => {
                        let group = self.op(Class::Bits, "mov.u32", format_args!("%ctaid.{axis}"));
                        if op == GlobalId && dim > 1 {
                            let tid = self.op(Class::Bits, "mov.u32", format_args!("%tid.{axis}"));
                            self.op(Class::Bits, "mad.lo.u32", format_args!("{group}, {dim}, {tid}"))
                        } else {
                            group
                        }
                    }
                };
                out.push(r);
            }
            return Ok(out);
        }
        match op {
            Barrier | WorkgroupBarrier => {
                self.inst("bar.sync", 0);
                return Ok(vec![]);
            }
            LocalIndex => return Ok(vec![self.local_index()]),
            SubgroupId => {
                let idx = self.local_index();
                return Ok(vec![self.op(Class::Bits, "shr.u32", format_args!("{idx}, 5"))]);
            }
            SubgroupLane => return Ok(vec![self.op(Class::Bits, "mov.u32", "%laneid")]),
            SubgroupSize => return Ok(vec![self.op(Class::Bits, "mov.u32", 32)]),
            AtomicAdd | AtomicMin | AtomicMax | AtomicCas | AtomicExch => {
                let Place::Mem(space @ ("global" | "shared"), base, disp, _) = self.place(args[0])? else {
                    return Err("PTX atomics require a storage or workgroup element".into());
                };
                let addr = self.materialize_mem(base, disp);
                let val = self.value(args[1])?[0];
                let s = self.scalar(ty)?;
                let kind = match op {
                    AtomicAdd => "add",
                    AtomicMin => "min",
                    AtomicMax => "max",
                    AtomicCas => "cas",
                    _ => "exch",
                };
                let ty = if matches!(op, AtomicCas | AtomicExch) { "b32" } else { suffix(s) };
                let opcode = format!("atom.{space}.{kind}.{ty}");
                return Ok(vec![if op == AtomicCas {
                    let desired = self.value(args[2])?[0];
                    self.op(class(s), &opcode, format_args!("[{addr}], {val}, {desired}"))
                } else {
                    self.op(class(s), &opcode, format_args!("[{addr}], {val}"))
                }]);
            }
            AsyncCopy16 | AsyncCopy8 => {
                let Place::Mem("shared", base, disp, _) = self.place(args[0])? else { return Err("async copy needs a workgroup destination".into()) };
                let dst = self.materialize_mem(base, disp);
                let Place::Mem("global", base, disp, _) = self.place(args[1])? else { return Err("async copy needs a storage source".into()) };
                let src = self.materialize_mem(base, disp);
                let n = self.value(args[2])?[0];
                let n = self.convert(n, self.scalar(self.f.ty_of(args[2]))?, U32);
                let (cache, width) = if op == AsyncCopy16 { ("cg", 16) } else { ("ca", 8) };
                self.inst(&format!("cp.async.{cache}.shared.global"), format_args!("[{dst}], [{src}], {width}, {n}"));
                return Ok(vec![]);
            }
            AsyncWait => {
                let ExprKind::Lit(IrLit::U32(n @ 0..=63)) = self.f.exprs[args[0] as usize].kind else {
                    return Err("async_wait requires a constant u32 in 0..=63".into());
                };
                self.inst("cp.async.wait_group", n);
                return Ok(vec![]);
            }
            AsyncCommit | AsyncWaitAll => {
                self.body.push_str(if op == AsyncCommit { "    cp.async.commit_group;\n" } else { "    cp.async.wait_all;\n" });
                return Ok(vec![]);
            }
            SubgroupBarrier => {
                if self.full_warp {
                    self.inst("bar.warp.sync", "0xffffffff");
                    return Ok(vec![]);
                }
                let mask = self.reg(Class::Bits);
                self.inst("activemask.b32", mask);
                self.inst("bar.warp.sync", mask);
                return Ok(vec![]);
            }
            Dot4U8 | Dot4I8 | Dot4U8I8 => {
                let a = self.value(args[0])?[0];
                let b = self.value(args[1])?[0];
                return Ok(vec![self.dp4a(op, a, b, 0)]);
            }
            _ => {}
        }
        let mut vals = args.iter().map(|e| self.value(*e)).collect::<Result<Vec<_>>>()?;
        let result_scalar = self.scalar(ty)?;
        let mut s = result_scalar;
        if matches!(op, Abs | Min | Max | Clamp | Fma) {
            s = match s { BF16 => F32, I8 => I32, U8 => U32, other => other };
            if s != result_scalar {
                for r in vals.iter_mut().flatten() { *r = self.convert(*r, result_scalar, s); }
            }
        }
        let a = vals.first().ok_or_else(|| format!("PTX builtin {op:?} needs an argument"))?;
        match op {
            SubgroupFirst | SubgroupAdd | SubgroupMin | SubgroupMax | SubgroupShuffle
            | SubgroupShuffleXor | SubgroupShuffleDown | SubgroupShuffleUp => {
                let full = self.full_warp;
                let mask = self.reg(Class::Bits);
                if full {
                    self.inst("mov.u32", format_args!("{mask}, 0xffffffff"));
                } else {
                    self.inst("activemask.b32", mask);
                }
                let shuffle = match op {
                    SubgroupFirst if full => Some(("idx", self.op(Class::Bits, "mov.u32", 0))),
                    SubgroupFirst => Some(("idx", self.first_lane(mask))),
                    SubgroupShuffle | SubgroupShuffleXor | SubgroupShuffleDown | SubgroupShuffleUp => {
                        // Splash can resolve a literal lane beside a float vector as f32.
                        // shfl uses the low five bits of an integer lane or XOR mask.
                        let selector_ty = self.scalar(self.f.ty_of(args[1]))?;
                        let selector = self.convert(vals[1][0], selector_ty, U32);
                        let kind = match op { SubgroupShuffle => "idx", SubgroupShuffleXor => "bfly", SubgroupShuffleUp => "up", _ => "down" };
                        Some((kind, selector))
                    }
                    _ => None,
                };
                if let Some((kind, peer)) = shuffle {
                    return Ok(a.iter().map(|&r| self.shuffle(kind, r, peer, mask)).collect());
                }
                return Ok(a
                    .iter()
                    .map(|&r| {
                        if s.is_float() || s.width() == 8 {
                            let wide = if s == BF16 { F32 } else { s };
                            let v = self.convert(r, s, wide);
                            let v = self.shuffle_reduce(op, wide, v, mask);
                            self.convert(v, wide, s)
                        } else {
                            let name = match op {
                                SubgroupAdd => "add",
                                SubgroupMin => "min",
                                _ => "max",
                            };
                            let wide = if s.is_signed() { I32 } else { U32 };
                            let v = self.convert(r, s, wide);
                            let v = self.op(Class::Bits, &format!("redux.sync.{name}.{}", suffix(wide)), format_args!("{v}, {mask}"));
                            self.convert(v, wide, s)
                        }
                    })
                    .collect());
            }
            SubgroupBallot | SubgroupAny | SubgroupAll => {
                let code = match op { SubgroupAny => "any.pred", SubgroupAll => "all.pred", _ => "ballot.b32" };
                if self.full_warp {
                    return Ok(vec![self.op(class(s), &format!("vote.sync.{code}"), format_args!("{}, 0xffffffff", a[0]))]);
                }
                let mask = self.reg(Class::Bits);
                self.inst("activemask.b32", mask);
                return Ok(vec![self.op(class(s), &format!("vote.sync.{code}"), format_args!("{}, {mask}", a[0]))]);
            }
            Erf => return Ok(vec![self.erf(a[0])]),
            IsNan | IsInf => {
                let f = self.convert(a[0], self.scalar(self.f.ty_of(args[0]))?, F32);
                return Ok(vec![self.op(Class::Pred, if op == IsNan { "testp.notanumber.f32" } else { "testp.infinite.f32" }, f)]);
            }
            PopCount | Clz | BitReverse => {
                let code = match op { PopCount => "popc.b32", Clz => "clz.b32", _ => "brev.b32" };
                return Ok(vec![self.op(Class::Bits, code, a[0])]);
            }
            BytePerm => return Ok(vec![self.op(Class::Bits, "prmt.b32", format_args!("{}, {}, {}", a[0], vals[1][0], vals[2][0]))]),
            MulHi => return Ok(vec![self.op(Class::Bits, &format!("mul.hi.{}", suffix(s)), format_args!("{}, {}", a[0], vals[1][0]))]),
            F32ToBf16Rn => return Ok(vec![self.convert(a[0], F32, BF16)]),
            F32ToBf16Trunc => {
                let bits = self.op(Class::Bits, "mov.b32", a[0]);
                let hi = self.op(Class::Bits, "shr.u32", format_args!("{bits}, 16"));
                let nan = self.op(Class::Pred, "testp.notanumber.f32", a[0]);
                let quiet = self.op(Class::Bits, "or.b32", format_args!("{hi}, 64"));
                let hi = self.select(nan, quiet, hi);
                return Ok(vec![self.op(Class::Half, "cvt.u16.u32", hi)]);
            }
            PackBf16x2 => {
                let pair = self.op(Class::Bits, "cvt.rn.bf16x2.f32", format_args!("{}, {}", a[1], a[0]));
                let lo = self.reg(Class::Half);
                let hi = self.reg(Class::Half);
                self.inst("mov.b32", format_args!("{{{lo}, {hi}}}, {pair}"));
                let lo = self.bf16_nan_payload(a[0], lo);
                let hi = self.bf16_nan_payload(a[1], hi);
                return Ok(vec![self.op(Class::Bits, "mov.b32", format_args!("{{{lo}, {hi}}}"))]);
            }
            UnpackBf16x2 => {
                let lo = self.op(Class::Bits, "shl.b32", format_args!("{}, 16", a[0]));
                let hi = self.op(Class::Bits, "and.b32", format_args!("{}, 0xffff0000", a[0]));
                return Ok(vec![self.op(Class::Float, "mov.b32", lo), self.op(Class::Float, "mov.b32", hi)]);
            }
            PackF4E2M1x2 | PackF8E4M3x2 => return Ok(vec![self.pack_quant(a[0], a[1], op == PackF4E2M1x2)]),
            UnpackF4E2M1x2 | UnpackF8E4M3x2 => return Ok(self.unpack_quant(a[0], op == UnpackF4E2M1x2)),
            PackHalf2 => {
                return Ok(vec![self.op(Class::Bits, "cvt.rn.f16x2.f32", format_args!("{}, {}", a[1], a[0]))])
            }
            Unpack2x16Float | Unpack2f16 => {
                let lo = self.reg(Class::Half);
                let hi = self.reg(Class::Half);
                self.inst("mov.b32", format_args!("{{{lo}, {hi}}}, {}", a[0]));
                return Ok(vec![self.convert(lo, F16, F32), self.convert(hi, F16, F32)]);
            }
            ExtractBits => {
                let offset = self.convert(vals[1][0], self.scalar(self.f.ty_of(args[1]))?, U32);
                let count = self.convert(vals[2][0], self.scalar(self.f.ty_of(args[2]))?, U32);
                return Ok(vec![self.op(
                    class(s),
                    &format!("bfe.{}", suffix(s)),
                    format_args!("{}, {offset}, {count}", a[0]),
                )])
            }
            Dot | Length | Distance | Normalize => {
                let mut sum = None;
                for (i, &r) in a.iter().enumerate() {
                    let x = if op == Distance { self.arith(BinOp::Sub, s, r, vals[1][i])? } else { r };
                    let y = if op == Dot { vals[1][i] } else { x };
                    let term = self.arith(BinOp::Mul, s, x, y)?;
                    sum = Some(if let Some(prev) = sum {
                        self.arith(BinOp::Add, s, prev, term)?
                    } else {
                        term
                    });
                }
                let sum = sum.ok_or("empty PTX dot product")?;
                if op == Dot {
                    return Ok(vec![sum]);
                }
                let len = self.float_unary("sqrt.rn.f32", sum, s);
                return if op == Normalize {
                    a.iter().map(|&r| self.arith(BinOp::Div, s, r, len)).collect()
                } else {
                    Ok(vec![len])
                };
            }
            _ => {}
        }
        let mut out = vec![];
        for i in 0..self.m.lanes(ty).max(1) as usize {
            let x = lane(a, i);
            let arg = |k: usize| lane(&vals[k], i);
            let r = match op {
                Abs if s.is_int() && !s.is_signed() => x,
                Abs => self.op(class(s), &format!("abs.{}", suffix(s)), x),
                Min | Max => self.op(
                    class(s),
                    &format!("{}.{}", if op == Min { "min" } else { "max" }, suffix(s)),
                    format_args!("{x}, {}", arg(1)),
                ),
                Clamp => {
                    let lo =
                        self.op(class(s), &format!("max.{}", suffix(s)), format_args!("{x}, {}", arg(1)));
                    self.op(class(s), &format!("min.{}", suffix(s)), format_args!("{lo}, {}", arg(2)))
                }
                Fma if s.is_int() => self.op(
                    class(s), &format!("mad.lo.{}", suffix(s)), format_args!("{x}, {}, {}", arg(1), arg(2)),
                ),
                Fma => self.op(
                    class(s),
                    &format!("fma.rn.{}", suffix(s)),
                    format_args!("{x}, {}, {}", arg(1), arg(2)),
                ),
                Floor | Ceil | Trunc | Round => self.float_unary(
                    match op {
                        Floor => "cvt.rmi.f32.f32",
                        Ceil => "cvt.rpi.f32.f32",
                        Trunc => "cvt.rzi.f32.f32",
                        _ => "cvt.rni.f32.f32",
                    },
                    x,
                    s,
                ),
                Sqrt | InverseSqrt | Exp2 | Log2 | Cos | Sin | Tanh => self.float_unary(
                    match op {
                        Sqrt => "sqrt.rn.f32",
                        InverseSqrt => "rsqrt.approx.f32",
                        Exp2 => "ex2.approx.f32",
                        Log2 => "lg2.approx.f32",
                        Cos => "cos.approx.f32",
                        Sin => "sin.approx.f32",
                        _ => "tanh.approx.f32",
                    },
                    x,
                    s,
                ),
                Exp | Log | Pow => {
                    let x = self.convert(x, s, F32);
                    let result = if op == Exp {
                        let k = self.number(F32, std::f32::consts::LOG2_E);
                        let t = self.arith(BinOp::Mul, F32, x, k)?;
                        self.op(Class::Float, "ex2.approx.f32", t)
                    } else {
                        let log = self.op(Class::Float, "lg2.approx.f32", x);
                        let k = if op == Log {
                            self.number(F32, std::f32::consts::LN_2)
                        } else {
                            self.convert(arg(1), s, F32)
                        };
                        let y = self.arith(BinOp::Mul, F32, log, k)?;
                        if op == Pow {
                            self.op(Class::Float, "ex2.approx.f32", y)
                        } else {
                            y
                        }
                    };
                    self.convert(result, F32, s)
                }
                Sign | Step => {
                    let zero = self.number(s, 0.0);
                    let one = self.number(s, 1.0);
                    if op == Step {
                        let below = self.arith(BinOp::Lt, s, arg(1), x)?;
                        self.select(below, zero, one)
                    } else {
                        let pos = self.arith(BinOp::Gt, s, x, zero)?;
                        let gt = self.select(pos, one, zero);
                        if s.is_int() && !s.is_signed() {
                            gt
                        } else {
                            let neg = self.arith(BinOp::Lt, s, x, zero)?;
                            let minus = self.number(s, -1.0);
                            self.select(neg, minus, gt)
                        }
                    }
                }
                _ => return Err(format!("unsupported PTX builtin {op:?}")),
            };
            out.push(self.convert(r, s, result_scalar));
        }
        Ok(out)
    }
    fn float_unary(&mut self, op: &str, x: Reg, s: IrScalar) -> Reg {
        let x = self.convert(x, s, F32);
        let y = self.op(Class::Float, op, x);
        self.convert(y, F32, s)
    }
    /// A statement `atomic_add/min/max` whose old value nobody reads: `red.*`.
    fn try_emit_red(&mut self, id: ExprId) -> Result<bool> {
        let ExprKind::Builtin(op @ (Builtin::AtomicAdd | Builtin::AtomicMin | Builtin::AtomicMax), args) =
            &self.f.exprs[id as usize].kind
        else {
            return Ok(false);
        };
        let (op, args) = (*op, args.clone());
        let s = self.scalar(self.f.ty_of(id))?;
        let legal = match op {
            Builtin::AtomicAdd => matches!(s, U32 | I32 | U64 | F32),
            _ => matches!(s, U32 | I32 | U64 | I64),
        };
        if !legal {
            return Ok(false);
        }
        let Place::Mem(space @ ("global" | "shared"), base, disp, _) = self.place(args[0])? else {
            return Err("PTX atomics require a storage or workgroup element".into());
        };
        let addr = self.materialize_mem(base, disp);
        let val = self.value(args[1])?[0];
        let kind = match op {
            Builtin::AtomicAdd => "add",
            Builtin::AtomicMin => "min",
            _ => "max",
        };
        self.inst(&format!("red.{space}.{kind}.{}", suffix(s)), format_args!("[{addr}], {val}"));
        Ok(true)
    }

    fn is_builtin(&self, id: ExprId, op: Builtin) -> bool {
        matches!(&self.f.exprs[id as usize].kind, ExprKind::Builtin(b, _) if *b == op)
    }

    /// `local_id().x` (tid.x), directly or through a never-reassigned local.
    fn is_local_x(&self, id: ExprId) -> bool {
        match &self.f.exprs[id as usize].kind {
            ExprKind::Convert(e) => self.is_local_x(*e),
            ExprKind::Local(l) => self.local_x.get(*l as usize).copied().unwrap_or(false),
            ExprKind::Field(b, 0) => self.is_builtin(*b, Builtin::LocalId),
            ExprKind::Swizzle(b, c, 1) => c[0] == 0 && self.is_builtin(*b, Builtin::LocalId),
            _ => false,
        }
    }

    /// The same value in all 32 lanes of a warp (given workgroup.x % 32 == 0).
    fn uniform(&self, id: ExprId) -> bool {
        use Builtin::*;
        let lit = |e: ExprId| literal_index(self.f, e);
        match &self.f.exprs[id as usize].kind {
            ExprKind::Lit(_) => true,
            ExprKind::Global(g) => matches!(
                self.m.globals[*g as usize].kind,
                IrGlobalKind::Io(IrIo::Uniform) | IrGlobalKind::IterCounter
            ),
            ExprKind::Local(l) => self.uniform_locals.get(*l as usize).copied().unwrap_or(false),
            ExprKind::Field(b, k) if self.is_builtin(*b, LocalId) || self.is_builtin(*b, GlobalId) => *k != 0,
            ExprKind::Swizzle(b, c, n) if self.is_builtin(*b, LocalId) || self.is_builtin(*b, GlobalId) => {
                c[..*n as usize].iter().all(|&k| k != 0)
            }
            ExprKind::Field(e, _) | ExprKind::Swizzle(e, _, _) => self.uniform(*e),
            ExprKind::Unary(_, e) | ExprKind::Convert(e) | ExprKind::Bitcast(e) => self.uniform(*e),
            ExprKind::Binary(op, a, b) if self.is_local_x(*a) => match (op, lit(*b)) {
                (BinOp::Shr, Some(k)) => k >= 5,
                (BinOp::Div, Some(k)) => k > 0 && k % 32 == 0,
                (BinOp::Lt | BinOp::Ge, Some(k)) => k % 32 == 0,
                (BinOp::Le | BinOp::Gt, Some(k)) => k % 32 == 31,
                _ => false,
            },
            ExprKind::Binary(_, a, b) => self.uniform(*a) && self.uniform(*b),
            ExprKind::Construct(args) => args.iter().all(|&e| self.uniform(e)),
            ExprKind::Select(c, a, b) => self.uniform(*c) && self.uniform(*a) && self.uniform(*b),
            ExprKind::Builtin(GroupId | GroupCount | SubgroupSize | SubgroupId, _) => true,
            // Full-warp reductions and votes: evaluated where the warp is converged
            // (a divergent site has already cleared `full_warp` and the local).
            ExprKind::Builtin(SubgroupAdd | SubgroupMin | SubgroupMax | SubgroupBallot | SubgroupAny | SubgroupAll
                | SubgroupFirst, _) => true,
            ExprKind::Builtin(
                Abs | Min | Max | Clamp | Fma | Floor | Ceil | Round | Trunc | Sign | Exp | Exp2 | Log2 | Sqrt
                | InverseSqrt | Pow | PopCount | MulHi | ExtractBits,
                args,
            ) => args.iter().all(|&e| self.uniform(e)),
            _ => false,
        }
    }

    fn root_local(&self, mut id: ExprId) -> Option<LocalId> {
        loop {
            match &self.f.exprs[id as usize].kind {
                ExprKind::Local(l) => return Some(*l),
                ExprKind::Field(b, _) | ExprKind::Swizzle(b, _, _) | ExprKind::Index(b, _) | ExprKind::Deref(b)
                | ExprKind::AddrOf(b) => id = *b,
                _ => return None,
            }
        }
    }

    fn place_uniform(&self, mut id: ExprId) -> bool {
        loop {
            match &self.f.exprs[id as usize].kind {
                ExprKind::Index(b, i) => {
                    if !self.uniform(*i) {
                        return false;
                    }
                    id = *b;
                }
                ExprKind::Field(b, _) | ExprKind::Swizzle(b, _, _) | ExprKind::Deref(b) | ExprKind::AddrOf(b) => id = *b,
                _ => return true,
            }
        }
    }

    fn mark_varying(&mut self, l: LocalId, changed: &mut bool) {
        if let Some(u) = self.uniform_locals.get_mut(l as usize) {
            if *u {
                *u = false;
                *changed = true;
            }
        }
    }

    /// One pass of the warp-convergence transfer function codegen applies: `u` is
    /// "every lane of the warp runs here". Returns the state after `stmts`.
    fn warp_walk(&mut self, stmts: &[Stmt], mut u: bool, changed: &mut bool) -> bool {
        for s in stmts {
            match s {
                Stmt::Local(l, e) => {
                    if !(u && (*e == NO_EXPR || self.uniform(*e))) {
                        self.mark_varying(*l, changed);
                    }
                }
                Stmt::Assign(p, e) | Stmt::CompoundAssign(p, _, e) => {
                    if let Some(l) = self.root_local(*p) {
                        if !(u && self.uniform(*e) && self.place_uniform(*p)) {
                            self.mark_varying(l, changed);
                        }
                    }
                }
                Stmt::If(c, a, b) => {
                    let cu = u && self.uniform(*c);
                    let ua = self.warp_walk(a, cu, changed);
                    let ub = self.warp_walk(b, cu, changed);
                    u = if cu { ua && ub } else { u && !has_escape(a, 0) && !has_escape(b, 0) };
                }
                Stmt::For(l, a, b, body) => {
                    let bu = u && self.uniform(*a) && self.uniform(*b);
                    u = self.warp_loop(s, Some(*l), bu, body, u, changed);
                }
                Stmt::Loop(body) => u = self.warp_loop(s, None, u, body, u, changed),
                _ => {}
            }
        }
        u
    }

    /// A loop body starts converged only if no lane leaves it divergently (else the
    /// next iteration runs on fewer lanes); after it the lanes reconverge unless one
    /// returned divergently.
    fn warp_loop(&mut self, s: &Stmt, var: Option<LocalId>, mut bu: bool, body: &[Stmt], u: bool, changed: &mut bool) -> bool {
        loop {
            if let (Some(l), false) = (var, bu) {
                self.mark_varying(l, changed);
            }
            let end = self.warp_walk(body, bu, changed);
            if bu && !end {
                bu = false;
                continue;
            }
            break;
        }
        self.loop_entry.insert(s as *const Stmt, bu);
        u && (bu || !has_return(body))
    }

    fn warp_flow(&mut self) {
        let n = self.f.locals.len();
        self.uniform_locals = vec![true; n];
        self.local_x = vec![false; n];
        self.full_warp = self.layout.workgroup[0] % 32 == 0;
        if !self.full_warp {
            return;
        }
        // Locals initialized to tid.x once and never written again.
        fn scan(stmts: &[Stmt], init: &mut Vec<(LocalId, ExprId)>, written: &mut Vec<ExprId>, vars: &mut Vec<LocalId>) {
            for s in stmts {
                match s {
                    Stmt::Local(l, e) => init.push((*l, *e)),
                    Stmt::Assign(p, _) | Stmt::CompoundAssign(p, _, _) => written.push(*p),
                    Stmt::If(_, a, b) => {
                        scan(a, init, written, vars);
                        scan(b, init, written, vars);
                    }
                    Stmt::For(l, _, _, body) => {
                        vars.push(*l);
                        scan(body, init, written, vars);
                    }
                    Stmt::Loop(body) => scan(body, init, written, vars),
                    _ => {}
                }
            }
        }
        let (mut init, mut written, mut vars) = (vec![], vec![], vec![]);
        scan(&self.f.body, &mut init, &mut written, &mut vars);
        let mut count = vec![0u32; n];
        for &(l, _) in &init {
            count[l as usize] += 1;
        }
        for &p in &written {
            if let Some(l) = self.root_local(p) {
                count[l as usize] += 2;
            }
        }
        for &l in &vars {
            count[l as usize] += 2;
        }
        for &(l, e) in &init {
            if count[l as usize] == 1 && e != NO_EXPR && self.is_local_x(e) {
                self.local_x[l as usize] = true;
            }
        }
        let f = self.f;
        let body = f.body.as_slice();
        loop {
            let mut changed = false;
            self.loop_entry.clear();
            self.warp_walk(body, true, &mut changed);
            if !changed {
                break;
            }
        }
    }

    fn stmts(&mut self, stmts: &[Stmt]) -> Result<()> {
        for s in stmts {
            match s {
                Stmt::Local(l, e) => {
                    let p = self.locals[*l as usize].clone();
                    let v = if *e == NO_EXPR || matches!(self.f.exprs[*e as usize].kind, ExprKind::Error) {
                        self.zero(self.f.locals[*l as usize].ty)?
                    } else {
                        self.value(*e)?
                    };
                    self.store(&p, &v)?;
                }
                Stmt::Assign(a, b) => {
                    let p = self.place(*a)?;
                    let v = self.value(*b)?;
                    self.store(&p, &v)?;
                }
                Stmt::CompoundAssign(a, op, b) => {
                    let p = self.place(*a)?;
                    let x = self.load(&p)?;
                    let v = if let (BinOp::Add, 1, Some((dot, [a, b]))) = (op, x.len(), self.dot_args(*b)) {
                        let a = self.value(a)?[0];
                        let b = self.value(b)?[0];
                        vec![self.dp4a(dot, a, b, x[0])]
                    } else {
                        let y = self.value(*b)?;
                        let s = self.scalar(self.f.ty_of(*a))?;
                        x.iter()
                            .enumerate()
                            .map(|(i, &r)| self.arith(*op, s, r, lane(&y, i)))
                            .collect::<Result<_>>()?
                    };
                    self.store(&p, &v)?;
                }
                Stmt::Expr(e) => {
                    if !self.try_emit_red(*e)? {
                        self.value(*e)?;
                    }
                }
                Stmt::If(c, a, b) => {
                    let cond = self.value(*c)?[0];
                    let prior = self.full_warp;
                    let cu = prior && self.uniform(*c);
                    let end = self.label();
                    let no = if b.is_empty() { end } else { self.label() };
                    self.branch(cond, false, no);
                    self.full_warp = cu;
                    self.stmts(a)?;
                    let ua = self.full_warp;
                    self.full_warp = cu;
                    if !b.is_empty() {
                        self.jump(end);
                        self.mark(no);
                        self.stmts(b)?;
                    }
                    let ub = self.full_warp;
                    self.full_warp =
                        if cu { ua && ub } else { prior && !has_escape(a, 0) && !has_escape(b, 0) };
                    self.mark(end);
                }
                Stmt::For(l, a, b, body) => {
                    let start = self.value(*a)?[0];
                    let end_val = self.value(*b)?[0];
                    let ls = self.scalar(self.f.locals[*l as usize].ty)?;
                    let bound = self.op(class(ls), &format!("mov.{}", class(ls).name().1), end_val);
                    let Place::Regs(v) = &self.locals[*l as usize] else {
                        return Err("invalid PTX loop variable".into());
                    };
                    let var = v[0];
                    self.copy(var, start);
                    let head = self.label();
                    let next = self.label();
                    let end = self.label();
                    self.mark(head);
                    let done = self.op(Class::Pred, &format!("setp.ge.{}", suffix(ls)), format_args!("{var}, {bound}"));
                    self.branch(done, true, end);
                    self.loops.push((end, next));
                    let prior = self.full_warp;
                    let bu = self.loop_entry.get(&(s as *const Stmt)).copied().unwrap_or(false);
                    self.full_warp = bu;
                    self.stmts(body)?;
                    self.full_warp = prior && (bu || !has_return(body));
                    self.loops.pop();
                    self.mark(next);
                    self.inst(&format!("add.{}", suffix(ls)), format_args!("{var}, {var}, 1"));
                    self.jump(head);
                    self.mark(end);
                }
                Stmt::Loop(body) => {
                    let head = self.label();
                    let end = self.label();
                    self.mark(head);
                    self.loops.push((end, head));
                    let prior = self.full_warp;
                    let bu = self.loop_entry.get(&(s as *const Stmt)).copied().unwrap_or(false);
                    self.full_warp = bu;
                    self.stmts(body)?;
                    self.full_warp = prior && (bu || !has_return(body));
                    self.loops.pop();
                    self.jump(head);
                    self.mark(end);
                }
                Stmt::Break | Stmt::Continue => {
                    let &(end, next) = self.loops.last().ok_or("PTX loop control outside a loop")?;
                    self.jump(if matches!(s, Stmt::Break) { end } else { next });
                }
                Stmt::Return(NO_EXPR) => self.body.push_str("    ret;\n"),
                Stmt::Return(_) | Stmt::Discard => return Err("unsupported compute entry terminator".into()),
            }
        }
        Ok(())
    }
}

fn lane(v: &[Reg], i: usize) -> Reg {
    if v.len() == 1 {
        v[0]
    } else {
        v[i]
    }
}

pub fn ir_to_ptx(m: &IrModule, entry: FuncId, layout: &ComputeLayout, arch: PtxArch) -> Result<String> {
    if !layout.cooperative_matrices.is_empty() {
        validate_cooperative_workgroup(layout.workgroup, "PTX cooperative matrices require")?;
        if layout.cooperative_matrices.iter().any(|cm| cm.scalar == CooperativeScalar::F32 && cm.usage != CooperativeUse::Accumulator) {
            return Err("PTX Tensor Core MMA does not support f32 matrix_a/matrix_b operands; use shader.tf32, f16, or bf16".into());
        }
    }
    let f = m.functions.get(entry as usize).ok_or("invalid PTX entry")?;
    if layout.target != ComputeTarget::Ptx || f.ret != TY_VOID || !f.params.is_empty() {
        return Err("PTX needs a parameterless void compute entry and a PTX layout".into());
    }
    let mut p = Ptx {
        m,
        f,
        layout,
        arch,
        counts: [0; 6],
        locals: vec![],
        globals: vec![],
        declarations: String::new(),
        body: String::new(),
        labels: 0,
        loops: vec![],
        uniform_locals: vec![],
        local_x: vec![],
        loop_entry: Default::default(),
        full_warp: false,
    };
    p.prologue()?;
    p.warp_flow();
    p.stmts(&f.body)?;
    let mut out =
        format!(".version {}\n.target {}\n.address_size 64\n", arch.ptx_version(), arch.target_str());
    if layout.dynamic_shared_bytes > 0 {
        out.push_str(".extern .shared .align 16 .b8 _mp_dyn_smem[];\n");
    }
    let param = if layout.push_size == 0 {
        String::new()
    } else {
        format!(".param .align 16 .b8 _mp_params[{}]", layout.push_size)
    };
    let [x, y, z] = layout.workgroup;
    writeln!(out, ".visible .entry kernel_main({param})\n.reqntid {x}, {y}, {z}").unwrap();
    if layout.min_blocks_per_sm > 0 {
        writeln!(out, ".minnctapersm {}", layout.min_blocks_per_sm).unwrap();
    }
    out.push_str("{\n");
    out.push_str(&p.declarations);
    for c in [Class::Pred, Class::Bits, Class::Wide, Class::Float, Class::Half, Class::Byte] {
        let n = p.counts[c as usize];
        if n > 0 {
            let (name, ty) = c.name();
            writeln!(out, "    .reg .{ty} %{name}<{n}>;").unwrap();
        }
    }
    out.push_str(&p.body);
    out.push_str("    ret;\n}\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_locals_and_empty_constructors_use_typed_zero() {
        let mut m = IrModule::new();
        let vec4 = m.vec_ty(4, F32);
        for (ty, empty_constructor) in [(TY_F32, false), (vec4, false), (vec4, true)] {
            let mut f = IrFunction::new("main".into(), TY_VOID);
            let local = f.local(makepad_live_id::LiveId(1), 0, ty, true, LocalKind::Temp);
            let init = if empty_constructor { f.expr(ExprKind::Construct(vec![]), ty) } else { NO_EXPR };
            f.body.push(Stmt::Local(local, init));
            m.functions.clear();
            m.functions.push(f);
            let entry = build_compute_entry(&mut m, 0);
            crate::shader_ir_inline::inline_entry(&mut m, entry, 100).unwrap();
            let layout = compute_target_layout(&m, ComputeTarget::Ptx).unwrap();
            let ptx = ir_to_ptx(&m, entry, &layout, PtxArch::Sm80).unwrap();
            let moves = || ptx.lines().map(str::trim).filter(|line| line.starts_with("mov.f32 "));
            assert!(moves().any(|line| line.ends_with(", 0f00000000;")), "missing f32 zero for type {ty}");
            assert!(moves().all(|line| !line.ends_with(", 0;")), "integer zero in f32 move for type {ty}");
        }
    }

    #[test]
    fn ptx_empty_params_and_shared_boundary() {
        let mut m = IrModule::new();
        let body = IrFunction::new("main".into(), TY_VOID);
        m.functions.push(body);
        let entry = build_compute_entry(&mut m, 0);
        crate::shader_ir_inline::inline_entry(&mut m, entry, 100).unwrap();
        m.min_blocks_per_sm = 2;
        for (len, dynamic) in [(12288, 0), (12289, 49156)] {
            m.globals.clear();
            let ty = m.ty(IrTy::Array(TY_F32, len));
            m.global(IrGlobalKind::Io(IrIo::Workgroup), makepad_live_id::LiveId(1), ty);
            let layout = compute_target_layout(&m, ComputeTarget::Ptx).unwrap();
            assert_eq!(layout.dynamic_shared_bytes, dynamic);
            let ptx = ir_to_ptx(&m, entry, &layout, PtxArch::Sm80).unwrap();
            assert!(ptx.contains("kernel_main()") && ptx.contains(".minnctapersm 2"));
            assert_eq!(ptx.contains(".extern .shared"), dynamic != 0);
        }
    }
}
