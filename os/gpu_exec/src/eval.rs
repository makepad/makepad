//! Evaluate a linked draw program on the CPU, four lanes at a time. The lanes
//! of a fragment are a 2x2 quad, which derivatives and sampling need. A value
//! is its type's flat 32-bit components, in the order of `SassUniform`.

use crate::raster::{Surface, Texture};
use crate::{FilterMode, WrapMode};
use crate::format::{half_bits, half_value};
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_draw::{SassDrawInfo, SassLane, SASS_ATTR_GENERIC, SASS_ATTR_POSITION};
use makepad_shader::shader_output::TextureType;
use makepad_shader::spirv_read::ir_check;
use std::array::from_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub(crate) type Word = [u32; 4];
pub(crate) type Value = Vec<Word>;
pub(crate) const ALL: u8 = 15;

/// Private words that the deepest path of calls and expressions may hold.
/// Hardware register files and scratch are far smaller, and a guest must not
/// size the host's heap.
const MAX_PRIVATE_WORDS: usize = 1 << 18;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trap {
    Timeout,
    /// The context closes and drops the rest of its work.
    Stopped,
    Invalid,
}

pub(crate) type Eval<T> = Result<T, Trap>;

/// Ends a submission at its deadline or when its context closes. All the work
/// of a submission counts on the same watchdog.
pub(crate) struct Watchdog {
    deadline: Instant,
    stop: Arc<AtomicBool>,
    left: usize,
    #[cfg(test)]
    skip_checks: usize,
}

impl Watchdog {
    /// Steps between two looks at the clock. A step is an expression, a texel
    /// or a few hundred copied bytes.
    const INTERVAL: usize = 4096;

    pub fn new(deadline: Instant, stop: Arc<AtomicBool>) -> Self {
        Self {
            deadline,
            stop,
            left: Self::INTERVAL,
            #[cfg(test)]
            skip_checks: 0,
        }
    }

    #[cfg(test)]
    pub fn with_skip_checks(mut self, skip_checks: usize) -> Self {
        self.skip_checks = skip_checks;
        self
    }

    pub fn tick(&mut self, steps: usize) -> Eval<()> {
        self.left = self.left.saturating_sub(steps);
        if self.left == 0 { self.check() } else { Ok(()) }
    }

    pub fn check(&mut self) -> Eval<()> {
        self.left = Self::INTERVAL;
        #[cfg(test)]
        if self.skip_checks > 0 {
            self.skip_checks -= 1;
            return Ok(());
        }
        if self.stop.load(Ordering::Acquire) { return Err(Trap::Stopped) }
        if Instant::now() >= self.deadline { return Err(Trap::Timeout) }
        Ok(())
    }
}

/// Steps to clear or copy a value of this many words.
pub(crate) const fn value_steps(words: usize) -> usize { 1 + words / 16 }

/// Two entries and the flat size of every type. Zero is an opaque type.
#[derive(Debug)]
pub struct DrawProgram {
    ir: IrModule,
    pub(crate) info: SassDrawInfo,
    words: Vec<usize>,
}

/// None if the size overflows.
fn flat_words(ir: &IrModule, ty: TyId, words: &mut [Option<usize>]) -> Option<usize> {
    if words[ty as usize].is_some() { return words[ty as usize] }
    let n = match *ir.get(ty) {
        IrTy::Scalar(IrScalar::Bool | IrScalar::F32 | IrScalar::I32 | IrScalar::U32) => 1,
        IrTy::Vec(n, IrScalar::Bool | IrScalar::F32 | IrScalar::I32 | IrScalar::U32) => n.into(),
        IrTy::Mat(c, r) => usize::from(c) * usize::from(r),
        IrTy::Array(elem, n) => flat_words(ir, elem, words)?.checked_mul(n as usize)?,
        IrTy::Struct(s) => {
            let mut sum = 0usize;
            for f in &ir.structs[s as usize].fields {
                // An opaque field makes the whole struct opaque.
                let n = flat_words(ir, f.ty, words)?;
                if n == 0 { sum = 0; break }
                sum = sum.checked_add(n)?;
            }
            sum
        }
        _ => 0,
    };
    words[ty as usize] = Some(n);
    words[ty as usize]
}

/// The most private words that a call holds at once. None is past the limit.
struct Footprint<'a> {
    ir: &'a IrModule,
    words: &'a [usize],
    calls: Vec<Option<usize>>,
}

impl Footprint<'_> {
    fn add(a: usize, b: usize) -> Option<usize> { a.checked_add(b).filter(|&n| n <= MAX_PRIVATE_WORDS) }

    fn sum(&self, mut types: impl Iterator<Item = TyId>) -> Option<usize> {
        types.try_fold(0, |sum, ty| Self::add(sum, self.words[ty as usize]))
    }

    /// The frame of a function and its most demanding statement.
    fn call(&mut self, id: FuncId) -> Option<usize> {
        if let Some(n) = self.calls[id as usize] { return Some(n) }
        let f = &self.ir.functions[id as usize];
        let frame = self.sum(f.locals.iter().map(|l| l.ty).chain(f.params.iter().map(|p| p.ty)).chain([f.ret]))?;
        let mut exprs = vec![None; f.exprs.len()];
        let mut peak = 0;
        let mut blocks = vec![&f.body[..]];
        while let Some(block) = blocks.pop() {
            for stmt in block {
                let held = match stmt {
                    Stmt::Local(id, e) => Self::add(self.words[f.locals[*id as usize].ty as usize], self.expr(f, *e, &mut exprs)?)?,
                    Stmt::Expr(e) | Stmt::Return(e) => self.expr(f, *e, &mut exprs)?,
                    Stmt::Assign(dst, e) => Self::add(self.expr(f, *dst, &mut exprs)?, self.expr(f, *e, &mut exprs)?)?,
                    Stmt::CompoundAssign(dst, _, e) => {
                        // The place, its old value and the result.
                        let old = self.words[f.ty_of(*dst) as usize];
                        let operands = Self::add(self.expr(f, *dst, &mut exprs)?, self.expr(f, *e, &mut exprs)?)?;
                        Self::add(operands, old.checked_mul(2)?)?
                    }
                    Stmt::If(c, yes, no) => {
                        blocks.extend([&yes[..], &no[..]]);
                        self.expr(f, *c, &mut exprs)?
                    }
                    Stmt::For(_, start, end, body) => {
                        blocks.push(body);
                        self.expr(f, *start, &mut exprs)?.max(self.expr(f, *end, &mut exprs)?)
                    }
                    Stmt::Loop(body) => { blocks.push(body); 0 }
                    Stmt::Break | Stmt::Continue | Stmt::Discard => 0,
                };
                peak = peak.max(held);
            }
        }
        self.calls[id as usize] = Self::add(frame, peak);
        self.calls[id as usize]
    }

    /// The value, its operands and what evaluating the largest of them holds.
    fn expr(&mut self, f: &IrFunction, e: ExprId, exprs: &mut [Option<usize>]) -> Option<usize> {
        if e == NO_EXPR { return Some(0) }
        if let Some(n) = exprs[e as usize] { return Some(n) }
        let ex = &f.exprs[e as usize];
        let mut operands = Vec::new();
        expr_children(&ex.kind, &mut operands);
        operands.retain(|&e| e != NO_EXPR);
        let held = self.sum(operands.iter().map(|&e| f.ty_of(e)).chain([ex.ty]))?;
        let mut deepest = if let ExprKind::Call(callee, _) = ex.kind { self.call(callee)? } else { 0 };
        for e in operands { deepest = deepest.max(self.expr(f, e, exprs)?); }
        exprs[e as usize] = Self::add(held, deepest);
        exprs[e as usize]
    }
}

fn supported(op: Builtin) -> bool {
    use Builtin::*;
    matches!(op, Abs | Acos | Acosh | Asin | Asinh | Atan | Atanh | Atan2 | Ceil | Clamp | Cos | Cosh | Cross | Degrees
        | Distance | Dot | Exp | Exp2 | Floor | Fma | Fract | InverseSqrt | Length | Log | Log2 | Max | Min | Mix
        | Normalize | Pow | Radians | Round | Sign | Sin | Sinh | Smoothstep | Sqrt | Step | Tan | Tanh | Trunc
        | Dpdx | Dpdy | Unpack2f16 | Unpack4u8 | Unpack2x16Float | Unpack2x16Unorm | Unpack2x16Snorm | Unpack4x8Unorm
        | Unpack4x8Snorm | PackHalf2 | ExtractBits | IsNan | IsInf | PopCount | Clz | BitReverse | MulHi)
}

impl DrawProgram {
    /// Refuse here what `Quad` cannot run, so that no draw fails later.
    pub(crate) fn new(ir: &IrModule, info: &SassDrawInfo) -> Result<Self, String> {
        // Calls and expressions must not recurse.
        ir_check(ir)?;
        let mut sizes = vec![None; ir.types.len()];
        let words = (0..ir.types.len() as TyId).map(|ty| flat_words(ir, ty, &mut sizes)).collect::<Option<Vec<_>>>()
            .ok_or("a type of the draw is too large")?;
        let mut footprint = Footprint { ir, words: &words, calls: vec![None; ir.functions.len()] };
        footprint.sum(ir.globals.iter().map(|g| g.ty)).ok_or("the draw's globals are too large")?;
        for entry in [info.vertex, info.fragment] {
            footprint.call(entry).ok_or_else(|| {
                format!("`{}` needs too much private memory", ir.functions[entry as usize].name)
            })?;
        }
        // The rasterizer indexes with these lanes and offsets.
        let inside = |l: &SassLane| ir.globals.get(l.global as usize).is_some_and(|g| (l.comp as usize) < words[g.ty as usize]);
        let builtin = SASS_ATTR_POSITION..SASS_ATTR_POSITION + 16;
        if info.varyings.len() < 4 || !info.vs_in.iter().chain(&info.varyings).chain(&info.fs_out).all(inside)
            || info.varyings.iter().any(|l| l.addr < SASS_ATTR_GENERIC && !builtin.contains(&l.addr))
            || info.fs_out.iter().any(|l| l.addr >= 16)
            || info.uniforms.iter().any(|u| u.global as usize >= ir.globals.len() || u.offset > info.cbuf0_bytes) {
            return Err("invalid draw interface".into())
        }
        for id in [info.vertex, info.fragment].into_iter().flat_map(|root| ir.reachable(root)) {
            let f = &ir.functions[id as usize];
            for (e, live) in f.exprs.iter().zip(live_exprs(f)) {
                if !live { continue }
                let ok = match &e.kind {
                    // Opaque globals are reached only through a sample or query.
                    ExprKind::Global(_) => true,
                    ExprKind::Call(..) | ExprKind::Nop => e.ty == TY_VOID || words[e.ty as usize] != 0,
                    ExprKind::Lit(_) | ExprKind::Local(_) | ExprKind::Param(_) | ExprKind::Field(..) | ExprKind::Swizzle(..)
                    | ExprKind::Index(..) | ExprKind::Deref(_) | ExprKind::Unary(..) | ExprKind::Binary(..)
                    | ExprKind::Convert(_) | ExprKind::Bitcast(_) | ExprKind::AddrOf(_)
                    | ExprKind::Select(..) => words[e.ty as usize] != 0,
                    ExprKind::Construct(args) => {
                        // None is a null value and a single word fills the type.
                        let given: usize = args.iter().map(|&a| words[f.ty_of(a) as usize]).sum();
                        let n = words[e.ty as usize];
                        n != 0 && (args.is_empty() || given == 1 || given == n)
                    }
                    ExprKind::Builtin(op, _) => supported(*op) && words[e.ty as usize] != 0,
                    ExprKind::Sample(s) => s.tex_type == TextureType::Texture2d && matches!(s.kind,
                        SampleKind::Implicit | SampleKind::Lod | SampleKind::Bias | SampleKind::Grad),
                    ExprKind::TexSize(_) => true,
                    ExprKind::TexLoad(_, _, layer, _) => *layer == NO_EXPR,
                    _ => false,
                };
                if !ok { return Err(format!("software draws do not support {:?}", e.kind)) }
            }
        }
        Ok(Self { ir: ir.clone(), info: info.clone(), words })
    }

    /// Zeroed globals with the uniforms of one constant bank.
    pub(crate) fn globals(&self, bank: &[u8]) -> Vec<Value> {
        let mut globals: Vec<Value> = self.ir.globals.iter().map(|g| vec![[0; 4]; self.words[g.ty as usize]]).collect();
        for u in &self.info.uniforms {
            let words = bank[u.offset as usize..].chunks_exact(4).take(u.words as usize);
            for (dst, src) in globals[u.global as usize].iter_mut().zip(words) {
                *dst = [u32::from_le_bytes([src[0], src[1], src[2], src[3]]); 4];
            }
        }
        globals
    }

    /// Steps to reset the globals for the next invocations.
    pub(crate) fn reset_steps(&self) -> usize {
        value_steps(self.ir.globals.iter().map(|g| self.words[g.ty as usize]).sum())
    }
}

enum Arg {
    Value(Value),
    Pointer(Place),
}

struct Frame {
    func: FuncId,
    locals: Vec<Value>,
    params: Vec<Arg>,
    ret: Value,
}

#[derive(Clone, Copy)]
enum Root {
    Global(GlobalId),
    Local(usize, LocalId),
    Param(usize, u32),
}

/// The component of `root` that each lane of a value names.
#[derive(Clone)]
struct Place {
    root: Root,
    at: Vec<Word>,
}

/// Four invocations of one stage in lockstep. Bit `i` of a mask is lane `i`.
pub(crate) struct Quad<'a> {
    program: &'a DrawProgram,
    pool: &'a [u8],
    textures: &'a [Texture],
    globals: &'a mut [Value],
    frames: Vec<Frame>,
    killed: u8,
    broken: u8,
    continued: u8,
    watchdog: &'a mut Watchdog,
}

const ONE: u32 = 1f32.to_bits();

fn lanes(f: impl FnMut(usize) -> u32) -> Word { from_fn(f) }
fn float(w: Word) -> [f32; 4] { w.map(f32::from_bits) }
fn truthy(w: Word) -> u8 { (0..4).fold(0, |m, l| m | u8::from(w[l] != 0) << l) }

fn binary(op: BinOp, ty: IrScalar, a: u32, b: u32) -> u32 {
    use BinOp::*;
    if ty == IrScalar::F32 {
        let (x, y) = (f32::from_bits(a), f32::from_bits(b));
        return match op {
            Add => (x + y).to_bits(), Sub => (x - y).to_bits(), Mul => (x * y).to_bits(),
            Div => (x / y).to_bits(), Rem => (x % y).to_bits(),
            Eq => u32::from(x == y), Ne => u32::from(x != y), Lt => u32::from(x < y),
            Le => u32::from(x <= y), Gt => u32::from(x > y), Ge => u32::from(x >= y),
            Shl | Shr | BitAnd | BitOr | BitXor | LogicAnd | LogicOr => 0,
        }
    }
    let signed = ty == IrScalar::I32;
    let (i, j) = (a as i32, b as i32);
    match op {
        Add => a.wrapping_add(b), Sub => a.wrapping_sub(b), Mul => a.wrapping_mul(b),
        Div if b == 0 => 0,
        Div if signed => i.wrapping_div(j) as u32,
        Div => a / b,
        Rem if b == 0 => 0,
        Rem if signed => i.wrapping_rem(j) as u32,
        Rem => a % b,
        Shl => a.wrapping_shl(b),
        Shr if signed => i.wrapping_shr(b) as u32,
        Shr => a.wrapping_shr(b),
        BitAnd | LogicAnd => a & b, BitOr | LogicOr => a | b, BitXor => a ^ b,
        Eq => u32::from(a == b), Ne => u32::from(a != b),
        Lt => u32::from(if signed { i < j } else { a < b }),
        Le => u32::from(if signed { i <= j } else { a <= b }),
        Gt => u32::from(if signed { i > j } else { a > b }),
        Ge => u32::from(if signed { i >= j } else { a >= b }),
    }
}

fn convert(from: IrScalar, to: IrScalar, w: u32) -> u32 {
    use IrScalar::*;
    match (from, to) {
        (F32, I32) => f32::from_bits(w) as i32 as u32,
        (F32, U32) => f32::from_bits(w) as u32,
        (F32, Bool) => u32::from(f32::from_bits(w) != 0.),
        (I32, F32) => (w as i32 as f32).to_bits(),
        (_, F32) => (w as f32).to_bits(),
        (_, Bool) => u32::from(w != 0),
        _ => w,
    }
}

fn unpacked(op: Builtin, w: u32, k: usize) -> f32 {
    use Builtin::*;
    let (half, byte) = ((w >> (16 * (k & 1))) as u16, (w >> (8 * k)) as u8);
    match op {
        Unpack2f16 | Unpack2x16Float => half_value(half),
        Unpack2x16Unorm => f32::from(half) / 65535.,
        Unpack2x16Snorm => (f32::from(half as i16) / 32767.).max(-1.),
        Unpack4x8Snorm => (f32::from(byte as i8) / 127.).max(-1.),
        _ => f32::from(byte) / 255.,
    }
}

fn component(op: Builtin, ty: IrScalar, [a, b, c]: [u32; 3]) -> u32 {
    use Builtin::*;
    let (x, y, z) = (f32::from_bits(a), f32::from_bits(b), f32::from_bits(c));
    match (op, ty) {
        (Abs, IrScalar::I32) => return (a as i32).unsigned_abs(),
        (Sign, IrScalar::I32) => return (a as i32).signum() as u32,
        (Min, IrScalar::I32) => return (a as i32).min(b as i32) as u32,
        (Max, IrScalar::I32) => return (a as i32).max(b as i32) as u32,
        (Clamp, IrScalar::I32) => return (a as i32).max(b as i32).min(c as i32) as u32,
        (MulHi, IrScalar::I32) => return ((i64::from(a as i32) * i64::from(b as i32)) >> 32) as u32,
        (Abs, IrScalar::U32) => return a,
        (Min, IrScalar::U32) => return a.min(b),
        (Max, IrScalar::U32) => return a.max(b),
        (Clamp, IrScalar::U32) => return a.max(b).min(c),
        (MulHi, _) => return ((u64::from(a) * u64::from(b)) >> 32) as u32,
        (PopCount, _) => return a.count_ones(),
        (Clz, _) => return a.leading_zeros(),
        (BitReverse, _) => return a.reverse_bits(),
        (ExtractBits, _) => {
            // The field ends at the last bit of the word.
            if b >= 32 || c == 0 { return 0 }
            let bits = c.min(32 - b);
            let field = a << (32 - b - bits);
            return if ty == IrScalar::I32 { (field as i32 >> (32 - bits)) as u32 } else { field >> (32 - bits) }
        }
        (IsNan, _) => return u32::from(x.is_nan()),
        (IsInf, _) => return u32::from(x.is_infinite()),
        _ => {}
    }
    match op {
        Abs => x.abs(), Acos => x.acos(), Acosh => x.acosh(), Asin => x.asin(), Asinh => x.asinh(), Atan => x.atan(),
        Atanh => x.atanh(), Atan2 => x.atan2(y), Ceil => x.ceil(), Clamp => x.max(y).min(z), Cos => x.cos(),
        Cosh => x.cosh(), Degrees => x.to_degrees(), Exp => x.exp(), Exp2 => x.exp2(), Floor => x.floor(),
        Fma => x.mul_add(y, z), Fract => x - x.floor(), InverseSqrt => 1. / x.sqrt(), Log => x.ln(), Log2 => x.log2(),
        Max => x.max(y), Min => x.min(y), Mix => x * (1. - z) + y * z, Pow => x.powf(y), Radians => x.to_radians(),
        Round => x.round_ties_even(), Sign => if x > 0. { 1. } else if x < 0. { -1. } else { 0. }, Sin => x.sin(),
        Sinh => x.sinh(), Sqrt => x.sqrt(), Step => if y < x { 0. } else { 1. }, Tan => x.tan(), Tanh => x.tanh(),
        Smoothstep => { let t = ((z - x) / (y - x)).clamp(0., 1.); t * t * (3. - 2. * t) }
        Trunc => x.trunc(),
        _ => 0.,
    }.to_bits()
}

fn dot(a: &[Word], b: &[Word]) -> [f32; 4] {
    from_fn(|l| a.iter().zip(b).map(|(x, y)| f32::from_bits(x[l]) * f32::from_bits(y[l])).sum())
}

/// The nearest texels along one axis and the weight of the second.
fn texels(at: f32, size: u32, filter: FilterMode, wrap: WrapMode) -> ([u32; 2], f32) {
    let position = at * size as f32 - if filter == FilterMode::Linear { 0.5 } else { 0. };
    let base = position.floor().clamp(-1e9, 1e9);
    let n = i64::from(size);
    let index = |i: i64| match wrap {
        WrapMode::ClampToEdge => i.clamp(0, n - 1),
        WrapMode::Repeat => i.rem_euclid(n),
    } as u32;
    let weight = if filter == FilterMode::Linear && position.is_finite() { (position - base).clamp(0., 1.) } else { 0. };
    ([index(base as i64), index(base as i64 + 1)], weight)
}

fn sample(pool: &[u8], image: &Surface, uv: [f32; 2], filter: FilterMode, wrap: [WrapMode; 2]) -> [f32; 4] {
    let (x, fx) = texels(uv[0], image.target.width, filter, wrap[0]);
    let (y, fy) = texels(uv[1], image.target.height, filter, wrap[1]);
    let near = image.read(pool, x[0], y[0], 0);
    if (fx, fy) == (0., 0.) { return near }
    let texel = [near, image.read(pool, x[1], y[0], 0), image.read(pool, x[0], y[1], 0), image.read(pool, x[1], y[1], 0)];
    from_fn(|i| (texel[0][i] * (1. - fx) + texel[1][i] * fx) * (1. - fy) + (texel[2][i] * (1. - fx) + texel[3][i] * fx) * fy)
}

impl<'a> Quad<'a> {
    /// Run one stage and return the lanes it discarded.
    pub(crate) fn run(program: &'a DrawProgram, entry: FuncId, pool: &'a [u8], textures: &'a [Texture],
        globals: &'a mut [Value], mask: u8, watchdog: &'a mut Watchdog) -> Eval<u8> {
        let mut quad = Self {
            program, pool, textures, globals, frames: Vec::new(), killed: 0, broken: 0, continued: 0, watchdog,
        };
        quad.call(entry, Vec::new(), mask)?;
        Ok(quad.killed)
    }

    fn words(&self, ty: TyId) -> usize { self.program.words[ty as usize] }

    fn function(&self) -> Eval<&'a IrFunction> {
        let frame = self.frames.last().ok_or(Trap::Invalid)?;
        Ok(&self.program.ir.functions[frame.func as usize])
    }

    fn call(&mut self, func: FuncId, params: Vec<Arg>, mask: u8) -> Eval<Value> {
        let f = &self.program.ir.functions[func as usize];
        self.watchdog.tick(value_steps(f.locals.iter().map(|l| self.words(l.ty)).sum::<usize>() + self.words(f.ret)))?;
        let zeroed = |ty: TyId| vec![[0; 4]; self.program.words[ty as usize]];
        let locals = f.locals.iter().map(|l| zeroed(l.ty)).collect();
        self.frames.push(Frame { func, locals, params, ret: zeroed(f.ret) });
        // A loop of the caller is not a target for the callee.
        let outer = (std::mem::take(&mut self.broken), std::mem::take(&mut self.continued));
        self.block(&f.body, mask)?;
        (self.broken, self.continued) = outer;
        Ok(self.frames.pop().ok_or(Trap::Invalid)?.ret)
    }

    /// Returns the lanes that reach the end of the block.
    fn block(&mut self, stmts: &'a [Stmt], mut mask: u8) -> Eval<u8> {
        for stmt in stmts {
            if mask == 0 { break }
            self.watchdog.tick(1)?;
            match stmt {
                Stmt::Local(id, e) => {
                    let v = if *e == NO_EXPR { None } else { Some(self.eval(*e, mask)?) };
                    let root = Root::Local(self.frames.len() - 1, *id);
                    let at = self.whole(self.function()?.locals[*id as usize].ty);
                    self.store(&Place { root, at }, &v.unwrap_or_else(|| vec![[0; 4]]), mask);
                }
                Stmt::Assign(dst, e) => {
                    let v = self.eval(*e, mask)?;
                    let place = self.place(*dst, mask)?;
                    self.store(&place, &v, mask);
                }
                Stmt::CompoundAssign(dst, op, e) => {
                    let v = self.eval(*e, mask)?;
                    let place = self.place(*dst, mask)?;
                    let f = self.function()?;
                    let old = self.load(&place);
                    let v = self.arithmetic(*op, &old, f.ty_of(*dst), &v, f.ty_of(*e))?;
                    self.store(&place, &v, mask);
                }
                Stmt::Expr(e) => { self.eval(*e, mask)?; }
                Stmt::If(c, yes, no) => {
                    let taken = truthy(self.scalar(*c, mask)?);
                    mask = self.block(yes, mask & taken)? | self.block(no, mask & !taken)?;
                }
                Stmt::For(id, start, end, body) => {
                    let (mut i, end) = (self.scalar(*start, mask)?, self.scalar(*end, mask)?);
                    let place = Place { root: Root::Local(self.frames.len() - 1, *id), at: vec![[0; 4]] };
                    let outer = (std::mem::take(&mut self.broken), std::mem::take(&mut self.continued));
                    let (mut live, mut done) = (mask, 0);
                    loop {
                        self.watchdog.tick(1)?;
                        let more = (0..4).fold(0, |m, l| m | u8::from(i[l] < end[l]) << l);
                        done |= live & !more;
                        live &= more;
                        if live == 0 { break }
                        self.store(&place, &[i], live);
                        live = self.block(body, live)? | std::mem::take(&mut self.continued);
                        i = i.map(|n| n.saturating_add(1));
                    }
                    mask = done | self.broken;
                    (self.broken, self.continued) = outer;
                }
                Stmt::Loop(body) => {
                    let outer = (std::mem::take(&mut self.broken), std::mem::take(&mut self.continued));
                    while mask != 0 {
                        self.watchdog.tick(1)?;
                        mask = self.block(body, mask)? | std::mem::take(&mut self.continued);
                    }
                    mask = self.broken;
                    (self.broken, self.continued) = outer;
                }
                Stmt::Break => { self.broken |= mask; return Ok(0) }
                Stmt::Continue => { self.continued |= mask; return Ok(0) }
                Stmt::Return(e) => {
                    if *e != NO_EXPR {
                        let v = self.eval(*e, mask)?;
                        let ret = &mut self.frames.last_mut().ok_or(Trap::Invalid)?.ret;
                        for (dst, src) in ret.iter_mut().zip(v) { *dst = lanes(|l| if mask >> l & 1 != 0 { src[l] } else { dst[l] }); }
                    }
                    return Ok(0)
                }
                Stmt::Discard => { self.killed |= mask; return Ok(0) }
            }
            mask &= !self.killed;
        }
        Ok(mask)
    }

    fn scalar(&mut self, e: ExprId, mask: u8) -> Eval<Word> { self.eval(e, mask)?.first().copied().ok_or(Trap::Invalid) }

    fn whole(&self, ty: TyId) -> Vec<Word> { (0..self.words(ty) as u32).map(|i| [i; 4]).collect() }

    fn slot(&mut self, root: Root) -> Option<&mut Value> {
        match root {
            Root::Global(g) => self.globals.get_mut(g as usize),
            Root::Local(frame, id) => self.frames.get_mut(frame)?.locals.get_mut(id as usize),
            Root::Param(frame, id) => match self.frames.get_mut(frame)?.params.get_mut(id as usize)? {
                Arg::Value(v) => Some(v),
                Arg::Pointer(_) => None,
            },
        }
    }

    fn load(&mut self, place: &Place) -> Value {
        let Some(slot) = self.slot(place.root) else { return Vec::new() };
        place.at.iter().map(|at| lanes(|l| slot.get(at[l] as usize).map_or(0, |w| w[l]))).collect()
    }

    fn store(&mut self, place: &Place, v: &[Word], mask: u8) {
        let Some(slot) = self.slot(place.root) else { return };
        for (i, at) in place.at.iter().enumerate() {
            let Some(src) = v.get(if v.len() == 1 { 0 } else { i }) else { return };
            for l in (0..4).filter(|l| mask >> l & 1 != 0) {
                if let Some(w) = slot.get_mut(at[l] as usize) { w[l] = src[l]; }
            }
        }
    }

    fn is_place(f: &IrFunction, e: ExprId) -> bool {
        match f.exprs[e as usize].kind {
            ExprKind::Global(_) | ExprKind::Local(_) | ExprKind::Param(_) | ExprKind::Deref(_) => true,
            ExprKind::Field(b, _) | ExprKind::Index(b, _) | ExprKind::Swizzle(b, ..) => Self::is_place(f, b),
            _ => false,
        }
    }

    fn place(&mut self, e: ExprId, mask: u8) -> Eval<Place> {
        let f = self.function()?;
        let ex = &f.exprs[e as usize];
        let top = self.frames.len() - 1;
        self.watchdog.tick(value_steps(self.words(ex.ty)))?;
        let root = match ex.kind {
            ExprKind::Global(g) => Root::Global(g),
            ExprKind::Local(id) => Root::Local(top, id),
            ExprKind::Param(id) => {
                if let Some(Arg::Pointer(place)) = self.frames[top].params.get(id as usize) { return Ok(place.clone()) }
                Root::Param(top, id)
            }
            ExprKind::Deref(a) | ExprKind::AddrOf(a) => return self.place(a, mask),
            ExprKind::Field(b, _) | ExprKind::Index(b, _) | ExprKind::Swizzle(b, ..) => {
                let Place { root, at } = self.place(b, mask)?;
                return Ok(Place { root, at: self.project(f, &ex.kind, at, mask)? })
            }
            _ => return Err(Trap::Invalid),
        };
        Ok(Place { root, at: self.whole(ex.ty) })
    }

    /// Select a part of a flat value, or of the flat positions of a place. An
    /// index past the end reads the last element.
    fn project(&mut self, f: &IrFunction, kind: &ExprKind, base: Vec<Word>, mask: u8) -> Eval<Vec<Word>> {
        let ir = &self.program.ir;
        match *kind {
            ExprKind::Field(b, i) => {
                let IrTy::Struct(s) = *ir.get(f.ty_of(b)) else { return Err(Trap::Invalid) };
                let fields = &ir.structs[s as usize].fields;
                let start: usize = fields[..i as usize].iter().map(|x| self.words(x.ty)).sum();
                Ok(base.get(start..start + self.words(fields[i as usize].ty)).ok_or(Trap::Invalid)?.to_vec())
            }
            ExprKind::Swizzle(_, at, n) => {
                at[..n as usize].iter().map(|&i| base.get(i as usize).copied().ok_or(Trap::Invalid)).collect()
            }
            ExprKind::Index(b, i) => {
                let size = match *ir.get(f.ty_of(b)) {
                    IrTy::Array(elem, _) => self.words(elem),
                    IrTy::Mat(_, rows) => rows.into(),
                    _ => 1,
                };
                let last = (base.len() / size.max(1)).checked_sub(1).ok_or(Trap::Invalid)?;
                let index = self.scalar(i, mask)?.map(|i| (i as usize).min(last) * size);
                Ok((0..size).map(|k| lanes(|l| base[index[l] + k][l])).collect())
            }
            _ => Err(Trap::Invalid),
        }
    }

    fn arithmetic(&self, op: BinOp, a: &[Word], ta: TyId, b: &[Word], tb: TyId) -> Eval<Value> {
        let ir = &self.program.ir;
        if op == BinOp::Mul {
            let column = |m: &[Word], v: &[Word], r: usize, i: usize| -> Word {
                from_fn(|l| v.iter().enumerate().map(|(c, x)| f32::from_bits(m[c * r + i][l]) * f32::from_bits(x[l])).sum::<f32>().to_bits())
            };
            match (ir.get(ta), ir.get(tb)) {
                (&IrTy::Mat(c, r), &IrTy::Vec(n, _)) if c == n => {
                    return Ok((0..r.into()).map(|i| column(a, b, r.into(), i)).collect())
                }
                (&IrTy::Vec(n, _), &IrTy::Mat(_, r)) if r == n => {
                    return Ok(b.chunks_exact(r.into()).map(|c| dot(a, c).map(f32::to_bits)).collect())
                }
                (&IrTy::Mat(c, r), &IrTy::Mat(_, n)) if c == n => {
                    return Ok(b.chunks_exact(n.into()).flat_map(|v| (0..r.into()).map(move |i| (v, i)))
                        .map(|(v, i)| column(a, v, r.into(), i)).collect())
                }
                _ => {}
            }
        }
        let scalar = ir.scalar_of(ta).ok_or(Trap::Invalid)?;
        let at = |v: &[Word], i: usize| v.get(if v.len() == 1 { 0 } else { i }).copied().ok_or(Trap::Invalid);
        (0..a.len().max(b.len())).map(|i| {
            let (x, y) = (at(a, i)?, at(b, i)?);
            Ok(lanes(|l| binary(op, scalar, x[l], y[l])))
        }).collect()
    }

    fn eval(&mut self, e: ExprId, mask: u8) -> Eval<Value> {
        let f = self.function()?;
        let ex = &f.exprs.get(e as usize).ok_or(Trap::Invalid)?;
        self.watchdog.tick(value_steps(self.words(ex.ty)))?;
        if Self::is_place(f, e) {
            let place = self.place(e, mask)?;
            return Ok(self.load(&place))
        }
        let ir = &self.program.ir;
        let scalar = |ty| ir.scalar_of(ty).ok_or(Trap::Invalid);
        let n = self.words(ex.ty);
        Ok(match &ex.kind {
            ExprKind::Nop => Vec::new(),
            ExprKind::Lit(lit) => {
                let word = match *lit {
                    IrLit::Bool(v) => v.into(),
                    IrLit::F32(v) => v.to_bits(),
                    IrLit::I32(v) => v as u32,
                    IrLit::U32(v) => v,
                    _ => return Err(Trap::Invalid),
                };
                vec![[word; 4]]
            }
            ExprKind::Field(b, _) | ExprKind::Index(b, _) | ExprKind::Swizzle(b, ..) => {
                let base = self.eval(*b, mask)?;
                self.project(f, &ex.kind, base, mask)?
            }
            ExprKind::Unary(op, a) => {
                let ty = scalar(f.ty_of(*a))?;
                let word = |w: u32| match (op, ty) {
                    (UnOp::Neg, IrScalar::F32) => w ^ 1 << 31,
                    (UnOp::Neg, _) => w.wrapping_neg(),
                    (UnOp::Not, _) => u32::from(w == 0),
                    (UnOp::BitNot, _) => !w,
                };
                self.eval(*a, mask)?.into_iter().map(|w| w.map(word)).collect()
            }
            ExprKind::Binary(op @ (BinOp::LogicAnd | BinOp::LogicOr), a, b) => {
                let left = self.scalar(*a, mask)?;
                let decided = if *op == BinOp::LogicAnd { !truthy(left) } else { truthy(left) };
                let right = if mask & !decided != 0 { self.scalar(*b, mask & !decided)? } else { left };
                vec![lanes(|l| if decided >> l & 1 != 0 { left[l] } else { right[l] })]
            }
            ExprKind::Binary(op, a, b) => {
                let (x, y) = (self.eval(*a, mask)?, self.eval(*b, mask)?);
                self.arithmetic(*op, &x, f.ty_of(*a), &y, f.ty_of(*b))?
            }
            ExprKind::Convert(a) => {
                let (from, to) = (scalar(f.ty_of(*a))?, scalar(ex.ty)?);
                self.eval(*a, mask)?.into_iter().map(|w| w.map(|w| convert(from, to, w))).collect()
            }
            ExprKind::Bitcast(a) => self.eval(*a, mask)?,
            ExprKind::Construct(args) => {
                if args.is_empty() { return Ok(vec![[0; 4]; n]) }
                let mut v = Vec::with_capacity(n);
                for a in args { v.extend(self.eval(*a, mask)?); }
                if v.len() == 1 { v.resize(n, v[0]); }
                if v.len() != n { return Err(Trap::Invalid) }
                v
            }
            ExprKind::Select(c, yes, no) => {
                let (c, yes, no) = (self.eval(*c, mask)?, self.eval(*yes, mask)?, self.eval(*no, mask)?);
                if c.is_empty() || yes.len() != no.len() { return Err(Trap::Invalid) }
                yes.iter().zip(&no).enumerate().map(|(i, (a, b))| {
                    let c = c.get(i).unwrap_or(&c[0]);
                    lanes(|l| if c[l] != 0 { a[l] } else { b[l] })
                }).collect()
            }
            ExprKind::Call(func, args) => {
                let mut params = Vec::with_capacity(args.len());
                for (a, p) in args.iter().zip(&ir.functions[*func as usize].params) {
                    params.push(if p.inout { Arg::Pointer(self.place(*a, mask)?) } else { Arg::Value(self.eval(*a, mask)?) });
                }
                self.call(*func, params, mask)?
            }
            ExprKind::Builtin(op, args) => {
                let ty = scalar(f.ty_of(*args.first().ok_or(Trap::Invalid)?))?;
                let mut v = Vec::with_capacity(args.len());
                for a in args { v.push(self.eval(*a, mask)?); }
                self.builtin(*op, ty, n, &v)?
            }
            ExprKind::TexSize(tex) => {
                let target = &self.texture(f, *tex)?.image.target;
                [target.width, target.height].map(|v| [(v as f32).to_bits(); 4]).to_vec()
            }
            ExprKind::TexLoad(tex, coord, _, lod) => {
                let at = self.eval(*coord, mask)?;
                let lod = if *lod == NO_EXPR { [0; 4] } else { self.scalar(*lod, mask)? };
                let image = &self.texture(f, *tex)?.image;
                let [x, y] = at[..] else { return Err(Trap::Invalid) };
                let texel: [_; 4] = from_fn(|l| {
                    let inside = x[l] < image.target.width && y[l] < image.target.height && lod[l] == 0;
                    if inside { image.read(self.pool, x[l], y[l], 0) } else { [0.; 4] }
                });
                (0..n).map(|i| lanes(|l| texel[l][i].to_bits())).collect()
            }
            ExprKind::Sample(s) => {
                let uv = self.eval(s.coord, mask)?;
                let [u, v] = uv[..] else { return Err(Trap::Invalid) };
                let (u, v) = (float(u), float(v));
                let mut lod = if s.lod == NO_EXPR { [0.; 4] } else { float(self.scalar(s.lod, mask)?) };
                let mut gradient = |e: ExprId| -> Eval<[[f32; 4]; 2]> {
                    let [x, y] = self.eval(e, mask)?[..] else { return Err(Trap::Invalid) };
                    Ok([float(x), float(y)])
                };
                let steps = match s.kind {
                    SampleKind::Grad => Some([gradient(s.dx)?, gradient(s.dy)?]),
                    SampleKind::Lod => None,
                    _ => Some([1usize, 2].map(|d| [&u, &v].map(|c| [c[d] - c[0]; 4]))),
                };
                let Texture { image, sampler } = self.texture(f, s.tex)?;
                if let Some(steps) = steps {
                    let size = [image.target.width as f32, image.target.height as f32];
                    for l in 0..4 {
                        let [x, y] = steps.map(|d| (d[0][l] * size[0]).hypot(d[1][l] * size[1]));
                        lod[l] += x.max(y).log2();
                    }
                }
                let texel: [_; 4] = from_fn(|l| {
                    let filter = if lod[l] > 0. { sampler.min_filter } else { sampler.mag_filter };
                    sample(self.pool, image, [u[l], v[l]], filter, [sampler.wrap_u, sampler.wrap_v])
                });
                (0..n).map(|i| lanes(|l| texel[l][i].to_bits())).collect()
            }
            _ => return Err(Trap::Invalid),
        })
    }

    fn texture(&self, f: &IrFunction, e: ExprId) -> Eval<&'a Texture> {
        let ExprKind::Global(g) = f.exprs[e as usize].kind else { return Err(Trap::Invalid) };
        let i = self.program.info.textures.iter().position(|t| t.global == g).ok_or(Trap::Invalid)?;
        self.textures.get(i).ok_or(Trap::Invalid)
    }

    fn builtin(&self, op: Builtin, ty: IrScalar, n: usize, args: &[Value]) -> Eval<Value> {
        use Builtin::*;
        let arg = |i: usize| args.get(i).map(Vec::as_slice).ok_or(Trap::Invalid);
        let a = arg(0)?;
        let wide = |v: [f32; 4]| v.map(f32::to_bits);
        Ok(match op {
            Dot => vec![wide(dot(a, arg(1)?))],
            Length => vec![wide(dot(a, a).map(f32::sqrt))],
            Distance => {
                let d: Value = a.iter().zip(arg(1)?).map(|(x, y)| lanes(|l| binary(BinOp::Sub, ty, x[l], y[l]))).collect();
                vec![wide(dot(&d, &d).map(f32::sqrt))]
            }
            Normalize => {
                let length = dot(a, a).map(f32::sqrt);
                a.iter().map(|w| lanes(|l| (f32::from_bits(w[l]) / length[l]).to_bits())).collect()
            }
            Cross => {
                let ([a, b, c], [x, y, z]) = (a, arg(1)?) else { return Err(Trap::Invalid) };
                let minor = |p: &Word, q: &Word, r: &Word, s: &Word| {
                    lanes(|l| (f32::from_bits(p[l]) * f32::from_bits(q[l]) - f32::from_bits(r[l]) * f32::from_bits(s[l])).to_bits())
                };
                vec![minor(b, z, y, c), minor(c, x, z, a), minor(a, y, x, b)]
            }
            Dpdx | Dpdy => a.iter().map(|w| {
                let w = float(*w);
                lanes(|l| if op == Dpdx { w[l | 1] - w[l & 2] } else { w[l | 2] - w[l & 1] }.to_bits())
            }).collect(),
            Unpack2f16 | Unpack4u8 | Unpack2x16Float | Unpack2x16Unorm | Unpack2x16Snorm | Unpack4x8Unorm | Unpack4x8Snorm => {
                let w = a.first().ok_or(Trap::Invalid)?;
                (0..n).map(|k| w.map(|w| unpacked(op, w, k).to_bits())).collect()
            }
            PackHalf2 => {
                let [x, y] = a else { return Err(Trap::Invalid) };
                let half = |w: u32| u32::from(half_bits(f32::from_bits(w)));
                vec![lanes(|l| half(x[l]) | half(y[l]) << 16)]
            }
            _ => (0..n).map(|i| {
                let at = |k: usize| args.get(k).and_then(|v| v.get(if v.len() == 1 { 0 } else { i })).copied().unwrap_or([0; 4]);
                let words = [at(0), at(1), at(2)];
                lanes(|l| component(op, ty, words.map(|w| w[l])))
            }).collect(),
        })
    }
}

/// A fragment without an alpha output is opaque.
pub(crate) const OPAQUE: [u32; 4] = [0, 0, 0, ONE];

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_shader::shader_ir_draw::SassUniform;
    use std::time::Duration;

    /// A draw whose fragment writes the varying global zero.
    fn draw(build: impl FnOnce(&mut IrModule, &mut IrFunction)) -> (IrModule, SassDrawInfo) {
        let mut ir = IrModule::new();
        let vector = ir.vec_ty(4, IrScalar::F32);
        ir.global(IrGlobalKind::Io(IrIo::Varying), Default::default(), vector);
        for name in ["vertex", "fragment"] { ir.functions.push(IrFunction::new(name.into(), TY_VOID)); }
        let mut fragment = IrFunction::new("fragment".into(), TY_VOID);
        build(&mut ir, &mut fragment);
        ir.functions[1] = fragment;
        let lanes = |first| (0..4).map(|comp| SassLane { global: 0, comp, addr: first + 4 * comp, interp: Default::default() }).collect();
        let info = SassDrawInfo { vertex: 0, fragment: 1, varyings: lanes(SASS_ATTR_POSITION), fs_out: lanes(0), ..Default::default() };
        (ir, info)
    }

    fn accepts(build: impl FnOnce(&mut IrModule, &mut IrFunction)) -> Result<(), String> {
        let (ir, info) = draw(build);
        DrawProgram::new(&ir, &info).map(|_| ())
    }

    /// The fragment calls the first of `n` functions of `words` private words,
    /// which either call one another or are all called by the fragment.
    fn calls(n: u32, words: u32, chain: bool) -> Result<(), String> {
        accepts(|ir, f| {
            let array = ir.ty(IrTy::Array(TY_F32, words));
            for i in 0..n {
                let mut callee = IrFunction::new(format!("f{i}"), TY_VOID);
                callee.local(Default::default(), 0, array, true, LocalKind::User);
                if chain && i + 1 < n {
                    let call = callee.expr(ExprKind::Call(3 + i, vec![]), TY_VOID);
                    callee.body.push(Stmt::Expr(call));
                }
                ir.functions.push(callee);
                if i == 0 || !chain {
                    let call = f.expr(ExprKind::Call(2 + i, vec![]), TY_VOID);
                    f.body.push(Stmt::Expr(call));
                }
            }
        })
    }

    #[test]
    fn private_memory_is_bounded_along_every_path_of_calls_and_expressions() {
        const MAX: u32 = MAX_PRIVATE_WORDS as u32;
        let returns = |words| accepts(|ir, f| {
            let array = ir.ty(IrTy::Array(TY_F32, words));
            ir.functions.push(IrFunction::new("callee".into(), array));
            let call = f.expr(ExprKind::Call(2, vec![]), array);
            f.body.push(Stmt::Expr(call));
        });
        // The return slot of the frame and the value that the call yields.
        returns(MAX / 2).unwrap();
        assert!(returns(MAX / 2 + 1).unwrap_err().contains("private memory"));
        let constructs = |words, args: usize| accepts(|ir, f| {
            let array = ir.ty(IrTy::Array(TY_F32, words));
            let one = f.expr(ExprKind::Lit(IrLit::F32(1.)), TY_F32);
            let value = f.expr(ExprKind::Construct(vec![one; args]), array);
            f.body.push(Stmt::Expr(value));
        });
        constructs(MAX, 0).unwrap();
        for args in [0, 1] { assert!(constructs(MAX + 1, args).unwrap_err().contains("private memory")); }
        constructs(4, 4).unwrap();
        assert!(constructs(4, 3).unwrap_err().contains("do not support"));
        // One value alone fits. Its many copies in one expression do not.
        let nested = |copies| accepts(|ir, f| {
            let part = ir.ty(IrTy::Array(TY_F32, 1024));
            let whole = ir.ty(IrTy::Array(part, copies));
            let value = f.expr(ExprKind::Construct(vec![]), part);
            let whole = f.expr(ExprKind::Construct(vec![value; copies as usize]), whole);
            f.body.push(Stmt::Expr(whole));
        });
        nested(64).unwrap();
        assert!(nested(200).unwrap_err().contains("private memory"));

        calls(50, 4096, true).unwrap();
        assert!(calls(500, 4096, true).unwrap_err().contains("private memory"));
        // Frames of one level replace each other.
        calls(500, 4096, false).unwrap();
        let overflow = accepts(|ir, _| {
            let mut ty = TY_F32;
            for _ in 0..3 { ty = ir.ty(IrTy::Array(ty, u32::MAX)); }
        });
        assert_eq!(overflow, Err("a type of the draw is too large".into()));
    }

    #[test]
    fn interfaces_the_rasterizer_cannot_index_are_refused() {
        let (ir, info) = draw(|_, _| {});
        DrawProgram::new(&ir, &info).unwrap();
        let changes: [fn(&mut SassDrawInfo); 7] = [
            |i| i.varyings.truncate(3),
            |i| i.varyings[1].addr = SASS_ATTR_POSITION - 4,
            |i| i.fs_out[3].addr = 16,
            |i| i.fs_out[0].comp = 4,
            |i| i.varyings[2].global = 1,
            |i| i.uniforms.push(SassUniform { io: 0, global: 1, offset: 0, words: 1 }),
            |i| i.uniforms.push(SassUniform { io: 0, global: 0, offset: 4, words: 1 }),
        ];
        for (n, change) in changes.into_iter().enumerate() {
            let mut info = info.clone();
            change(&mut info);
            assert_eq!(DrawProgram::new(&ir, &info).unwrap_err(), "invalid draw interface", "{n}");
        }
    }

    #[test]
    fn empty_constructors_are_null_values_of_any_shape() {
        let (ir, info) = draw(|ir, f| {
            let vector = ir.vec_ty(4, IrScalar::F32);
            let array = ir.ty(IrTy::Array(vector, 3));
            let out = f.expr(ExprKind::Global(0), vector);
            let null = f.expr(ExprKind::Construct(vec![]), array);
            let last = f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
            let element = f.expr(ExprKind::Index(null, last), vector);
            f.body.push(Stmt::Assign(out, element));
        });
        let program = DrawProgram::new(&ir, &info).unwrap();
        let mut globals = vec![vec![[ONE; 4]; 4]];
        let mut watchdog = Watchdog::new(Instant::now() + Duration::from_secs(10), Arc::default());
        assert_eq!(Quad::run(&program, 1, &[], &[], &mut globals, 0b0101, &mut watchdog), Ok(0));
        assert_eq!(globals, [vec![[0, ONE, 0, ONE]; 4]]);
    }

    #[test]
    fn signed_bit_fields_extend_their_top_bit() {
        for (word, offset, count, signed, unsigned) in [
            (0x80, 0, 8, -128, 128), (0x7f, 0, 8, 127, 127), (0xf0, 4, 4, -1, 15), (0x8000_0000, 31, 1, -1, 1),
            (u32::MAX, 0, 0, 0, 0), (u32::MAX, 32, 1, 0, 0), (0x8000_0001, 0, 32, i32::MIN + 1, 0x8000_0001),
            // Fields past the end of the word are undefined, but must not panic.
            (0x8000_0000, 28, 8, -8, 8), (0x8000_0000, 0, u32::MAX, i32::MIN, 0x8000_0000), (1, u32::MAX, u32::MAX, 0, 0),
        ] {
            let extract = |ty| component(Builtin::ExtractBits, ty, [word, offset, count]);
            assert_eq!(extract(IrScalar::I32) as i32, signed, "{word:x} {offset} {count}");
            assert_eq!(extract(IrScalar::U32), unsigned, "{word:x} {offset} {count}");
        }
    }
}
