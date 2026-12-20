//! Shader IR → structured MIR: one inlined, parameterless compute entry and its
//! `ComputeLayout` become SASS instructions over virtual registers.
//!
//! The semantics follow the PTX backend (`shader_ir_ptx.rs`) operation by operation, so the
//! two can be compared bit for bit: buffer addresses and params come from the parameter block
//! (`c[0x0][param_cbank_offset + slot.offset]`), workgroup arrays are laid out in global order
//! with `align.max(16)`, integer division by zero (and `i32::MIN / -1`) divides by 1, float
//! division and `sqrt` round correctly (`div.rn`/`sqrt.rn`), `exp2`/`log2`/`inverseSqrt`
//! take the driver's non-flushing `ex2`/`lg2`/`rsqrt.approx` sequences, and a subgroup
//! reduction of a full warp is the butterfly over 16, 8, 4, 2, 1.
//!
//! Booleans are 0/1 registers; a predicate is made right before the instruction that reads
//! it. Narrow integers (8 and 16 bits) live sign- or zero-extended in 32-bit registers.

use crate::gfx::{DrawIo, Interp, IoLane, Stage};
use crate::isa::*;
use crate::mir::*;
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_compute::{ComputeLayout, ComputeSlotKind};
use IrScalar::*;

mod wide;

type Value = Vec<VRef>;
type R<T> = Result<T, String>;

#[derive(Clone, Copy)]
struct QuantFloat {
    width: u32,
    mantissa: u32,
    bias: u32,
    has_nan: bool,
}

const E4M3FN: QuantFloat = QuantFloat { width: 8, mantissa: 3, bias: 7, has_nan: true };
const E2M1: QuantFloat = QuantFloat { width: 4, mantissa: 1, bias: 1, has_nan: false };

#[derive(Clone, Copy)]
struct Tile {
    cm: CooperativeMatrix,
    rows: u32,
    cols: u32,
    words: u32,
}

impl Tile {
    fn new(cm: CooperativeMatrix) -> R<Self> {
        use CooperativeScalar as S;
        use CooperativeUse::*;
        let (rows, cols) = match (cm.usage, cm.scalar) {
            (A, S::F16 | S::BF16) => (16, 16),
            (B, S::F16 | S::BF16) => (16, 8),
            (A, S::I8) if cm.cols == 16 => (16, 16),
            (B, S::I8) if cm.rows == 16 => (16, 8),
            (A, S::I8 | S::F8E4M3 | S::F8E5M2) => (16, 32),
            (B, S::I8 | S::F8E4M3 | S::F8E5M2) => (32, 8),
            (A, S::F4E2M1) => (16, 64),
            (B, S::F4E2M1) => (64, 8),
            (Accumulator, S::F32 | S::F16 | S::BF16 | S::I32) => (16, 8),
            _ => return Err(format!("unsupported SM120 cooperative matrix {cm:?}")),
        };
        if cm.rows == 0 || cm.cols == 0 || cm.rows % rows != 0 || cm.cols % cols != 0 {
            return Err(format!("unsupported SM120 cooperative matrix shape {cm:?}"));
        }
        Ok(Self { cm, rows, cols, words: rows * cols * cm.scalar.bits() / 1024 })
    }
    fn count(self) -> usize {
        (self.cm.rows / self.rows * (self.cm.cols / self.cols) * self.words) as usize
    }
    fn start(self, r: u32, c: u32) -> usize {
        ((r * (self.cm.cols / self.cols) + c) * self.words) as usize
    }
}

pub(crate) fn validate_tile(cm: CooperativeMatrix) -> R<()> {
    Tile::new(cm).map(|_| ())
}

// Base is in bytes. Stride counts backing-array elements, which can differ in size
// from the matrix components. Global addresses retain the full product.
#[derive(Clone, Copy)]
struct TileMemory {
    global: bool,
    base: VRef,
    offset: i32,
    stride: VRef,
    elem_bytes: u32,
    col_major: bool,
    swizzle32: bool,
}

/// Where a value lives.
#[derive(Clone, Debug)]
enum Place {
    /// Registers, one per flattened 32-bit component.
    Regs(Vec<VRef>),
    /// Global memory at the 64-bit address `base` (a register pair) plus `off`.
    Global { base: VRef, off: i64, ty: TyId },
    /// Shared memory at the 32-bit window address `base` plus `off`.
    Shared { base: VRef, off: i64, ty: TyId },
    /// A swizzle's components.
    Parts(Vec<Place>),
    /// A runtime selection from equally sized register tuples.
    Indexed { regs: Value, index: VRef, words: usize },
}

impl Place {
    /// Project a field or component before selecting a runtime array element.
    fn register_slice(self, at: usize, n: usize) -> R<Self> {
        match self {
            Self::Regs(v) => Ok(Self::Regs(v.get(at..at + n).ok_or("SASS register index out of bounds")?.to_vec())),
            Self::Indexed { regs, index, words } if at + n <= words && n != 0 => {
                let regs = regs.chunks_exact(words).flat_map(|item| item[at..at + n].iter().copied()).collect();
                Ok(Self::Indexed { regs, index, words: n })
            }
            _ => Err("invalid SASS register field".into()),
        }
    }
}

struct Lower<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    layout: &'a ComputeLayout,
    isa: &'a dyn SassIsa,
    out: MirFunc,
    stack: Vec<Vec<MNode>>,
    /// The value of a virtual register only ever set by one `MOV` of an immediate.
    konst: Vec<Option<u32>>,
    special: [Option<VRef>; 9],
    special_reads: Vec<MNode>,
    facts: Vec<LocalFacts>,
    expr_uses: Vec<u32>,
    locals: Vec<Place>,
    globals: Vec<Option<Place>>,
    /// Set for a draw stage (`lower_stage`); a compute kernel has none.
    stage: Option<StageCx<'a>>,
}

/// What lowering a draw stage adds to the function being built.
struct StageCx<'a> {
    stage: Stage,
    io: &'a DrawIo,
    kills: bool,
    /// Vertex: the attribute words written as the program's last act, the registers that
    /// hold them meanwhile, and whether a register holds an explicit `f16` lane (widened to
    /// its f32 word as it is written).
    stores: Vec<(u16, VRef, bool)>,
    /// Fragment: the output lanes by address (`16 * target + 4 * lane`), their registers, and
    /// whether a register holds an explicit `f16` lane.
    outputs: Vec<(u16, VRef, bool)>,
    /// Fragment: the fragment's clip w (the reciprocal of the interpolated 1/w), once a
    /// perspective lane was read.
    w: Option<VRef>,
    pins: Vec<(u32, u8)>,
}

/// A lowered draw stage: its machine IR, the registers `compile_mir_pinned` must hold at
/// fixed hardware registers (a fragment program's outputs), and whether it can kill.
pub struct StageMir {
    pub mir: MirFunc,
    pub pins: Vec<(u32, u8)>,
    pub kills: bool,
}

/// Lowers the inlined entry `entry` of `m`.
pub fn lower(m: &IrModule, entry: FuncId, layout: &ComputeLayout, isa: &dyn SassIsa) -> R<MirFunc> {
    Ok(lower_with(m, entry, layout, isa, None)?.0)
}

/// Lowers the inlined vertex or fragment entry `entry` of `m`, its globals placed by `io`.
/// Everything but the places is `lower` itself: the same expressions, statements and facts.
pub fn lower_stage(m: &IrModule, entry: FuncId, stage: Stage, io: &DrawIo, isa: &dyn SassIsa) -> R<StageMir> {
    let layout = ComputeLayout::default();
    let cx = StageCx { stage, io, kills: false, stores: Vec::new(), outputs: Vec::new(), w: None, pins: Vec::new() };
    let (mut mir, cx) = lower_with(m, entry, &layout, isa, Some(cx))?;
    let slots = crate::cf_reconv::MAX_CONV_DEPTH;
    if exceeds_depth(&mir.body, slots) {
        let body = std::mem::take(&mut mir.body);
        mir.body = split_branches(&mut mir, body, slots, None);
    }
    let cx = cx.ok_or("a stage lost its context")?;
    Ok(StageMir { mir, pins: cx.pins, kills: cx.kills })
}

fn exceeds_depth(nodes: &[MNode], slots: usize) -> bool {
    nodes.iter().any(|node| match node {
        MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. }
        | MNode::Loop { body: then_, cont: else_ } =>
            slots == 0 || exceeds_depth(then_, slots - 1) || exceeds_depth(else_, slots - 1),
        _ => false,
    })
}

/// Inlined draw functions can nest more branches than there are reconvergence
/// barriers. Save the choice per lane, then run each arm in a separate region.
/// A nested choice starts with both arms disabled for lanes outside its parent.
/// Never replay a condition, speculate an arm, or move a loop escape out of its loop.
fn split_branches(mir: &mut MirFunc, nodes: Vec<MNode>, slots: usize, active: Option<VRef>) -> Vec<MNode> {
    fn flag(dst: VRef, enabled: bool) -> MNode {
        let mut i = Inst::new(Opc::Mov);
        i.d = Some(dst);
        i.b = if enabled { Src::Imm(1) } else { Src::Zero };
        MNode::Inst(i)
    }
    let flush = |out: &mut Vec<MNode>, pending: &mut Vec<MNode>| {
        if pending.is_empty() { return; }
        if let Some(cond) = active {
            out.push(MNode::If { cond, then_: std::mem::take(pending), else_: vec![] });
        } else {
            out.append(pending);
        }
    };
    let available = slots.saturating_sub(usize::from(active.is_some()));
    let mut out = Vec::new();
    let mut pending = Vec::new();
    for mut node in nodes {
        if available > 0 && exceeds_depth(std::slice::from_ref(&node), available) {
            match &mut node {
                MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => {
                    let mut arms = Vec::new();
                    for arm in [then_, else_] {
                        if arm.is_empty() { continue; }
                        let cond = VRef { v: mir.vreg(1), c: 0 };
                        out.push(flag(cond, false));
                        arms.push((cond, std::mem::replace(arm, vec![flag(cond, true)])));
                    }
                    pending.push(node);
                    flush(&mut out, &mut pending);
                    for (cond, arm) in arms {
                        out.extend(split_branches(mir, arm, slots, Some(cond)));
                    }
                    continue;
                }
                MNode::Loop { body, cont } => {
                    for arm in [body, cont] {
                        *arm = split_branches(mir, std::mem::take(arm), available - 1, None);
                    }
                }
                _ => {}
            }
        }
        pending.push(node);
    }
    flush(&mut out, &mut pending);
    out
}

fn lower_with<'a>(m: &'a IrModule, entry: FuncId, layout: &'a ComputeLayout, isa: &'a dyn SassIsa, stage: Option<StageCx<'a>>) -> R<(MirFunc, Option<StageCx<'a>>)> {
    let f = m.functions.get(entry as usize).ok_or("invalid SASS entry")?;
    if f.ret != TY_VOID || !f.params.is_empty() {
        return Err("SASS needs a parameterless void compute entry".into());
    }
    let mut expr_uses = vec![0; f.exprs.len()];
    let mut roots = vec![f.body.as_slice()];
    let mut ids = Vec::new();
    while let Some(block) = roots.pop() {
        for stmt in block {
            match stmt {
                Stmt::Local(_, e) | Stmt::Expr(e) | Stmt::Return(e) => ids.push(*e),
                Stmt::Assign(a,b) | Stmt::CompoundAssign(a,_,b) => ids.extend([*a,*b]),
                Stmt::If(c,yes,no) => { ids.push(*c); roots.extend([yes.as_slice(),no.as_slice()]); }
                Stmt::For(_,start,end,body) => { ids.extend([*start,*end]); roots.push(body); }
                Stmt::Loop(body) => roots.push(body),
                Stmt::Break | Stmt::Continue | Stmt::Discard => {}
            }
        }
    }
    while let Some(id) = ids.pop() {
        if id == NO_EXPR { continue; }
        let count = &mut expr_uses[id as usize];
        *count += 1;
        if *count == 1 { expr_children(&f.exprs[id as usize].kind, &mut ids); }
    }
    let mut l = Lower {
        m,
        f,
        layout,
        isa,
        out: MirFunc { relax_half_roundtrip: !m.precise, ..Default::default() },
        stack: vec![Vec::new()],
        konst: Vec::new(),
        locals: Vec::new(),
        globals: Vec::new(),
        special: [None; 9],
        special_reads: Vec::new(),
        facts: analyze_locals(f),
        expr_uses,
        stage,
    };
    if l.stage.is_some() {
        l.stage_prologue()?;
    } else {
        l.prologue()?;
    }
    l.stmts(&f.body)?;
    l.stage_epilogue()?;
    l.special_reads.append(l.stack.last_mut().unwrap());
    l.out.body = l.special_reads;
    Ok((l.out, l.stage))
}

fn lane(v: &[VRef], i: usize) -> VRef {
    if v.len() == 1 {
        v[0]
    } else {
        v[i]
    }
}

#[derive(Clone, Copy, Default)]
struct LocalFacts {
    immutable: bool,
    konst: Option<u32>,
    align_tz: u32,
    lane_span: Option<(u32, u32)>,
    offset_from: Option<(VRef, u32)>,
    range: Option<(u32, u32)>,
    addressed: bool,
}

fn local_root(f: &IrFunction, mut e: ExprId) -> Option<LocalId> {
    loop {
        match f.exprs[e as usize].kind {
            ExprKind::Local(l) => return Some(l),
            ExprKind::Field(x, _) | ExprKind::Swizzle(x, ..) | ExprKind::Index(x, _) => e = x,
            _ => return None,
        }
    }
}

fn analyze_locals(f: &IrFunction) -> Vec<LocalFacts> {
    let mut facts = vec![LocalFacts { immutable: true, ..Default::default() }; f.locals.len()];
    let mut declared = vec![false; f.locals.len()];
    for e in &f.exprs {
        if let ExprKind::AddrOf(x) = e.kind {
            if let Some(l) = local_root(f, x) {
                facts[l as usize].immutable = false;
                facts[l as usize].addressed = true;
            }
        }
    }
    let mut todo = vec![f.body.as_slice()];
    while let Some(block) = todo.pop() {
        for stmt in block {
            match stmt {
                Stmt::Local(l, e) => {
                    let k = *l as usize;
                    facts[k].immutable &= !declared[k] && *e != NO_EXPR;
                    declared[k] = true;
                }
                Stmt::Assign(x, _) | Stmt::CompoundAssign(x, _, _) => {
                    if let Some(l) = local_root(f, *x) {
                        facts[l as usize].immutable = false;
                    }
                }
                Stmt::For(l, _, _, body) => {
                    facts[*l as usize].immutable = false;
                    todo.push(body);
                }
                Stmt::If(_, a, b) => todo.extend([a.as_slice(), b.as_slice()]),
                Stmt::Loop(body) => todo.push(body),
                _ => {}
            }
        }
    }
    facts
}

impl Lower<'_> {
    /// Each lane starts at a multiple of scale, with lane IDs in 0..width.
    fn lane_span(&self, id: ExprId) -> Option<(u32, u32)> {
        let f = self.f;
        if f.ty_of(id) != TY_U32 {
            return None;
        }
        match &f.exprs[id as usize].kind {
            ExprKind::Local(l) => self.facts[*l as usize].lane_span,
            ExprKind::Builtin(Builtin::LocalIndex, _) => Some((self.layout.workgroup.into_iter().try_fold(1u32, u32::checked_mul)?, 1)),
            ExprKind::Swizzle(e, lanes, 1) if matches!(f.exprs[*e as usize].kind, ExprKind::Builtin(Builtin::LocalId, _)) => {
                Some((*self.layout.workgroup.get(lanes[0] as usize)?, 1))
            }
            ExprKind::Binary(BinOp::Mul, a, b) => {
                let ((w, scale), n) =
                    self.lane_span(*a).zip(self.expr_facts(*b).0).or_else(|| self.lane_span(*b).zip(self.expr_facts(*a).0))?;
                Some((w, scale.checked_mul(n)?))
            }
            _ => None,
        }
    }

    fn unsigned_range(&self, e: ExprId) -> Option<(u32, u32)> {
        if self.f.ty_of(e) != TY_U32 {
            return None;
        }
        if let Some(k) = self.expr_facts(e).0 {
            return Some((k, k));
        }
        if let Some((w, scale)) = self.lane_span(e) {
            return Some((0, w.checked_sub(1)?.checked_mul(scale)?));
        }
        match self.f.exprs[e as usize].kind {
            ExprKind::Local(l) => self.facts[l as usize].range,
            ExprKind::Binary(op, a, b) => {
                let (lo, hi) = self.unsigned_range(a).unwrap_or((0, u32::MAX));
                let (min, max) = self.unsigned_range(b).unwrap_or((0, u32::MAX));
                Some(match op {
                    BinOp::Add => (lo.checked_add(min)?, hi.checked_add(max)?),
                    BinOp::Sub => (lo.checked_sub(max)?, hi.checked_sub(min)?),
                    BinOp::Mul => (lo.checked_mul(min)?, hi.checked_mul(max)?),
                    BinOp::Shr if max < 32 => (lo >> max, hi >> min),
                    BinOp::BitAnd => (0, hi.min(max)),
                    BinOp::Div if min > 0 => (lo / max, hi / min),
                    BinOp::Rem if min > 0 => (0, hi.min(max - 1)),
                    _ => return None,
                })
            }
            _ => None,
        }
    }

    fn index_offset(&self, mut e: ExprId, stride: u32, mut off: i64, shared: bool) -> (ExprId, i64) {
        while let ExprKind::Binary(op @ (BinOp::Add | BinOp::Sub), a, b) = self.f.exprs[e as usize].kind {
            let (base, k) = if let Some(k) = self.expr_facts(b).0 {
                (a, k)
            } else if let Some(k) = self.expr_facts(a).0.filter(|_| op == BinOp::Add) {
                (b, k)
            } else {
                break;
            };
            let delta = if op == BinOp::Sub { -i64::from(k) } else { i64::from(k) };
            // Global addresses extend a 32-bit index before scaling. Folding must
            // preserve that extension when the source arithmetic wraps.
            if !shared {
                if self.f.ty_of(e) != TY_U32 {
                    break;
                }
                let (lo, hi) = self.unsigned_range(base).unwrap_or((0, u32::MAX));
                if (delta < 0 && lo < k) || (delta > 0 && hi > u32::MAX - k) {
                    break;
                }
            }
            let Some(sum) = delta.checked_mul(i64::from(stride)).and_then(|d| off.checked_add(d)) else { break };
            if !fits24(sum) {
                break;
            }
            e = base;
            off = sum;
        }
        (e, off)
    }

    /// Exact values and low zero bits of the 32-bit integer expressions used in addresses.
    fn expr_facts(&self, id: ExprId) -> (Option<u32>, u32) {
        use BinOp::*;
        let f = self.f;
        if !matches!(f.ty_of(id), TY_U32 | TY_I32 | TY_AINT) {
            return (None, 0);
        }
        let (value, align) = match &f.exprs[id as usize].kind {
            ExprKind::Lit(IrLit::U32(v)) => (Some(*v), 0),
            ExprKind::Lit(IrLit::I32(v)) => (Some(*v as u32), 0),
            ExprKind::Lit(IrLit::AbstractInt(v)) => (i32::try_from(*v).ok().map(|n| n as u32), 0),
            ExprKind::Local(l) => {
                let x = self.facts[*l as usize];
                (x.konst, x.align_tz)
            }
            ExprKind::Convert(e) => self.expr_facts(*e),
            ExprKind::Builtin(Builtin::SubgroupSize, args) if args.is_empty() => (Some(32), 0),
            ExprKind::Binary(op @ (Mul | Add | Sub | BitAnd | BitOr | BitXor | Shl | Shr | Div | Rem), a, b) => {
                let (x, ax) = self.expr_facts(*a);
                let (y, ay) = self.expr_facts(*b);
                let signed = f.ty_of(*a) != TY_U32;
                let v = x.zip(y).map(|(x, y)| match op {
                    Add => x.wrapping_add(y),
                    Sub => x.wrapping_sub(y),
                    Mul => x.wrapping_mul(y),
                    BitAnd => x & y,
                    BitOr => x | y,
                    BitXor => x ^ y,
                    Shl => x.checked_shl(y).unwrap_or(0),
                    Shr if signed => ((x as i32) >> y.min(31)) as u32,
                    Shr => x.checked_shr(y).unwrap_or(0),
                    Div | Rem => {
                        let d = if y == 0 || signed && x == 0x8000_0000 && y == u32::MAX { 1 } else { y };
                        match (op, signed) {
                            (Div, true) => ((x as i32) / (d as i32)) as u32,
                            (Div, false) => x / d,
                            (_, true) => ((x as i32) % (d as i32)) as u32,
                            _ => x % d,
                        }
                    }
                    _ => unreachable!(),
                });
                let align = match op {
                    Mul => (ax + ay).min(32),
                    Add | Sub | BitOr | BitXor => ax.min(ay),
                    Shl => (ax + y.unwrap_or(0).min(32)).min(32),
                    BitAnd => ax.max(ay),
                    _ => 0,
                };
                (v, align)
            }
            _ => (None, 0),
        };
        (value, value.map_or(align, u32::trailing_zeros))
    }
}

fn literal_index(f: &IrFunction, id: ExprId) -> Option<i64> {
    match f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::U32(x)) => Some(x as i64),
        ExprKind::Lit(IrLit::I32(x)) if x >= 0 => Some(x as i64),
        ExprKind::Lit(IrLit::AbstractInt(x)) if x >= 0 => Some(x),
        ExprKind::Convert(e) => literal_index(f, e),
        _ => None,
    }
}

pub fn half_bits(v: f32) -> u16 {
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
    let (mant, shift, base) = if exp < 113 { (mantissa | 0x800000, 126 - exp, 0) } else { (mantissa, 13, ((exp - 112) as u16) << 10) };
    let mid = 1u32 << (shift - 1);
    let rounded = (mant + mid - 1 + ((mant >> shift) & 1)) >> shift;
    sign | (base + rounded as u16)
}

/// Expands IEEE binary16 storage bits, including signed zero and subnormals.
pub fn half_float(word: u16) -> f32 {
    let sign = (word as u32 & 0x8000) << 16;
    let exp = (word >> 10) & 31;
    let frac = u32::from(word & 1023);
    let bits = match exp {
        0 if frac == 0 => 0,
        0 => {
            let shift = frac.leading_zeros() - 21;
            ((113 - shift) << 23) | (((frac << shift) & 1023) << 13)
        }
        31 => 0x7f80_0000 | (frac << 13),
        e => ((u32::from(e) + 112) << 23) | (frac << 13),
    };
    f32::from_bits(sign | bits)
}

/// Multiplier and correction for a non-power-of-two unsigned divisor.
fn magic_u32(d: u32) -> (u32, bool, u32) {
    let shift = d.ilog2();
    let power = 1u64 << (32 + shift);
    let (q, r) = (power / u64::from(d), power % u64::from(d));
    let add = u64::from(d) - r >= 1u64 << shift;
    let m = if add { 2 * q + (2 * r) / u64::from(d) } else { q };
    ((m + 1) as u32, add, shift)
}

/// Signed multiply-high magic for positive, non-power-of-two divisors.
fn magic_s32(d: u32) -> (i32, u32) {
    let d = u64::from(d);
    let sign = 1u64 << 31;
    let limit = sign - 1 - sign % d;
    let mut power = sign;
    loop {
        power *= 2;
        let delta = d - power % d;
        let q = power / limit;
        if q > delta || q == delta && power % limit != 0 {
            return ((power / d + 1) as i32, power.ilog2() - 32);
        }
    }
}

fn fits24(o: i64) -> bool {
    (-(1 << 23)..(1 << 23)).contains(&o)
}

impl<'a> Lower<'a> {
    // ---- building blocks ------------------------------------------------------------------

    fn node(&mut self, n: MNode) {
        self.stack.last_mut().expect("node stack").push(n);
    }
    fn emit(&mut self, i: MInst) {
        self.node(MNode::Inst(i));
    }
    fn new_v(&mut self, size: u8) -> u32 {
        self.konst.push(None);
        self.out.vreg(size)
    }
    fn r1(&mut self) -> VRef {
        VRef { v: self.new_v(1), c: 0 }
    }
    fn konst(&self, r: VRef) -> Option<u32> {
        if self.out.vsize[r.v as usize] == 1 {
            self.konst[r.v as usize]
        } else {
            None
        }
    }
    /// The `b` operand form of a register: an immediate when it holds a known constant.
    fn src(&self, r: VRef) -> Src<VRef> {
        match self.konst(r) {
            Some(0) => Src::Zero,
            Some(k) => Src::Imm(k),
            None => Src::Reg(r),
        }
    }
    fn def(&mut self, opc: Opc, a: Option<VRef>, b: Src<VRef>, c: Option<VRef>) -> VRef {
        let w = opc.widths().d;
        let d = if w == 1 { self.r1() } else { VRef { v: self.new_v(w), c: 0 } };
        let mut i = Inst::new(opc);
        i.d = Some(d);
        i.a = a;
        i.b = b;
        i.c = c;
        self.emit(i);
        d
    }
    fn imm(&mut self, bits: u32) -> VRef {
        let d = self.def(Opc::Mov, None, Src::Imm(bits), None);
        self.konst[d.v as usize] = Some(bits);
        d
    }
    fn mov(&mut self, d: VRef, s: VRef) {
        let mut i = Inst::new(Opc::Mov);
        i.d = Some(d);
        i.b = self.src(s);
        self.konst[d.v as usize] = None;
        self.emit(i);
    }
    fn copy(&mut self, s: VRef) -> VRef {
        let d = self.r1();
        self.mov(d, s);
        d
    }
    fn lop3(&mut self, a: VRef, b: Src<VRef>, lut: u8) -> VRef {
        self.def(Opc::Lop3 { lut }, Some(a), b, None)
    }
    fn iadd(&mut self, a: VRef, b: Src<VRef>) -> VRef {
        self.def(Opc::IAdd { neg_a: false, neg_b: false, wide: false }, Some(a), b, None)
    }
    fn isub(&mut self, a: VRef, b: VRef) -> VRef {
        match self.konst(b) {
            Some(k) => self.iadd(a, Src::Imm(k.wrapping_neg())),
            None => self.def(Opc::IAdd { neg_a: false, neg_b: true, wide: false }, Some(a), Src::Reg(b), None),
        }
    }
    fn ineg(&mut self, a: VRef) -> VRef {
        self.def(Opc::IAdd { neg_a: true, neg_b: false, wide: false }, Some(a), Src::Zero, None)
    }
    fn imad(&mut self, a: VRef, b: Src<VRef>, c: Option<VRef>) -> VRef {
        self.def(Opc::IMad { signed: false }, Some(a), b, c)
    }
    fn shr_imm(&mut self, a: VRef, k: u32, signed: bool) -> VRef {
        let kind = if signed { ShfKind::RightS32 } else { ShfKind::RightU32 };
        self.def(Opc::Shf(kind), None, Src::Imm(k), Some(a))
    }
    fn imnmx(&mut self, signed: bool, max: bool, a: VRef, b: VRef) -> VRef {
        self.def(Opc::IMnmx { signed, max }, Some(a), Src::Reg(b), None)
    }
    fn fmul(&mut self, a: VRef, b: Src<VRef>) -> VRef {
        self.def(Opc::FMul { rz: false }, Some(a), b, None)
    }
    fn fadd(&mut self, a: VRef, b: Src<VRef>) -> VRef {
        self.def(Opc::FAdd { neg_a: false, neg_b: false, abs_a: false }, Some(a), b, None)
    }
    /// `FFMA d, [-](a * b) + c`.
    fn ffma(&mut self, neg: bool, a: VRef, b: VRef, c: VRef) -> VRef {
        self.def(Opc::FFma { neg }, Some(a), Src::Reg(b), Some(c))
    }
    fn mufu(&mut self, f: MufuFn, x: VRef) -> VRef {
        self.def(Opc::Mufu(f), None, Src::Reg(x), None)
    }
    fn s2r(&mut self, sr: SpecialReg) -> VRef {
        if let Some(r) = self.special[sr as usize] {
            return r;
        }
        let d = self.r1();
        let mut i = Inst::new(Opc::S2R(sr));
        i.d = Some(d);
        self.special_reads.push(MNode::Inst(i));
        self.special[sr as usize] = Some(d);
        d
    }
    fn ldc(&mut self, offset: u32, wide: bool) -> R<VRef> {
        if offset % 4 != 0 || offset >= 0x1_0000 {
            return Err(format!("c[0x0][{offset:#x}] is not a word of the constant bank"));
        }
        Ok(self.def(Opc::Ldc { offset: offset as u16, wide }, None, Src::Zero, None))
    }

    fn isetp_ps(&mut self, cmp: ICmp, signed: bool, logic: PredLogic, a: VRef, b: Src<VRef>, ps: Option<(VPred, bool)>) -> VPred {
        let p = self.out.pred();
        let mut i = Inst::new(Opc::ISetp { cmp, signed, logic });
        i.a = Some(a);
        i.b = b;
        i.pd = Some(p);
        i.ps = ps;
        self.emit(i);
        p
    }
    fn isetp(&mut self, cmp: ICmp, signed: bool, a: VRef, b: Src<VRef>) -> VPred {
        self.isetp_ps(cmp, signed, PredLogic::And, a, b, None)
    }
    fn fsetp(&mut self, cmp: FCmp, a: VRef, b: Src<VRef>, abs_a: bool) -> VPred {
        let p = self.out.pred();
        let mut i = Inst::new(Opc::FSetp { cmp, logic: PredLogic::And, abs_a });
        i.a = Some(a);
        i.b = b;
        i.pd = Some(p);
        self.emit(i);
        p
    }
    /// `(p ^ neg) ? a : b` (`a` None = 0).
    fn sel(&mut self, p: VPred, neg: bool, a: Option<VRef>, b: Src<VRef>) -> VRef {
        let d = self.r1();
        let mut i = Inst::new(Opc::Sel);
        i.d = Some(d);
        i.a = a;
        i.b = b;
        i.ps = Some((p, neg));
        self.emit(i);
        d
    }
    /// A 0/1 register of `p ^ neg`.
    fn bool_of(&mut self, p: VPred, neg: bool) -> VRef {
        self.sel(p, !neg, None, Src::Imm(1))
    }
    fn pred_of(&mut self, b: VRef) -> VPred {
        self.isetp(ICmp::Ne, false, b, Src::Zero)
    }
    fn select(&mut self, c: VRef, a: VRef, b: VRef) -> VRef {
        let p = self.pred_of(c);
        let b = self.src(b);
        self.sel(p, false, Some(a), b)
    }
    /// A guarded `MOV d, s` (`@p MOV`).
    fn mov_if(&mut self, p: VPred, d: VRef, s: VRef) {
        let mut i = Inst::new(Opc::Mov);
        i.d = Some(d);
        i.b = self.src(s);
        self.konst[d.v as usize] = None;
        i.guard = Some((p, false));
        self.emit(i);
    }

    fn scope(&mut self, body: impl FnOnce(&mut Self) -> R<()>) -> R<Vec<MNode>> {
        self.stack.push(Vec::new());
        let r = body(self);
        let nodes = self.stack.pop().unwrap_or_default();
        r.map(|_| nodes)
    }
    fn if_else(&mut self, cond: VRef, t: impl FnOnce(&mut Self) -> R<()>, e: impl FnOnce(&mut Self) -> R<()>) -> R<()> {
        let then_ = self.scope(t)?;
        let else_ = self.scope(e)?;
        self.node(MNode::If { cond, then_, else_ });
        Ok(())
    }
    fn integer_comparison(&mut self, cond: ExprId) -> R<Option<(VRef, Src<VRef>, ICmp, bool)>> {
        let f = self.f;
        let (cond, invert) = match f.exprs[cond as usize].kind {
            ExprKind::Unary(UnOp::Not, c) => (c, true),
            _ => (cond, false),
        };
        let ExprKind::Binary(op, a, b) = f.exprs[cond as usize].kind else { return Ok(None) };
        if !matches!(f.ty_of(a), TY_U32 | TY_I32 | TY_AINT) {
            return Ok(None);
        }
        let cmp = match (op, invert) {
            (BinOp::Eq, false) | (BinOp::Ne, true) => ICmp::Eq,
            (BinOp::Ne, false) | (BinOp::Eq, true) => ICmp::Ne,
            (BinOp::Lt, false) | (BinOp::Ge, true) => ICmp::Lt,
            (BinOp::Le, false) | (BinOp::Gt, true) => ICmp::Le,
            (BinOp::Gt, false) | (BinOp::Le, true) => ICmp::Gt,
            (BinOp::Ge, false) | (BinOp::Lt, true) => ICmp::Ge,
            _ => return Ok(None),
        };
        let signed = self.scalar(f.ty_of(a))?.is_signed();
        let a = self.value(a)?[0];
        let b = self.value(b)?[0];
        Ok(Some((a, self.src(b), cmp, signed)))
    }

    fn condition_pred(&mut self, cond: ExprId) -> R<VPred> {
        if let ExprKind::Binary(op @ (BinOp::LogicAnd | BinOp::LogicOr), a, b) = self.f.exprs[cond as usize].kind {
            if self.speculatable(a,&mut 32) && self.speculatable(b,&mut 32)
                && [a,b].iter().all(|&e| matches!(self.f.exprs[e as usize].kind,ExprKind::Binary(BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne,x,_) if matches!(self.f.ty_of(x),TY_I32 | TY_U32 | TY_AINT))) {
                let (x,y,cmp,signed) = self.integer_comparison(a)?.unwrap();
                let (r,s,next,sign) = self.integer_comparison(b)?.unwrap();
                let p = self.isetp(cmp,signed,x,y);
                let logic = if op == BinOp::LogicAnd { PredLogic::And } else { PredLogic::Or };
                return Ok(self.isetp_ps(next,sign,logic,r,s,Some((p,false))));
            }
        }
        if let Some((x, y, cmp, signed)) = self.integer_comparison(cond)? {
            return Ok(self.isetp(cmp, signed, x, y));
        }
        let v = self.value(cond)?[0];
        Ok(self.pred_of(v))
    }

    fn loop_(&mut self, body: impl FnOnce(&mut Self) -> R<()>, cont: impl FnOnce(&mut Self) -> R<()>) -> R<()> {
        let body = self.scope(body)?;
        let cont = self.scope(cont)?;
        self.node(MNode::Loop { body, cont });
        Ok(())
    }
    fn break_if(&mut self, cond: VRef) {
        self.node(MNode::If { cond, then_: vec![MNode::Break], else_: vec![] });
    }

    // ---- types ----------------------------------------------------------------------------

    fn scalar(&self, ty: TyId) -> R<IrScalar> {
        let s = match self.m.get(ty) {
            IrTy::Scalar(s) | IrTy::Vec(_, s) => *s,
            IrTy::AbstractInt => I32,
            IrTy::AbstractFloat => F32,
            t => return Err(format!("SASS: no scalar in {t:?}")),
        };
        match s {
            Bool | F32 | F16 | BF16 | I32 | U32 | I8 | U8 | I16 | U16 => Ok(s),
            _ => Err(format!("SASS (Slice 3A) does not lower {s:?} values yet")),
        }
    }
    fn flat_len(&self, ty: TyId) -> usize {
        match self.m.get(ty) {
            IrTy::CooperativeMatrix(cm) => Tile::new(*cm).map_or(0, Tile::count),
            IrTy::Array(elem, n) => *n as usize * self.flat_len(*elem),
            IrTy::Struct(s) => self.m.structs[*s as usize].fields.iter().map(|f| self.flat_len(f.ty)).sum(),
            // Column-major: word `rows * c + r` is column c, row r.
            IrTy::Mat(cols, rows) => usize::from(*cols) * usize::from(*rows),
            // Transfers keep both halves of a wide integer. Arithmetic still
            // goes through scalar(), which requires a single register.
            IrTy::Scalar(I64 | U64) | IrTy::Vec(_, I64 | U64) => self.m.lanes(ty) as usize * 2,
            _ => self.m.lanes(ty).max(1) as usize,
        }
    }
    /// The scalar of a value of `ty` and its words: a matrix is `cols * rows` f32 words. Where
    /// a matrix is a value like any other (globals, constructors); `scalar` refuses one, so
    /// per-lane arithmetic never takes a matrix by accident.
    fn elem(&self, ty: TyId) -> R<(IrScalar, usize)> {
        match self.m.get(ty) {
            IrTy::Mat(cols, rows) => Ok((F32, usize::from(*cols) * usize::from(*rows))),
            _ => Ok((self.scalar(ty)?, self.m.lanes(ty).max(1) as usize)),
        }
    }
    fn is_mat(&self, ty: TyId) -> bool {
        matches!(self.m.get(ty), IrTy::Mat(..))
    }
    fn fresh(&mut self, ty: TyId) -> R<Value> {
        if let IrTy::CooperativeMatrix(cm) = self.m.get(ty) {
            let t = Tile::new(*cm)?;
            let mut out = Vec::new();
            for _ in 0..cm.rows / t.rows {
                let mut n = cm.cols / t.cols * t.words;
                while n > 0 {
                    let width = n.min(4) as u8;
                    let v = self.new_v(width);
                    out.extend((0..width).map(|c| VRef { v, c }));
                    n -= u32::from(width);
                }
            }
            return Ok(out);
        }
        Ok((0..self.flat_len(ty)).map(|_| self.r1()).collect())
    }
    fn zero(&mut self, ty: TyId) -> Value {
        let z = self.imm(0);
        vec![z; self.flat_len(ty)]
    }

    // ---- prologue ---------------------------------------------------------------------------

    fn prologue(&mut self) -> R<()> {
        let (m, f) = (self.m, self.f);
        let mut used = vec![false; m.globals.len()];
        for e in &f.exprs {
            if let ExprKind::Global(g) = e.kind {
                used[g as usize] = true;
            }
        }
        let mut shared_at = vec![None; m.globals.len()];
        let mut end = 0u32;
        for (i, g) in m.globals.iter().enumerate() {
            if g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
                let (size, align) = ir_layout(m, g.ty);
                let at = round_up(end, align.max(16));
                shared_at[i] = Some(at);
                end = at + size;
            }
        }
        self.out.shared_bytes = round_up(end, 16);
        let params = self.isa.param_cbank_offset() as u32;
        let uses_memory = m.globals.iter().enumerate().any(|(i, g)| used[i] && matches!(g.kind, IrGlobalKind::Io(IrIo::Storage(_) | IrIo::UniformBuffer)));
        if uses_memory {
            self.emit(Inst::new(Opc::LdcuDesc { offset: self.isa.mem_desc_cbank_offset() }));
        }
        let mut window = None;
        for (i, g) in m.globals.iter().enumerate() {
            if !used[i] {
                self.globals.push(None);
                continue;
            }
            let p = match g.kind {
                IrGlobalKind::Io(IrIo::Storage(_) | IrIo::UniformBuffer | IrIo::Uniform) => {
                    let slot = self.layout.slots.iter().find(|s| s.global as usize == i).ok_or("missing SASS parameter slot")?;
                    match slot.kind {
                        ComputeSlotKind::Buffer { .. } => {
                            let base = self.ldc(params + slot.offset, true)?;
                            Place::Global { base, off: 0, ty: g.ty }
                        }
                        ComputeSlotKind::Param { .. } => {
                            let mut regs = Vec::new();
                            for (at, width) in self.accesses(g.ty, false)? {
                                if width.bytes() < 4 || at + width.bytes() > slot.size {
                                    return Err("invalid SASS parameter layout".into());
                                }
                                for k in 0..u32::from(width.regs()) {
                                    regs.push(self.ldc(params + slot.offset + at + 4 * k, false)?);
                                }
                            }
                            Place::Regs(regs)
                        }
                    }
                }
                IrGlobalKind::Io(IrIo::Workgroup) => {
                    let win = match window {
                        Some(w) => w,
                        None => {
                            // the CTA's shared window: (CgaCtaId << 24) + the reserved bytes
                            let cga = self.s2r(SpecialReg::CgaCtaId);
                            let w = self.imad(cga, Src::Imm(1 << 24), None);
                            window = Some(w);
                            w
                        }
                    };
                    let at = self.isa.shared_base() + shared_at[i].unwrap_or(0);
                    Place::Shared { base: win, off: i64::from(at), ty: g.ty }
                }
                IrGlobalKind::IterCounter => Place::Regs(vec![self.zeroed()]),
                IrGlobalKind::Io(IrIo::Varying) if g.ty == TY_U32 => Place::Regs(vec![self.zeroed()]),
                k => return Err(format!("unsupported SASS resource {k:?}")),
            };
            self.globals.push(Some(p));
        }
        for l in &f.locals {
            let regs = self.fresh(l.ty)?;
            self.locals.push(Place::Regs(regs));
        }
        Ok(())
    }

    // ---- draw stages -----------------------------------------------------------------------

    /// A register that starts at zero and may be assigned.
    fn zeroed(&mut self) -> VRef {
        let zero = self.imm(0);
        self.copy(zero)
    }

    /// The scalar of each lane of I/O global `ty`, in flattened order. An attribute or varying
    /// lane is one 32-bit word; an explicit `f16` lane travels as its f32 word (the hardware
    /// interpolates f32) and is an `f16` register inside the stage. Nothing narrows on its own.
    fn io_scalars(&self, ty: TyId, out: &mut Vec<IrScalar>) -> R<()> {
        match self.m.get(ty) {
            IrTy::Array(elem, n) => {
                for _ in 0..*n {
                    self.io_scalars(*elem, out)?;
                }
                Ok(())
            }
            IrTy::Struct(s) => self.m.structs[*s as usize].fields.iter().try_for_each(|f| self.io_scalars(f.ty, out)),
            _ => match self.elem(ty)? {
                (s @ (Bool | F32 | I32 | U32 | F16), n) => {
                    out.extend(core::iter::repeat_n(s, n));
                    Ok(())
                }
                (s, _) => Err(format!("a draw stage's {s:?} I/O global: 32-bit or explicit f16 lanes only")),
            },
        }
    }

    /// Every leaf of `ty` is one 32-bit word (what an attribute lane or a bank-0 word holds).
    fn words_only(&self, ty: TyId) -> R<()> {
        match self.m.get(ty) {
            IrTy::Array(elem, _) => self.words_only(*elem),
            IrTy::Struct(s) => self.m.structs[*s as usize].fields.iter().try_for_each(|f| self.words_only(f.ty)),
            _ => match self.elem(ty)?.0 {
                Bool | F32 | I32 | U32 => Ok(()),
                s => Err(format!("a draw stage's {s:?} global: 32-bit lanes only")),
            },
        }
    }

    /// The globals of a draw stage, each where `DrawIo` puts it (see `gfx`).
    fn stage_prologue(&mut self) -> R<()> {
        let (m, f) = (self.m, self.f);
        let Some((stage, io)) = self.stage.as_ref().map(|cx| (cx.stage, cx.io)) else { return Err("no stage".into()) };
        let mut used = vec![false; m.globals.len()];
        for e in &f.exprs {
            if let ExprKind::Global(g) = e.kind {
                used[g as usize] = true;
            }
        }
        for (i, g) in m.globals.iter().enumerate() {
            if !used[i] {
                self.globals.push(None);
                continue;
            }
            let gi = i as u32;
            let n = self.flat_len(g.ty);
            let p = if let Some(&(_, at)) = io.cbuf0.iter().find(|(x, _)| *x == gi) {
                self.words_only(g.ty)?;
                let mut regs = Vec::with_capacity(n);
                for k in 0..n as u32 {
                    regs.push(self.ldc(at + 4 * k, false)?);
                }
                Place::Regs(regs)
            } else if io.tex_handles.iter().any(|t| t.global == gi) {
                let mut handles = Vec::new();
                for t in io.tex_handles.iter().filter(|t| t.global == gi) {
                    handles.push(self.ldc(t.offset, false)?);
                }
                Place::Regs(handles)
            } else if g.kind == IrGlobalKind::IterCounter {
                Place::Regs(vec![self.zeroed()])
            } else {
                use IrGlobalKind as K;
                let scratch = matches!(
                    g.kind,
                    K::Io(IrIo::Geometry | IrIo::DynInstance | IrIo::RustInstance | IrIo::Varying | IrIo::FragmentOutput(_) | IrIo::FragmentPosition)
                        | K::VertexPosition
                        | K::InstanceBuffer
                        | K::InstanceIndex
                );
                if !scratch {
                    return Err(format!("unsupported SASS draw resource {:?} ({stage:?} stage)", g.kind));
                }
                let mut scalars = Vec::with_capacity(n);
                self.io_scalars(g.ty, &mut scalars)?;
                if scalars.len() != n {
                    return Err(format!("a draw stage's I/O global of {} lanes flattens to {n}", scalars.len()));
                }
                Place::Regs(self.stage_lanes(stage, io, gi, &scalars)?)
            };
            self.globals.push(Some(p));
        }
        for l in &f.locals {
            let regs = self.fresh(l.ty)?;
            self.locals.push(Place::Regs(regs));
        }
        Ok(())
    }

    /// The lanes of I/O global `global`, one per entry of `scalars`: attribute loads,
    /// interpolated inputs, or zeroed registers the epilogue writes out (and plain scratch for
    /// a lane `io` does not list). An `f16` lane read from attribute memory is narrowed from its
    /// f32 word (`F2FP.F16.F32`); one written out is widened back at the epilogue.
    fn stage_lanes(&mut self, stage: Stage, io: &DrawIo, global: u32, scalars: &[IrScalar]) -> R<Vec<VRef>> {
        let n = scalars.len();
        let find = |list: &[IoLane], c: usize| list.iter().find(|l| l.global == global && usize::from(l.comp) == c).copied();
        let mut regs = Vec::with_capacity(n);
        while regs.len() < n {
            let c = regs.len();
            let half = scalars[c] == F16;
            if let (Stage::Vertex, Some(l)) = (stage, find(&io.vs_in, c)) {
                // A whole attribute in one load when its other three lanes follow.
                let quad = l.addr % 16 == 0 && c + 4 <= n && (1..4).all(|k| find(&io.vs_in, c + k).is_some_and(|x| x.addr == l.addr + 4 * k as u16));
                let comps = if quad { 4 } else { 1 };
                let d = self.def(Opc::Ald { offset: l.addr, comps }, None, Src::Zero, None);
                for k in 0..comps {
                    let word = VRef { v: d.v, c: k };
                    let r = if scalars[c + usize::from(k)] == F16 { self.convert(word, F32, F16)? } else { word };
                    regs.push(r);
                }
                continue;
            }
            let reg = match (stage, find(&io.varyings, c), find(&io.fs_out, c)) {
                (Stage::Vertex, Some(l), _) => {
                    let r = self.zeroed();
                    self.stage.as_mut().unwrap().stores.push((l.addr, r, half));
                    r
                }
                (Stage::Fragment, Some(l), _) => {
                    let r = self.interpolated(l);
                    if half { self.convert(r, F32, F16)? } else { r }
                }
                (Stage::Fragment, None, Some(l)) => {
                    let r = self.zeroed();
                    self.stage.as_mut().unwrap().outputs.push((l.addr, r, half));
                    r
                }
                _ => self.zeroed(),
            };
            regs.push(reg);
        }
        Ok(regs)
    }

    /// A fragment input lane. The hardware interpolates in window space: a flat lane comes
    /// back as it was written, a screen-linear one as interpolated, and a perspective lane as
    /// its value over w, which the fragment's own w (1 over the interpolated 1/w at 0x7C)
    /// multiplies back.
    fn interpolated(&mut self, l: IoLane) -> VRef {
        let ipa = |s: &mut Self, offset: u16, mode: IpaMode| s.def(Opc::Ipa { offset, mode }, None, Src::Zero, None);
        match l.interp {
            Interp::Flat => ipa(self, l.addr, IpaMode::Constant),
            Interp::ScreenLinear => ipa(self, l.addr, IpaMode::Pass),
            Interp::Perspective => {
                let w = match self.stage.as_ref().and_then(|cx| cx.w) {
                    Some(w) => w,
                    None => {
                        let inv = ipa(self, ATTR_POSITION + 12, IpaMode::Pass);
                        let w = self.mufu(MufuFn::Rcp, inv);
                        self.stage.as_mut().unwrap().w = Some(w);
                        w
                    }
                };
                let v = ipa(self, l.addr, IpaMode::Pass);
                self.def(Opc::FMul { rz: true }, Some(v), Src::Reg(w), None)
            }
        }
    }

    /// A stage's last act: the vertex stage stores its outputs (`AST`, a whole attribute at a
    /// time where its four lanes are all written), the fragment stage moves each target's
    /// lanes into the registers the hardware reads them from.
    fn stage_epilogue(&mut self) -> R<()> {
        let Some(cx) = self.stage.as_mut() else { return Ok(()) };
        let stage = cx.stage;
        let stores = core::mem::take(&mut cx.stores);
        let outputs = core::mem::take(&mut cx.outputs);
        // An explicit `f16` lane leaves as its f32 word (`HADD2.F32`), read at the end so it
        // carries the lane's last value.
        let mut widen = |list: Vec<(u16, VRef, bool)>| -> R<Vec<(u16, VRef)>> {
            list.into_iter().map(|(addr, r, half)| Ok((addr, if half { self.convert(r, F16, F32)? } else { r }))).collect()
        };
        let mut stores = widen(stores)?;
        let mut outputs = widen(outputs)?;
        stores.sort_by_key(|s| s.0);
        outputs.sort_by_key(|s| s.0);
        if stores.windows(2).chain(outputs.windows(2)).any(|w| w[0].0 == w[1].0) {
            return Err("two lanes of a draw stage share an output address".into());
        }
        let mut k = 0;
        while k < stores.len() {
            let (addr, reg) = stores[k];
            let quad = addr % 16 == 0 && k + 4 <= stores.len() && (1..4).all(|j| stores[k + j].0 == addr + 4 * j as u16);
            let comps = if quad { 4 } else { 1 };
            let src = if quad { self.gather(&[reg, stores[k + 1].1, stores[k + 2].1, stores[k + 3].1]) } else { reg };
            let mut i = Inst::new(Opc::Ast { offset: addr, comps });
            i.b = Src::Reg(src);
            self.emit(i);
            k += usize::from(comps);
        }
        if stage == Stage::Fragment {
            let mut pins = Vec::new();
            let mut k = 0;
            while k < outputs.len() {
                let target = outputs[k].0 / 16;
                if outputs[k].0 % 4 != 0 || target >= 8 {
                    return Err(format!("fragment output address {:#x}", outputs[k].0));
                }
                let quad = self.new_v(4);
                let mut lanes = [None; 4];
                while k < outputs.len() && outputs[k].0 / 16 == target {
                    lanes[usize::from(outputs[k].0 % 16 / 4)] = Some(outputs[k].1);
                    k += 1;
                }
                for (c, lane) in lanes.into_iter().enumerate() {
                    let d = VRef { v: quad, c: c as u8 };
                    match lane {
                        Some(r) => self.mov(d, r),
                        None => {
                            let mut i = Inst::new(Opc::Mov);
                            i.d = Some(d);
                            i.b = Src::Zero;
                            self.emit(i);
                        }
                    }
                }
                pins.push((quad, 4 * target as u8));
            }
            self.stage.as_mut().unwrap().pins = pins;
        }
        Ok(())
    }

    /// `discard`: the fragment is dropped (its helper lanes keep running, so later
    /// derivatives stay defined) and the header says the program can kill.
    fn discard(&mut self) -> R<()> {
        match self.stage.as_mut() {
            Some(cx) if cx.stage == Stage::Fragment => cx.kills = true,
            _ => return Err("unsupported compute entry terminator".into()),
        }
        self.emit(Inst::new(Opc::Kill));
        Ok(())
    }

    /// A 2D texture sample: `TEX` with the coordinates and the texture's bank-0 handle, the
    /// level picked by the hardware from the quad's derivatives (fragment stage only), given
    /// (`sample_lod`), from explicit gradients (`TXD`), level 0 (`sample_video`), or level 0
    /// with a depth comparison.
    fn sample(&mut self, s: &IrSample, ty: TyId) -> R<Value> {
        use makepad_shader::shader_output::TextureType;
        let Some((stage, io)) = self.stage.as_ref().map(|cx| (cx.stage, cx.io)) else { return Err("SASS compute kernels sample no textures".into()) };
        let depth = s.kind == SampleKind::CompareLevel0;
        match (s.tex_type, depth) {
            // A video texture is a plain 2D texture here, as on every HAL backend.
            (TextureType::Texture2d | TextureType::TextureVideo, false) | (TextureType::TextureDepth, true) => {}
            (t, _) => return Err(format!("SASS samples 2D textures only, not {t:?} ({:?})", s.kind)),
        }
        let handle = match self.f.exprs[s.tex as usize].kind {
            ExprKind::Global(g) => match self.globals.get(g as usize) {
                Some(Some(Place::Regs(r))) => {
                    let slot = io.tex_handles.iter().filter(|t| t.global == g).position(|t| t.sampler == Some(s.sampler));
                    *slot.and_then(|k| r.get(k)).ok_or_else(|| "no handle for the sampled texture and sampler".to_string())?
                }
                _ => return Err("a sampled texture without a handle word".into()),
            },
            _ => return Err("a sampled texture that is not a texture global".into()),
        };
        let coord = self.value(s.coord)?;
        if coord.len() != 2 {
            return Err(format!("a 2D sample with {} coordinates", coord.len()));
        }
        let quad = match s.kind {
            SampleKind::Implicit => {
                if stage != Stage::Fragment {
                    return Err("an implicit-level sample outside the fragment stage".into());
                }
                let uv = self.gather(&coord);
                self.def(Opc::Tex { dim: TexDim::D2, lod: TexLod::Auto, shadow: false }, Some(uv), Src::Reg(handle), None)
            }
            SampleKind::Lod | SampleKind::CompareLevel0 => {
                let extra = self.value(if depth { s.reference } else { s.lod })?[0];
                let uv = self.gather(&coord);
                let (lod, args) = if depth {
                    (TexLod::Zero, self.gather(&[handle, extra]))
                } else if self.konst(extra) == Some(0) {
                    (TexLod::Zero, handle)
                } else {
                    (TexLod::Lod, self.gather(&[handle, extra]))
                };
                self.def(Opc::Tex { dim: TexDim::D2, lod, shadow: depth }, Some(uv), Src::Reg(args), None)
            }
            SampleKind::Grad => {
                let (dx, dy) = (self.value(s.dx)?, self.value(s.dy)?);
                if dx.len() != 2 || dy.len() != 2 {
                    return Err("2D gradients have two lanes each".into());
                }
                let zero = self.imm(0);
                let head = self.gather(&[handle, coord[0], coord[1], zero]);
                let grads = self.gather(&[dx[0], dy[0], dx[1], dy[1]]);
                self.def(Opc::Txd { dim: TexDim::D2 }, Some(head), Src::Reg(grads), None)
            }
            // `sample_video` reads level 0 without derivatives.
            SampleKind::Video => {
                let uv = self.gather(&coord);
                self.def(Opc::Tex { dim: TexDim::D2, lod: TexLod::Zero, shadow: false }, Some(uv), Src::Reg(handle), None)
            }
            SampleKind::Bias => return Err("SASS has no lod-bias sample yet (TEX.B.LB is not encoded)".into()),
        };
        Ok((0..self.flat_len(ty).min(4) as u8).map(|c| VRef { v: quad.v, c }).collect())
    }

    /// `dFdx` / `dFdy`: the lane's horizontal (vertical) neighbour in its 2x2 quad, and the
    /// difference of the two, right (lower) minus left (upper), in every lane.
    fn derivative(&mut self, x: VRef, vertical: bool) -> R<VRef> {
        if self.stage.as_ref().map(|cx| cx.stage) != Some(Stage::Fragment) {
            return Err("a screen-space derivative outside the fragment stage".into());
        }
        if self.konst(x).is_some() {
            return Ok(self.imm(0));
        }
        let other = self.shfl(ShflMode::Bfly, x, Src::Imm(if vertical { 2 } else { 1 }), SHFL_QUAD_CLAMP);
        Ok(self.def(Opc::FSwzAdd { ops: if vertical { SWZ_DDY } else { SWZ_DDX } }, Some(other), Src::Zero, Some(x)))
    }

    // ---- places ----------------------------------------------------------------------------

    fn component(&mut self, p: Place, idx: i64, ty: TyId, stride: u32) -> R<Place> {
        Ok(match p {
            Place::Regs(_) | Place::Indexed { .. } => {
                let n = self.flat_len(ty);
                p.register_slice(idx as usize * n, n)?
            }
            Place::Global { base, off, .. } => Place::Global { base, off: off + idx * stride as i64, ty },
            Place::Shared { base, off, .. } => Place::Shared { base, off: off + idx * stride as i64, ty },
            Place::Parts(v) => v.get(idx as usize).ok_or("invalid SASS component")?.clone(),
        })
    }

    fn place(&mut self, id: ExprId) -> R<Place> {
        let f = self.f;
        let ex = &f.exprs[id as usize];
        match &ex.kind {
            ExprKind::Global(g) => self.globals[*g as usize].clone().ok_or_else(|| "unused global".into()),
            ExprKind::Local(l) => Ok(self.locals[*l as usize].clone()),
            ExprKind::Index(a, b) => {
                let mut p = self.place(*a)?;
                let ty = ex.ty;
                if f.ty_of(*b) == TY_U64 {
                    let Place::Global { base, off, .. } = p else { return Err("wide index requires a storage buffer".into()); };
                    let index = self.value(*b)?;
                    let addr = self.wide_address(base, &index, ir_array_stride(self.m, ty))?;
                    return Ok(Place::Global { base: addr, off, ty });
                }
                let mut stride = ir_array_stride(self.m, ty);
                if let Some(i) = literal_index(f, *b) {
                    return self.component(p, i, ty, stride);
                }
                let shared = matches!(p, Place::Shared { .. });
                let ix = match &mut p {
                    Place::Shared { off, .. } | Place::Global { off, .. } => {
                        let (mut ix, mut folded) = self.index_offset(*b, stride, *off, shared);
                        // Shared address arithmetic is modulo 2^32. Scale the byte
                        // stride first to expose row offsets such as (row + k) * pitch.
                        while shared {
                            let ExprKind::Binary(BinOp::Mul, a, b) = f.exprs[ix as usize].kind else { break };
                            let Some((variable, scale)) = self.expr_facts(b).0.map(|k| (a, k))
                                .or_else(|| self.expr_facts(a).0.map(|k| (b, k))) else { break };
                            let Some(scaled) = stride.checked_mul(scale) else { break };
                            stride = scaled;
                            (ix, folded) = self.index_offset(variable, stride, folded, true);
                        }
                        *off = folded;
                        ix
                    }
                    _ => *b,
                };
                let s = self.scalar(f.ty_of(ix))?;
                // In (base + k) + part, remove k before forming the register sum.
                // For a globally extended index both sums must fit in u32.
                let mut split = None;
                if let Place::Global { off, .. } | Place::Shared { off, .. } = &mut p {
                    if let ExprKind::Binary(BinOp::Add, left, right) = f.exprs[ix as usize].kind {
                        if shared || self.unsigned_range(ix).is_some() {
                            let (base, folded) = self.index_offset(left, stride, *off, shared);
                            if base != left && (shared || folded >= *off) {
                                *off = folded;
                                split = Some((base, right));
                            }
                        }
                    }
                }
                let mut induction_base = None;
                if let (Place::Shared { off, .. }, ExprKind::Local(l)) = (&mut p, &f.exprs[ix as usize].kind) {
                    if let Some((base, k)) = self.facts[*l as usize].offset_from {
                        if let Some(folded) = i64::from(k).checked_mul(i64::from(stride)).and_then(|d| off.checked_add(d)).filter(|&x| fits24(x)) {
                            *off = folded;
                            induction_base = Some(base);
                        }
                    }
                }
                let index = if let Some(base) = induction_base {
                    base
                } else if let Some((left, right)) = split {
                    let a = self.value(left)?[0];
                    let b = self.value(right)?[0];
                    self.iadd(a, Src::Reg(b))
                } else {
                    self.value(ix)?[0]
                };
                match p {
                    Place::Global { base, off, .. } => {
                        let addr = self.def(Opc::IMadWide { signed: s.is_signed() }, Some(index), Src::Imm(stride), Some(base));
                        Ok(Place::Global { base: addr, off, ty })
                    }
                    Place::Shared { base, off, .. } => {
                        let addr = self.imad(index, Src::Imm(stride), Some(base));
                        Ok(Place::Shared { base: addr, off, ty })
                    }
                    p => {
                        let index = self.convert(index, s, U32)?;
                        let words = self.flat_len(ty);
                        if words == 0 { return Err("empty SASS register element".into()); }
                        let (regs, index) = match p {
                            Place::Regs(regs) => (regs, index),
                            // Combine nested dynamic indices so a store updates
                            // the original tuple, even through a projected field.
                            Place::Indexed { regs, index: outer, words: n } if n % words == 0 => {
                                (regs, self.imad(outer, Src::Imm((n / words) as u32), Some(index)))
                            }
                            p => (self.load(&p)?, index),
                        };
                        if regs.is_empty() || regs.len() % words != 0 {
                            return Err("invalid SASS register array".into());
                        }
                        Ok(Place::Indexed { regs, index, words })
                    }
                }
            }
            ExprKind::Swizzle(a, lanes, n) => {
                let p = self.place(*a)?;
                let s = self.m.scalar_of(f.ty_of(*a)).ok_or("invalid SASS swizzle")?;
                let mut parts = Vec::new();
                for &i in &lanes[..*n as usize] {
                    parts.push(self.component(p.clone(), i as i64, s.ty_id(), s.width())?);
                }
                Ok(Place::Parts(parts))
            }
            ExprKind::Field(a, idx) => {
                let p = self.place(*a)?;
                let IrTy::Struct(s) = self.m.get(f.ty_of(*a)) else {
                    return Err("field of non-struct in SASS".into());
                };
                let s = *s;
                let fields = &self.m.structs[s as usize].fields;
                match p {
                    Place::Regs(_) | Place::Indexed { .. } => {
                        let at: usize = fields[..*idx as usize].iter().map(|f| self.flat_len(f.ty)).sum();
                        p.register_slice(at, self.flat_len(ex.ty))
                    }
                    Place::Global { base, off, .. } => Ok(Place::Global { base, off: off + ir_struct_offsets(self.m, s)[*idx as usize] as i64, ty: ex.ty }),
                    Place::Shared { base, off, .. } => Ok(Place::Shared { base, off: off + ir_struct_offsets(self.m, s)[*idx as usize] as i64, ty: ex.ty }),
                    _ => Err("invalid SASS struct place".into()),
                }
            }
            _ => Ok(Place::Regs(self.value(id)?)),
        }
    }

    /// Memory byte offsets in register order. Arrays use their element stride,
    /// matrices their column stride, and the padding of a vec3 is never accessed.
    fn accesses(&self, ty: TyId, store: bool) -> R<Vec<(u32, MemWidth)>> {
        fn visit(m: &IrModule, ty: TyId, base: u32, store: bool, out: &mut Vec<(u32, MemWidth)>) -> R<()> {
            let (s, cols, rows, stride) = match *m.get(ty) {
                IrTy::Array(elem, n) => {
                    let stride = ir_array_stride(m, elem);
                    for i in 0..n {
                        visit(m, elem, base + i * stride, store, out)?;
                    }
                    return Ok(());
                }
                IrTy::Struct(s) => {
                    for (field, at) in m.structs[s as usize].fields.iter().zip(ir_struct_offsets(m, s)) {
                        visit(m, field.ty, base + at, store, out)?;
                    }
                    return Ok(());
                }
                IrTy::Mat(cols, rows) => (F32, cols, u32::from(rows), ir_layout(m, ty).1),
                IrTy::Scalar(s) | IrTy::Vec(_, s) => (s, 1, m.lanes(ty), 0),
                ref t => return Err(format!("invalid SASS memory type {t:?}")),
            };
            for col in 0..cols {
                let mut at = base + u32::from(col) * stride;
                let end = at + rows * s.width();
                while at < end {
                    let width = match s {
                        Bool => return Err("SASS: booleans in memory are unsupported".into()),
                        U8 => MemWidth::U8,
                        I8 => if store { MemWidth::U8 } else { MemWidth::S8 },
                        U16 | F16 | BF16 => MemWidth::U16,
                        I16 => if store { MemWidth::U16 } else { MemWidth::S16 },
                        _ if end - at >= 16 => MemWidth::B128,
                        _ if end - at >= 8 => MemWidth::B64,
                        _ => MemWidth::B32,
                    };
                    out.push((at, width));
                    at += width.bytes();
                }
            }
            Ok(())
        }
        let mut out = Vec::new();
        visit(self.m, ty, 0, store, &mut out)?;
        Ok(out)
    }

    /// A base and an offset the 24-bit offset field holds.
    fn reach(&mut self, global: bool, base: VRef, off: i64) -> R<(VRef, i32)> {
        if fits24(off) {
            return Ok((base, off as i32));
        }
        if !(0..1 << 32).contains(&off) {
            return Err(format!("SASS memory offset {off} out of range"));
        }
        let o = self.imm(off as u32);
        Ok(if global {
            (self.def(Opc::IMadWide { signed: false }, Some(o), Src::Imm(1), Some(base)), 0)
        } else {
            (self.iadd(base, Src::Reg(o)), 0)
        })
    }

    fn load_mem(&mut self, global: bool, base: VRef, off: i64, ty: TyId) -> R<Value> {
        let mut out = Vec::new();
        for (at, width) in self.accesses(ty, false)? {
            let (b, o) = self.reach(global, base, off + i64::from(at))?;
            let opc = if global { Opc::Ldg { width, offset: o } } else { Opc::Lds { width, offset: o } };
            let d = self.def(opc, Some(b), Src::Zero, None);
            out.extend((0..width.regs()).map(|c| VRef { v: d.v, c }));
        }
        Ok(out)
    }

    /// `vals` as one aligned register tuple.
    fn gather(&mut self, vals: &[VRef]) -> VRef {
        let n = vals.len();
        if let Some(base) = VRef::aligned_slice(vals) {
            return base;
        }
        let t = self.new_v(n as u8);
        for (c, &r) in vals.iter().enumerate() {
            self.mov(VRef { v: t, c: c as u8 }, r);
        }
        VRef { v: t, c: 0 }
    }

    fn store_mem(&mut self, global: bool, base: VRef, off: i64, ty: TyId, vals: &[VRef]) -> R<()> {
        let mut first = 0;
        for (at, width) in self.accesses(ty, true)? {
            let end = first + usize::from(width.regs());
            let src = self.gather(vals.get(first..end).ok_or("short SASS memory store")?);
            first = end;
            let (b, o) = self.reach(global, base, off + i64::from(at))?;
            let mut inst = Inst::new(if global { Opc::Stg { width, offset: o } } else { Opc::Sts { width, offset: o } });
            inst.a = Some(b);
            inst.b = Src::Reg(src);
            self.emit(inst);
        }
        if first != vals.len() { return Err("long SASS memory store".into()); }
        Ok(())
    }

    fn load(&mut self, p: &Place) -> R<Value> {
        match p {
            Place::Regs(v) => Ok(v.clone()),
            Place::Global { base, off, ty } => self.load_mem(true, *base, *off, *ty),
            Place::Shared { base, off, ty } => self.load_mem(false, *base, *off, *ty),
            Place::Parts(parts) => {
                let mut out = Vec::new();
                for p in parts {
                    out.extend(self.load(p)?);
                }
                Ok(out)
            }
            Place::Indexed { regs, index, words } => {
                let mut val = regs[..*words].to_vec();
                for (i, item) in regs.chunks_exact(*words).enumerate().skip(1) {
                    let p = self.isetp(ICmp::Eq, false, *index, Src::Imm(i as u32));
                    for (dst, &src) in val.iter_mut().zip(item) {
                        *dst = self.sel(p, false, Some(src), self.src(*dst));
                    }
                }
                Ok(val)
            }
        }
    }

    fn store(&mut self, p: &Place, value: &[VRef]) -> R<()> {
        match p {
            Place::Regs(dst) => {
                if dst.len() != value.len() {
                    return Err(format!("SASS assignment has {} components for {} destinations", value.len(), dst.len()));
                }
                // a swizzle assignment can overlap its source
                let src: Vec<VRef> = value.iter().map(|&r| if dst.len() > 1 && dst.contains(&r) { self.copy(r) } else { r }).collect();
                for (&d, s) in dst.iter().zip(src) {
                    if d != s {
                        self.mov(d, s);
                    }
                }
                Ok(())
            }
            Place::Global { base, off, ty } => self.store_mem(true, *base, *off, *ty, value),
            Place::Shared { base, off, ty } => self.store_mem(false, *base, *off, *ty, value),
            Place::Parts(parts) => {
                let saved: Vec<VRef> = value.iter().map(|&r| self.copy(r)).collect();
                if saved.is_empty() || parts.is_empty() || saved.len() % parts.len() != 0 {
                    return Err("invalid SASS swizzle assignment".into());
                }
                for (p, lane) in parts.iter().zip(saved.chunks_exact(saved.len() / parts.len())) {
                    self.store(p, lane)?;
                }
                Ok(())
            }
            Place::Indexed { regs, index, words } => {
                if value.len() != *words {
                    return Err("invalid SASS array assignment".into());
                }
                let saved: Value = value.iter().map(|&r| if regs.contains(&r) { self.copy(r) } else { r }).collect();
                for (i, item) in regs.chunks_exact(*words).enumerate() {
                    let p = self.isetp(ICmp::Eq, false, *index, Src::Imm(i as u32));
                    for (&dst, &src) in item.iter().zip(&saved) {
                        self.mov_if(p, dst, src);
                    }
                }
                Ok(())
            }
        }
    }

    // ---- values ----------------------------------------------------------------------------

    fn lit(&mut self, l: IrLit) -> Value {
        let bits = match l {
            IrLit::F32(v) => v.to_bits(),
            IrLit::F16(v) => u32::from(half_bits(v)),
            IrLit::BF16(v) => u32::from(bf16_bits(v)),
            IrLit::I32(v) => v as u32,
            IrLit::U32(v) => v,
            IrLit::Bool(v) => v as u32,
            IrLit::AbstractInt(v) => v as i32 as u32,
            IrLit::AbstractFloat(v) => (v as f32).to_bits(),
            IrLit::I8(v) => v as i32 as u32,
            IrLit::U8(v) => v as u32,
            IrLit::I16(v) => v as i32 as u32,
            IrLit::U16(v) => v as u32,
            IrLit::I64(v) => return vec![self.imm(v as u32), self.imm((v >> 32) as u32)],
            IrLit::U64(v) => return vec![self.imm(v as u32), self.imm((v >> 32) as u32)],
        };
        vec![self.imm(bits)]
    }

    fn number(&mut self, s: IrScalar, n: f32) -> VRef {
        let bits = match s {
            F32 => n.to_bits(),
            F16 => u32::from(half_bits(n)),
            BF16 => u32::from(bf16_bits(n)),
            Bool => (n != 0.0) as u32,
            I8 | I16 | I32 => n as i32 as u32,
            _ => n as u32,
        };
        self.imm(bits)
    }

    fn value(&mut self, id: ExprId) -> R<Value> {
        let f = self.f;
        let ex = &f.exprs[id as usize];
        let ty = ex.ty;
        use ExprKind::*;
        if !matches!(ex.kind, Lit(_)) {
            if let Some(k) = self.expr_facts(id).0 {
                return Ok(vec![self.imm(k)]);
            }
        }
        Ok(match &ex.kind {
            Lit(l) => self.lit(*l),
            Local(_) | Global(_) | Field(..) | Index(..) | Swizzle(..) => {
                let p = self.place(id)?;
                self.load(&p)?
            }
            Unary(op, a) => {
                let s = self.scalar(ty)?;
                let a = self.value(*a)?;
                let promoted = match s {
                    I8 | I16 => I32,
                    U8 | U16 => U32,
                    F16 | BF16 => F32,
                    _ => s,
                };
                let mut out = Vec::new();
                for r in a {
                    let r = self.convert(r, s, promoted)?;
                    let r = match op {
                        UnOp::Neg if promoted == F32 => self.def(Opc::FAdd { neg_a: true, neg_b: true, abs_a: false }, Some(r), Src::Zero, None),
                        UnOp::Neg => self.ineg(r),
                        UnOp::Not => self.lop3(r, Src::Imm(1), 0x3c),
                        UnOp::BitNot => self.lop3(r, Src::Imm(u32::MAX), 0x3c),
                    };
                    out.push(self.convert(r, promoted, s)?);
                }
                out
            }
            Binary(op, a, b) if self.is_mat(f.ty_of(*a)) || self.is_mat(f.ty_of(*b)) => self.mat_binary(*op, *a, *b)?,
            Binary(op, a, b) if f.ty_of(*a) == TY_U64 => {
                let x = self.value(*a)?;
                let y = self.value(*b)?;
                self.wide_binary(*op, &x, &y, f.ty_of(*b))?
            }
            Binary(op, a, b) => {
                let s = self.scalar(f.ty_of(*a))?;
                if let Some(r) = self.fused_binary(*op, *a, *b, s)? {
                    return Ok(vec![r]);
                }
                let x = self.value(*a)?;
                if f.needs_short_circuit(id) && !self.speculatable(*b, &mut 32) {
                    let dst = self.copy(x[0]);
                    let cond = if *op == BinOp::LogicOr { self.lop3(x[0], Src::Imm(1), 0x3c) } else { x[0] };
                    let b = *b;
                    self.if_else(
                        cond,
                        |l| {
                            let rhs = l.value(b)?;
                            l.mov(dst, rhs[0]);
                            Ok(())
                        },
                        |_| Ok(()),
                    )?;
                    vec![dst]
                } else {
                    let y = self.value(*b)?;
                    let mut out = Vec::new();
                    for i in 0..x.len().max(y.len()) {
                        out.push(self.arith(*op, s, lane(&x, i), lane(&y, i))?);
                    }
                    out
                }
            }
            Convert(a) if matches!(self.m.get(ty), IrTy::CooperativeMatrix(_)) => {
                let src = self.tile(f.ty_of(*a))?;
                let dst = self.tile(ty)?;
                if (src.cm.rows, src.cm.cols, src.cm.usage) != (dst.cm.rows, dst.cm.cols, dst.cm.usage) {
                    return Err("unsupported matrix layout conversion".into());
                }
                let x = self.value(*a)?;
                self.convert_tile(src, dst, x)?
            }
            Convert(a) if matches!(self.m.scalar_of(ty), Some(I64 | U64)) || matches!(self.m.scalar_of(f.ty_of(*a)), Some(I64 | U64)) => {
                let from = f.ty_of(*a);
                if self.m.lanes(from).max(1) != self.m.lanes(ty).max(1) { return Err("wide conversion requires equal lane counts".into()); }
                let to = self.m.scalar_of(ty).ok_or("invalid wide conversion result")?;
                let x = self.value(*a)?;
                self.wide_convert(from, to, x)?
            }
            Convert(a) => {
                let from = self.scalar(f.ty_of(*a))?;
                let to = self.scalar(ty)?;
                let x = self.value(*a)?;
                let mut out = Vec::new();
                for i in 0..self.m.lanes(ty).max(1) as usize {
                    out.push(self.convert(lane(&x, i), from, to)?);
                }
                out
            }
            Bitcast(a) => {
                if matches!(self.m.scalar_of(ty), Some(I64 | U64)) || matches!(self.m.scalar_of(f.ty_of(*a)), Some(I64 | U64)) {
                    if self.flat_len(ty) != self.flat_len(f.ty_of(*a)) {
                        return Err("unsupported SASS wide bitcast".into());
                    }
                    return self.value(*a);
                }
                let from = self.scalar(f.ty_of(*a))?;
                let to = self.scalar(ty)?;
                if from.width() == 2 && matches!(to.width(), 2 | 4) {
                    let v = self.value(*a)?;
                    return Ok(v
                        .into_iter()
                        .map(|r| {
                            if to == I16 {
                                let t = self.imad(r, Src::Imm(1 << 16), None);
                                self.shr_imm(t, 16, true)
                            } else {
                                self.lop3(r, Src::Imm(0xffff), 0xc0)
                            }
                        })
                        .collect());
                }
                if from.width() != 4 || to.width() != 4 {
                    return Err(format!("unsupported SASS bitcast {from:?} to {to:?}"));
                }
                self.value(*a)?
            }
            Construct(args) if matches!(self.m.get(ty), IrTy::CooperativeMatrix(_)) => {
                let t = self.tile(ty)?;
                let Some(scalar) = t.cm.scalar.ir_scalar() else {
                    if args.is_empty() || self.expr_facts(args[0]).0 == Some(0)
                        || matches!(self.f.exprs[args[0] as usize].kind, ExprKind::Lit(IrLit::F32(0.0))) {
                        return Ok(self.zero(ty));
                    }
                    return Err("narrow matrix fill requires a packed load or zero".into());
                };
                let v = if let Some(&id) = args.first() {
                    let x = self.value(id)?[0];
                    self.convert(x, self.scalar(f.ty_of(id))?, scalar)?
                } else {
                    self.imm(0)
                };
                let word = match t.cm.scalar.bits() {
                    8 => {
                        let byte = self.lop3(v, Src::Imm(255), 0xc0);
                        self.imad(byte, Src::Imm(0x01010101), None)
                    }
                    16 => self.imad(v, Src::Imm(0x10001), None),
                    _ => v,
                };
                vec![word; t.count()]
            }
            Construct(args) if args.is_empty() => self.zero(ty),
            Construct(args) => {
                let mut vals = Vec::new();
                let numeric = self.m.scalar_of(ty);
                for a in args {
                    let v = self.value(*a)?;
                    if let Some(to) = numeric {
                        if matches!(to, I64 | U64) || matches!(self.m.scalar_of(f.ty_of(*a)), Some(I64 | U64)) {
                            vals.extend(self.wide_convert(f.ty_of(*a), to, v)?);
                            continue;
                        }
                        let (from, _) = self.elem(f.ty_of(*a))?;
                        for r in v {
                            vals.push(self.convert(r, from, to)?);
                        }
                    } else {
                        vals.extend(v);
                    }
                }
                let n = self.flat_len(ty);
                if matches!(numeric, Some(I64 | U64)) && vals.len() == 2 && n > 2 {
                    vals = vals.repeat(n / 2);
                } else if vals.len() == 1 && n > 1 {
                    if self.is_mat(ty) {
                        return Err(format!("SASS: a {:?} from one scalar (a diagonal matrix) is not lowered", self.m.get(ty)));
                    }
                    vals.resize(n, vals[0]);
                }
                if vals.len() != n {
                    return Err(format!("invalid SASS constructor for {:?}: {} values", self.m.get(ty), vals.len()));
                }
                vals
            }
            Select(c, a, b) => {
                let c = self.value(*c)?;
                let a = self.value(*a)?;
                let b = self.value(*b)?;
                let mut out = Vec::new();
                let words = if matches!(self.m.scalar_of(ty), Some(I64 | U64)) { 2 } else { 1 };
                for i in 0..a.len() {
                    out.push(self.select(lane(&c, i / words), a[i], b[i]));
                }
                out
            }
            Builtin(op, args) => self.builtin(*op, ty, args)?,
            Nop => vec![],
            Sample(s) => self.sample(s, ty)?,
            TexSize(tex) => self.tex_size(*tex, ty)?,
            // MakepadOS has no XR depth picture: the colour as it is, as on the other backends.
            DepthClip(_, color, _) => self.value(*color)?,
            kind => return Err(format!("unsupported SASS expression {kind:?}")),
        })
    }

    /// A binary operation with a matrix operand: `Mat4 * Vec4` and `Mat4 * Mat4` only.
    fn mat_binary(&mut self, op: BinOp, a: ExprId, b: ExprId) -> R<Value> {
        let (ta, tb) = (self.f.ty_of(a), self.f.ty_of(b));
        if op != BinOp::Mul {
            return Err(format!("SASS: matrix {op:?} is not lowered"));
        }
        let IrTy::Mat(cols, rows) = *self.m.get(ta) else {
            return Err("SASS: vector or scalar times matrix is not lowered".into());
        };
        if (cols, rows) != (4, 4) {
            return Err(format!("SASS: a {cols}x{rows} matrix is not lowered (Mat4 only)"));
        }
        let b_cols = match *self.m.get(tb) {
            IrTy::Vec(4, F32) => 1,
            IrTy::Mat(4, 4) => 4,
            IrTy::Mat(c, r) => return Err(format!("SASS: a {c}x{r} matrix is not lowered (Mat4 only)")),
            IrTy::Scalar(_) | IrTy::AbstractFloat | IrTy::AbstractInt => return Err("SASS: matrix times scalar is not lowered".into()),
            ref t => return Err(format!("SASS: Mat4 times {t:?} is not lowered")),
        };
        let x = self.value(a)?;
        let y = self.value(b)?;
        if x.len() != 16 || y.len() != 4 * b_cols {
            return Err("SASS: a matrix product with operands of the wrong size".into());
        }
        Ok(self.mat_mul(&x, (cols, rows), &y, b_cols as u8))
    }

    /// `m * v` (m: Mat(c, r), v: Vec c) -> Vec r, and `a * b` (Mat(k, r) * Mat(c, k)) -> Mat(c, r),
    /// column-major. Lane i of a column is `((m[0][i] v[0] + m[1][i] v[1]) + m[2][i] v[2]) + ...`,
    /// each product an `FMUL` and each sum an `FADD`, left to right: host f32 arithmetic in the
    /// same order, bit for bit (draw stages lower precise math, so nothing contracts them).
    fn mat_mul(&mut self, a: &[VRef], a_dims: (u8, u8), b: &[VRef], b_cols: u8) -> Vec<VRef> {
        let (k, rows) = (usize::from(a_dims.0), usize::from(a_dims.1));
        let mut out = Vec::with_capacity(usize::from(b_cols) * rows);
        for j in 0..usize::from(b_cols) {
            let v = &b[j * k..(j + 1) * k];
            for i in 0..rows {
                let mut acc = self.fmul(a[i], Src::Reg(v[0]));
                for c in 1..k {
                    let t = self.fmul(a[c * rows + i], Src::Reg(v[c]));
                    acc = self.fadd(acc, Src::Reg(t));
                }
                out.push(acc);
            }
        }
        out
    }

    /// `tex.size()`: the two f32 words of the texture's size the bank holds (`DrawIo::tex_sizes`),
    /// through `F2I` for an integer vector.
    fn tex_size(&mut self, tex: ExprId, ty: TyId) -> R<Value> {
        let Some(io) = self.stage.as_ref().map(|cx| cx.io) else { return Err("SASS compute kernels read no texture sizes".into()) };
        let ExprKind::Global(g) = self.f.exprs[tex as usize].kind else { return Err("the size of a texture that is not a texture global".into()) };
        let Some(&(_, at)) = io.tex_sizes.iter().find(|(x, _)| *x == g) else { return Err("the size of a texture the bank holds no size words for".into()) };
        let to = self.scalar(ty)?;
        if self.m.lanes(ty) != 2 {
            return Err(format!("a texture size as {:?}: two lanes only", self.m.get(ty)));
        }
        let mut out = Vec::with_capacity(2);
        for k in 0..2 {
            let w = self.ldc(at + 4 * k, false)?;
            out.push(self.convert(w, F32, to)?);
        }
        Ok(out)
    }

    fn dot_expr(&self, id: ExprId) -> Option<(IdpSign, [ExprId; 2])> {
        let f = self.f;
        let id = match f.exprs[id as usize].kind {
            ExprKind::Convert(e) if matches!(f.ty_of(id), TY_I32 | TY_U32) && matches!(f.ty_of(e), TY_I32 | TY_U32) => e,
            _ => id,
        };
        let ExprKind::Builtin(op, args) = &f.exprs[id as usize].kind else { return None };
        let sign = match op {
            Builtin::Dot4I8 => IdpSign::S8S8,
            Builtin::Dot4U8I8 => IdpSign::U8S8,
            Builtin::Dot4U8 => IdpSign::U8U8,
            _ => return None,
        };
        Some((sign, args.as_slice().try_into().ok()?))
    }

    fn fused_binary(&mut self, op: BinOp, left: ExprId, right: ExprId, s: IrScalar) -> R<Option<VRef>> {
        if !matches!(op, BinOp::Add | BinOp::Sub) {
            return Ok(None);
        }
        for (term, acc, first) in [(left, right, true), (right, left, false)] {
            if op == BinOp::Add && matches!(self.f.ty_of(acc), TY_I32 | TY_U32 | TY_AINT) {
                if let Some((sign, [a, b])) = self.dot_expr(term) {
                    let c = if !first { Some(self.value(acc)?[0]) } else { None };
                    let a = self.value(a)?[0];
                    let b = self.value(b)?[0];
                    let c = match c {
                        Some(r) => r,
                        None => self.value(acc)?[0],
                    };
                    return Ok(Some(self.def(Opc::Idp4a { sign }, Some(a), Src::Reg(b), Some(c))));
                }
            }
            if s == F32
                && !self.m.precise
                && self.expr_uses[term as usize] == 1
                && (op == BinOp::Add || !first)
                && self.f.ty_of(term) == TY_F32
                && self.f.ty_of(acc) == TY_F32
            {
                if let ExprKind::Binary(BinOp::Mul, a, b) = self.f.exprs[term as usize].kind {
                    let c = if !first { Some(self.value(acc)?[0]) } else { None };
                    let a = self.value(a)?[0];
                    let b = self.value(b)?[0];
                    let c = match c {
                        Some(r) => r,
                        None => self.value(acc)?[0],
                    };
                    return Ok(Some(self.ffma(op == BinOp::Sub, a, b, c)));
                }
            }
        }
        Ok(None)
    }

    fn quiet_bf16(&mut self, f: VRef, rounded: VRef) -> VRef {
        let hi = self.shr_imm(f, 16, false);
        let quiet = self.lop3(hi, Src::Imm(64), 0xfc);
        let nan = self.fsetp(FCmp::Nan, f, Src::Reg(f), false);
        self.sel(nan, false, Some(quiet), Src::Reg(rounded))
    }

    fn unpack_quant_lane(&mut self, word: VRef, fmt: QuantFloat) -> VRef {
        let mask = (1 << (fmt.width - 1)) - 1;
        let mag = self.lop3(word, Src::Imm(mask), 0xc0);
        let base = self.imm((127 - fmt.bias) << 23);
        let normal = self.imad(mag, Src::Imm(1 << (23 - fmt.mantissa)), Some(base));
        let sub = if fmt.has_nan {
            // E4M3FN has a subnormal step of 2^-9.
            let m = self.def(Opc::I2F { signed: false }, None, Src::Reg(mag), None);
            self.fmul(m, Src::Imm((1.0f32 / 512.0).to_bits()))
        } else {
            // The only E2M1 magnitudes with exponent zero are 0 and 0.5.
            self.imad(mag, Src::Imm(0.5f32.to_bits()), None)
        };
        let tiny = self.isetp(ICmp::Lt, false, mag, Src::Imm(1 << fmt.mantissa));
        let bits = self.sel(tiny, false, Some(sub), Src::Reg(normal));
        let shifted = self.imad(word, Src::Imm(1 << (32 - fmt.width)), None);
        // (shifted & sign_bit) | bits, including negative zero.
        let signed = self.def(Opc::Lop3 { lut: 0xea }, Some(shifted), Src::Imm(0x8000_0000), Some(bits));
        if fmt.has_nan {
            let nan = self.isetp(ICmp::Eq, false, mag, Src::Imm(mask));
            self.sel(nan, true, Some(signed), Src::Imm(0x7fff_ffff))
        } else {
            signed
        }
    }

    fn pack_quant_lane(&mut self, x: VRef, fmt: QuantFloat) -> VRef {
        let mag = self.lop3(x, Src::Imm(0x7fff_ffff), 0xc0);
        // For normal numbers add just under half a step, plus one if the
        // retained LSB is odd. Carries into the exponent are intentional.
        let shift = 23 - fmt.mantissa;
        let top = self.shr_imm(mag, shift, false);
        let odd = self.lop3(top, Src::Imm(1), 0xc0);
        let bias = self.iadd(odd, Src::Imm((1 << (shift - 1)) - 1));
        let rounded = self.iadd(mag, Src::Reg(bias));
        let top = self.shr_imm(rounded, shift, false);
        let normal = self.iadd(top, Src::Imm(((127 - fmt.bias) << fmt.mantissa).wrapping_neg()));
        let mask = (1 << (fmt.width - 1)) - 1;
        let limit = self.imm(mask - u32::from(fmt.has_nan));
        let normal = self.imnmx(false, false, normal, limit);

        // Round once at the subnormal spacing by adding an f32 whose ULP
        // equals that spacing. Rounding up to the first normal is exact too.
        let min_exp = 127 + 1 - fmt.bias;
        let magic = (min_exp + shift) << 23;
        let sub = self.fadd(mag, Src::Imm(magic));
        let sub = self.iadd(sub, Src::Imm(magic.wrapping_neg()));
        let tiny = self.isetp(ICmp::Lt, false, mag, Src::Imm(min_exp << 23));
        let code = self.sel(tiny, false, Some(sub), Src::Reg(normal));
        let sign = self.shr_imm(x, 32 - fmt.width, false);
        let signed = self.def(Opc::Lop3 { lut: 0xea }, Some(sign), Src::Imm(mask + 1), Some(code));
        // SATFINITE maps either NaN sign to positive NaN (E4M3FN) or +6 (E2M1).
        let nan = self.isetp(ICmp::Gt, false, mag, Src::Imm(f32::INFINITY.to_bits()));
        self.sel(nan, true, Some(signed), Src::Imm(mask))
    }

    fn erf(&mut self, x: VRef) -> VRef {
        const SMALL: [f32; 7] = [-0.034531262, -0.2810722, 0.07940999, -0.018283356, 0.0034802167, -0.0005654102, 0.00007875875];
        const TAIL: [f32; 7] = [0.2715529, 0.97758424, 0.4823566, -0.4109098, -0.22188841, 0.5433298, -0.18135148];
        let poly = |l: &mut Self, t, coeffs: [f32; 7]| {
            let mut p = l.number(F32, coeffs[6]);
            for &k in coeffs[..6].iter().rev() {
                let c = l.number(F32, k);
                p = l.ffma(false, p, t, c);
            }
            p
        };
        let a = self.lop3(x, Src::Imm(0x7fff_ffff), 0xc0);
        let half = self.number(F32, -0.5);
        let u = self.ffma(false, a, a, half);
        let small = poly(self, u, SMALL);
        let small = self.ffma(false, a, small, a);
        let one = self.number(F32, 1.0);
        let d = self.fadd(a, Src::Imm(1f32.to_bits()));
        let inv = self.fdiv(one, d);
        let t = self.fadd(inv, Src::Imm((-0.35f32).to_bits()));
        let tail = poly(self, t, TAIL);
        let aa = self.fmul(a, Src::Reg(a));
        let z = self.fmul(aa, Src::Imm(0xbfb8aa3b));
        let exp = self.fex2(z);
        let tail = self.ffma(true, exp, tail, one);
        let large = self.fsetp(FCmp::Ge, a, Src::Imm(4f32.to_bits()), false);
        let tail = self.sel(large, false, Some(one), Src::Reg(tail));
        let near = self.fsetp(FCmp::Lt, a, Src::Imm(1f32.to_bits()), false);
        let mag = self.sel(near, false, Some(small), Src::Reg(tail));
        let sign = self.lop3(x, Src::Imm(1 << 31), 0xc0);
        let signed = self.lop3(mag, Src::Reg(sign), 0xfc);
        let nan = self.fsetp(FCmp::Nan, x, Src::Reg(x), false);
        self.sel(nan, false, Some(x), Src::Reg(signed))
    }

    fn convert(&mut self, r: VRef, from: IrScalar, to: IrScalar) -> R<VRef> {
        if from == to {
            return Ok(r);
        }
        if matches!(from, F16 | BF16) {
            let f = if from == F16 {
                self.def(Opc::F2F16 { half: HalfSel::H0 }, None, Src::Reg(r), None)
            } else {
                self.imad(r, Src::Imm(1 << 16), None)
            };
            return self.convert(f, F32, to);
        }
        if matches!(to, F16 | BF16) {
            let f = self.convert(r, from, F32)?;
            let kind = if to == F16 { F16PackKind::F16x2 } else { F16PackKind::Bf16x2 };
            let h = self.def(Opc::F2Fp { kind }, None, Src::Reg(f), None);
            return Ok(if to == BF16 && self.m.precise { self.quiet_bf16(f, h) } else { h });
        }
        if from == Bool {
            return Ok(if to == F32 { self.def(Opc::I2F { signed: false }, None, Src::Reg(r), None) } else { r });
        }
        if to == Bool {
            let p = if from == F32 { self.fsetp(FCmp::Neu, r, Src::Zero, false) } else { self.pred_of(r) };
            return Ok(self.bool_of(p, false));
        }
        if from.is_int() && to.is_int() {
            return Ok(match to {
                U8 => self.lop3(r, Src::Imm(0xff), 0xc0),
                U16 => self.lop3(r, Src::Imm(0xffff), 0xc0),
                I8 | I16 => {
                    let k = 32 - 8 * to.width();
                    let t = self.imad(r, Src::Imm(1 << k), None);
                    self.shr_imm(t, k, true)
                }
                _ => r,
            });
        }
        if from == F32 && to.is_int() {
            let t = self.def(Opc::F2I { signed: to.is_signed(), rnd: Round::Trunc }, None, Src::Reg(r), None);
            let clamp = |l: &mut Self, signed: bool, lo: Option<i32>, hi: i32| {
                let mut t = t;
                if let Some(lo) = lo {
                    let lo = l.imm(lo as u32);
                    t = l.imnmx(signed, true, t, lo);
                }
                let hi = l.imm(hi as u32);
                l.imnmx(signed, false, t, hi)
            };
            return Ok(match to {
                U8 => clamp(self, false, None, 0xff),
                U16 => clamp(self, false, None, 0xffff),
                I8 => clamp(self, true, Some(-128), 127),
                I16 => clamp(self, true, Some(-32768), 32767),
                _ => t,
            });
        }
        if from.is_int() && to == F32 {
            return Ok(self.def(Opc::I2F { signed: from.is_signed() }, None, Src::Reg(r), None));
        }
        Err(format!("unsupported SASS conversion {from:?} to {to:?}"))
    }

    fn arith(&mut self, op: BinOp, s: IrScalar, a: VRef, b: VRef) -> R<VRef> {
        use BinOp::*;
        if matches!(s, F16 | BF16) {
            let a = self.convert(a, s, F32)?;
            let b = self.convert(b, s, F32)?;
            let v = self.arith(op, F32, a, b)?;
            return if op.is_compare() { Ok(v) } else { self.convert(v, F32, s) };
        }
        if s.is_int() && s.width() < 4 {
            let wide = if s.is_signed() { I32 } else { U32 };
            let r = self.arith(op, wide, a, b)?;
            return if op.is_compare() { Ok(r) } else { self.convert(r, wide, s) };
        }
        if op.is_compare() {
            if s == Bool {
                let bs = self.src(b);
                let x = self.lop3(a, bs, 0x3c);
                return Ok(if op == Eq { self.lop3(x, Src::Imm(1), 0x3c) } else { x });
            }
            let bs = self.src(b);
            let p = if s == F32 {
                let cmp = match op {
                    Eq => FCmp::Eq,
                    Ne => FCmp::Neu,
                    Lt => FCmp::Lt,
                    Le => FCmp::Le,
                    Gt => FCmp::Gt,
                    _ => FCmp::Ge,
                };
                self.fsetp(cmp, a, bs, false)
            } else {
                let cmp = match op {
                    Eq => ICmp::Eq,
                    Ne => ICmp::Ne,
                    Lt => ICmp::Lt,
                    Le => ICmp::Le,
                    Gt => ICmp::Gt,
                    _ => ICmp::Ge,
                };
                self.isetp(cmp, s.is_signed(), a, bs)
            };
            return Ok(self.bool_of(p, false));
        }
        if s == F32 {
            return Ok(match op {
                Add => {
                    let bs = self.src(b);
                    self.fadd(a, bs)
                }
                Sub => match self.konst(b) {
                    Some(k) => self.fadd(a, Src::Imm(k ^ 0x8000_0000)),
                    None => self.def(Opc::FAdd { neg_a: false, neg_b: true, abs_a: false }, Some(a), Src::Reg(b), None),
                },
                Mul => {
                    let bs = self.src(b);
                    self.fmul(a, bs)
                }
                Div => self.fdiv(a, b),
                Rem => {
                    let q = self.fdiv(a, b);
                    let q = self.def(Opc::Frnd(Round::Trunc), None, Src::Reg(q), None);
                    let p = self.fmul(b, Src::Reg(q));
                    self.def(Opc::FAdd { neg_a: false, neg_b: true, abs_a: false }, Some(a), Src::Reg(p), None)
                }
                op => return Err(format!("unsupported SASS float operator {op:?}")),
            });
        }
        let bs = self.src(b);
        Ok(match op {
            Add => self.iadd(a, bs),
            Sub => self.isub(a, b),
            Mul => self.imad(a, bs, None),
            Div | Rem => self.idiv(op == Div, s.is_signed(), a, b),
            BitAnd | LogicAnd => self.lop3(a, bs, 0xc0),
            BitOr | LogicOr => self.lop3(a, bs, 0xfc),
            BitXor => self.lop3(a, bs, 0x3c),
            Shl => match self.konst(b) {
                Some(k) if k >= 32 => self.imm(0),
                Some(k) => self.imad(a, Src::Imm(1 << k), None),
                None => self.def(Opc::Shf(ShfKind::LeftU32), Some(a), Src::Reg(b), None),
            },
            Shr => {
                let kind = if s.is_signed() { ShfKind::RightS32 } else { ShfKind::RightU32 };
                match self.konst(b) {
                    Some(k) if k >= 32 && !s.is_signed() => self.imm(0),
                    Some(k) => self.shr_imm(a, k.min(31), s.is_signed()),
                    None => self.def(Opc::Shf(kind), None, Src::Reg(b), Some(a)),
                }
            }
            op => return Err(format!("unsupported SASS integer operator {op:?}")),
        })
    }

    // ---- integer division ------------------------------------------------------------------

    /// `a / b` or `a % b` with PTX's safe divisor (1 for b == 0, and for i32::MIN / -1).
    fn idiv(&mut self, div: bool, signed: bool, a: VRef, b: VRef) -> VRef {
        if let Some(bits) = self.konst(b) {
            let negative = signed && (bits as i32) < 0;
            let d = if negative { bits.wrapping_neg() } else { bits };
            if d <= 1 {
                return if !div {
                    self.imm(0)
                } else if negative {
                    self.ineg(a)
                } else {
                    a
                };
            }
            if !signed && d.is_power_of_two() {
                return if div { self.shr_imm(a, d.trailing_zeros(), false) } else { self.lop3(a, Src::Imm(d - 1), 0xc0) };
            }
            let q = if signed {
                let v = if d.is_power_of_two() {
                    let sign = self.shr_imm(a, 31, true);
                    let bias = self.lop3(sign, Src::Imm(d - 1), 0xc0);
                    let sum = self.iadd(a, Src::Reg(bias));
                    self.shr_imm(sum, d.trailing_zeros(), true)
                } else {
                    let (mul, shift) = magic_s32(d);
                    let hi = self.def(Opc::IMadHi { signed: true }, Some(a), Src::Imm(mul as u32), None);
                    let hi = if mul < 0 { self.iadd(hi, Src::Reg(a)) } else { hi };
                    let hi = if shift != 0 { self.shr_imm(hi, shift, true) } else { hi };
                    let fix = self.shr_imm(a, 31, false);
                    self.iadd(hi, Src::Reg(fix))
                };
                if negative {
                    self.ineg(v)
                } else {
                    v
                }
            } else {
                let (mul, add, shift) = magic_u32(d);
                let mut t = self.def(Opc::IMadHi { signed: false }, Some(a), Src::Imm(mul), None);
                if add {
                    let difference = self.isub(a, t);
                    let half = self.shr_imm(difference, 1, false);
                    t = self.iadd(half, Src::Reg(t));
                }
                self.shr_imm(t, shift, false)
            };
            return if div { q } else { self.imad(q, Src::Imm(bits.wrapping_neg()), Some(a)) };
        }
        let pz = self.isetp(ICmp::Eq, false, b, Src::Zero);
        let mut bad = self.bool_of(pz, false);
        if signed {
            let pmin = self.isetp(ICmp::Eq, false, a, Src::Imm(0x8000_0000));
            let pov = self.isetp_ps(ICmp::Eq, false, PredLogic::And, b, Src::Imm(u32::MAX), Some((pmin, false)));
            let ov = self.bool_of(pov, false);
            bad = self.lop3(bad, Src::Reg(ov), 0xfc);
        }
        let pbad = self.pred_of(bad);
        let bsrc = self.src(b);
        let one = self.imm(1);
        let safe = self.sel(pbad, false, Some(one), bsrc);
        let (ua, ub) = if signed { (self.iabs(a), self.iabs(safe)) } else { (a, safe) };
        let (q, r) = self.udivrem(ua, ub);
        if !signed {
            return if div { q } else { r };
        }
        let (v, sign) = if div { (q, self.lop3(a, Src::Reg(safe), 0x3c)) } else { (r, a) };
        let p = self.isetp(ICmp::Lt, true, sign, Src::Zero);
        let n = self.ineg(v);
        self.sel(p, false, Some(n), Src::Reg(v))
    }

    fn iabs(&mut self, x: VRef) -> VRef {
        let n = self.ineg(x);
        self.imnmx(true, true, x, n)
    }

    /// Two biased-down reciprocal estimates leave at most one divisor in excess.
    /// The bias covers conversion, reciprocal and product rounding even at u32::MAX.
    fn udivrem(&mut self, a: VRef, d: VRef) -> (VRef, VRef) {
        let df = self.def(Opc::I2F { signed: false }, None, Src::Reg(d), None);
        let reciprocal = self.mufu(MufuFn::Rcp, df);
        let reciprocal = self.fmul(reciprocal, Src::Imm(0x3f7f_fff8));
        let neg = self.ineg(d);
        let estimate = |l: &mut Self, n| {
            let nf = l.def(Opc::I2F { signed: false }, None, Src::Reg(n), None);
            let scaled = l.fmul(nf, Src::Reg(reciprocal));
            let q = l.def(Opc::F2I { signed: false, rnd: Round::Trunc }, None, Src::Reg(scaled), None);
            (q, l.imad(q, Src::Reg(neg), Some(n)))
        };
        let (q0, r0) = estimate(self, a);
        let (dq, r1) = estimate(self, r0);
        let q1 = self.iadd(q0, Src::Reg(dq));
        let ge = self.isetp(ICmp::Ge, false, r1, Src::Reg(d));
        let bit = self.bool_of(ge, false);
        let q = self.iadd(q1, Src::Reg(bit));
        let diff = self.isub(r1, d);
        let r = self.sel(ge, false, Some(diff), Src::Reg(r1));
        (q, r)
    }

    // ---- float division and roots ----------------------------------------------------------

    fn exp_field(&mut self, x: VRef) -> VRef {
        let t = self.shr_imm(x, 23, false);
        self.lop3(t, Src::Imm(0xff), 0xc0)
    }

    /// The driver's correctly rounded reciprocal-and-correct sequence (`div.rn`'s fast path).
    fn fdiv_core(&mut self, a: VRef, b: VRef) -> VRef {
        let r = self.mufu(MufuFn::Rcp, b);
        let one = self.imm(1.0f32.to_bits());
        let t = self.ffma(true, b, r, one);
        let r2 = self.ffma(false, r, t, r);
        let q = self.fmul(a, Src::Reg(r2));
        let e = self.ffma(true, b, q, a);
        self.ffma(false, r2, e, q)
    }

    /// `a` as `n * 2^k` with `n` in [1, 2) (finite nonzero `a`, subnormals included).
    fn fnormalize(&mut self, x: VRef) -> (VRef, VRef) {
        let e0 = self.exp_field(x);
        let pz = self.isetp(ICmp::Eq, false, e0, Src::Zero);
        let xs = self.fmul(x, Src::Imm(0x5f80_0000)); // 2^64
        let x2 = self.sel(pz, false, Some(xs), Src::Reg(x));
        let m64 = self.imm((-64i32) as u32);
        let adj = self.sel(pz, false, Some(m64), Src::Zero);
        let e = self.exp_field(x2);
        let t = self.lop3(x2, Src::Imm(0x807f_ffff), 0xc0);
        let n = self.lop3(t, Src::Imm(0x3f80_0000), 0xfc);
        let k = self.iadd(e, Src::Imm((-127i32) as u32));
        let k = self.iadd(k, Src::Reg(adj));
        (n, k)
    }

    /// `a / b` rounded to nearest even, as `div.rn.f32` (results in the subnormal range may
    /// round twice).
    fn fdiv(&mut self, a: VRef, b: VRef) -> VRef {
        if !self.m.precise {
            let r0 = self.mufu(MufuFn::Rcp, b);
            let one = self.imm(1.0f32.to_bits());
            let e = self.ffma(true, b, r0, one);
            let r1 = self.ffma(false, r0, e, r0);
            let valid = self.fsetp(FCmp::Num, e, Src::Reg(e), false);
            let mut select = Inst::new(Opc::FSel);
            let r = self.r1();
            select.d = Some(r);
            select.a = Some(r1);
            select.b = Src::Reg(r0);
            select.ps = Some((valid, false));
            self.emit(select);
            return self.fmul(a, Src::Reg(r));
        }
        self.fdiv_rn(a, b)
    }

    fn fdiv_rn(&mut self, a: VRef, b: VRef) -> VRef {
        let q = self.r1();
        let ea = self.exp_field(a);
        let eb = self.exp_field(b);
        // the fast sequence is exact where neither operand is special or tiny, the reciprocal
        // is normal and the quotient and its remainder stay normal
        let t1 = self.iadd(ea, Src::Imm((-26i32) as u32));
        let t2 = self.iadd(eb, Src::Imm(u32::MAX));
        let d = self.isub(ea, eb);
        let t3 = self.iadd(d, Src::Imm(124));
        let p1 = self.isetp(ICmp::Lt, false, t1, Src::Imm(229));
        let p2 = self.isetp_ps(ICmp::Lt, false, PredLogic::And, t2, Src::Imm(252), Some((p1, false)));
        let p3 = self.isetp_ps(ICmp::Lt, false, PredLogic::And, t3, Src::Imm(250), Some((p2, false)));
        let fast = self.bool_of(p3, false);
        let res = self.if_else(
            fast,
            |l| {
                let r = l.fdiv_core(a, b);
                l.mov(q, r);
                Ok(())
            },
            |l| {
                // zero, infinity and NaN: a * rcp(b) gives the IEEE answer
                let pa = l.isetp(ICmp::Eq, false, ea, Src::Imm(0xff));
                let pb = l.isetp_ps(ICmp::Eq, false, PredLogic::Or, eb, Src::Imm(0xff), Some((pa, false)));
                let ma = l.lop3(a, Src::Imm(0x7fff_ffff), 0xc0);
                let mb = l.lop3(b, Src::Imm(0x7fff_ffff), 0xc0);
                let pc = l.isetp_ps(ICmp::Eq, false, PredLogic::Or, ma, Src::Zero, Some((pb, false)));
                let pd = l.isetp_ps(ICmp::Eq, false, PredLogic::Or, mb, Src::Zero, Some((pc, false)));
                let special = l.bool_of(pd, false);
                l.if_else(
                    special,
                    |l| {
                        let r = l.mufu(MufuFn::Rcp, b);
                        let v = l.fmul(a, Src::Reg(r));
                        l.mov(q, v);
                        Ok(())
                    },
                    |l| {
                        // both finite and nonzero: divide the significands, then scale
                        let (na, ka) = l.fnormalize(a);
                        let (nb, kb) = l.fnormalize(b);
                        let mut v = l.fdiv_core(na, nb);
                        let mut k = l.isub(ka, kb);
                        let lo = l.imm((-126i32) as u32);
                        let hi = l.imm(127);
                        let bias = l.imm(127 << 23);
                        for _ in 0..3 {
                            let kc = l.imnmx(true, true, k, lo);
                            let kc = l.imnmx(true, false, kc, hi);
                            let scale = l.imad(kc, Src::Imm(1 << 23), Some(bias));
                            v = l.fmul(v, Src::Reg(scale));
                            k = l.isub(k, kc);
                        }
                        l.mov(q, v);
                        Ok(())
                    },
                )
            },
        );
        debug_assert!(res.is_ok());
        q
    }

    fn sqrt_newton(&mut self, x: VRef) -> VRef {
        let y = self.mufu(MufuFn::Rsq, x);
        let s = self.fmul(x, Src::Reg(y));
        let h = self.fmul(y, Src::Imm(0.5f32.to_bits()));
        let e = self.ffma(true, s, s, x);
        self.ffma(false, e, h, s)
    }

    /// `sqrt.rn.f32`.
    fn fsqrt(&mut self, x: VRef) -> VRef {
        let q = self.r1();
        let t = self.iadd(x, Src::Imm(0u32.wrapping_sub(0x0d00_0000)));
        let p = self.isetp(ICmp::Le, false, t, Src::Imm(0x727f_ffff));
        let fast = self.bool_of(p, false);
        let res = self.if_else(
            fast,
            |l| {
                let r = l.sqrt_newton(x);
                l.mov(q, r);
                Ok(())
            },
            |l| {
                let xs = l.fmul(x, Src::Imm(0x5f80_0000)); // 2^64
                let r = l.sqrt_newton(xs);
                let r = l.fmul(r, Src::Imm(0x2f80_0000)); // 2^-32
                let pinf = l.fsetp(FCmp::Eq, x, Src::Imm(0x7f80_0000), true);
                let r = l.sel(pinf, false, Some(x), Src::Reg(r));
                let pnan = l.fsetp(FCmp::Gtu, x, Src::Imm(0x7f80_0000), true);
                let xn = l.fadd(x, Src::Imm(1.0f32.to_bits()));
                let r = l.sel(pnan, false, Some(xn), Src::Reg(r));
                let pneg = l.fsetp(FCmp::Lt, x, Src::Zero, false);
                let nan = l.imm(0x7fff_ffff);
                let r = l.sel(pneg, false, Some(nan), Src::Reg(r));
                let mag = l.lop3(x, Src::Imm(0x7fff_ffff), 0xc0);
                let pz = l.isetp(ICmp::Eq, false, mag, Src::Zero);
                let r = l.sel(pz, false, Some(x), Src::Reg(r));
                l.mov(q, r);
                Ok(())
            },
        );
        debug_assert!(res.is_ok());
        q
    }

    /// `ex2.approx.f32` (no flush): halve below -126 and square the result.
    fn fex2(&mut self, x: VRef) -> VRef {
        let p = self.fsetp(FCmp::Geu, x, Src::Imm((-126.0f32).to_bits()), false);
        let h = self.fmul(x, Src::Imm(0.5f32.to_bits()));
        let t = self.sel(p, false, Some(x), Src::Reg(h));
        let r = self.mufu(MufuFn::Ex2, t);
        let sq = self.fmul(r, Src::Reg(r));
        self.sel(p, false, Some(r), Src::Reg(sq))
    }

    /// `lg2.approx.f32` / `rsqrt.approx.f32` (no flush): scale subnormal inputs by 2^24 first.
    fn prescaled(&mut self, f: MufuFn, x: VRef) -> VRef {
        let p = self.fsetp(FCmp::Geu, x, Src::Imm(0x0080_0000), true);
        let xs = self.fmul(x, Src::Imm(16_777_216.0f32.to_bits()));
        let t = self.sel(p, false, Some(x), Src::Reg(xs));
        let r = self.mufu(f, t);
        let fixed = if f == MufuFn::Lg2 { self.fadd(r, Src::Imm((-24.0f32).to_bits())) } else { self.fmul(r, Src::Imm(4096.0f32.to_bits())) };
        self.sel(p, false, Some(r), Src::Reg(fixed))
    }

    // ---- builtins --------------------------------------------------------------------------

    /// Reduce atan2 to atan on [-tan(pi/8), tan(pi/8)] by reflecting the
    /// octants and rotating around pi/4. The alternating series through
    /// t^17 has truncation error below 3e-9 radians over that interval.
    fn atan2(&mut self, y: VRef, x: VRef) -> VRef {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI, SQRT_2};
        let ax = self.lop3(x, Src::Imm(0x7fff_ffff), 0xc0);
        let ay = self.lop3(y, Src::Imm(0x7fff_ffff), 0xc0);
        let swap = self.fsetp(FCmp::Gt, ay, Src::Reg(ax), false);
        let hi = self.sel(swap, false, Some(ay), Src::Reg(ax));
        let lo = self.sel(swap, false, Some(ax), Src::Reg(ay));
        let ratio = self.fdiv_rn(lo, hi);
        // Equal magnitudes include a pair of infinities. Only two zeros
        // count as the origin so either NaN still propagates.
        let diagonal = self.fsetp(FCmp::Eq, lo, Src::Reg(hi), false);
        let ratio = self.sel(diagonal, true, Some(ratio), Src::Imm(1f32.to_bits()));
        let either = self.lop3(ax, Src::Reg(ay), 0xfc);
        let origin = self.isetp(ICmp::Eq, false, either, Src::Zero);
        let z = self.sel(origin, false, None, Src::Reg(ratio));
        let num = self.fadd(z, Src::Imm((-1f32).to_bits()));
        let den = self.fadd(z, Src::Imm(1f32.to_bits()));
        let inv = self.mufu(MufuFn::Rcp, den);
        let rotated = self.fmul(num, Src::Reg(inv));
        let rotate = self.fsetp(FCmp::Gt, z, Src::Imm((SQRT_2 - 1.0).to_bits()), false);
        let t = self.sel(rotate, false, Some(rotated), Src::Reg(z));
        let base = self.sel(rotate, true, None, Src::Imm(FRAC_PI_4.to_bits()));
        let square = self.fmul(t, Src::Reg(t));
        let mut p = self.imm((1.0f32 / 17.0).to_bits());
        for i in (0..8).rev() {
            let coefficient = self.imm((1.0f32 / (2 * i + 1) as f32).to_bits());
            p = self.ffma(true, p, square, coefficient);
        }
        let a = self.ffma(false, t, p, base);
        let reflected = self.def(Opc::FAdd { neg_a: true, neg_b: false, abs_a: false }, Some(a), Src::Imm(FRAC_PI_2.to_bits()), None);
        let swap = self.fsetp(FCmp::Gt, ay, Src::Reg(ax), false);
        let a = self.sel(swap, false, Some(reflected), Src::Reg(a));
        let left = self.def(Opc::FAdd { neg_a: true, neg_b: false, abs_a: false }, Some(a), Src::Imm(PI.to_bits()), None);
        let negative = self.isetp(ICmp::Lt, true, x, Src::Zero);
        let a = self.sel(negative, false, Some(left), Src::Reg(a));
        let sign = self.lop3(y, Src::Imm(0x8000_0000), 0xc0);
        self.lop3(a, Src::Reg(sign), 0x3c)
    }

    fn local_index(&mut self) -> VRef {
        let [bx, by, bz] = self.layout.workgroup;
        let x = self.s2r(SpecialReg::TidX);
        if by == 1 && bz == 1 {
            return x;
        }
        let y = self.s2r(SpecialReg::TidY);
        let row = if bz == 1 {
            y
        } else {
            let z = self.s2r(SpecialReg::TidZ);
            self.imad(z, Src::Imm(by), Some(y))
        };
        self.imad(row, Src::Imm(bx), Some(x))
    }

    fn activemask(&mut self) -> VRef {
        self.def(Opc::Vote, None, Src::Zero, None)
    }

    fn shfl(&mut self, mode: ShflMode, x: VRef, lane: Src<VRef>, clamp: u16) -> VRef {
        match lane {
            Src::Imm(k) => self.def(Opc::Shfl { mode, lane: Some((k & 31) as u8), clamp }, Some(x), Src::Zero, None),
            Src::Zero => self.def(Opc::Shfl { mode, lane: Some(0), clamp }, Some(x), Src::Zero, None),
            l => self.def(Opc::Shfl { mode, lane: None, clamp }, Some(x), l, None),
        }
    }

    fn combine(&mut self, op: Builtin, s: IrScalar, a: VRef, b: VRef) -> R<VRef> {
        Ok(match op {
            Builtin::SubgroupAdd => self.arith(BinOp::Add, s, a, b)?,
            _ => {
                let max = op == Builtin::SubgroupMax;
                if s == F32 {
                    self.def(Opc::FMnmx { max }, Some(a), Src::Reg(b), None)
                } else {
                    self.imnmx(s.is_signed(), max, a, b)
                }
            }
        })
    }

    fn subgroup_reduce(&mut self, op: Builtin, s: IrScalar, val: VRef) -> R<VRef> {
        let s = match s {
            F32 | I32 | U32 => s,
            I8 | I16 => I32,
            U8 | U16 => U32,
            s => return Err(format!("SASS subgroup reduction of {s:?}")),
        };
        let acc = self.copy(val);
        let mask = self.activemask();
        let full = |l: &mut Self| -> R<()> {
            for shift in [16, 8, 4, 2, 1] {
                let r = l.shfl(ShflMode::Bfly, acc, Src::Imm(shift), 0x1f);
                let t = l.combine(op, s, acc, r)?;
                l.mov(acc, t);
            }
            Ok(())
        };
        // a partial warp: every active lane's value in lane order
        let partial = |l: &mut Self| -> R<()> {
            let identity = match (op, s) {
                (Builtin::SubgroupAdd, F32) => 0,
                (Builtin::SubgroupAdd, _) => 0,
                (Builtin::SubgroupMin, F32) => f32::INFINITY.to_bits(),
                (Builtin::SubgroupMin, I32) => i32::MAX as u32,
                (Builtin::SubgroupMin, _) => u32::MAX,
                (_, F32) => f32::NEG_INFINITY.to_bits(),
                (_, I32) => i32::MIN as u32,
                _ => 0,
            };
            let init = l.imm(identity);
            let res = l.copy(init);
            let zero = l.imm(0);
            let k = l.copy(zero);
            l.loop_(
                |l| {
                    let v = l.shfl(ShflMode::Idx, val, Src::Reg(k), 0x1f);
                    let bits = l.def(Opc::Shf(ShfKind::RightU32), None, Src::Reg(k), Some(mask));
                    let bit = l.lop3(bits, Src::Imm(1), 0xc0);
                    let c = l.combine(op, s, res, v)?;
                    let p = l.pred_of(bit);
                    let nv = l.sel(p, false, Some(c), Src::Reg(res));
                    l.mov(res, nv);
                    let k2 = l.iadd(k, Src::Imm(1));
                    l.mov(k, k2);
                    let pd = l.isetp(ICmp::Eq, false, k, Src::Imm(32));
                    let done = l.bool_of(pd, false);
                    l.break_if(done);
                    Ok(())
                },
                |_| Ok(()),
            )?;
            l.mov(acc, res);
            Ok(())
        };
        let threads: u64 = self.layout.workgroup.iter().map(|&x| x as u64).product();
        if threads >= 32 {
            let pf = self.isetp(ICmp::Eq, false, mask, Src::Imm(u32::MAX));
            let is_full = self.bool_of(pf, false);
            self.if_else(is_full, full, partial)?;
        } else {
            partial(self)?;
        }
        Ok(acc)
    }

    fn tile(&self, ty: TyId) -> R<Tile> {
        match self.m.get(ty) {
            IrTy::CooperativeMatrix(cm) => Tile::new(*cm),
            _ => Err("expected cooperative matrix".into()),
        }
    }

    fn convert_tile(&mut self, src: Tile, dst: Tile, v: Value) -> R<Value> {
        if src.cm.scalar == dst.cm.scalar {
            return Ok(v);
        }
        let mut scalars = Vec::new();
        for r in v {
            match src.cm.scalar {
                CooperativeScalar::F32 => scalars.push(r),
                CooperativeScalar::F16 => {
                    for half in [HalfSel::H0, HalfSel::H1] {
                        scalars.push(self.def(Opc::F2F16 { half }, None, Src::Reg(r), None));
                    }
                }
                CooperativeScalar::BF16 => {
                    scalars.push(self.imad(r, Src::Imm(1 << 16), None));
                    scalars.push(self.lop3(r, Src::Imm(0xffff0000), 0xc0));
                }
                _ => return Err("unsupported matrix conversion".into()),
            }
        }
        if dst.cm.scalar == CooperativeScalar::F32 {
            return Ok(scalars);
        }
        let kind = match dst.cm.scalar {
            CooperativeScalar::F16 => F16PackKind::F16x2,
            CooperativeScalar::BF16 => F16PackKind::Bf16x2,
            _ => return Err("unsupported matrix conversion".into()),
        };
        Ok(scalars.chunks_exact(2).map(|p| self.def(Opc::F2Fp { kind }, Some(p[1]), Src::Reg(p[0]), None)).collect())
    }

    fn mma(&mut self, op: Builtin, args: &[ExprId], in_place: Option<&[VRef]>) -> R<Value> {
        let scaled = op == Builtin::CooperativeMulAddScaled;
        if args.len() != if scaled { 6 } else { 3 } {
            return Err("invalid MMA operand count".into());
        }
        let [a, b, c] = [args[0], args[1], args[2]].map(|id| self.tile(self.f.ty_of(id)));
        let (a, b, c) = (a?, b?, c?);
        if a.cm.usage != CooperativeUse::A
            || b.cm.usage != CooperativeUse::B
            || c.cm.usage != CooperativeUse::Accumulator
            || a.cm.cols != b.cm.rows
            || a.cm.rows != c.cm.rows
            || b.cm.cols != c.cm.cols
        {
            return Err("incompatible MMA fragments".into());
        }
        use CooperativeScalar as S;
        let kind = match (a.cm.scalar, b.cm.scalar, c.cm.scalar, scaled) {
            (S::F16, S::F16, S::F32, false) => HmmaKind::F16,
            (S::BF16, S::BF16, S::F32, false) => HmmaKind::Bf16,
            (S::F16, S::F16, S::F16, false) => HmmaKind::F16Acc,
            (S::I8, S::I8, S::I32, false) if a.cols == 16 => HmmaKind::ImmaS8K16,
            (S::I8, S::I8, S::I32, false) => HmmaKind::ImmaS8,
            (S::F8E4M3 | S::F8E5M2, S::F8E4M3 | S::F8E5M2, S::F32, false) => {
                let fp = |s| if s == S::F8E4M3 { Fp8::E4M3 } else { Fp8::E5M2 };
                HmmaKind::Qmma { a: fp(a.cm.scalar), b: fp(b.cm.scalar) }
            }
            (S::F4E2M1, S::F4E2M1, S::F32, true) => {
                if a.cm.rows != 16 || a.cm.cols != 64 || !matches!(b.cm.cols, 8 | 16)
                    || args[3..5].iter().any(|&id| self.f.ty_of(id) != TY_U32)
                {
                    return Err("scaled MMA needs one M16 K64 tile, N8 or N16 and two u32 scales".into());
                }
                HmmaKind::Omma(match literal_index(self.f, args[5]) {
                    Some(0) => BlockScale::Ue8M0,
                    Some(1) => BlockScale::Ue4M3,
                    _ => return Err("unknown FP4 block scale format".into()),
                })
            }
            _ => return Err("unsupported MMA operands or accumulator".into()),
        };
        let av = self.value(args[0])?;
        let bv = self.value(args[1])?;
        let cv = self.value(args[2])?;
        let scales = if scaled {
            Some(MmaScales { a: self.value(args[3])?[0], b: self.value(args[4])?[0], selector: ScaleSelector::Zero })
        } else { None };
        let out = if let Some(dst) = in_place { dst.to_vec() } else { self.fresh(self.f.ty_of(args[2]))? };
        for r in 0..a.cm.rows / 16 {
            for j in 0..b.cm.cols / 8 {
                let ci = c.start(r, j);
                let mut acc = self.gather(&cv[ci..ci + c.words as usize]);
                for k in 0..a.cm.cols / a.cols {
                    let ai = a.start(r, k);
                    let bi = b.start(k, j);
                    let mut inst = Inst::new(Opc::Hmma { kind });
                    inst.a = Some(self.gather(&av[ai..ai + a.words as usize]));
                    inst.b = Src::Reg(self.gather(&bv[bi..bi + b.words as usize]));
                    inst.c = Some(acc);
                    inst.d = Some(out[ci]);
                    // URZ selects A from lanes 4q and 4q+1, B from 4q.
                    // The second N8 atom's B scales reside in 4q+1.
                    inst.scales = scales.map(|mut s| {
                        if j == 1 { s.b = self.shfl(ShflMode::Bfly, s.b, Src::Imm(1), 31); }
                        s
                    });
                    self.emit(inst);
                    acc = out[ci];
                }
            }
        }
        Ok(out)
    }

    fn tile_address(&mut self, m: TileMemory, outer: VRef, inner: VRef, bytes: u32) -> VRef {
        if !m.global {
            let stride = self.imad(m.stride, Src::Imm(m.elem_bytes), None);
            let row = self.imad(outer, Src::Reg(stride), Some(m.base));
            return self.imad(inner, Src::Imm(bytes), Some(row));
        }
        let mut row = self.def(Opc::IMadWide { signed: false }, Some(outer), Src::Reg(m.stride), None);
        // Multiply the full row offset by the backing element's size.
        for _ in 0..m.elem_bytes.trailing_zeros() {
            row = self.def(Opc::IAdd { neg_a: false, neg_b: false, wide: true }, Some(row), Src::Reg(row), None);
        }
        let row = self.def(Opc::IAdd { neg_a: false, neg_b: false, wide: true }, Some(m.base), Src::Reg(row), None);
        self.def(Opc::IMadWide { signed: false }, Some(inner), Src::Imm(bytes), Some(row))
    }

    fn matrix_memory(&mut self, op: Builtin, ty: TyId, args: &[ExprId], dst: Option<&[VRef]>) -> R<Value> {
        self.matrix_memory_aligned(op, ty, args, dst, None)
    }

    fn matrix_memory_aligned(&mut self, op: Builtin, ty: TyId, args: &[ExprId], dst: Option<&[VRef]>, known: Option<bool>) -> R<Value> {
        use CooperativeUse::*;
        let store = op == Builtin::CooperativeStore;
        let ty = if store { self.f.ty_of(args[1]) } else { ty };
        let tile = self.tile(ty)?;
        let (global, base, off, elem) = match self.place(args[0])? {
            Place::Shared { base, off, ty } => (false, base, off, ty),
            Place::Global { base, off, ty } => (true, base, off, ty),
            _ => return Err("matrix memory needs global or shared storage".into()),
        };
        let stride_id = args[1 + usize::from(store)];
        let stride = self.value(stride_id)?[0];
        let elem_bytes = ir_array_stride(self.m, elem);
        if !elem_bytes.is_power_of_two() {
            return Err(format!("unsupported matrix backing element stride {elem_bytes}"));
        }
        let (col_major, swizzle32) = match literal_index(self.f, args[2 + usize::from(store)]) {
            Some(code @ 0..=3) => (code & 1 != 0, code & 2 != 0),
            _ => return Err("unknown or nonconstant matrix layout".into()),
        };
        let divisor = 16u64 >> elem_bytes.trailing_zeros().min(4);
        let aligned = !global
            && matches!(self.f.exprs[args[0] as usize].kind,ExprKind::Index(array,off)
            if matches!(self.f.exprs[array as usize].kind,ExprKind::Global(g) if self.m.globals[g as usize].kind==IrGlobalKind::Io(IrIo::Workgroup))
            && self.expr_facts(off).1 >= divisor.trailing_zeros() && self.expr_facts(stride_id).1 >= divisor.trailing_zeros());
        let (base, offset) = if swizzle32 {
            if !aligned || store || tile.cm.usage == Accumulator || tile.cm.scalar.bits() != 16 {
                return Err("swizzle32 requires an aligned shared 16-bit A or B load".into());
            }
            // Folded index terms participate in the permutation. The array's own
            // displacement does not, even when it happens to contain bit 7.
            let ExprKind::Index(array, _) = self.f.exprs[args[0] as usize].kind else { unreachable!() };
            let Place::Shared { off: root, .. } = self.place(array)? else { unreachable!() };
            let relative = self.iadd(base, Src::Imm((off - root) as u32));
            (relative, root as i32)
        } else {
            self.reach(global, base, off)?
        };
        let m = TileMemory { global, base, offset, stride, elem_bytes, col_major, swizzle32 };
        let regs = if store {
            self.value(args[1])?
        } else if let Some(dst) = dst {
            dst.to_vec()
        } else {
            self.fresh(ty)?
        };
        let lane = self.s2r(SpecialReg::LaneId);
        let transpose = (tile.cm.usage == A) == col_major;
        let ldsm = !store && !global && tile.cm.usage != Accumulator && (!transpose || tile.cm.scalar.bits() == 16);
        let direct = if tile.cm.usage == Accumulator { !col_major } else { !transpose };
        let fast = |l: &mut Self| {
            if ldsm {
                l.ldmatrix(tile, m, lane, &regs)
            } else {
                l.direct_tile(tile, m, lane, &regs, store, true)
            }
        };
        if store && tile.cm.scalar.bits() == 4 && !direct {
            return Err("transposed FP4 stores would split a byte across lanes".into());
        }
        if !ldsm && !direct {
            self.direct_tile(tile, m, lane, &regs, store, false)?
        } else if aligned || known == Some(true) {
            fast(self)?
        } else if known == Some(false) {
            self.direct_tile(tile, m, lane, &regs, store, false)?
        } else {
            let base = self.iadd(base, Src::Imm(offset as u32));
            let stride = self.imad(stride, Src::Imm(elem_bytes), None);
            let either = self.lop3(base, Src::Reg(stride), 0xfc);
            let bits = self.lop3(either, Src::Imm(15), 0xc0);
            let p = self.isetp(ICmp::Eq, false, bits, Src::Zero);
            let aligned = self.bool_of(p, false);
            self.if_else(aligned, fast, |l| l.direct_tile(tile, m, lane, &regs, store, false))?;
        }
        Ok(if store { vec![] } else { regs })
    }

    fn ldmatrix(&mut self, t: Tile, m: TileMemory, lane: VRef, regs: &[VRef]) -> R<()> {
        let a = t.cm.usage == CooperativeUse::A;
        for r in 0..t.cm.rows / t.rows {
            let mut c = 0;
            while c < t.cm.cols / t.cols {
                let pair = !a && c + 1 < t.cm.cols / t.cols;
                let n = t.words * if pair { 2 } else { 1 };
                let count = match n {
                    1 => LdsmCount::X1,
                    2 => LdsmCount::X2,
                    4 => LdsmCount::X4,
                    _ => return Err("invalid LDSM tuple".into()),
                };
                let idx = self.lop3(lane, Src::Imm(n * 8 - 1), 0xc0);
                let sel = self.shr_imm(idx, 3, false);
                let lane8 = self.lop3(idx, Src::Imm(7), 0xc0);
                let segments = if a { t.rows / 8 } else { t.rows * t.cm.scalar.bits() / 128 };
                let lo = self.lop3(sel, Src::Imm(segments - 1), 0xc0);
                let hi = self.shr_imm(sel, segments.trailing_zeros(), false);
                let (o, i, ob, ib) = if m.col_major { (hi, lo, c * t.cols, r * t.rows) } else { (lo, hi, r * t.rows, c * t.cols) };
                let o = self.imad(o, Src::Imm(8), Some(lane8));
                let o = self.iadd(o, Src::Imm(ob));
                let i0 = (ib != 0).then(|| self.imm(ib * t.cm.scalar.bits() / 8));
                let i = self.imad(i, Src::Imm(16), i0);
                let address = self.tile_address(m, o, i, 1);
                let address = if m.swizzle32 {
                    // Same 16-byte half swap as the producer, relative to the array.
                    let bit = self.lop3(address, Src::Imm(128), 0xc0);
                    let flip = self.shr_imm(bit, 3, false);
                    self.lop3(address, Src::Reg(flip), 0x3c)
                } else { address };
                let mut inst = Inst::new(Opc::Ldsm { count, trans: a == m.col_major, offset: m.offset });
                inst.d = Some(regs[t.start(r, c)]);
                inst.a = Some(address);
                self.emit(inst);
                c += if pair { 2 } else { 1 };
            }
        }
        Ok(())
    }

    fn direct_tile(&mut self, t: Tile, m: TileMemory, lane: VRef, regs: &[VRef], store: bool, aligned: bool) -> R<()> {
        use CooperativeUse::*;
        let bits = t.cm.scalar.bits();
        let pack = 32 / bits;
        let row_lane = self.shr_imm(lane, 2, false);
        let q = self.lop3(lane, Src::Imm(3), 0xc0);
        for rb in 0..t.cm.rows / t.rows {
            for cb in 0..t.cm.cols / t.cols {
                let mut w = 0;
                while w < t.words {
                    let ri = t.start(rb, cb) + w as usize;
                    let d = regs[ri];
                    let (rx, rs, ro, cx, cs, co) = match t.cm.usage {
                        A => (row_lane, 1, w % 2 * 8, q, pack, w / 2 * 4 * pack),
                        B => (q, pack, w * 4 * pack, row_lane, 1, 0),
                        Accumulator => (row_lane, 1, w * pack / 2 * 8, q, 2, w * pack % 2),
                    };
                    let r0 = self.imm(rb * t.rows + ro);
                    let row = self.imad(rx, Src::Imm(rs), Some(r0));
                    let c0 = self.imm(cb * t.cols + co);
                    let col = self.imad(cx, Src::Imm(cs), Some(c0));
                    let pair = aligned && t.cm.usage == Accumulator && bits == 32;
                    // A contiguous K run owns both nibbles of each byte. Only
                    // transposed loads need to select individual nibbles.
                    let nibble = bits == 4 && (t.cm.usage == A) == m.col_major;
                    let step = if bits == 4 && !nibble { 2 } else { 1 };
                    let width = if pair {
                        MemWidth::B64
                    } else if aligned || bits == 32 {
                        MemWidth::B32
                    } else {
                        if bits <= 8 { MemWidth::U8 } else { MemWidth::U16 }
                    };
                    let mut low = None;
                    for p in (0..if aligned { 1 } else { pack }).step_by(step as usize) {
                        let row = if p != 0 && t.cm.usage == B { self.iadd(row, Src::Imm(p)) } else { row };
                        let col = if p != 0 && t.cm.usage != B { self.iadd(col, Src::Imm(p)) } else { col };
                        let (outer, inner) = if m.col_major { (col, row) } else { (row, col) };
                        let (addr, offset) = if t.cm.usage == Accumulator && bits == 32 && !m.col_major {
                            // Every word in the pair shares a row and lane column.
                            // The tile column and component are constant byte offsets.
                            let addr = self.tile_address(m, row, q, 8);
                            self.reach(m.global, addr, i64::from(m.offset) + 4 * i64::from(cb * t.cols + co))?
                        } else if bits == 4 {
                            let byte = self.shr_imm(inner, 1, false);
                            (self.tile_address(m, outer, byte, 1), m.offset)
                        } else {
                            (self.tile_address(m, outer, inner, bits / 8), m.offset)
                        };
                        let opc = match (m.global, store) {
                            (true, true) => Opc::Stg { width, offset },
                            (false, true) => Opc::Sts { width, offset },
                            (true, false) => Opc::Ldg { width, offset },
                            (false, false) => Opc::Lds { width, offset },
                        };
                        let mut inst = Inst::new(opc);
                        inst.a = Some(addr);
                        if store {
                            inst.b = Src::Reg(if pair {
                                self.gather(&regs[ri..ri + 2])
                            } else if p == 0 {
                                d
                            } else {
                                self.shr_imm(d, p * bits, false)
                            });
                            self.emit(inst);
                        } else if matches!(width, MemWidth::U8 | MemWidth::U16) {
                            let x = self.def(opc, Some(addr), Src::Zero, None);
                            let x = if nibble {
                                let odd = self.lop3(inner, Src::Imm(1), 0xc0);
                                let shift = self.imad(odd, Src::Imm(4), None);
                                let part = self.def(Opc::Shf(ShfKind::RightU32), None, Src::Reg(shift), Some(x));
                                self.lop3(part, Src::Imm(15), 0xc0)
                            } else { x };
                            let word = if p == 0 { x } else { self.imad(x, Src::Imm(1 << (p * bits)), low) };
                            if p + step == pack { self.mov(d, word); }
                            low = Some(word);
                        } else {
                            inst.d = Some(d);
                            self.emit(inst)
                        }
                    }
                    w += if pair { 2 } else { 1 };
                }
            }
        }
        Ok(())
    }

    /// Rebase displacements that do not fit the instruction, preserving the high word
    /// of global addresses across both positive and negative displacements.
    fn bounded_address(&mut self, global: bool, base: VRef, off: i64, range: std::ops::Range<i64>) -> (VRef, i32) {
        if range.contains(&off) {
            return (base, off as i32);
        }
        let lo = self.imm(off as u32);
        if global {
            let hi = self.imm((off >> 32) as u32);
            let addend = self.gather(&[lo, hi]);
            (self.def(Opc::IAdd { wide: true, neg_a: false, neg_b: false }, Some(base), Src::Reg(addend), None), 0)
        } else {
            (self.iadd(base, self.src(lo)), 0)
        }
    }

    fn async_copy(&mut self, op: Builtin, args: &[ExprId]) -> R<Value> {
        let &[dst, src, count] = args else { return Err("async copy needs a destination, source and byte count".into()) };
        let Place::Shared { base: sm, off: so, .. } = self.place(dst)? else { return Err("async copy needs shared destination".into()) };
        let Place::Global { base: gm, off: go, .. } = self.place(src)? else { return Err("async copy needs global source".into()) };
        let n = self.value(count)?[0];
        let n = self.convert(n, self.scalar(self.f.ty_of(count))?, U32)?;
        let bypass = op == Builtin::AsyncCopy16;
        let width = if bypass { MemWidth::B128 } else { MemWidth::B64 };
        let bytes = width.bytes();
        let (mode, gm, go, pred) = match self.konst(n) {
            Some(0) => (LdgstsMode::ZeroAll, gm, go, None),
            Some(k) if k == bytes => (LdgstsMode::Full, gm, go, None),
            Some(k) if k < bytes => (LdgstsMode::ZFill, gm, go + i64::from(bytes - k), None),
            Some(k) => return Err(format!("async copy of {bytes} bytes with source size {k}")),
            None => {
                let p = self.isetp(ICmp::Ne, false, n, Src::Zero);
                let delta = self.def(Opc::IAdd { neg_a: true, neg_b: false, wide: false }, Some(n), Src::Imm(bytes), None);
                let z = self.lop3(delta, Src::Imm(bytes - 1), 0xc0);
                let addr = self.def(Opc::IMadWide { signed: false }, Some(z), Src::Imm(1), Some(gm));
                (LdgstsMode::ZFill, addr, go, Some((p, false)))
            }
        };
        let (sm, sm_off) = self.bounded_address(false, sm, so, -(1 << 19)..1 << 19);
        let (gm, gm_off) = self.bounded_address(true, gm, go, -2048..2048);
        let mut i = Inst::new(Opc::Ldgsts { width, bypass, mode, sm_off, gm_off });
        i.a = Some(gm);
        i.b = Src::Reg(sm);
        i.ps = pred;
        self.emit(i);
        Ok(vec![])
    }

    fn extract_bits(&mut self, x: VRef, off: VRef, len: VRef, signed: bool) -> VRef {
        if let (Some(off), Some(len)) = (self.konst(off), self.konst(len)) {
            let off = off & 255;
            let len = (len & 255).min(32);
            if len == 0 {
                return self.imm(0);
            }
            if off >= 32 {
                return if signed { self.shr_imm(x, 31, true) } else { self.imm(0) };
            }
            let v = if off == 0 { x } else { self.shr_imm(x, off, signed) };
            if len >= 32 - off {
                return v;
            }
            if signed {
                let v = self.imad(v, Src::Imm(1 << (32 - len)), None);
                return self.shr_imm(v, 32 - len, true);
            }
            return self.lop3(v, Src::Imm((1 << len) - 1), 0xc0);
        }
        let pos = self.lop3(off, Src::Imm(255), 0xc0);
        let n = self.lop3(len, Src::Imm(255), 0xc0);
        let thirty_two = self.imm(32);
        let n = self.imnmx(false, false, n, thirty_two);
        let shift = self.isub(thirty_two, n);
        let right = if signed { ShfKind::RightS32 } else { ShfKind::RightU32 };
        let within = self.isetp(ICmp::Lt, false, pos, Src::Imm(32));
        let shifted = self.def(Opc::Shf(right), None, Src::Reg(pos), Some(x));
        let beyond = if signed { Src::Reg(self.shr_imm(x, 31, true)) } else { Src::Zero };
        let shifted = self.sel(within, false, Some(shifted), beyond);
        let v = self.def(Opc::Shf(ShfKind::LeftU32), Some(shifted), Src::Reg(shift), None);
        let field = self.def(Opc::Shf(right), None, Src::Reg(shift), Some(v));
        let nonempty = self.isetp(ICmp::Ne, false, n, Src::Zero);
        self.sel(nonempty, false, Some(field), Src::Zero)
    }

    fn atomic(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> R<Value> {
        let (place, values) = args.split_first().ok_or("atomic needs a place")?;
        if values.len() != if op == Builtin::AtomicCas { 2 } else { 1 } {
            return Err("invalid atomic argument count".into());
        }
        let (global, base, off) = match self.place(*place)? {
            Place::Shared { base, off, .. } => (false, base, off),
            Place::Global { base, off, .. } => (true, base, off),
            _ => return Err("atomic needs a storage or workgroup element".into()),
        };
        let scalar = self.scalar(ty)?;
        if !matches!(scalar, F32 | U32 | I32) {
            return Err(format!("unsupported atomic type {scalar:?}"));
        }
        let (base, offset) = self.bounded_address(global, base, off, 0..1 << 22);
        let val = self.value(values[0])?[0];
        let opcode = |op| {
            let signed = matches!(op, AtomOp::Add | AtomOp::Min | AtomOp::Max) && scalar == I32;
            if global {
                Opc::Atomg { op, signed, offset }
            } else {
                Opc::Atoms { op, signed, offset }
            }
        };
        if !global && scalar == F32 && matches!(op, Builtin::AtomicAdd | Builtin::AtomicMin | Builtin::AtomicMax) {
            let (initial, disp) = self.reach(false, base, i64::from(offset))?;
            let old = self.def(Opc::Lds { width: MemWidth::B32, offset: disp }, Some(initial), Src::Zero, None);
            self.loop_(
                |l| {
                    let next = if op == Builtin::AtomicAdd {
                        l.fadd(old, Src::Reg(val))
                    } else {
                        l.def(Opc::FMnmx { max: op == Builtin::AtomicMax }, Some(old), Src::Reg(val), None)
                    };
                    let pair = l.gather(&[old, next]);
                    let prev = l.def(opcode(AtomOp::Cas), Some(base), Src::Reg(pair), None);
                    let eq = l.isetp(ICmp::Eq, false, prev, Src::Reg(old));
                    let done = l.bool_of(eq, false);
                    l.break_if(done);
                    l.mov(old, prev);
                    Ok(())
                },
                |_| Ok(()),
            )?;
            return Ok(vec![old]);
        }
        let atom = match op {
            Builtin::AtomicCas => AtomOp::Cas,
            Builtin::AtomicExch => AtomOp::Exch,
            Builtin::AtomicAdd if scalar == F32 => AtomOp::FAdd,
            Builtin::AtomicAdd => AtomOp::Add,
            Builtin::AtomicMin if scalar != F32 => AtomOp::Min,
            Builtin::AtomicMax if scalar != F32 => AtomOp::Max,
            _ => return Err(format!("unsupported {op:?} on {scalar:?}")),
        };
        let data = if atom == AtomOp::Cas {
            let desired = self.value(values[1])?[0];
            self.gather(&[val, desired])
        } else {
            val
        };
        Ok(vec![self.def(opcode(atom), Some(base), Src::Reg(data), None)])
    }

    fn builtin(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> R<Value> {
        use Builtin::*;
        let f = self.f;
        match op {
            Min | Max if ty == TY_U64 => {
                if args.len() != 2 || args.iter().any(|id| f.ty_of(*id) != TY_U64) { return Err("expected scalar u64 operands".into()); }
                let x = self.value(args[0])?;
                let y = self.value(args[1])?;
                let p = self.wide_cmp(if op == Min { BinOp::Lt } else { BinOp::Gt }, &x, &y);
                return Ok(x.into_iter().zip(y).map(|(a, b)| self.sel(p, false, Some(a), self.src(b))).collect());
            }
            ArrayLength => {
                let g = self.m.array_length_global(f, args).ok_or("expected a runtime storage array")?;
                let offset = self.layout.array_length_offset(g).ok_or("missing SASS array length slot")?;
                return Ok(vec![self.ldc(self.isa.param_cbank_offset() as u32 + offset, false)?]);
            }
            AsyncCopy16 | AsyncCopy8 => return self.async_copy(op, args),
            AtomicAdd | AtomicMin | AtomicMax | AtomicCas | AtomicExch => return self.atomic(op, ty, args),
            AsyncCommit | AsyncWaitAll => {
                self.emit(Inst::new(Opc::Ldgdepbar));
                if op == AsyncWaitAll {
                    self.emit(Inst::new(Opc::Depbar { bar: 0, count: 0 }));
                }
                return Ok(vec![]);
            }
            AsyncWait => {
                let &[arg] = args else { return Err("async_wait expects one constant count".into()) };
                let count = self.value(arg)?[0];
                let Some(count @ 0..=63) = self.konst(count) else { return Err("async_wait requires a constant count in 0..=63".into()) };
                self.emit(Inst::new(Opc::Depbar { bar: 0, count: count as u8 }));
                return Ok(vec![]);
            }
            SubgroupBarrier => {
                let mut sync = Inst::new(Opc::Warpsync { all: false });
                sync.a = Some(self.activemask());
                self.emit(sync);
                return Ok(vec![]);
            }
            Dpdx | Dpdy => {
                let &[arg] = args else { return Err("a derivative takes one value".into()) };
                let x = self.value(arg)?;
                let mut out = Vec::with_capacity(x.len());
                for r in x {
                    out.push(self.derivative(r, op == Dpdy)?);
                }
                return Ok(out);
            }
            CooperativeLoad | CooperativeStore => return self.matrix_memory(op, ty, args, None),
            CooperativeMulAdd | CooperativeMulAddScaled => return self.mma(op, args, None),
            Inverse => return Err("SASS: matrix inverse is not lowered".into()),
            CooperativeLen | CooperativeRowOf | CooperativeColOf => {
                let t = self.tile(f.ty_of(args[0]))?;
                let count = t.cm.rows * t.cm.cols / 32;
                if op == CooperativeLen { return Ok(vec![self.imm(count)]); }
                if t.cm.usage != CooperativeUse::Accumulator { return Err("expected accumulator coordinates".into()); }
                let row = op == CooperativeRowOf;
                let lane = self.s2r(SpecialReg::LaneId);
                let base = if row { self.shr_imm(lane, 2, false) } else {
                    let quad_lane = self.lop3(lane, Src::Imm(3), 0xc0);
                    self.imad(quad_lane, Src::Imm(2), None)
                };
                let cols = t.cm.cols / 8;
                if let Some(i) = self.expr_facts(args[1]).0 {
                    if i >= count { return Err("matrix element index out of bounds".into()); }
                    let off = if row { (i / 4 / cols) * 16 + (i & 2) * 4 } else { (i / 4 % cols) * 8 + (i & 1) };
                    return Ok(vec![if off == 0 { base } else { self.iadd(base, Src::Imm(off)) }]);
                }
                let index = self.value(args[1])?[0];
                let atom = self.shr_imm(index, 2, false);
                let divisor = self.imm(cols);
                let block = self.idiv(row, false, atom, divisor);
                let local = self.lop3(index, Src::Imm(if row { 2 } else { 1 }), 0xc0);
                let pos = self.imad(local, Src::Imm(if row { 4 } else { 1 }), Some(base));
                return Ok(vec![self.imad(block, Src::Imm(if row { 16 } else { 8 }), Some(pos))]);
            }
            CooperativeGet | CooperativeSet => {
                let t = self.tile(f.ty_of(args[0]))?;
                let count = t.cm.rows * t.cm.cols / 32;
                let bits = t.cm.scalar.bits();
                let pack = 32 / bits;
                let mut v = self.value(args[0])?;
                let lit = self.expr_facts(args[1]).0;
                if lit.is_some_and(|i| i >= count) { return Err("matrix element index out of bounds".into()); }
                let dyn_idx = if lit.is_none() { Some(self.value(args[1])?[0]) } else { None };
                let new = if op == CooperativeSet { Some(self.value(args[2])?[0]) } else { None };
                let mut selected = None;
                for i in 0..count {
                    if lit.is_some_and(|j| i != j) { continue; }
                    let word = &mut v[(i / pack) as usize];
                    let shift = i % pack * bits;
                    let mask = u32::MAX >> (32 - bits);
                    let pred = dyn_idx.map(|idx| self.isetp(ICmp::Eq, false, idx, Src::Imm(i)));
                    if let Some(val) = new {
                        let merged = if bits == 32 { val } else {
                            let old = self.lop3(*word, Src::Imm(!(mask << shift)), 0xc0);
                            let field = self.lop3(val, Src::Imm(mask), 0xc0);
                            self.imad(field, Src::Imm(1 << shift), Some(old))
                        };
                        *word = if let Some(p) = pred { self.sel(p, false, Some(merged), Src::Reg(*word)) } else { merged };
                    } else {
                        let val = if bits == 32 { *word } else {
                            let top = self.imad(*word, Src::Imm(1 << (32 - bits - shift)), None);
                            self.shr_imm(top, 32 - bits, t.cm.scalar.is_signed())
                        };
                        selected = Some(match (pred, selected) {
                            (Some(p), Some(prev)) => self.sel(p, false, Some(val), Src::Reg(prev)),
                            _ => val,
                        });
                    }
                }
                return Ok(if let Some(val) = selected { vec![val] } else { v });
            }
            CooperativeRepackCToA => {
                let src = self.tile(f.ty_of(args[0]))?;
                let dst = self.tile(ty)?;
                if src.cm.usage != CooperativeUse::Accumulator || dst.cm.usage != CooperativeUse::A
                    || src.cm.rows != dst.cm.rows || src.cm.cols != dst.cm.cols || dst.cm.scalar.bits() != 16 {
                    return Err("unsupported matrix repack".into());
                }
                let x = self.value(args[0])?;
                return self.convert_tile(src, dst, x);
            }
            CooperativeRowScale => {
                let t = self.tile(ty)?;
                let v = self.value(args[0])?;
                let scale = self.value(args[1])?;
                let pair = [scale[0], scale[1]];
                match t.cm.scalar {
                    CooperativeScalar::F32 => return Ok(v.into_iter().enumerate().map(|(i, r)| self.fmul(r, Src::Reg(pair[i / 2 % 2]))).collect()),
                    CooperativeScalar::F16 => {
                        let packed = pair.map(|r| self.def(Opc::F2Fp { kind: F16PackKind::F16x2 }, Some(r), Src::Reg(r), None));
                        return Ok(v.into_iter().enumerate().map(|(i, r)| self.def(Opc::HMul2, Some(r), Src::Reg(packed[i % 2]), None)).collect());
                    }
                    _ => return Err("unsupported row scale".into()),
                }
            }
            CooperativeScale => {
                let tile = self.tile(ty)?;
                let v = self.value(args[0])?;
                let scalar = tile.cm.scalar.ir_scalar().ok_or("unsupported matrix scale")?;
                let factor = self.value(args[1])?[0];
                let scaled = self.convert(factor, self.scalar(f.ty_of(args[1]))?, scalar)?;
                if scalar == F16 {
                    let h = self.imad(scaled, Src::Imm(0x10001), None);
                    return Ok(v.into_iter().map(|r| self.def(Opc::HMul2, Some(r), Src::Reg(h), None)).collect());
                }
                if scalar == F32 {
                    return Ok(v.into_iter().map(|r| self.fmul(r, Src::Reg(scaled))).collect());
                }
                if scalar == I32 {
                    return Ok(v.into_iter().map(|r| self.imad(r, Src::Reg(scaled), None)).collect());
                }
                if scalar != BF16 { return Err("unsupported matrix scale".into()); }
                let factor = self.convert(scaled, BF16, F32)?;
                return Ok(v
                    .into_iter()
                    .map(|r| {
                        let lo = self.imad(r, Src::Imm(1 << 16), None);
                        let hi = self.lop3(r, Src::Imm(0xffff0000), 0xc0);
                        let lo = self.fmul(lo, Src::Reg(factor));
                        let hi = self.fmul(hi, Src::Reg(factor));
                        self.def(Opc::F2Fp { kind: F16PackKind::Bf16x2 }, Some(hi), Src::Reg(lo), None)
                    })
                    .collect());
            }
            GlobalId | LocalId | GroupCount | GroupId => {
                let mut out = Vec::new();
                for (axis, dim) in self.layout.workgroup.into_iter().enumerate() {
                    let tid = [SpecialReg::TidX, SpecialReg::TidY, SpecialReg::TidZ][axis];
                    let cta = [SpecialReg::CtaIdX, SpecialReg::CtaIdY, SpecialReg::CtaIdZ][axis];
                    let r = match op {
                        LocalId if dim == 1 => self.imm(0),
                        LocalId => self.s2r(tid),
                        GroupCount => {
                            let off = self.isa.nctaid_cbank_offset(axis) as u32;
                            self.ldc(off, false)?
                        }
                        _ => {
                            let group = self.s2r(cta);
                            if op == GlobalId && dim > 1 {
                                let t = self.s2r(tid);
                                self.imad(group, Src::Imm(dim), Some(t))
                            } else {
                                group
                            }
                        }
                    };
                    out.push(r);
                }
                return Ok(out);
            }
            LocalIndex => return Ok(vec![self.local_index()]),
            SubgroupSize => return Ok(vec![self.imm(32)]),
            SubgroupLane => return Ok(vec![self.s2r(SpecialReg::LaneId)]),
            SubgroupId => {
                let idx = self.local_index();
                return Ok(vec![self.shr_imm(idx, 5, false)]);
            }
            // `workgroup_barrier()` orders shared memory only; like the PTX backend, one CTA barrier
            Barrier | WorkgroupBarrier => {
                self.emit(Inst::new(Opc::BarSync));
                self.out.uses_bar = true;
                return Ok(vec![]);
            }
            _ => {}
        }
        let mut vals = Vec::new();
        for a in args {
            vals.push(self.value(*a)?);
        }
        let a = vals.first().cloned().ok_or_else(|| format!("SASS builtin {op:?} needs an argument"))?;
        let arg_s = self.scalar(f.ty_of(args[0]))?;
        match op {
            Dot4U8 | Dot4U8I8 | Dot4I8 => {
                let sign = match op {
                    Dot4U8 => IdpSign::U8U8,
                    Dot4I8 => IdpSign::S8S8,
                    _ => IdpSign::U8S8,
                };
                return Ok(vec![self.def(Opc::Idp4a { sign }, Some(a[0]), Src::Reg(vals[1][0]), None)]);
            }
            ExtractBits => return Ok(vec![self.extract_bits(a[0], vals[1][0], vals[2][0], arg_s.is_signed())]),
            BytePerm => return Ok(vec![self.def(Opc::Prmt, Some(a[0]), self.src(vals[2][0]), Some(vals[1][0]))]),
            PopCount => return Ok(vec![self.def(Opc::Popc, None, Src::Reg(a[0]), None)]),
            MulHi => return Ok(vec![self.def(Opc::IMadHi { signed: arg_s.is_signed() }, Some(a[0]), self.src(vals[1][0]), None)]),
            SubgroupFirst => {
                let mask = self.activemask();
                let neg = self.ineg(mask);
                let lowbit = self.lop3(mask, Src::Reg(neg), 0xc0);
                let below = self.iadd(lowbit, Src::Imm(u32::MAX));
                let first = self.def(Opc::Popc, None, Src::Reg(below), None);
                return Ok(a.iter().map(|&v| self.shfl(ShflMode::Idx, v, Src::Reg(first), 31)).collect());
            }
            Erf => return Ok(vec![self.erf(a[0])]),
            UnpackF8E4M3x2 | UnpackF4E2M1x2 => {
                let fmt = if op == UnpackF8E4M3x2 { E4M3FN } else { E2M1 };
                let lo = self.unpack_quant_lane(a[0], fmt);
                let hi = self.shr_imm(a[0], fmt.width, false);
                return Ok(vec![lo, self.unpack_quant_lane(hi, fmt)]);
            }
            PackF8E4M3x2 | PackF4E2M1x2 => {
                let fmt = if op == PackF8E4M3x2 { E4M3FN } else { E2M1 };
                let lo = self.pack_quant_lane(a[0], fmt);
                let hi = self.pack_quant_lane(a[1], fmt);
                return Ok(vec![self.imad(hi, Src::Imm(1 << fmt.width), Some(lo))]);
            }
            Unpack2x16Float | Unpack2f16 => {
                return Ok([HalfSel::H0, HalfSel::H1].map(|half| self.def(Opc::F2F16 { half }, None, Src::Reg(a[0]), None)).to_vec())
            }
            Unpack4u8 | Unpack4x8Unorm => {
                let divisor = self.imm(255.0f32.to_bits());
                let mut lanes = Vec::with_capacity(4);
                for lane in 0..4 {
                    let shifted = if lane == 0 { a[0] } else { self.shr_imm(a[0], 8 * lane, false) };
                    let byte = if lane == 3 { shifted } else { self.lop3(shifted, Src::Imm(0xff), 0xc0) };
                    let value = self.convert(byte, U32, F32)?;
                    lanes.push(self.fdiv_rn(value, divisor));
                }
                return Ok(lanes);
            }
            PackHalf2 => return Ok(vec![self.def(Opc::F2Fp { kind: F16PackKind::F16x2 }, Some(a[1]), Src::Reg(a[0]), None)]),
            F32ToBf16Rn => return Ok(vec![self.convert(a[0], F32, BF16)?]),
            F32ToBf16Trunc => {
                let hi = self.shr_imm(a[0], 16, false);
                return Ok(vec![self.quiet_bf16(a[0], hi)]);
            }
            UnpackBf16x2 => return Ok(vec![self.imad(a[0], Src::Imm(1 << 16), None), self.lop3(a[0], Src::Imm(0xffff_0000), 0xc0)]),
            PackBf16x2 => {
                let packed = self.def(Opc::F2Fp { kind: F16PackKind::Bf16x2 }, Some(a[1]), Src::Reg(a[0]), None);
                if !self.m.precise {
                    return Ok(vec![packed]);
                }
                let high = self.shr_imm(packed, 16, false);
                let low = self.lop3(packed, Src::Imm(0xffff), 0xc0);
                let lo = self.quiet_bf16(a[0], low);
                let hi = self.quiet_bf16(a[1], high);
                return Ok(vec![self.imad(hi, Src::Imm(1 << 16), Some(lo))]);
            }
            SubgroupAdd | SubgroupMin | SubgroupMax => {
                let mut out = Vec::new();
                for r in a {
                    out.push(self.subgroup_reduce(op, arg_s, r)?);
                }
                return Ok(out);
            }
            SubgroupShuffle | SubgroupShuffleXor | SubgroupShuffleDown | SubgroupShuffleUp => {
                let sel_s = self.scalar(f.ty_of(args[1]))?;
                let lane_r = self.convert(vals[1][0], sel_s, U32)?;
                let (mode, clamp) = match op {
                    SubgroupShuffle => (ShflMode::Idx, 0x1f),
                    SubgroupShuffleXor => (ShflMode::Bfly, 0x1f),
                    SubgroupShuffleUp => (ShflMode::Up, 0),
                    _ => (ShflMode::Down, 0x1f),
                };
                let mut out = Vec::new();
                for r in a {
                    out.push(self.shfl(mode, r, self.src(lane_r), clamp));
                }
                return Ok(out);
            }
            SubgroupBallot | SubgroupAny | SubgroupAll => {
                let p = self.pred_of(a[0]);
                let mut vote = Inst::new(Opc::Vote);
                let ballot = self.r1();
                vote.d = Some(ballot);
                vote.ps = Some((p, false));
                self.emit(vote);
                return Ok(vec![match op {
                    SubgroupBallot => ballot,
                    SubgroupAny => {
                        let p = self.pred_of(ballot);
                        self.bool_of(p, false)
                    }
                    _ => {
                        let mask = self.activemask();
                        let p = self.isetp(ICmp::Eq, false, ballot, Src::Reg(mask));
                        self.bool_of(p, false)
                    }
                }]);
            }
            IsNan | IsInf => {
                let x = self.convert(a[0], arg_s, F32)?;
                let p = if op == IsNan { self.fsetp(FCmp::Nan, x, Src::Reg(x), false) } else { self.fsetp(FCmp::Eq, x, Src::Imm(0x7f80_0000), true) };
                return Ok(vec![self.bool_of(p, false)]);
            }
            Dot | Length | Distance | Normalize => {
                let mut sum = None;
                for (i, &r) in a.iter().enumerate() {
                    let x = if op == Distance { self.arith(BinOp::Sub, arg_s, r, vals[1][i])? } else { r };
                    let y = if op == Dot { vals[1][i] } else { x };
                    if let Some(prev) = sum {
                        if op == Dot && arg_s == F32 && !self.m.precise {
                            sum = Some(self.ffma(false, x, y, prev));
                            continue;
                        }
                    }
                    let term = self.arith(BinOp::Mul, arg_s, x, y)?;
                    sum = Some(match sum {
                        Some(prev) => self.arith(BinOp::Add, arg_s, prev, term)?,
                        None => term,
                    });
                }
                let sum = sum.ok_or("empty SASS dot product")?;
                if op == Dot {
                    return Ok(vec![sum]);
                }
                if arg_s != F32 {
                    return Err("SASS length of a non-f32 vector".into());
                }
                let len = self.fsqrt(sum);
                if op == Normalize {
                    return a.iter().map(|&r| self.arith(BinOp::Div, F32, r, len)).collect();
                }
                return Ok(vec![len]);
            }
            _ => {}
        }
        let result_s = self.scalar(ty)?;
        let s = match result_s {
            F16 | BF16 => {
                for (&id, components) in args.iter().zip(&mut vals) {
                    let from = self.scalar(f.ty_of(id))?;
                    for r in components { *r = self.convert(*r, from, F32)?; }
                }
                F32
            }
            I8 | I16 if matches!(op, Abs | Min | Max | Clamp | Fma) => I32,
            U8 | U16 if matches!(op, Abs | Min | Max | Clamp | Fma) => U32,
            other => other,
        };
        let mut out = Vec::new();
        for i in 0..self.m.lanes(ty).max(1) as usize {
            let arg = |k: usize| lane(&vals[k], i);
            let x = arg(0);
            let float = s == F32;
            let r = match op {
                Cross if float => {
                    if vals.len() != 2 || vals[0].len() != 3 || vals[1].len() != 3 {
                        return Err("SASS cross requires two three-component vectors".into());
                    }
                    let (j, k) = ((i + 1) % 3, (i + 2) % 3);
                    let a = self.fmul(vals[0][j], Src::Reg(vals[1][k]));
                    let b = self.fmul(vals[0][k], Src::Reg(vals[1][j]));
                    self.arith(BinOp::Sub, F32, a, b)?
                }
                Abs if s.is_int() && !s.is_signed() => x,
                Abs if float => self.def(Opc::FAdd { neg_a: false, neg_b: true, abs_a: true }, Some(x), Src::Zero, None),
                Abs => self.iabs(x),
                Min | Max if float => self.def(Opc::FMnmx { max: op == Max }, Some(x), Src::Reg(arg(1)), None),
                Min | Max => self.imnmx(s.is_signed(), op == Max, x, arg(1)),
                Clamp if float => {
                    let lo = self.def(Opc::FMnmx { max: true }, Some(x), Src::Reg(arg(1)), None);
                    self.def(Opc::FMnmx { max: false }, Some(lo), Src::Reg(arg(2)), None)
                }
                Clamp => {
                    let lo = self.imnmx(s.is_signed(), true, x, arg(1));
                    self.imnmx(s.is_signed(), false, lo, arg(2))
                }
                Fma if float => self.ffma(false, x, arg(1), arg(2)),
                Fma => {
                    let b = self.src(arg(1));
                    self.imad(x, b, Some(arg(2)))
                }
                Floor | Ceil | Trunc | Round if float => {
                    let rnd = match op {
                        Floor => crate::isa::Round::Floor,
                        Ceil => crate::isa::Round::Ceil,
                        Trunc => crate::isa::Round::Trunc,
                        _ => crate::isa::Round::Rn,
                    };
                    self.def(Opc::Frnd(rnd), None, Src::Reg(x), None)
                }
                // The other backends' forms: `x - floor(x)` and `a + (b - a) * t`.
                Fract if float => {
                    let fl = self.def(Opc::Frnd(crate::isa::Round::Floor), None, Src::Reg(x), None);
                    self.def(Opc::FAdd { neg_a: false, neg_b: true, abs_a: false }, Some(x), Src::Reg(fl), None)
                }
                Mix if float => {
                    let d = self.def(Opc::FAdd { neg_a: false, neg_b: true, abs_a: false }, Some(arg(1)), Src::Reg(x), None);
                    let m = self.fmul(d, Src::Reg(arg(2)));
                    self.fadd(x, Src::Reg(m))
                }
                Smoothstep if float => {
                    let delta = self.arith(BinOp::Sub, F32, arg(2), x)?;
                    // For fixed edges a power-of-two width has an exact reciprocal.
                    // Multiplication then rounds identically to division in one instruction.
                    let width = self.konst(x).zip(self.konst(arg(1))).map(|(lo, hi)| f32::from_bits(hi) - f32::from_bits(lo));
                    let ratio = match width {
                        Some(w) if w.is_normal() && w.to_bits() & 0x7f_ffff == 0 && w.recip().is_normal() =>
                            self.fmul(delta, Src::Imm(w.recip().to_bits())),
                        _ => {
                            let width = self.arith(BinOp::Sub, F32, arg(1), x)?;
                            self.fdiv_rn(delta, width)
                        }
                    };
                    let lower = self.def(Opc::FMnmx { max: true }, Some(ratio), Src::Zero, None);
                    let one = self.imm(1.0f32.to_bits());
                    let t = self.def(Opc::FMnmx { max: false }, Some(lower), Src::Reg(one), None);
                    let square = self.fmul(t, Src::Reg(t));
                    let double = self.fmul(t, Src::Imm(2.0f32.to_bits()));
                    let three = self.imm(3.0f32.to_bits());
                    let factor = self.arith(BinOp::Sub, F32, three, double)?;
                    self.fmul(square, Src::Reg(factor))
                }
                Sqrt if float => self.fsqrt(x),
                InverseSqrt if float => self.prescaled(MufuFn::Rsq, x),
                Exp2 if float => self.fex2(x),
                Log2 if float => self.prescaled(MufuFn::Lg2, x),
                Tanh if float => self.mufu(MufuFn::Tanh, x),
                Atan2 if float => self.atan2(x, arg(1)),
                Atan if float => {
                    let one = self.imm(1f32.to_bits());
                    self.atan2(x, one)
                }
                Acos | Asin if float => {
                    let one = self.imm(1f32.to_bits());
                    let square = self.ffma(true, x, x, one);
                    let other = self.fsqrt(square);
                    if op == Acos { self.atan2(other, x) } else { self.atan2(x, other) }
                }
                Sin | Cos if float => {
                    let t = self.def(Opc::FMul { rz: true }, Some(x), Src::Imm(0x3e22_f983), None);
                    self.mufu(if op == Sin { MufuFn::Sin } else { MufuFn::Cos }, t)
                }
                Exp if float => {
                    let t = self.fmul(x, Src::Imm(std::f32::consts::LOG2_E.to_bits()));
                    self.fex2(t)
                }
                Log | Pow if float => {
                    let log = self.prescaled(MufuFn::Lg2, x);
                    if op == Log {
                        self.fmul(log, Src::Imm(std::f32::consts::LN_2.to_bits()))
                    } else {
                        let y = self.fmul(log, Src::Reg(arg(1)));
                        self.fex2(y)
                    }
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
                _ => return Err(format!("unsupported SASS builtin {op:?} on {s:?}")),
            };
            out.push(self.convert(r, s, result_s)?);
        }
        Ok(out)
    }

    // ---- statements ------------------------------------------------------------------------

    fn speculatable(&self, id: ExprId, budget: &mut usize) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match &self.f.exprs[id as usize].kind {
            ExprKind::Lit(_) | ExprKind::Local(_) => true,
            ExprKind::Global(g) => matches!(self.globals[*g as usize], Some(Place::Regs(_))),
            ExprKind::Convert(e) | ExprKind::Bitcast(e) | ExprKind::Swizzle(e, ..) | ExprKind::Unary(_, e) => self.speculatable(*e, budget),
            ExprKind::Construct(args) => args.iter().all(|&e| self.speculatable(e, budget)),
            ExprKind::Builtin(Builtin::Unpack2x16Float | Builtin::Unpack4u8 | Builtin::Unpack4x8Unorm, args) => args.iter().all(|&e| self.speculatable(e, budget)),
            ExprKind::Binary(op, a, b) => {
                (!matches!(op, BinOp::Div | BinOp::Rem) || matches!(self.f.ty_of(*a), TY_U32 | TY_I32 | TY_AINT))
                    && self.speculatable(*a, budget)
                    && self.speculatable(*b, budget)
            }
            _ => false,
        }
    }

    /// A small nested conditional assigning a scalar can select from every leaf.
    /// No arm can read memory, modify another local, or observe a prior arm.
    fn select_target(&self, branch: &[Stmt], target: &mut Option<LocalId>) -> bool {
        match branch {
            [] => true,
            [Stmt::Assign(d, e)] => {
                let ExprKind::Local(l) = self.f.exprs[*d as usize].kind else { return false };
                if self.flat_len(self.f.ty_of(*d)) != 1 || target.is_some_and(|t| t != l) || !self.speculatable(*e, &mut 8) {
                    return false;
                }
                *target = Some(l);
                true
            }
            [Stmt::If(c, a, b)] => self.speculatable(*c, &mut 32) && self.select_target(a, target) && self.select_target(b, target),
            _ => false,
        }
    }

    fn select_branch(&mut self, branch: &[Stmt], prior: VRef) -> R<VRef> {
        match branch {
            [] => Ok(prior),
            [Stmt::Assign(_, e)] => Ok(self.value(*e)?[0]),
            [Stmt::If(c, a, b)] => self.select_arms(*c, a, b, prior),
            _ => unreachable!(),
        }
    }

    fn select_arms(&mut self, c: ExprId, a: &[Stmt], b: &[Stmt], prior: VRef) -> R<VRef> {
        let yes = self.select_branch(a, prior)?;
        let no = self.select_branch(b, prior)?;
        let p = self.condition_pred(c)?;
        Ok(self.sel(p, false, Some(yes), self.src(no)))
    }

    fn two_assign(&mut self, cond: ExprId, yes: &[Stmt], no: &[Stmt]) -> R<bool> {
        if yes.len().max(no.len()) != 2 || !self.speculatable(cond, &mut 32) {
            return Ok(false);
        }
        let mut locals = Vec::new();
        for arm in [yes, no] {
            let mut budget = 8;
            for st in arm {
                let Stmt::Assign(d, v) = st else { return Ok(false) };
                let ExprKind::Local(l) = self.f.exprs[*d as usize].kind else { return Ok(false) };
                if self.flat_len(self.f.ty_of(*d)) != 1 || !self.speculatable(*v, &mut budget) {
                    return Ok(false);
                }
                if !locals.contains(&l) {
                    locals.push(l);
                }
            }
        }
        if locals.len() > 2 {
            return Ok(false);
        }
        let original: Vec<_> = locals.iter().map(|&l| self.locals[l as usize].clone()).collect();
        let cond_val = self.value(cond)?[0];
        let mut evaluate = |arm: &[Stmt]| -> R<Vec<VRef>> {
            for st in arm {
                let Stmt::Assign(d, v) = st else { unreachable!() };
                let ExprKind::Local(l) = self.f.exprs[*d as usize].kind else { unreachable!() };
                self.locals[l as usize] = Place::Regs(self.value(*v)?);
            }
            let mut values = Vec::new();
            for (&l, place) in locals.iter().zip(&original) {
                let evaluated = std::mem::replace(&mut self.locals[l as usize], place.clone());
                values.push(self.load(&evaluated)?[0]);
            }
            Ok(values)
        };
        let y = evaluate(yes)?;
        let n = evaluate(no)?;
        let p = self.pred_of(cond_val);
        let values: Vec<_> = y.into_iter().zip(n).map(|(a, b)| self.sel(p, false, Some(a), self.src(b))).collect();
        for (d, v) in original.iter().zip(values) {
            self.store(d, &[v])?;
        }
        Ok(true)
    }

    fn if_assign(&mut self, cond: ExprId, yes: &[Stmt], no: &[Stmt]) -> R<bool> {
        let f = self.f;
        if matches!(yes, [Stmt::If(..)]) || matches!(no, [Stmt::If(..)]) {
            let mut target = None;
            if self.speculatable(cond, &mut 32) && self.select_target(yes, &mut target) && self.select_target(no, &mut target) {
                if let Some(target) = target {
                    let place = self.locals[target as usize].clone();
                    let prev = self.load(&place)?[0];
                    let result = self.select_arms(cond, yes, no, prev)?;
                    self.store(&place, &[result])?;
                    return Ok(true);
                }
            }
        }
        let [Stmt::Assign(dst, rhs)] = yes else { return Ok(false) };
        let ExprKind::Local(l) = f.exprs[*dst as usize].kind else { return Ok(false) };
        let other = match no {
            [] => None,
            [Stmt::Assign(d, e)] if matches!(f.exprs[*d as usize].kind, ExprKind::Local(v) if v == l) && self.speculatable(*e, &mut 8) => {
                Some(*e)
            }
            _ => return Ok(false),
        };
        let Place::Regs(prior) = self.locals[l as usize].clone() else { return Ok(false) };
        let mut load = None;
        if let ExprKind::Index(buf, ix) = f.exprs[*rhs as usize].kind {
            let ExprKind::Global(g) = f.exprs[buf as usize].kind else { return Ok(false) };
            if !matches!(self.globals[g as usize], Some(Place::Global { .. })) || !self.speculatable(ix, &mut 32) {
                return Ok(false);
            }
            if !matches!(self.m.get(f.ty_of(*rhs)), IrTy::Scalar(_) | IrTy::Vec(..)) { return Ok(false); }
            let accesses = self.accesses(f.ty_of(*rhs), false)?;
            let [(0, w @ (MemWidth::B32 | MemWidth::B128))] = accesses.as_slice() else { return Ok(false) };
            if usize::from(w.regs()) != prior.len() {
                return Ok(false);
            }
            load = Some(*w);
        } else if !self.speculatable(*rhs, &mut 8) {
            return Ok(false);
        }
        let saved = if self.speculatable(cond, &mut 64) { None } else { Some(self.value(cond)?[0]) };
        let prev = if let Some(other) = other { self.value(other)? } else { prior.clone() };
        let pred = |l: &mut Self| match saved {
            Some(v) => Ok(l.pred_of(v)),
            None => l.condition_pred(cond),
        };
        let values = if let Some(width) = load {
            let Place::Global { base, off, .. } = self.place(*rhs)? else { unreachable!() };
            let (base, offset) = self.reach(true, base, off)?;
            let q = self.new_v(width.regs());
            let words: Vec<_> = (0..width.regs()).map(|c| VRef { v: q, c }).collect();
            for (&d, &v) in words.iter().zip(&prev) {
                self.mov(d, v);
            }
            let mut i = Inst::new(Opc::Ldg { width, offset });
            i.a = Some(base);
            i.d = Some(words[0]);
            i.guard = Some((pred(self)?, false));
            self.emit(i);
            words
        } else {
            let values = self.value(*rhs)?;
            let p = pred(self)?;
            values.iter().zip(prev).map(|(&v, fallback)| self.sel(p, false, Some(v), self.src(fallback))).collect()
        };
        self.store(&Place::Regs(prior), &values)?;
        Ok(true)
    }

    fn unroll_weight(&self, body: &[Stmt], induction: LocalId) -> Option<usize> {
        let mut weight = 0;
        for st in body {
            weight += 1;
            match st {
                Stmt::If(_, a, b) => {
                    weight += self.unroll_weight(a, induction)? + self.unroll_weight(b, induction)?;
                }
                Stmt::Assign(e, _) | Stmt::CompoundAssign(e, _, _) if local_root(self.f, *e) == Some(induction) => return None,
                Stmt::Local(l, _) if *l == induction => return None,
                Stmt::Assign(..) | Stmt::CompoundAssign(..) | Stmt::Local(..) | Stmt::Expr(_) => {}
                _ => return None,
            }
        }
        Some(weight)
    }

    /// The induction value is read-only within each copied body. Only its final
    /// value is written back to the original local, which can outlive the loop.
    fn emit_unrolled(&mut self, var: LocalId, init: ExprId, step: u32, trips: u32, body: &[Stmt]) -> R<()> {
        let slot = var as usize;
        let old_facts = self.facts[slot];
        let place = self.locals[slot].clone();
        let base = self.value(init)?[0];
        let (c, align) = self.expr_facts(init);
        let range = self.unsigned_range(init);
        for trip in 0..=trips {
            let off = trip * step;
            let konst = c.map(|v| v + off);
            let reg = match konst {
                Some(k) => self.imm(k),
                None if off != 0 => self.iadd(base, Src::Imm(off)),
                None => base,
            };
            if trip == trips {
                self.store(&place, &[reg])?;
            } else {
                self.locals[slot] = Place::Regs(vec![reg]);
                self.facts[slot] = LocalFacts {
                    konst,
                    align_tz: align.min(off.trailing_zeros()),
                    offset_from: (konst.is_none() && off != 0).then_some((base, off)),
                    range: range.map(|(l, h)| (l + off, h + off)),
                    ..Default::default()
                };
                for st in body {
                    if let Stmt::Local(l, _) = st {
                        let regs = self.fresh(self.f.locals[*l as usize].ty)?;
                        self.locals[*l as usize] = Place::Regs(regs);
                    }
                }
                self.stmts(body)?;
            }
        }
        self.locals[slot] = place;
        self.facts[slot] = old_facts;
        Ok(())
    }

    fn lane_loop(&mut self, prev: Option<&Stmt>, nodes: &[Stmt]) -> R<bool> {
        let f = self.f;
        let [Stmt::If(stop, brk, otherwise), body @ .., Stmt::CompoundAssign(dst, BinOp::Add, increment)] = nodes else { return Ok(false) };
        if !matches!(brk.as_slice(), [Stmt::Break]) || !otherwise.is_empty() {
            return Ok(false);
        }
        let ExprKind::Unary(UnOp::Not, test) = f.exprs[*stop as usize].kind else { return Ok(false) };
        let ExprKind::Binary(BinOp::Lt, index, end) = f.exprs[test as usize].kind else { return Ok(false) };
        let ExprKind::Local(var) = f.exprs[index as usize].kind else { return Ok(false) };
        if f.ty_of(index) != TY_U32
            || self.facts[var as usize].addressed
            || !matches!(f.exprs[*dst as usize].kind, ExprKind::Local(l) if l==var)
        {
            return Ok(false);
        }
        let init = match prev {
            Some(Stmt::Local(l, e)) if *l == var && *e != NO_EXPR => *e,
            Some(Stmt::Assign(d, e)) if matches!(f.exprs[*d as usize].kind, ExprKind::Local(l) if l==var) => *e,
            _ => return Ok(false),
        };
        let (Some(bound), Some(step)) = (self.expr_facts(end).0, self.expr_facts(*increment).0) else { return Ok(false) };
        if step == 0 {
            return Ok(false);
        }
        let (trips, high) = if let Some(start) = self.expr_facts(init).0 {
            (bound.saturating_sub(start).div_ceil(step), start)
        } else if let Some((w, scale)) = self.lane_span(init) {
            if w.checked_mul(scale) != Some(step) || bound % step != 0 {
                return Ok(false);
            }
            (bound / step, step - scale)
        } else {
            return Ok(false);
        };
        if trips > 8
            || trips.checked_mul(step).and_then(|n| n.checked_add(high)).is_none()
            || !self.unroll_weight(body, var).is_some_and(|w| w * trips as usize <= 96)
        {
            return Ok(false);
        }
        self.emit_unrolled(var, init, step, trips, body)?;
        Ok(true)
    }

    /// Aligned offsets into a common storage buffer have the same low address
    /// bits. Consecutive row-major accumulator stores can share the stride and
    /// pointer alignment test, including its scalar fallback.
    fn matrix_store_key(&self, st: &Stmt) -> Option<(u32, u32, u32)> {
        let Stmt::Expr(e) = st else { return None };
        let ExprKind::Builtin(Builtin::CooperativeStore, args) = &self.f.exprs[*e as usize].kind else { return None };
        let [dst, mat, stride, major] = args.as_slice() else { return None };
        let ExprKind::Index(array, off) = self.f.exprs[*dst as usize].kind else { return None };
        let ExprKind::Global(g) = self.f.exprs[array as usize].kind else { return None };
        let ExprKind::Global(s) = self.f.exprs[*stride as usize].kind else { return None };
        let t = self.tile(self.f.ty_of(*mat)).ok()?;
        let bytes = ir_array_stride(self.m, self.f.ty_of(*dst));
        if !matches!(self.globals[g as usize], Some(Place::Global { off: 0, .. }))
            || self.m.globals[s as usize].kind != IrGlobalKind::Io(IrIo::Uniform)
            || t.cm.usage != CooperativeUse::Accumulator
            || t.cm.scalar.bits() != 32
            || self.expr_facts(*major).0 != Some(0)
            || bytes == 0
            || !bytes.is_power_of_two()
            || self.expr_facts(off).1 + bytes.trailing_zeros() < 4
        {
            return None;
        }
        Some((g, s, bytes))
    }

    fn matrix_store_group(&mut self, list: &[Stmt]) -> R<usize> {
        let Some(key @ (g, s, bytes)) = self.matrix_store_key(&list[0]) else { return Ok(0) };
        let count = list.iter().take_while(|st| self.matrix_store_key(st) == Some(key)).count();
        if count < 2 {
            return Ok(0);
        }
        let Some(Place::Global { base, .. }) = self.globals[g as usize] else { unreachable!() };
        let Some(Place::Regs(stride)) = &self.globals[s as usize] else { unreachable!() };
        let pitch = self.imad(stride[0], Src::Imm(bytes), None);
        let both = self.lop3(base, Src::Reg(pitch), 0xfc);
        let low = self.lop3(both, Src::Imm(15), 0xc0);
        let mut branch = |aligned| {
            self.scope(|l| {
                let f = l.f;
                for st in &list[..count] {
                    let Stmt::Expr(e) = st else { unreachable!() };
                    let ExprKind::Builtin(op, args) = &f.exprs[*e as usize].kind else { unreachable!() };
                    l.matrix_memory_aligned(*op, f.ty_of(*e), args, None, Some(aligned))?;
                }
                Ok(())
            })
        };
        let then_ = branch(true)?;
        let else_ = branch(false)?;
        self.node(MNode::IfCmp { a: low, b: Src::Zero, cmp: ICmp::Eq, signed: false, then_, else_ });
        Ok(count)
    }

    fn stmts(&mut self, list: &[Stmt]) -> R<()> {
        let f = self.f;
        let mut next = 0;
        for (si, st) in list.iter().enumerate() {
            if si < next {
                continue;
            }
            if matches!(st, Stmt::Expr(_)) {
                let group = self.matrix_store_group(&list[si..])?;
                if group > 0 {
                    next = si + group;
                    continue;
                }
            }
            match st {
                Stmt::Local(l, e) => {
                    if self.facts[*l as usize].immutable && *e != NO_EXPR {
                        let (konst, align_tz) = self.expr_facts(*e);
                        self.facts[*l as usize] = LocalFacts {
                            immutable: true,
                            konst,
                            align_tz,
                            range: self.unsigned_range(*e),
                            lane_span: self.lane_span(*e),
                            offset_from: None,
                            addressed: false,
                        };
                    }
                    let p = self.locals[*l as usize].clone();
                    if *e != NO_EXPR {
                        if let (Place::Regs(dst), ExprKind::Builtin(Builtin::CooperativeLoad, args)) = (&p, &f.exprs[*e as usize].kind) {
                            self.matrix_memory(Builtin::CooperativeLoad, f.ty_of(*e), args, Some(dst))?;
                            continue;
                        }
                    }
                    let v = if *e == NO_EXPR || matches!(f.exprs[*e as usize].kind, ExprKind::Error) { self.zero(f.locals[*l as usize].ty) } else { self.value(*e)? };
                    self.store(&p, &v)?;
                }
                Stmt::Assign(a, b) => {
                    let p = self.place(*a)?;
                    if let (ExprKind::Local(l), ExprKind::Builtin(op @ (Builtin::CooperativeMulAdd | Builtin::CooperativeMulAddScaled), args)) =
                        (&f.exprs[*a as usize].kind, &f.exprs[*b as usize].kind)
                    {
                        if matches!(f.exprs[args[2] as usize].kind,ExprKind::Local(c) if c==*l) {
                            let Place::Regs(dst) = p else { return Err("matrix local needs register fragments".into()) };
                            self.mma(*op, args, Some(&dst))?;
                            continue;
                        }
                    }
                    let v = self.value(*b)?;
                    self.store(&p, &v)?;
                }
                Stmt::CompoundAssign(a, op, b) => {
                    let p = self.place(*a)?;
                    let x = self.load(&p)?;
                    if f.ty_of(*a) == TY_U64 {
                        let y = self.value(*b)?;
                        let v = self.wide_binary(*op, &x, &y, f.ty_of(*b))?;
                        self.store(&p, &v)?;
                        continue;
                    }
                    if !self.m.precise && matches!(op, BinOp::Add | BinOp::Sub) && self.scalar(f.ty_of(*a))? == F32 {
                        if let ExprKind::Binary(BinOp::Mul, left, right) = f.exprs[*b as usize].kind {
                            let left = self.value(left)?;
                            let right = self.value(right)?;
                            let v: Vec<_> = x
                                .iter()
                                .enumerate()
                                .map(|(i, &acc)| self.ffma(*op == BinOp::Sub, lane(&left, i), lane(&right, i), acc))
                                .collect();
                            self.store(&p, &v)?;
                            continue;
                        }
                    }
                    if *op == BinOp::Add && x.len() == 1 {
                        if let Some((sign, [a, b])) = self.dot_expr(*b) {
                            let a = self.value(a)?[0];
                            let b = self.value(b)?[0];
                            let d = self.def(Opc::Idp4a { sign }, Some(a), Src::Reg(b), Some(x[0]));
                            self.store(&p, &[d])?;
                            continue;
                        }
                    }
                    let y = self.value(*b)?;
                    let s = self.scalar(f.ty_of(*a))?;
                    let mut v = Vec::new();
                    for (i, &r) in x.iter().enumerate() {
                        v.push(self.arith(*op, s, r, lane(&y, i))?);
                    }
                    self.store(&p, &v)?;
                }
                Stmt::Expr(e) => {
                    self.value(*e)?;
                }
                Stmt::If(c, a, b) => {
                    if self.if_assign(*c, a, b)? || self.two_assign(*c, a, b)? {
                        continue;
                    }
                    if let Some((x, y, cmp, signed)) = self.integer_comparison(*c)? {
                        let then_ = self.scope(|l| l.stmts(a))?;
                        let else_ = self.scope(|l| l.stmts(b))?;
                        self.node(MNode::IfCmp { a: x, b: y, cmp, signed, then_, else_ });
                    } else {
                        let cond = self.value(*c)?[0];
                        self.if_else(cond, |l| l.stmts(a), |l| l.stmts(b))?;
                    }
                }
                Stmt::For(l, a, b, body) => {
                    let start = self.value(*a)?[0];
                    if let Some((lo, hi)) = self.expr_facts(*a).0.zip(self.expr_facts(*b).0) {
                        let trips = hi.saturating_sub(lo);
                        let budget = if body.iter().any(|st| matches!(st, Stmt::Local(_,e) | Stmt::Assign(_,e) if *e != NO_EXPR && matches!(f.exprs[*e as usize].kind,ExprKind::Builtin(Builtin::CooperativeLoad | Builtin::CooperativeMulAdd | Builtin::CooperativeMulAddScaled,_)))) {128} else {64};
                        if trips <= 8
                            && (f.ty_of(*a) == TY_U32 || lo.max(hi) <= i32::MAX as u32)
                            && !self.facts[*l as usize].addressed
                            && self.unroll_weight(body, *l).is_some_and(|w| w * trips as usize <= budget)
                        {
                            self.emit_unrolled(*l, *a, 1, trips, body)?;
                            continue;
                        }
                    }
                    let ls = self.scalar(f.locals[*l as usize].ty)?;
                    // The frontend snapshots the end expression in an immutable
                    // local immediately before For. A uniform is already stable.
                    let source = match (&f.exprs[*b as usize].kind, list[..si].last()) {
                        (ExprKind::Local(id), Some(Stmt::Local(l, init))) if id == l && self.facts[*id as usize].immutable => *init,
                        _ => *b,
                    };
                    let uniform_bound = source != NO_EXPR && matches!(f.exprs[source as usize].kind,
                        ExprKind::Global(g) if self.m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Uniform));
                    let end = self.value(if uniform_bound { source } else { *b })?[0];
                    let bound = if uniform_bound { end } else { self.copy(end) };
                    let Place::Regs(v) = self.locals[*l as usize].clone() else {
                        return Err("invalid SASS loop variable".into());
                    };
                    let var = v[0];
                    self.mov(var, start);
                    self.loop_(
                        |l| {
                            let p = l.isetp(ICmp::Ge, ls.is_signed(), var, Src::Reg(bound));
                            let done = l.bool_of(p, false);
                            l.break_if(done);
                            l.stmts(body)
                        },
                        |l| {
                            let n = l.iadd(var, Src::Imm(1));
                            l.mov(var, n);
                            Ok(())
                        },
                    )?;
                }
                Stmt::Loop(body) => {
                    if !self.lane_loop(si.checked_sub(1).map(|k| &list[k]), body)? {
                        self.loop_(|l| l.stmts(body), |_| Ok(()))?;
                    }
                }
                Stmt::Break => self.node(MNode::Break),
                Stmt::Continue => self.node(MNode::Continue),
                Stmt::Return(NO_EXPR) => self.node(MNode::Return),
                Stmt::Discard => self.discard()?,
                Stmt::Return(_) => return Err("unsupported compute entry terminator".into()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod division_tests {
    use super::{magic_s32, magic_u32};

    #[test]
    fn test_magic_div_u32_and_s32_exhaustive_boundaries() {
        for d in [3u32, 5, 6, 7, 9, 10, 12, 15, 24, 48, 63, 100, 127, 255, 1000, 65537, 0x7fff_ffff] {
            let (m, add, shift) = magic_u32(d);
            let (sm, sshift) = magic_s32(d);
            let mut rng = 43u32;
            let random = (0..10000).map(|_| {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                rng
            });
            for a in [0, 1, 2, 3, d - 1, d, d + 1, 0x7fff_ffff, 0x8000_0000, u32::MAX - 1, u32::MAX].into_iter().chain(random) {
                let hi = ((u64::from(a) * u64::from(m)) >> 32) as u32;
                let q = if add { ((a - hi) / 2 + hi) >> shift } else { hi >> shift };
                assert_eq!((q, a.wrapping_sub(q.wrapping_mul(d))), (a / d, a % d), "u32 {a}/{d}");
                let x = a as i32;
                let hi = ((i64::from(x) * i64::from(sm)) >> 32) as i32;
                let hi = if sm < 0 { hi.wrapping_add(x) } else { hi };
                let q = (hi >> sshift) + (a >> 31) as i32;
                for (d, q) in [(d as i32, q), (-(d as i32), -q)] {
                    assert_eq!((q, x.wrapping_sub(q.wrapping_mul(d))), (x / d, x % d), "i32 {x}/{d}");
                }
            }
        }
    }

    #[test]
    fn test_branchless_rcp_udiv_exactness() {
        let edges = [0, 1, 2, 3, 0x00ff_ffff, 0x0100_0001, 0x7fff_ffff, 0x8000_0001, u32::MAX - 1, u32::MAX];
        for &a in &edges {
            for &d in &edges[1..] {
                let bits = (1.0 / d as f32).to_bits();
                for b in [bits - 1, bits, bits + 1] {
                    let rcp = f32::from_bits(b) * f32::from_bits(0x3f7f_fff8);
                    let q0 = (a as f32 * rcp) as u32;
                    let r0 = a.checked_sub(q0.checked_mul(d).unwrap()).unwrap();
                    let dq = (r0 as f32 * rcp) as u32;
                    let r1 = r0.checked_sub(dq.checked_mul(d).unwrap()).unwrap();
                    let fix = u32::from(r1 >= d);
                    assert_eq!((q0 + dq + fix, r1 - fix * d), (a / d, a % d), "{a}/{d}, reciprocal {b:#x}");
                }
            }
        }
    }
}

#[cfg(test)]
mod draw_stage_tests {
    use crate::gfx::DrawIo;
    use crate::isa::disasm::decode;
    use crate::isa::{Opc, PhysInst, SassWord, Src, TexLod};
    use crate::{compile_draw, CompileOptions, CompiledDraw};
    use makepad_script::makepad_shader::shader_ir_draw::build_sass_entries;
    use makepad_script::shader_backend::ShaderBackend;
    use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
    use makepad_script::*;

    /// A Splash draw shader compiled for SM120, `precise` or relaxed.
    fn compile_splash(src: &str, precise: bool) -> Result<CompiledDraw, String> {
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
        let value = vm.eval(ScriptMod::new("", "", "draw.splash", 0, 0, &code, &[]));
        let errors = vm.take_errors();
        if !errors.is_empty() {
            return Err(format!("splash: {errors:?}"));
        }
        let obj = value.as_object().ok_or("not a draw shader object")?;
        let output = compile_draw_shader_ir_with(&mut vm, obj, &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false));
        if output.has_errors {
            return Err(output.errors.join("\n"));
        }
        let mut ir = output.ir.clone();
        let info = build_sass_entries(&output, &mut ir, &vm)?;
        ir.precise = precise;
        compile_draw(&ir, info.vertex, info.fragment, &DrawIo::from_info(&info)?, CompileOptions::default())
    }

    fn count(words: &[SassWord], f: impl Fn(Opc) -> bool) -> usize {
        words.iter().enumerate().filter(|(k, w)| f(decode(**w, 16 * *k as u32).unwrap().inst.opc)).count()
    }

    #[test]
    fn only_constant_zero_lod_uses_tex_lz() {
        let src = r#"{
            geom: shader.vertex_buffer(vec2f, nil)
            vertex_pos: shader.vertex_position(vec4f)
            fb0: shader.fragment_output(0, vec4f)
            uv: shader.varying(vec2f)
            atlas: shader.texture_2d(f32)
            vertex: fn() {
                self.uv = self.geom
                self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
            }
            fragment: fn() {
                self.fb0 = self.atlas.sample_nearest(self.uv, LEVEL)
            }
        }"#;
        for (level, expected) in [("0.0", TexLod::Zero), ("1.0", TexLod::Lod), ("self.uv.x", TexLod::Lod)] {
            let d = compile_splash(&src.replace("LEVEL", level), false).unwrap();
            let samples = count(&d.fragment.words, |o| matches!(o, Opc::Tex { lod, shadow: false, .. } if lod == expected));
            assert_eq!(samples, 1, "level {level} should use {expected:?}");
        }
    }

    /// The decoded program, and for each instruction the instructions that last wrote its
    /// `a` register and each register its `b` operand reads (straight-line code: the writer
    /// before it in program order).
    struct Flow {
        insts: Vec<PhysInst>,
        a_from: Vec<Option<usize>>,
        b_from: Vec<Vec<Option<usize>>>,
    }

    fn flow(words: &[SassWord]) -> Flow {
        let insts: Vec<PhysInst> = words.iter().enumerate().map(|(k, w)| decode(*w, 16 * k as u32).unwrap().inst).collect();
        let mut last = [None; 256];
        let (mut a_from, mut b_from) = (Vec::new(), Vec::new());
        for (k, i) in insts.iter().enumerate() {
            a_from.push(i.a.and_then(|r| last[usize::from(r)]));
            let reads = match i.opc { Opc::Ast { comps, .. } => comps, _ => 1 };
            b_from.push(match i.b {
                Src::Reg(r) => (0..reads).map(|j| last.get(usize::from(r) + usize::from(j)).copied().flatten()).collect(),
                _ => Vec::new(),
            });
            let writes = match i.opc { Opc::Ald { comps, .. } => comps, Opc::Tex { .. } | Opc::Txd { .. } => 4, _ => 1 };
            if let Some(d) = i.d.filter(|&d| d != 255) {
                for j in 0..writes {
                    if let Some(slot) = last.get_mut(usize::from(d) + usize::from(j)) {
                        *slot = Some(k);
                    }
                }
            }
        }
        Flow { insts, a_from, b_from }
    }

    impl Flow {
        /// The instruction that made the value `at` names, looking through register moves.
        fn origin(&self, mut at: Option<usize>) -> Option<usize> {
            while let Some(k) = at {
                if self.insts[k].opc != Opc::Mov {
                    return Some(k);
                }
                at = self.b_from[k].first().copied().flatten();
            }
            None
        }
        fn opc(&self, at: Option<usize>) -> Option<Opc> {
            self.origin(at).map(|k| self.insts[k].opc)
        }
    }

    /// Explicit `f16` / `vec2h` / `vec3h` / `vec4h` varyings (ten f16 lanes, every one computed
    /// from the geometry so none folds away) beside an f32 varying, with f16 locals and math
    /// in both stages.
    const F16_QUAD: &str = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        uv: shader.varying(vec2f)
        v_s: shader.varying(f16)
        v_2: shader.varying(vec2h)
        v_3: shader.varying(vec3h)
        v_4: shader.varying(vec4h)
        vertex: fn() {
            self.uv = self.geom
            let x = f16(self.geom.x)
            let y = f16(self.geom.y)
            self.v_s = x * 0.5h
            self.v_2 = vec2h(x, y) + vec2h(0.25h, 0.125h)
            self.v_3 = vec3h(y, x, x + y)
            self.v_4 = mix(vec4h(0.0h), vec4h(x, y, 0.5h, 1.0h), y)
            self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, self.geom.y * 2.0 - 1.0, 0.0, 1.0)
        }
        fragment: fn() {
            let gain = f16(clamp(self.uv.y, 0.0, 1.0))
            let t = self.v_4 * vec4h(gain, gain, gain, 1.0h)
            let r = t.x + self.v_s + self.v_2.x + self.v_3.x
            let g = t.y + self.v_2.y + self.v_3.y
            let b = t.z + self.v_3.z
            self.fb0 = vec4f(f32(r), f32(g), f32(b), f32(t.w))
        }
    }"#;

    #[test]
    fn explicit_f16_varyings_compile_to_sm120() {
        let f16_lanes = 1 + 2 + 3 + 4;
        let is_ast = |o| matches!(o, Opc::Ast { .. });
        let is_ipa = |o| matches!(o, Opc::Ipa { .. });
        let is_widen = |o| matches!(o, Opc::F2F16 { .. });
        let is_narrow = |o| matches!(o, Opc::F2Fp { .. });
        for precise in [false, true] {
            let d = compile_splash(F16_QUAD, precise).unwrap_or_else(|e| panic!("precise={precise}: {e}"));
            let (vs, fs) = (&d.vertex.words, &d.fragment.words);
            // Vertex: each f16 lane leaves as its f32 word, widened by `HADD2.F32` right
            // before the `AST` that stores it.
            let v = flow(vs);
            assert!(count(vs, is_ast) >= 1, "precise={precise}: the vertex stage stores its varyings");
            let widened_stores = (0..v.insts.len())
                .filter(|&k| is_ast(v.insts[k].opc))
                .flat_map(|k| v.b_from[k].clone())
                .filter(|&w| v.opc(w).is_some_and(is_widen))
                .count();
            assert_eq!(widened_stores, f16_lanes, "precise={precise}: stored words widened from f16");
            // Fragment: each f16 lane arrives as an interpolated f32 word (`IPA`, times the
            // fragment's w for a perspective lane) and `F2FP.F16` narrows it.
            let f = flow(fs);
            let narrowed_inputs = (0..f.insts.len())
                .filter(|&k| is_narrow(f.insts[k].opc))
                .filter_map(|k| f.origin(f.b_from[k].first().copied().flatten()))
                .filter(|&m| f.insts[m].opc == Opc::FMul { rz: true } && f.opc(f.a_from[m]).is_some_and(is_ipa))
                .count();
            assert_eq!(narrowed_inputs, f16_lanes, "precise={precise}: interpolated words narrowed to f16");
        }
    }

    /// No automatic narrowing: an all-f32 draw has no f16 conversion anywhere.
    #[test]
    fn f32_draw_gets_no_f16_conversions() {
        let src = r#"{
            geom: shader.vertex_buffer(vec2f, nil)
            vertex_pos: shader.vertex_position(vec4f)
            fb0: shader.fragment_output(0, vec4f)
            tint: shader.varying(vec4f)
            vertex: fn() {
                self.tint = vec4f(self.geom.x, self.geom.y, 0.5, 1.0) * 0.5
                self.vertex_pos = vec4f(self.geom.x * 2.0 - 1.0, self.geom.y * 2.0 - 1.0, 0.0, 1.0)
            }
            fragment: fn() {
                self.fb0 = self.tint * vec4f(2.0, 2.0, 2.0, 1.0)
            }
        }"#;
        let d = compile_splash(src, false).unwrap();
        for (stage, words) in [("vertex", &d.vertex.words), ("fragment", &d.fragment.words)] {
            assert_eq!(count(words, |o| matches!(o, Opc::F2F16 { .. } | Opc::F2Fp { .. })), 0, "{stage}: an f32 draw narrowed");
        }
    }
}
