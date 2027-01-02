//! A reference evaluator for RIR: what a function computes, by RIR's semantics written out in
//! plain safe Rust (no `unsafe`: the module is registered `forbid(unsafe_code)`), with no machine
//! code and the same answers on every host. The optimiser's differential tests run a body before
//! and after each pass through it. Its arithmetic is its own: it never calls the folders the
//! passes use (`passes::fold_*`, `cmp_*`, `bit_op`, ...), so a folding bug cannot hide in both.
//!
//! Values: integers are 64 bits (narrow types extended by their type), floats are their bits,
//! vectors their bytes. A register never written on the path is poison (`Val::Uninit`): it flows
//! through copies, arithmetic, selects and stores, and only branching on it, addressing memory
//! with it, dividing by it or returning it is undefined. Memory: the running frames' stack slots,
//! the caller's buffers and read-only data are separate address spaces (a tag in the address's
//! high bits), each byte with an initialised bit; an access outside a live region is undefined.
//! A body with 256-bit vectors runs as its two 128-bit halves (`legal::split_v256`, which defines
//! what a V256 operation means), and one with 512-bit vectors as their 256-bit halves first
//! (`legal::split_v512`).

use crate::rir::*;
use std::borrow::Cow;

/// A register's value.
#[derive(Clone, Copy, Debug)]
pub enum Val {
    /// never written on this path (poison)
    Uninit,
    I(u64),
    F32(u32),
    F64(u64),
    V128([u8; 16]),
}

/// Equal values; any two NaNs of one width are equal (which NaN an operation makes is the CPU's
/// choice). Vectors compare by bytes.
impl PartialEq for Val {
    fn eq(&self, o: &Val) -> bool {
        match (*self, *o) {
            (Val::Uninit, Val::Uninit) => true,
            (Val::I(a), Val::I(b)) => a == b,
            (Val::F32(a), Val::F32(b)) => a == b || (f32::from_bits(a).is_nan() && f32::from_bits(b).is_nan()),
            (Val::F64(a), Val::F64(b)) => a == b || (f64::from_bits(a).is_nan() && f64::from_bits(b).is_nan()),
            (Val::V128(a), Val::V128(b)) => a == b,
            _ => false,
        }
    }
}

/// One argument of the evaluated function (every parameter is an I vreg).
#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    I(u64),
    /// the address of byte `off` of caller buffer `buf`
    Buf { buf: usize, off: u32 },
    /// the address of byte `off` of read-only data `data`
    Ro { data: usize, off: u32 },
}

/// A call's inputs: the arguments and the memory they point into.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EvalInput {
    pub args: Vec<Arg>,
    /// the caller's buffers (written by the function; their final bytes are part of the outcome)
    pub bufs: Vec<Vec<u8>>,
    /// read-only data (a store into it is undefined)
    pub ro: Vec<Vec<u8>>,
}

/// What the caller sees of memory after the call: its buffers' bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct MemDigest {
    pub bufs: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrapKind {
    /// `Term::Unreachable` ran (a hardware trap: a panic path's end)
    Unreachable,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UbKind {
    /// poison observed: branched on, used as an address or a divisor, returned
    UninitVReg(VReg),
    /// the call returned with caller buffer bytes a poison store left
    UninitMem,
    /// an access outside every live region
    OutOfBounds { addr: u64, len: u32 },
    /// a store into read-only data
    ReadOnlyWrite { addr: u64 },
    /// an access to a returned frame's slot
    Dangling { addr: u64 },
    DivByZero,
    /// the signed type's minimum divided by -1
    DivOverflow,
    /// calls nested deeper than the evaluator follows
    StackOverflow,
}

/// What running a function did.
#[derive(Clone, Debug, PartialEq)]
pub enum EvalOutcome {
    Return(Vec<Val>, MemDigest),
    Trap(TrapKind),
    Ub(UbKind),
    /// more than the step budget ran (an endless loop, or a much longer one than expected)
    Timeout,
    /// an operation outside what the evaluator models (inline asm, host calls, ...)
    Unsupported(String),
}

/// The step budget `eval` runs with.
pub const DEFAULT_MAX_STEPS: u64 = 100_000;
/// Calls nested deeper than this end in `UbKind::StackOverflow`.
const MAX_DEPTH: usize = 1000;

/// What a run may call and how long it may run.
pub struct Env<'a> {
    /// `Callee::Fn(id)` bodies (a self-recursive function lists itself)
    pub funcs: &'a [(u32, &'a Func)],
    /// instructions and terminators executed before `EvalOutcome::Timeout`
    pub max_steps: u64,
}

/// `f` on `input`, calling nothing, within `DEFAULT_MAX_STEPS`.
pub fn eval(f: &Func, input: &EvalInput) -> EvalOutcome {
    eval_in(&Env { funcs: &[], max_steps: DEFAULT_MAX_STEPS }, f, input)
}

/// `f` on `input` in `env`.
pub fn eval_in(env: &Env, f: &Func, input: &EvalInput) -> EvalOutcome {
    let wide_cls = |c: &Cls| matches!(c, Cls::V256 | Cls::V512);
    let wide = |g: &Func| g.vregs.iter().any(|i| wide_cls(&i.cls()));
    if wide(f) || env.funcs.iter().any(|&(_, g)| wide(g)) {
        let at_interface = |g: &&Func| g.rets().iter().any(wide_cls) || g.params.iter().any(|p| wide_cls(&g.cls(p.vreg)));
        if let Some(g) = std::iter::once(f).chain(env.funcs.iter().map(|&(_, g)| g)).find(at_interface) {
            return unsupported(g, "a 256- or 512-bit value at its interface");
        }
        let bodies: Vec<(u32, Cow<'_, Func>)> = env.funcs.iter().map(|&(id, g)| (id, halves(g))).collect();
        let funcs: Vec<(u32, &Func)> = bodies.iter().map(|(id, g)| (*id, &**g)).collect();
        return eval_in(&Env { funcs: &funcs, max_steps: env.max_steps }, &halves(f), input);
    }
    match run(env, f, input) {
        Ok(o) | Err(o) => o,
    }
}

/// `f` with every 512-bit vector split into its 256-bit halves, and every 256-bit one into its
/// 128-bit halves.
fn halves(f: &Func) -> Cow<'_, Func> {
    if !f.vregs.iter().any(|c| matches!(c.cls(), Cls::V256 | Cls::V512)) {
        return Cow::Borrowed(f);
    }
    let mut g = f.clone();
    crate::legal::split_v512(&mut g);
    crate::legal::split_v256(&mut g);
    Cow::Owned(g)
}

// ------------------------------------------------------------------ memory

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Space {
    Slot = 1,
    Buf = 2,
    Ro = 3,
}

const TAG_SHIFT: u32 = 48;
const ID_SHIFT: u32 = 32;
const MAX_REGIONS: usize = 0xffff;

struct Region {
    space: Space,
    bytes: Vec<u8>,
    init: Vec<bool>,
    live: bool,
}

struct Memory {
    regions: Vec<Region>,
}

fn base_of(space: Space, id: usize) -> u64 {
    (space as u64) << TAG_SHIFT | (id as u64) << ID_SHIFT
}

impl Memory {
    fn add(&mut self, space: Space, bytes: Vec<u8>, init: bool) -> Result<usize, EvalOutcome> {
        if self.regions.len() >= MAX_REGIONS {
            return Err(EvalOutcome::Ub(UbKind::StackOverflow));
        }
        let n = bytes.len();
        self.regions.push(Region { space, bytes, init: vec![init; n], live: true });
        Ok(self.regions.len() - 1)
    }

    /// (region, offset) of `n` bytes at `addr`
    fn locate(&self, addr: u64, n: usize, write: bool) -> Result<(usize, usize), EvalOutcome> {
        let oob = EvalOutcome::Ub(UbKind::OutOfBounds { addr, len: n as u32 });
        let tag = addr >> TAG_SHIFT;
        let id = ((addr >> ID_SHIFT) & 0xffff) as usize;
        let off = (addr & 0xffff_ffff) as usize;
        let Some(r) = self.regions.get(id).filter(|r| r.space as u64 == tag) else { return Err(oob) };
        if !r.live {
            return Err(EvalOutcome::Ub(UbKind::Dangling { addr }));
        }
        if off + n > r.bytes.len() {
            return Err(oob);
        }
        if write && r.space == Space::Ro {
            return Err(EvalOutcome::Ub(UbKind::ReadOnlyWrite { addr }));
        }
        Ok((id, off))
    }

    /// `n` bytes at `addr`, and whether every one of them is initialised
    fn read(&self, addr: u64, n: usize) -> Result<(Vec<u8>, bool), EvalOutcome> {
        let (id, off) = self.locate(addr, n, false)?;
        let r = &self.regions[id];
        Ok((r.bytes[off..off + n].to_vec(), r.init[off..off + n].iter().all(|&x| x)))
    }

    fn write(&mut self, addr: u64, bytes: &[u8], init: bool) -> Result<(), EvalOutcome> {
        let (id, off) = self.locate(addr, bytes.len(), true)?;
        let r = &mut self.regions[id];
        r.bytes[off..off + bytes.len()].copy_from_slice(bytes);
        r.init[off..off + bytes.len()].fill(init);
        Ok(())
    }

    /// `n` bytes from `src` to `dst`, initialised bits along (memmove)
    fn copy(&mut self, dst: u64, src: u64, n: usize) -> Result<(), EvalOutcome> {
        let (sid, soff) = self.locate(src, n, false)?;
        let bytes = self.regions[sid].bytes[soff..soff + n].to_vec();
        let init = self.regions[sid].init[soff..soff + n].to_vec();
        let (did, doff) = self.locate(dst, n, true)?;
        let r = &mut self.regions[did];
        r.bytes[doff..doff + n].copy_from_slice(&bytes);
        r.init[doff..doff + n].copy_from_slice(&init);
        Ok(())
    }

    fn read_u(&self, addr: u64, n: usize) -> Result<Option<u64>, EvalOutcome> {
        let (b, init) = self.read(addr, n)?;
        Ok(init.then(|| le(&b)))
    }
}

fn le(b: &[u8]) -> u64 {
    b.iter().rev().fold(0u64, |x, &y| x << 8 | y as u64)
}

fn le_bytes(x: u64, n: usize) -> Vec<u8> {
    (0..n).map(|k| (x >> (8 * k)) as u8).collect()
}

// ------------------------------------------------------------------ integer semantics

/// The low `bits` of `v`, extended by sign (64 or more, or 0: `v`).
fn extend(v: u64, bits: u32, signed: bool) -> u64 {
    if bits == 0 || bits >= 64 {
        return v;
    }
    let sh = 64 - bits;
    if signed { (((v << sh) as i64) >> sh) as u64 } else { (v << sh) >> sh }
}

fn ext_ty(v: u64, it: IntTy) -> u64 {
    extend(v, it.bits as u32, it.signed)
}

fn crc_bits(bits: u32, castagnoli: bool, crc: u64, data: u64) -> u64 {
    let poly: u32 = if castagnoli { 0x82F6_3B78 } else { 0xEDB8_8320 };
    let mut r = crc as u32;
    for i in 0..bits {
        let bit = ((data >> i) & 1) as u32;
        let lsb = (r ^ bit) & 1;
        r >>= 1;
        if lsb == 1 {
            r ^= poly;
        }
    }
    r as u64
}

/// `a op b` in `it` (Err: undefined for these operands).
fn int_bin(op: IOp, it: IntTy, a: u64, b: u64) -> Result<u64, UbKind> {
    let bits = (it.bits as u32).clamp(1, 64);
    let r = match op {
        IOp::Add => a.wrapping_add(b),
        IOp::Sub => a.wrapping_sub(b),
        IOp::Mul => a.wrapping_mul(b),
        IOp::And => a & b,
        IOp::Or => a | b,
        IOp::Xor => a ^ b,
        IOp::Shl => a << (b & 63),
        IOp::Shr => {
            if it.signed {
                ((a as i64) >> (b & 63)) as u64
            } else {
                a >> (b & 63)
            }
        }
        IOp::MulHi => {
            if it.signed {
                ((a as i64 as i128 * b as i64 as i128) >> 64) as u64
            } else {
                ((a as u128 * b as u128) >> 64) as u64
            }
        }
        IOp::Rotl => {
            let k = (b % bits as u64) as u32;
            if bits == 64 {
                a.rotate_left(k)
            } else {
                let mask = (1u64 << bits) - 1;
                let x = a & mask;
                if k == 0 { x } else { ((x << k) | (x >> (bits - k))) & mask }
            }
        }
        IOp::Bzhi => {
            let n = b % 64;
            if n == 0 { 0 } else { a & ((1u64 << n) - 1) }
        }
        IOp::Div | IOp::Rem => {
            if b == 0 {
                return Err(UbKind::DivByZero);
            }
            if it.signed {
                let (x, y) = (a as i64, b as i64);
                let min = if bits == 64 { i64::MIN } else { -(1i64 << (bits - 1)) };
                if y == -1 && x == min {
                    return Err(UbKind::DivOverflow);
                }
                (if op == IOp::Div { x.wrapping_div(y) } else { x.wrapping_rem(y) }) as u64
            } else if op == IOp::Div {
                a / b
            } else {
                a % b
            }
        }
        IOp::Crc32B => crc_bits(8, false, a, b),
        IOp::Crc32H => crc_bits(16, false, a, b),
        IOp::Crc32W => crc_bits(32, false, a, b),
        IOp::Crc32X => crc_bits(64, false, a, b),
        IOp::Crc32CB => crc_bits(8, true, a, b),
        IOp::Crc32CH => crc_bits(16, true, a, b),
        IOp::Crc32CW => crc_bits(32, true, a, b),
        IOp::Crc32CX => crc_bits(64, true, a, b),
    };
    Ok(ext_ty(r, it))
}

fn int_cmp(c: Cond, signed: bool, a: u64, b: u64) -> bool {
    let ord = if signed { (a as i64).cmp(&(b as i64)) } else { a.cmp(&b) };
    match c {
        Cond::Eq => ord.is_eq(),
        Cond::Ne => ord.is_ne(),
        Cond::Lt => ord.is_lt(),
        Cond::Le => ord.is_le(),
        Cond::Gt => ord.is_gt(),
        Cond::Ge => ord.is_ge(),
    }
}

fn bit_count(op: BitOp, x: u64) -> u64 {
    match op {
        BitOp::Popcnt => x.count_ones() as u64,
        BitOp::Clz => x.leading_zeros() as u64,
        BitOp::Ctz => x.trailing_zeros() as u64,
        BitOp::Bswap => x.swap_bytes(),
        BitOp::Rev => x.reverse_bits(),
    }
}

/// `a op b` overflows the signed type of `it`'s width (Add, Sub, Mul at 32 or 64 bits).
fn overflows(op: IOp, it: IntTy, a: u64, b: u64) -> Option<bool> {
    let (x, y) = (a as i64, b as i64);
    if it.bits == 32 {
        let (x, y) = (x as i32, y as i32);
        return match op {
            IOp::Add => Some(x.checked_add(y).is_none()),
            IOp::Sub => Some(x.checked_sub(y).is_none()),
            IOp::Mul => Some(x.checked_mul(y).is_none()),
            _ => None,
        };
    }
    match op {
        IOp::Add => Some(x.checked_add(y).is_none()),
        IOp::Sub => Some(x.checked_sub(y).is_none()),
        IOp::Mul => Some(x.checked_mul(y).is_none()),
        _ => None,
    }
}

// ------------------------------------------------------------------ float semantics

fn f_cmp(c: Cond, a: f64, b: f64) -> bool {
    match c {
        Cond::Eq => a == b,
        Cond::Ne => a != b,
        Cond::Lt => a < b,
        Cond::Le => a <= b,
        Cond::Gt => a > b,
        Cond::Ge => a >= b,
    }
}

/// `FOp::Min` / `Max` of equal operands (`0.0` and `-0.0`): what the host's instruction gives
/// (x86-64: the second operand; AArch64's fminnm / fmaxnm: -0.0 below 0.0).
fn min_max_tie(min: bool, a: u64, b: u64) -> u64 {
    if cfg!(target_arch = "aarch64") {
        if min { a | b } else { a & b }
    } else {
        b
    }
}

/// Scalar `FBin` on bits (f32 bits in the low word when `!w`).
fn float_bin(op: FOp, w: bool, a: u64, b: u64) -> u64 {
    let (x, y) = if w { (f64::from_bits(a), f64::from_bits(b)) } else { (f32::from_bits(a as u32) as f64, f32::from_bits(b as u32) as f64) };
    match op {
        FOp::MinLt => return if x < y { a } else { b },
        FOp::MaxGt => return if x > y { a } else { b },
        FOp::Min | FOp::Max => {
            if x.is_nan() {
                return b;
            }
            if y.is_nan() {
                return a;
            }
            if x == y {
                return min_max_tie(op == FOp::Min, a, b);
            }
            let pick_a = if op == FOp::Min { x < y } else { x > y };
            return if pick_a { a } else { b };
        }
        _ => {}
    }
    if w {
        let r = match op {
            FOp::Add => x + y,
            FOp::Sub => x - y,
            FOp::Mul => x * y,
            _ => x / y,
        };
        r.to_bits()
    } else {
        let (x, y) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
        let r = match op {
            FOp::Add => x + y,
            FOp::Sub => x - y,
            FOp::Mul => x * y,
            _ => x / y,
        };
        r.to_bits() as u64
    }
}

fn float_un(op: FUn, w: bool, a: u64) -> u64 {
    let sign = if w { 1u64 << 63 } else { 1u64 << 31 };
    match op {
        FUn::Neg => return a ^ sign,
        FUn::Abs => return a & !sign,
        _ => {}
    }
    if w {
        let x = f64::from_bits(a);
        let r = match op {
            FUn::Sqrt => x.sqrt(),
            FUn::Floor => x.floor(),
            FUn::Ceil => x.ceil(),
            FUn::Trunc => x.trunc(),
            FUn::RoundEven => x.round_ties_even(),
            _ => x.round(),
        };
        r.to_bits()
    } else {
        let x = f32::from_bits(a as u32);
        let r = match op {
            FUn::Sqrt => x.sqrt(),
            FUn::Floor => x.floor(),
            FUn::Ceil => x.ceil(),
            FUn::Trunc => x.trunc(),
            FUn::RoundEven => x.round_ties_even(),
            _ => x.round(),
        };
        r.to_bits() as u64
    }
}

/// A float to an integer type: truncating, saturating at the type's bounds, NaN -> 0 (Rust `as`).
fn float_to_int(x: f64, it: IntTy) -> u64 {
    match (it.bits, it.signed) {
        (8, true) => x as i8 as i64 as u64,
        (8, false) => x as u8 as u64,
        (16, true) => x as i16 as i64 as u64,
        (16, false) => x as u16 as u64,
        (32, true) => x as i32 as i64 as u64,
        (32, false) => x as u32 as u64,
        (_, true) => x as i64 as u64,
        (_, false) => x as u64,
    }
}

/// Lane `i` of `bits` bits, zero-extended.
fn lane(v: &[u8; 16], bits: u32, i: usize) -> u64 {
    let n = (bits / 8) as usize;
    le(&v[i * n..i * n + n])
}

fn set_lane(v: &mut [u8; 16], bits: u32, i: usize, x: u64) {
    let n = (bits / 8) as usize;
    for k in 0..n {
        v[i * n + k] = (x >> (8 * k)) as u8;
    }
}

fn lanes(bits: u32) -> usize {
    (128 / bits) as usize
}

fn map1(a: &[u8; 16], bits: u32, f: impl Fn(u64) -> u64) -> [u8; 16] {
    let mut d = [0u8; 16];
    for i in 0..lanes(bits) {
        set_lane(&mut d, bits, i, f(lane(a, bits, i)));
    }
    d
}

fn map2(a: &[u8; 16], b: &[u8; 16], bits: u32, f: impl Fn(u64, u64) -> u64) -> [u8; 16] {
    let mut d = [0u8; 16];
    for i in 0..lanes(bits) {
        set_lane(&mut d, bits, i, f(lane(a, bits, i), lane(b, bits, i)));
    }
    d
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 }
}

fn sx(x: u64, bits: u32) -> i64 {
    extend(x, bits, true) as i64
}

fn ones(t: bool, bits: u32) -> u64 {
    if t { mask(bits) } else { 0 }
}

fn float_w(w: VW) -> Option<bool> {
    match w {
        VW::S => Some(false),
        VW::D => Some(true),
        _ => None,
    }
}

/// A float lane as f64 (f32 lanes widened exactly).
fn fl(x: u64, wide: bool) -> f64 {
    if wide { f64::from_bits(x) } else { f32::from_bits(x as u32) as f64 }
}

/// Lane-wise float op: `f32op` on f32 lanes, `f64op` on f64 lanes.
fn fmap2(w: VW, a: &[u8; 16], b: &[u8; 16], f32op: impl Fn(f32, f32) -> f32, f64op: impl Fn(f64, f64) -> f64) -> Option<[u8; 16]> {
    match float_w(w)? {
        false => Some(map2(a, b, 32, |x, y| f32op(f32::from_bits(x as u32), f32::from_bits(y as u32)).to_bits() as u64)),
        true => Some(map2(a, b, 64, |x, y| f64op(f64::from_bits(x), f64::from_bits(y)).to_bits())),
    }
}

fn fmap1(w: VW, a: &[u8; 16], f32op: impl Fn(f32) -> f32, f64op: impl Fn(f64) -> f64) -> Option<[u8; 16]> {
    match float_w(w)? {
        false => Some(map1(a, 32, |x| f32op(f32::from_bits(x as u32)).to_bits() as u64)),
        true => Some(map1(a, 64, |x| f64op(f64::from_bits(x)).to_bits())),
    }
}

fn sat_s(x: i64, bits: u32) -> u64 {
    if bits >= 64 {
        return x as u64;
    }
    let lo = -(1i64 << (bits - 1));
    let hi = (1i64 << (bits - 1)) - 1;
    (x.clamp(lo, hi) as u64) & mask(bits)
}

fn sat_u(x: i64, bits: u32) -> u64 {
    if bits >= 64 {
        return x.max(0) as u64;
    }
    x.clamp(0, mask(bits) as i64) as u64
}

fn round_to(x: f64, r: RoundTo) -> f64 {
    match r {
        RoundTo::Floor => x.floor(),
        RoundTo::Ceil => x.ceil(),
        RoundTo::Trunc => x.trunc(),
        RoundTo::Away => x.round(),
        RoundTo::Even => x.round_ties_even(),
    }
}

fn round_to32(x: f32, r: RoundTo) -> f32 {
    match r {
        RoundTo::Floor => x.floor(),
        RoundTo::Ceil => x.ceil(),
        RoundTo::Trunc => x.trunc(),
        RoundTo::Away => x.round(),
        RoundTo::Even => x.round_ties_even(),
    }
}

/// NEON fmin / fmax: a NaN operand gives a NaN; -0.0 orders below 0.0.
fn neon_min_max(min: bool, wide: bool, a: u64, b: u64) -> u64 {
    let (x, y) = (fl(a, wide), fl(b, wide));
    if x.is_nan() {
        return a;
    }
    if y.is_nan() {
        return b;
    }
    if x == y {
        return if min { a | b } else { a & b };
    }
    if (x < y) == min { a } else { b }
}

/// IEEE minNum / maxNum: a NaN lane takes the other operand.
fn num_min_max(min: bool, wide: bool, a: u64, b: u64) -> u64 {
    let (x, y) = (fl(a, wide), fl(b, wide));
    if x.is_nan() {
        return b;
    }
    if y.is_nan() {
        return a;
    }
    if x == y {
        return if min { a | b } else { a & b };
    }
    if (x < y) == min { a } else { b }
}

fn clmul(a: u64, b: u64) -> u128 {
    let mut r = 0u128;
    for i in 0..64 {
        if (b >> i) & 1 == 1 {
            r ^= (a as u128) << i;
        }
    }
    r
}

/// A lane-typed vector op on 128-bit operands (`b` repeats `a` for unary ops); None: not modelled.
fn vx128(op: VX, a: &[u8; 16], b: &[u8; 16]) -> Option<[u8; 16]> {
    use VX::*;
    Some(match op {
        FAdd(w, _) => fmap2(w, a, b, |x, y| x + y, |x, y| x + y)?,
        FSub(w, _) => fmap2(w, a, b, |x, y| x - y, |x, y| x - y)?,
        FMul(w, _) => fmap2(w, a, b, |x, y| x * y, |x, y| x * y)?,
        FDiv(w, _) => fmap2(w, a, b, |x, y| x / y, |x, y| x / y)?,
        FMinLt(w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| if fl(x, wide) < fl(y, wide) { x } else { y })
        }
        FMaxGt(w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| if fl(x, wide) > fl(y, wide) { x } else { y })
        }
        FMinNeon(w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| neon_min_max(true, wide, x, y))
        }
        FMaxNeon(w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| neon_min_max(false, wide, x, y))
        }
        FMinNum(w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| num_min_max(true, wide, x, y))
        }
        FMaxNum(w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| num_min_max(false, wide, x, y))
        }
        FCmp(c, w) => {
            let wide = float_w(w)?;
            map2(a, b, w.bits(), |x, y| ones(f_cmp(c, fl(x, wide), fl(y, wide)), w.bits()))
        }
        ICmp(c, w) => map2(a, b, w.bits(), |x, y| ones(int_cmp(c, true, sx(x, w.bits()) as u64, sx(y, w.bits()) as u64), w.bits())),
        UCmp(c, w) => map2(a, b, w.bits(), |x, y| ones(int_cmp(c, false, x, y), w.bits())),
        ShlV(w) => map2(a, b, w.bits(), |x, y| if y >= w.bits() as u64 { 0 } else { (x << y) & mask(w.bits()) }),
        ShrUV(w) => map2(a, b, w.bits(), |x, y| if y >= w.bits() as u64 { 0 } else { x >> y }),
        ShrSV(w) => map2(a, b, w.bits(), |x, y| (sx(x, w.bits()) >> y.min(w.bits() as u64 - 1)) as u64 & mask(w.bits())),
        Narrow(w) => {
            let (bits, half) = (w.bits(), w.bits() / 2);
            if bits < 16 {
                return None;
            }
            let n = lanes(bits);
            let mut d = [0u8; 16];
            for i in 0..n {
                set_lane(&mut d, half, i, lane(a, bits, i) & mask(half));
                set_lane(&mut d, half, n + i, lane(b, bits, i) & mask(half));
            }
            d
        }
        FCvtNarrow => {
            let mut d = [0u8; 16];
            for i in 0..2 {
                set_lane(&mut d, 32, i, (f64::from_bits(lane(a, 64, i)) as f32).to_bits() as u64);
                set_lane(&mut d, 32, 2 + i, (f64::from_bits(lane(b, 64, i)) as f32).to_bits() as u64);
            }
            d
        }
        Add(w) => map2(a, b, w.bits(), |x, y| x.wrapping_add(y) & mask(w.bits())),
        Sub(w) => map2(a, b, w.bits(), |x, y| x.wrapping_sub(y) & mask(w.bits())),
        MulLo(w) => map2(a, b, w.bits(), |x, y| x.wrapping_mul(y) & mask(w.bits())),
        MinS(w) => map2(a, b, w.bits(), |x, y| if sx(x, w.bits()) < sx(y, w.bits()) { x } else { y }),
        MaxS(w) => map2(a, b, w.bits(), |x, y| if sx(x, w.bits()) > sx(y, w.bits()) { x } else { y }),
        MinU(w) => map2(a, b, w.bits(), |x, y| x.min(y)),
        MaxU(w) => map2(a, b, w.bits(), |x, y| x.max(y)),
        CmpEq(w) => map2(a, b, w.bits(), |x, y| ones(x == y, w.bits())),
        CmpGtS(w) => map2(a, b, w.bits(), |x, y| ones(sx(x, w.bits()) > sx(y, w.bits()), w.bits())),
        AddSatU(w) => map2(a, b, w.bits(), |x, y| x.saturating_add(y).min(mask(w.bits()))),
        SubSatU(w) => map2(a, b, w.bits(), |x, y| x.saturating_sub(y)),
        AddSatS(w) => map2(a, b, w.bits(), |x, y| sat_s(sx(x, w.bits()).saturating_add(sx(y, w.bits())), w.bits())),
        SubSatS(w) => map2(a, b, w.bits(), |x, y| sat_s(sx(x, w.bits()).saturating_sub(sx(y, w.bits())), w.bits())),
        AvgU(w) => map2(a, b, w.bits(), |x, y| ((x as u128 + y as u128 + 1) >> 1) as u64),
        And => map2(a, b, 64, |x, y| x & y),
        Or => map2(a, b, 64, |x, y| x | y),
        Xor => map2(a, b, 64, |x, y| x ^ y),
        AndNot => map2(a, b, 64, |x, y| x & !y),
        ZipLo(w) | ZipHi(w) => {
            let bits = w.bits();
            let n = lanes(bits);
            let first = if matches!(op, ZipHi(_)) { n / 2 } else { 0 };
            let mut d = [0u8; 16];
            for i in 0..n / 2 {
                set_lane(&mut d, bits, 2 * i, lane(a, bits, first + i));
                set_lane(&mut d, bits, 2 * i + 1, lane(b, bits, first + i));
            }
            d
        }
        MaddH => {
            let mut d = [0u8; 16];
            for i in 0..4 {
                let p0 = sx(lane(a, 16, 2 * i), 16) * sx(lane(b, 16, 2 * i), 16);
                let p1 = sx(lane(a, 16, 2 * i + 1), 16) * sx(lane(b, 16, 2 * i + 1), 16);
                set_lane(&mut d, 32, i, ((p0 + p1) as u64) & mask(32));
            }
            d
        }
        MaddUbs => {
            let mut d = [0u8; 16];
            for i in 0..8 {
                let p0 = lane(a, 8, 2 * i) as i64 * sx(lane(b, 8, 2 * i), 8);
                let p1 = lane(a, 8, 2 * i + 1) as i64 * sx(lane(b, 8, 2 * i + 1), 8);
                set_lane(&mut d, 16, i, sat_s(p0 + p1, 16));
            }
            d
        }
        SadU8 => {
            let mut d = [0u8; 16];
            for h in 0..2 {
                let s: u64 = (0..8).map(|k| lane(a, 8, 8 * h + k).abs_diff(lane(b, 8, 8 * h + k))).sum();
                set_lane(&mut d, 64, h, s);
            }
            d
        }
        PackUsH | PackSsH | PackSsS | PackUsS => {
            let (src, dst, signed) = match op {
                PackUsH => (16, 8, false),
                PackSsH => (16, 8, true),
                PackSsS => (32, 16, true),
                _ => (32, 16, false),
            };
            let n = lanes(src);
            let mut d = [0u8; 16];
            for (k, v) in [a, b].into_iter().enumerate() {
                for i in 0..n {
                    let x = sx(lane(v, src, i), src);
                    set_lane(&mut d, dst, k * n + i, if signed { sat_s(x, dst) } else { sat_u(x, dst) });
                }
            }
            d
        }
        ByteShuffle => {
            let mut d = [0u8; 16];
            for i in 0..16 {
                d[i] = if b[i] & 0x80 != 0 { 0 } else { a[(b[i] & 15) as usize] };
            }
            d
        }
        Clmul(sel) => {
            let x = lane(a, 64, (sel & 1) as usize);
            let y = lane(b, 64, ((sel >> 1) & 1) as usize);
            let p = clmul(x, y);
            let mut d = [0u8; 16];
            set_lane(&mut d, 64, 0, p as u64);
            set_lane(&mut d, 64, 1, (p >> 64) as u64);
            d
        }
        ArmUShl(w) | ArmSShl(w) => {
            let bits = w.bits();
            let signed = matches!(op, ArmSShl(_));
            map2(a, b, bits, |x, y| {
                let n = y as u8 as i8 as i64;
                if n >= 0 {
                    if n >= bits as i64 { 0 } else { (x << n) & mask(bits) }
                } else if signed {
                    (sx(x, bits) >> (-n).min(bits as i64 - 1)) as u64 & mask(bits)
                } else if -n >= bits as i64 {
                    0
                } else {
                    x >> -n
                }
            })
        }
        FNeg(w) => {
            let bits = w.bits();
            float_w(w)?;
            map1(a, bits, |x| x ^ (1u64 << (bits - 1)))
        }
        FAbs(w) => {
            let bits = w.bits();
            float_w(w)?;
            map1(a, bits, |x| x & !(1u64 << (bits - 1)))
        }
        FSqrt(w, _) => fmap1(w, a, |x| x.sqrt(), |x| x.sqrt())?,
        FRound(w, r) => fmap1(w, a, |x| round_to32(x, r), |x| round_to(x, r))?,
        FToI(w) => match float_w(w)? {
            false => map1(a, 32, |x| f32::from_bits(x as u32) as i32 as u32 as u64),
            true => map1(a, 64, |x| f64::from_bits(x) as i64 as u64),
        },
        IToF(w) => match float_w(w)? {
            false => map1(a, 32, |x| (x as u32 as i32 as f32).to_bits() as u64),
            true => map1(a, 64, |x| (x as i64 as f64).to_bits()),
        },
        Neg(w) => map1(a, w.bits(), |x| x.wrapping_neg() & mask(w.bits())),
        Abs(w) => map1(a, w.bits(), |x| sx(x, w.bits()).unsigned_abs() & mask(w.bits())),
        FCvtLo => {
            let mut d = [0u8; 16];
            for i in 0..2 {
                set_lane(&mut d, 64, i, (f32::from_bits(lane(a, 32, i) as u32) as f64).to_bits());
            }
            d
        }
        ShlI(w, k) => map1(a, w.bits(), |x| if k as u32 >= w.bits() { 0 } else { (x << k) & mask(w.bits()) }),
        ShrUI(w, k) => map1(a, w.bits(), |x| if k as u32 >= w.bits() { 0 } else { x >> k }),
        ShrSI(w, k) => map1(a, w.bits(), |x| (sx(x, w.bits()) >> (k as u32).min(w.bits() - 1)) as u64 & mask(w.bits())),
        ShufS(sel) => {
            let mut d = [0u8; 16];
            for i in 0..4 {
                set_lane(&mut d, 32, i, lane(a, 32, ((sel >> (2 * i)) & 3) as usize));
            }
            d
        }
        BytesShrI(k) => {
            let mut d = [0u8; 16];
            for i in 0..16 {
                let j = i + k as usize;
                d[i] = if j < 16 { a[j] } else { 0 };
            }
            d
        }
        BytesShlI(k) => {
            let mut d = [0u8; 16];
            for i in 0..16 {
                d[i] = if i >= k as usize { a[i - k as usize] } else { 0 };
            }
            d
        }
        WidenLoU(w) | WidenHiU(w) | WidenLoS(w) | WidenHiS(w) => {
            let bits = w.bits();
            if bits >= 64 {
                return None;
            }
            let n = lanes(bits) / 2;
            let first = if matches!(op, WidenHiU(_) | WidenHiS(_)) { n } else { 0 };
            let signed = matches!(op, WidenLoS(_) | WidenHiS(_));
            let mut d = [0u8; 16];
            for i in 0..n {
                let x = lane(a, bits, first + i);
                set_lane(&mut d, 2 * bits, i, if signed { sx(x, bits) as u64 & mask(2 * bits) } else { x });
            }
            d
        }
        PairAddLongU(w) => {
            let bits = w.bits();
            if bits >= 64 {
                return None;
            }
            let n = lanes(bits) / 2;
            let mut d = [0u8; 16];
            for i in 0..n {
                set_lane(&mut d, 2 * bits, i, lane(a, bits, 2 * i) + lane(a, bits, 2 * i + 1));
            }
            d
        }
        _ => return None,
    })
}

// ------------------------------------------------------------------ the machine

/// What an instruction asks of the machine after it.
enum Next {
    Go,
    Call(u32, Vec<Val>, Vec<VReg>),
}

struct Frame<'f> {
    f: &'f Func,
    regs: Vec<Val>,
    /// the frame's stack slots' regions
    slots: Vec<usize>,
    block: usize,
    ip: usize,
    /// the caller's result vregs of the call that made this frame
    ret_into: Vec<VReg>,
}

fn unsupported(f: &Func, what: impl std::fmt::Display) -> EvalOutcome {
    EvalOutcome::Unsupported(format!("{}: {}", f.name(), what))
}

fn ub_poison(v: VReg) -> EvalOutcome {
    EvalOutcome::Ub(UbKind::UninitVReg(v))
}

/// An I value (None: poison).
fn get_i(f: &Func, regs: &[Val], v: VReg) -> Result<Option<u64>, EvalOutcome> {
    match regs[v.0 as usize] {
        Val::I(x) => Ok(Some(x)),
        Val::Uninit => Ok(None),
        other => Err(unsupported(f, format_args!("v{} holds {:?} where an integer is read", v.0, other))),
    }
}

/// An I value that must be defined (an address, a divisor, a branch condition).
fn need_i(f: &Func, regs: &[Val], v: VReg) -> Result<u64, EvalOutcome> {
    get_i(f, regs, v)?.ok_or_else(|| ub_poison(v))
}

/// A float's bits (`wide`: f64; else the f32 bits; None: poison).
fn get_f(f: &Func, regs: &[Val], v: VReg, wide: bool) -> Result<Option<u64>, EvalOutcome> {
    match (regs[v.0 as usize], wide) {
        (Val::F64(x), true) => Ok(Some(x)),
        (Val::F32(x), false) => Ok(Some(x as u64)),
        (Val::Uninit, _) => Ok(None),
        (other, _) => Err(unsupported(f, format_args!("v{} holds {:?} where an f{} is read", v.0, other, if wide { 64 } else { 32 }))),
    }
}

/// A V128 value (None: poison).
fn get_v(f: &Func, regs: &[Val], v: VReg) -> Result<Option<[u8; 16]>, EvalOutcome> {
    match regs[v.0 as usize] {
        Val::V128(x) => Ok(Some(x)),
        Val::Uninit => Ok(None),
        other => Err(unsupported(f, format_args!("v{} holds {:?} where a V128 is read", v.0, other))),
    }
}

/// The low 32 bits of an I or F32 value (None: poison).
fn get_word(f: &Func, regs: &[Val], v: VReg) -> Result<Option<u32>, EvalOutcome> {
    match regs[v.0 as usize] {
        Val::I(x) => Ok(Some(x as u32)),
        Val::F32(x) => Ok(Some(x)),
        Val::Uninit => Ok(None),
        other => Err(unsupported(f, format_args!("v{} holds {:?} where a 32-bit word is read", v.0, other))),
    }
}

fn float_val(bits: u64, wide: bool) -> Val {
    if wide { Val::F64(bits) } else { Val::F32(bits as u32) }
}

fn int_or_poison(x: Option<u64>) -> Val {
    x.map_or(Val::Uninit, Val::I)
}

/// A value's raw bits for a store of `n` bytes (None: poison).
fn store_bits(f: &Func, regs: &[Val], v: VReg) -> Result<Option<u64>, EvalOutcome> {
    match regs[v.0 as usize] {
        Val::I(x) | Val::F64(x) => Ok(Some(x)),
        Val::F32(x) => Ok(Some(x as u64)),
        Val::Uninit => Ok(None),
        other => Err(unsupported(f, format_args!("v{} holds {:?} where a scalar is stored", v.0, other))),
    }
}

fn mem_bytes(m: Mem) -> usize {
    match m {
        Mem::Int(n, _) => n as usize,
        Mem::F32 => 4,
        Mem::F64 => 8,
    }
}

fn load_val(mem: &Memory, m: Mem, addr: u64) -> Result<Val, EvalOutcome> {
    let n = mem_bytes(m);
    let Some(x) = mem.read_u(addr, n)? else { return Ok(Val::Uninit) };
    Ok(match m {
        Mem::Int(n, signed) => Val::I(extend(x, 8 * n as u32, signed)),
        Mem::F32 => Val::F32(x as u32),
        Mem::F64 => Val::F64(x),
    })
}

fn store_val(mem: &mut Memory, m: Mem, addr: u64, x: Option<u64>) -> Result<(), EvalOutcome> {
    let n = mem_bytes(m);
    mem.write(addr, &le_bytes(x.unwrap_or(0), n), x.is_some())
}

fn load_v(mem: &Memory, addr: u64) -> Result<Val, EvalOutcome> {
    let (b, init) = mem.read(addr, 16)?;
    Ok(if init { Val::V128(b.try_into().expect("16 bytes")) } else { Val::Uninit })
}

fn store_v(mem: &mut Memory, addr: u64, v: Option<[u8; 16]>) -> Result<(), EvalOutcome> {
    mem.write(addr, &v.unwrap_or([0; 16]), v.is_some())
}

fn cmp_holds(f: &Func, regs: &[Val], c: Cmp) -> Result<Option<bool>, EvalOutcome> {
    Ok(match c {
        Cmp::R(cc, s, a, b) => match (get_i(f, regs, a)?, get_i(f, regs, b)?) {
            (Some(x), Some(y)) => Some(int_cmp(cc, s, x, y)),
            _ => None,
        },
        Cmp::K(cc, s, a, k) => get_i(f, regs, a)?.map(|x| int_cmp(cc, s, x, k as u64)),
        Cmp::F(cc, w, a, b) => match (get_f(f, regs, a, w)?, get_f(f, regs, b, w)?) {
            (Some(x), Some(y)) => Some(f_cmp(cc, fl(x, w), fl(y, w))),
            _ => None,
        },
        Cmp::O(op, it, a, b) => match (get_i(f, regs, a)?, get_i(f, regs, b)?) {
            (Some(x), Some(y)) => Some(overflows(op, it, x, y).ok_or_else(|| unsupported(f, format_args!("overflow test of {:?}", op)))?),
            _ => None,
        },
    })
}

fn rmw(op: RmwOp, bits: u32, old: u64, x: u64) -> u64 {
    let (so, sxv) = (extend(old, bits, true) as i64, extend(x, bits, true) as i64);
    let (uo, ux) = (old & mask(bits), x & mask(bits));
    let r = match op {
        RmwOp::Xchg => x,
        RmwOp::Add => old.wrapping_add(x),
        RmwOp::Sub => old.wrapping_sub(x),
        RmwOp::And => old & x,
        RmwOp::Nand => !(old & x),
        RmwOp::Or => old | x,
        RmwOp::Xor => old ^ x,
        RmwOp::Max => so.max(sxv) as u64,
        RmwOp::Min => so.min(sxv) as u64,
        RmwOp::UMax => uo.max(ux),
        RmwOp::UMin => uo.min(ux),
    };
    r & mask(bits)
}

fn run(env: &Env, f0: &Func, input: &EvalInput) -> Result<EvalOutcome, EvalOutcome> {
    if f0.aux().cabi.is_some() {
        return Err(unsupported(f0, "a C ABI body"));
    }
    if f0.params.len() != input.args.len() {
        return Err(unsupported(f0, format_args!("{} parameters, {} arguments", f0.params.len(), input.args.len())));
    }
    let mut mem = Memory { regions: Vec::new() };
    for b in &input.bufs {
        mem.add(Space::Buf, b.clone(), true)?;
    }
    let nbufs = input.bufs.len();
    let mut ro_ids = Vec::new();
    for d in &input.ro {
        ro_ids.push(mem.add(Space::Ro, d.clone(), true)?);
    }
    let mut regs = vec![Val::Uninit; f0.vregs.len()];
    for (p, a) in f0.params.iter().zip(&input.args) {
        if f0.cls(p.vreg) != Cls::I {
            return Err(unsupported(f0, format_args!("parameter v{} is not an integer", p.vreg.0)));
        }
        regs[p.vreg.0 as usize] = Val::I(match *a {
            Arg::I(x) => x,
            Arg::Buf { buf, off } if buf < nbufs => base_of(Space::Buf, buf) + off as u64,
            Arg::Ro { data, off } if data < ro_ids.len() => base_of(Space::Ro, ro_ids[data]) + off as u64,
            ref other => return Err(unsupported(f0, format_args!("argument {:?} names no input memory", other))),
        });
    }
    let mut frames: Vec<Frame> = Vec::new();
    let slots = enter_slots(&mut mem, f0)?;
    frames.push(Frame { f: f0, regs, slots, block: 0, ip: 0, ret_into: Vec::new() });
    let mut steps = 0u64;
    loop {
        steps += 1;
        if steps > env.max_steps {
            return Ok(EvalOutcome::Timeout);
        }
        let fr = frames.last_mut().expect("a frame runs");
        let f = fr.f;
        let b = f.blocks.at(fr.block);
        if fr.ip < b.insts.len() {
            let inst = &b.insts[fr.ip];
            fr.ip += 1;
            if let Next::Call(id, args, rets) = step(f, &mut fr.regs, &fr.slots, &mut mem, inst)? {
                let Some(&(_, callee)) = env.funcs.iter().find(|x| x.0 == id) else { return Err(unsupported(f, format_args!("call of slot {} (no body given)", id))) };
                if frames.len() >= MAX_DEPTH {
                    return Ok(EvalOutcome::Ub(UbKind::StackOverflow));
                }
                if callee.params.len() != args.len() || callee.aux().cabi.is_some() {
                    return Err(unsupported(f, format_args!("call of {} with {} arguments", callee.name(), args.len())));
                }
                let mut cregs = vec![Val::Uninit; callee.vregs.len()];
                for (p, a) in callee.params.iter().zip(args) {
                    cregs[p.vreg.0 as usize] = a;
                }
                let slots = enter_slots(&mut mem, callee)?;
                frames.push(Frame { f: callee, regs: cregs, slots, block: 0, ip: 0, ret_into: rets });
            }
            continue;
        }
        let next = match &b.term {
            Term::Jump(t) => *t,
            Term::Branch(c, t, e) => if need_i(f, &fr.regs, *c)? != 0 { *t } else { *e },
            Term::BranchCmp(c, t, e) => {
                let Some(h) = cmp_holds(f, &fr.regs, f.ops.cmp(*c))? else {
                    let mut v = VReg(0);
                    f.ops.cmp(*c).uses(|u| if matches!(fr.regs[u.0 as usize], Val::Uninit) { v = u });
                    return Ok(ub_poison(v));
                };
                if h { *t } else { *e }
            }
            Term::Switch(v, sw) => {
                let sw = f.ops.switch(*sw);
                let x = need_i(f, &fr.regs, *v)?.wrapping_sub(sw.min as u64);
                if x < sw.targets.len() as u64 { sw.targets[x as usize] } else { sw.default }
            }
            // no unwinding is modelled: the call returned, so its normal successor follows
            Term::Invoke(normal, _) => *normal,
            Term::Unreachable => return Ok(EvalOutcome::Trap(TrapKind::Unreachable)),
            Term::Resume => return Err(unsupported(f, "unwinding (Resume)")),
            any_ret!() => {
                let vs = f.ops.as_ret(&b.term).unwrap();
                let mut out = Vec::with_capacity(vs.len());
                for v in vs {
                    let x = fr.regs[v.0 as usize];
                    if matches!(x, Val::Uninit) {
                        return Ok(ub_poison(*v));
                    }
                    out.push(x);
                }
                let done = frames.pop().expect("the returning frame");
                for id in done.slots {
                    mem.regions[id].live = false;
                }
                let Some(caller) = frames.last_mut() else {
                    let mut bufs = Vec::with_capacity(nbufs);
                    for r in &mem.regions[..nbufs] {
                        if r.init.iter().any(|&x| !x) {
                            return Ok(EvalOutcome::Ub(UbKind::UninitMem));
                        }
                        bufs.push(r.bytes.clone());
                    }
                    return Ok(EvalOutcome::Return(out, MemDigest { bufs }));
                };
                if out.len() != done.ret_into.len() {
                    return Err(unsupported(done.f, format_args!("{} results for {} result vregs", out.len(), done.ret_into.len())));
                }
                for (d, x) in done.ret_into.iter().zip(out) {
                    caller.regs[d.0 as usize] = x;
                }
                continue;
            }
        };
        fr.block = next as usize;
        fr.ip = 0;
    }
}

fn enter_slots(mem: &mut Memory, f: &Func) -> Result<Vec<usize>, EvalOutcome> {
    f.slots.iter().map(|s| mem.add(Space::Slot, vec![0; s.size as usize], false)).collect()
}

/// One instruction.
fn step(f: &Func, regs: &mut [Val], slots: &[usize], mem: &mut Memory, inst: &Inst) -> Result<Next, EvalOutcome> {
    let set = |regs: &mut [Val], d: VReg, x: Val| regs[d.0 as usize] = x;
    match *inst {
        Inst::Iconst(d, k) => set(regs, d, Val::I(k as u64)),
        Inst::Fconst(d, bits, w) => set(regs, d, float_val(bits, w)),
        Inst::Mov(d, s) => {
            let x = regs[s.0 as usize];
            set(regs, d, x)
        }
        Inst::IBin(op, it, d, a, b) => {
            let x = get_i(f, regs, a)?;
            let y = if matches!(op, IOp::Div | IOp::Rem) { Some(need_i(f, regs, b)?) } else { get_i(f, regs, b)? };
            let r = match (x, y) {
                (Some(x), Some(y)) => Some(int_bin(op, it, x, y).map_err(EvalOutcome::Ub)?),
                _ => None,
            };
            set(regs, d, int_or_poison(r))
        }
        Inst::IBinI(op, it, d, a, k) => {
            let r = match get_i(f, regs, a)? {
                Some(x) => Some(int_bin(op, it, x, k as u64).map_err(EvalOutcome::Ub)?),
                None => None,
            };
            set(regs, d, int_or_poison(r))
        }
        Inst::INeg(it, d, a) => {
            let r = get_i(f, regs, a)?.map(|x| ext_ty(x.wrapping_neg(), it));
            set(regs, d, int_or_poison(r))
        }
        Inst::INot(it, d, a) => {
            let r = get_i(f, regs, a)?.map(|x| ext_ty(!x, it));
            set(regs, d, int_or_poison(r))
        }
        Inst::IBit(op, d, a) => {
            let r = get_i(f, regs, a)?.map(|x| bit_count(op, x));
            set(regs, d, int_or_poison(r))
        }
        Inst::ICmp(c, s, d, a, b) => {
            let r = match (get_i(f, regs, a)?, get_i(f, regs, b)?) {
                (Some(x), Some(y)) => Some(int_cmp(c, s, x, y) as u64),
                _ => None,
            };
            set(regs, d, int_or_poison(r))
        }
        Inst::ICmpI(c, s, d, a, k) => {
            let r = get_i(f, regs, a)?.map(|x| int_cmp(c, s, x, k as u64) as u64);
            set(regs, d, int_or_poison(r))
        }
        Inst::FBin(op, w, d, a, b) => {
            let r = match (get_f(f, regs, a, w)?, get_f(f, regs, b, w)?) {
                (Some(x), Some(y)) => float_val(float_bin(op, w, x, y), w),
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::FUnary(op, w, d, a) => {
            let r = get_f(f, regs, a, w)?.map_or(Val::Uninit, |x| float_val(float_un(op, w, x), w));
            set(regs, d, r)
        }
        Inst::FCmp(c, w, d, a, b) => {
            let r = match (get_f(f, regs, a, w)?, get_f(f, regs, b, w)?) {
                (Some(x), Some(y)) => Some(f_cmp(c, fl(x, w), fl(y, w)) as u64),
                _ => None,
            };
            set(regs, d, int_or_poison(r))
        }
        Inst::Conv(c, d, a) => {
            let r = match c {
                Conv::IntToInt(it) => int_or_poison(get_i(f, regs, a)?.map(|x| ext_ty(x, it))),
                Conv::IntToF(from, w) => match get_i(f, regs, a)? {
                    None => Val::Uninit,
                    Some(x) => {
                        let x = ext_ty(x, from);
                        match (from.signed, w) {
                            (true, true) => Val::F64((x as i64 as f64).to_bits()),
                            (true, false) => Val::F32((x as i64 as f32).to_bits()),
                            (false, true) => Val::F64((x as f64).to_bits()),
                            (false, false) => Val::F32((x as f32).to_bits()),
                        }
                    }
                },
                Conv::FToInt(w, it) => int_or_poison(get_f(f, regs, a, w)?.map(|x| float_to_int(fl(x, w), it))),
                Conv::F32ToF64 => get_f(f, regs, a, false)?.map_or(Val::Uninit, |x| Val::F64((f32::from_bits(x as u32) as f64).to_bits())),
                Conv::F64ToF32 => get_f(f, regs, a, true)?.map_or(Val::Uninit, |x| Val::F32((f64::from_bits(x) as f32).to_bits())),
                Conv::BitsToF(w) => get_i(f, regs, a)?.map_or(Val::Uninit, |x| float_val(if w { x } else { x & 0xffff_ffff }, w)),
                Conv::FToBits(w) => int_or_poison(get_f(f, regs, a, w)?),
            };
            set(regs, d, r)
        }
        Inst::Load(m, d, base, off) => {
            let addr = need_i(f, regs, base)?.wrapping_add(off as i64 as u64);
            let x = load_val(mem, m, addr)?;
            set(regs, d, x)
        }
        Inst::Store(m, base, off, src) => {
            let addr = need_i(f, regs, base)?.wrapping_add(off as i64 as u64);
            let x = store_bits(f, regs, src)?;
            store_val(mem, m, addr, x)?
        }
        Inst::LoadX(m, d, base, idx, sh, off) => {
            let addr = need_i(f, regs, base)?.wrapping_add(need_i(f, regs, idx)? << sh).wrapping_add(off as i64 as u64);
            let x = load_val(mem, m, addr)?;
            set(regs, d, x)
        }
        Inst::StoreX(m, base, idx, sh, off, src) => {
            let addr = need_i(f, regs, base)?.wrapping_add(need_i(f, regs, idx)? << sh).wrapping_add(off as i64 as u64);
            let x = store_bits(f, regs, src)?;
            store_val(mem, m, addr, x)?
        }
        Inst::SlotAddr(d, s) => {
            let Some(&id) = slots.get(s as usize) else { return Err(unsupported(f, format_args!("slot {} out of range", s))) };
            set(regs, d, Val::I(base_of(Space::Slot, id)))
        }
        any_call!() => {
            let CallRef { callee: c, args, rets, .. } = f.ops.as_call(inst).unwrap();
            let Callee::Fn(id) = c else { return Err(unsupported(f, format_args!("call of {:?}", f.ops.callee(c)))) };
            let vals = args.iter().map(|a| regs[a.0 as usize]).collect();
            return Ok(Next::Call(id, vals, rets.to_vec()));
        }
        Inst::Copy(dst, src, n) => {
            let (d, s) = (need_i(f, regs, dst)?, need_i(f, regs, src)?);
            mem.copy(d, s, n as usize)?
        }
        Inst::Sel(d, c, a, b) => {
            let r = match get_i(f, regs, c)? {
                Some(x) => {
                    let pick = if x != 0 { a } else { b };
                    regs[pick.0 as usize]
                }
                None => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::SelCmp(d, c, a, b) => {
            let r = match cmp_holds(f, regs, f.ops.cmp(c))? {
                Some(h) => {
                    let pick = if h { a } else { b };
                    regs[pick.0 as usize]
                }
                None => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::FMulAdd(np, na, w, d, a, b, c) => {
            let r = match (get_f(f, regs, a, w)?, get_f(f, regs, b, w)?, get_f(f, regs, c, w)?) {
                (Some(x), Some(y), Some(z)) => {
                    if w {
                        let (x, y, z) = (f64::from_bits(x), f64::from_bits(y), f64::from_bits(z));
                        Val::F64((if np { -x } else { x }).mul_add(y, if na { -z } else { z }).to_bits())
                    } else {
                        let (x, y, z) = (f32::from_bits(x as u32), f32::from_bits(y as u32), f32::from_bits(z as u32));
                        Val::F32((if np { -x } else { x }).mul_add(y, if na { -z } else { z }).to_bits())
                    }
                }
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::AtomicLoad(m, _, d, a) => {
            let addr = need_i(f, regs, a)?;
            let x = load_val(mem, m, addr)?;
            set(regs, d, x)
        }
        Inst::AtomicStore(m, _, a, src) => {
            let addr = need_i(f, regs, a)?;
            let x = store_bits(f, regs, src)?;
            store_val(mem, m, addr, x)?
        }
        Inst::AtomicRmw(op, m, _, d, a, src) => {
            let Mem::Int(n, signed) = m else { return Err(unsupported(f, "a float atomic")) };
            let addr = need_i(f, regs, a)?;
            let bits = 8 * n as u32;
            let old = mem.read_u(addr, n as usize)?;
            let x = get_i(f, regs, src)?;
            let new = match (old, x) {
                (Some(o), Some(x)) => Some(rmw(op, bits, o, x)),
                _ => None,
            };
            store_val(mem, m, addr, new)?;
            set(regs, d, int_or_poison(old.map(|o| extend(o, bits, signed))))
        }
        Inst::AtomicCas(m, _, _, d, a, expected, new) => {
            let Mem::Int(n, signed) = m else { return Err(unsupported(f, "a float atomic")) };
            let addr = need_i(f, regs, a)?;
            let bits = 8 * n as u32;
            let Some(old) = mem.read_u(addr, n as usize)? else { return Err(EvalOutcome::Ub(UbKind::UninitMem)) };
            let e = need_i(f, regs, expected)?;
            if old & mask(bits) == e & mask(bits) {
                let x = store_bits(f, regs, new)?;
                store_val(mem, m, addr, x)?;
            }
            set(regs, d, Val::I(extend(old, bits, signed)))
        }
        Inst::Fence(..) | Inst::StorageDead(_) => {}
        Inst::VSel(d, m, a, b) => {
            let r = match (get_v(f, regs, m)?, get_v(f, regs, a)?, get_v(f, regs, b)?) {
                (Some(m), Some(a), Some(b)) => Val::V128(std::array::from_fn(|i| (m[i] & a[i]) | (!m[i] & b[i]))),
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::VFma(np, na, keep_nan, w, d, a, b, c) => {
            let r = match (get_v(f, regs, a)?, get_v(f, regs, b)?, get_v(f, regs, c)?) {
                (Some(x), Some(y), Some(z)) => {
                    let mut out = [0u8; 16];
                    if w {
                        for i in 0..2 {
                            let (p, q, s) = (f64::from_bits(lane(&x, 64, i)), f64::from_bits(lane(&y, 64, i)), f64::from_bits(lane(&z, 64, i)));
                            let neg = |v: f64, on: bool| if on && !(keep_nan && v.is_nan()) { -v } else { v };
                            set_lane(&mut out, 64, i, neg(p, np).mul_add(q, neg(s, na)).to_bits());
                        }
                    } else {
                        for i in 0..4 {
                            let (p, q, s) = (f32::from_bits(lane(&x, 32, i) as u32), f32::from_bits(lane(&y, 32, i) as u32), f32::from_bits(lane(&z, 32, i) as u32));
                            let neg = |v: f32, on: bool| if on && !(keep_nan && v.is_nan()) { -v } else { v };
                            set_lane(&mut out, 32, i, neg(p, np).mul_add(q, neg(s, na)).to_bits() as u64);
                        }
                    }
                    Val::V128(out)
                }
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::VSplat(d, s) => {
            let r = get_word(f, regs, s)?.map_or(Val::Uninit, |x| Val::V128(map1(&[0; 16], 32, |_| x as u64)));
            set(regs, d, r)
        }
        Inst::VConst(d, k) => set(regs, d, Val::V128(map1(&[0; 16], 32, |_| k as u64))),
        Inst::VExtract(d, v, l) => {
            let r = match get_v(f, regs, v)? {
                Some(x) => {
                    let w = lane(&x, 32, (l & 3) as usize);
                    if f.cls(d) == Cls::F32 { Val::F32(w as u32) } else { Val::I(extend(w, 32, true)) }
                }
                None => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::VInsert(d, v, l, s) => {
            let r = match (get_v(f, regs, v)?, get_word(f, regs, s)?) {
                (Some(mut x), Some(w)) => {
                    set_lane(&mut x, 32, (l & 3) as usize, w as u64);
                    Val::V128(x)
                }
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::VLoad(d, base, off) => {
            let addr = need_i(f, regs, base)?.wrapping_add(off as i64 as u64);
            let x = load_v(mem, addr)?;
            set(regs, d, x)
        }
        Inst::VStore(base, off, src) => {
            let addr = need_i(f, regs, base)?.wrapping_add(off as i64 as u64);
            let x = get_v(f, regs, src)?;
            store_v(mem, addr, x)?
        }
        Inst::VLoadX(d, base, idx, sh, off) => {
            let addr = need_i(f, regs, base)?.wrapping_add(need_i(f, regs, idx)? << sh).wrapping_add(off as i64 as u64);
            let x = load_v(mem, addr)?;
            set(regs, d, x)
        }
        Inst::VStoreX(base, idx, sh, off, src) => {
            let addr = need_i(f, regs, base)?.wrapping_add(need_i(f, regs, idx)? << sh).wrapping_add(off as i64 as u64);
            let x = get_v(f, regs, src)?;
            store_v(mem, addr, x)?
        }
        // lane i is accessed only when mask bit i is set: a lane left out touches no memory (any
        // address is fine) and loads as 0
        Inst::VMaskLoad(d, base, off, w, mask) => {
            let addr = need_i(f, regs, base)?.wrapping_add(off as i64 as u64);
            let m = need_i(f, regs, mask)?;
            let n = (w.bits() / 8) as usize;
            let (mut out, mut init) = ([0u8; 16], true);
            for i in (0..16 / n).filter(|i| m >> i & 1 != 0) {
                let (b, ok) = mem.read(addr.wrapping_add((i * n) as u64), n)?;
                out[i * n..i * n + n].copy_from_slice(&b);
                init &= ok;
            }
            set(regs, d, if init { Val::V128(out) } else { Val::Uninit })
        }
        Inst::VMaskStore(base, off, src, w, mask) => {
            let addr = need_i(f, regs, base)?.wrapping_add(off as i64 as u64);
            let m = need_i(f, regs, mask)?;
            let x = get_v(f, regs, src)?;
            let n = (w.bits() / 8) as usize;
            for i in (0..16 / n).filter(|i| m >> i & 1 != 0) {
                let bytes = x.unwrap_or([0; 16]);
                mem.write(addr.wrapping_add((i * n) as u64), &bytes[i * n..i * n + n], x.is_some())?;
            }
        }
        Inst::VAny(d, v) => {
            let r = get_v(f, regs, v)?.map(|x| x.iter().any(|&b| b != 0) as u64);
            set(regs, d, int_or_poison(r))
        }
        Inst::VGather(d, base, idx) => {
            let b = need_i(f, regs, base)?;
            let r = match get_v(f, regs, idx)? {
                Some(ix) => {
                    let mut out = [0u8; 16];
                    let mut init = true;
                    for i in 0..4 {
                        match mem.read_u(b.wrapping_add(4 * lane(&ix, 32, i)), 4)? {
                            Some(w) => set_lane(&mut out, 32, i, w),
                            None => init = false,
                        }
                    }
                    if init { Val::V128(out) } else { Val::Uninit }
                }
                None => return Err(ub_poison(idx)),
            };
            set(regs, d, r)
        }
        Inst::VTbl(d, base, bidx, n) => {
            let b = need_i(f, regs, base)?;
            let Some(ix) = get_v(f, regs, bidx)? else { return Err(ub_poison(bidx)) };
            let mut out = [0u8; 16];
            for k in 0..16 {
                if ix[k] as u32 >= 4 * n as u32 {
                    return Err(unsupported(f, "a table index past the table"));
                }
                let Some(x) = mem.read_u(b.wrapping_add(ix[k] as u64), 1)? else { return Err(EvalOutcome::Ub(UbKind::UninitMem)) };
                out[k] = x as u8;
            }
            set(regs, d, Val::V128(out))
        }
        Inst::VShuffle(d, a, b, idx) => {
            let idx = f.ops.shuffle(idx);
            let r = match (get_v(f, regs, a)?, get_v(f, regs, b)?) {
                (Some(x), Some(y)) => Val::V128(std::array::from_fn(|i| match idx[i] {
                    k @ 0..=15 => x[k as usize],
                    k @ 16..=31 => y[k as usize - 16],
                    _ => 0,
                })),
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::VX(op, d, a, b) => {
            let r = vx(f, regs, op, a, b)?;
            set(regs, d, r)
        }
        Inst::VX3(op @ (VX::SDot | VX::UDot), d, acc, a, b) => {
            let r = match (get_v(f, regs, acc)?, get_v(f, regs, a)?, get_v(f, regs, b)?) {
                (Some(acc), Some(x), Some(y)) => {
                    let byte = |v: u8| if op == VX::SDot { v as i8 as i32 } else { v as i32 };
                    let mut out = [0u8; 16];
                    for i in 0..4 {
                        let mut sum = i32::from_le_bytes(acc[4 * i..4 * i + 4].try_into().expect("4 bytes"));
                        for j in 4 * i..4 * i + 4 {
                            sum = sum.wrapping_add(byte(x[j]).wrapping_mul(byte(y[j])));
                        }
                        out[4 * i..4 * i + 4].copy_from_slice(&sum.to_le_bytes());
                    }
                    Val::V128(out)
                }
                _ => Val::Uninit,
            };
            set(regs, d, r)
        }
        Inst::VX3(op, ..) => return Err(unsupported(f, format_args!("ternary vector op {:?}", op))),
        Inst::Coverage { .. } | Inst::Addr(..) | Inst::FnAddr(..) | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..) => {
            return Err(unsupported(f, format_args!("{:?}", inst)));
        }
    }
    Ok(Next::Go)
}

/// `Inst::VX` (poison in, poison out).
fn vx(f: &Func, regs: &[Val], op: VX, a: VReg, b: VReg) -> Result<Val, EvalOutcome> {
    let not_modelled = || unsupported(f, format_args!("vector op {:?}", op));
    match op {
        VX::Splat(w) => {
            let Some(x) = get_i(f, regs, a)? else { return Ok(Val::Uninit) };
            return Ok(Val::V128(map1(&[0; 16], w.bits(), |_| x & mask(w.bits()))));
        }
        VX::FromLo64 => {
            let Some(x) = get_i(f, regs, a)? else { return Ok(Val::Uninit) };
            let mut d = [0u8; 16];
            set_lane(&mut d, 64, 0, x);
            return Ok(Val::V128(d));
        }
        VX::Insert(w, k) => {
            let (Some(mut v), Some(x)) = (get_v(f, regs, a)?, get_i(f, regs, b)?) else { return Ok(Val::Uninit) };
            if k as usize >= lanes(w.bits()) {
                return Err(not_modelled());
            }
            set_lane(&mut v, w.bits(), k as usize, x & mask(w.bits()));
            return Ok(Val::V128(v));
        }
        _ => {}
    }
    let Some(x) = get_v(f, regs, a)? else { return Ok(Val::Uninit) };
    if op.scalar_result() {
        return Ok(Val::I(match op {
            VX::Extract(w, k) => {
                if k as usize >= lanes(w.bits()) {
                    return Err(not_modelled());
                }
                lane(&x, w.bits(), k as usize)
            }
            VX::MoveMaskB => (0..16).fold(0u64, |m, i| m | ((x[i] >> 7) as u64) << i),
            VX::MoveMask(w) => (0..lanes(w.bits())).fold(0u64, |m, i| m | (lane(&x, w.bits(), i) >> (w.bits() - 1)) << i),
            VX::AddAcross(w) => (0..lanes(w.bits())).fold(0u64, |s, i| s.wrapping_add(lane(&x, w.bits(), i))) & mask(w.bits()),
            VX::MaxAcrossU(w) => (0..lanes(w.bits())).map(|i| lane(&x, w.bits(), i)).max().unwrap_or(0),
            _ => return Err(not_modelled()),
        }));
    }
    let y = if op.arity() == 1 {
        x
    } else {
        match get_v(f, regs, b)? {
            Some(y) => y,
            None => return Ok(Val::Uninit),
        }
    };
    vx128(op, &x, &y).map(Val::V128).ok_or_else(not_modelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn func(name: &str, nparams: usize, rets: &[Cls]) -> (Func, Vec<VReg>) {
        let mut f = Func::new(name.into(), 0);
        let ps: Vec<VReg> = (0..nparams).map(|_| f.vreg(Cls::I)).collect();
        f.set_params(ps.clone());
        f.set_rets(rets.to_vec());
        (f, ps)
    }

    fn put(f: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
        let b = f.block();
        f.blocks.at_mut(b as usize).set_insts(insts, 0);
        f.blocks[b as usize].term = term;
        b
    }

    fn ints(args: &[u64]) -> EvalInput {
        EvalInput { args: args.iter().map(|&x| Arg::I(x)).collect(), ..EvalInput::default() }
    }

    fn ret_i(o: EvalOutcome) -> u64 {
        match o {
            EvalOutcome::Return(v, _) => match v[..] {
                [Val::I(x)] => x,
                _ => panic!("not one integer: {:?}", v),
            },
            other => panic!("no return: {:?}", other),
        }
    }

    #[test]
    fn arithmetic_narrow_types_and_compares() {
        let (mut f, p) = func("arith", 2, &[Cls::I]);
        let [a, b, c, d, e, g, h] = std::array::from_fn(|_| f.vreg(Cls::I));
        let i8t = IntTy { bits: 8, signed: true };
        put(&mut f, vec![
            Inst::IBin(IOp::Add, i8t, a, p[0], p[1]),
            Inst::IBinI(IOp::Rotl, U32, b, p[0], 4),
            Inst::IBin(IOp::MulHi, U64, c, p[0], p[1]),
            Inst::IBinI(IOp::Div, I64, d, p[0], -3),
            Inst::ICmp(Cond::Lt, true, e, a, p[1]),
            Inst::IBin(IOp::Xor, U64, g, a, b),
            Inst::IBin(IOp::Add, U64, g, g, c),
            Inst::IBin(IOp::Add, U64, g, g, d),
            Inst::IBin(IOp::Add, U64, h, g, e),
        ], Term::Ret1(h));
        let (x, y) = (0x8000_0001_7fu64, 3u64);
        let a = ((0x7fu8 as i8).wrapping_add(3)) as i64 as u64;
        let b = (0x0000_017fu32).rotate_left(4) as u64;
        let c = ((x as u128 * y as u128) >> 64) as u64;
        let d = (x as i64 / -3) as u64;
        let e = ((a as i64) < 3) as u64;
        assert_eq!(ret_i(eval(&f, &ints(&[x, y]))), (a ^ b).wrapping_add(c).wrapping_add(d).wrapping_add(e));
    }

    #[test]
    fn division_by_zero_and_overflow_are_undefined() {
        let (mut f, p) = func("div", 2, &[Cls::I]);
        let q = f.vreg(Cls::I);
        put(&mut f, vec![Inst::IBin(IOp::Div, I32, q, p[0], p[1])], Term::Ret1(q));
        assert_eq!(eval(&f, &ints(&[7, 0])), EvalOutcome::Ub(UbKind::DivByZero));
        assert_eq!(eval(&f, &ints(&[(i32::MIN as i64) as u64, u64::MAX])), EvalOutcome::Ub(UbKind::DivOverflow));
        assert_eq!(ret_i(eval(&f, &ints(&[(-7i64) as u64, 2]))), (-3i64) as u64);
    }

    #[test]
    fn poison_is_undefined_only_where_observed() {
        let (mut f, p) = func("poison", 1, &[Cls::I]);
        let [x, y, z] = std::array::from_fn(|_| f.vreg(Cls::I));
        // y = x + 1 with x never written: poison flows; branching on it is undefined
        put(&mut f, vec![Inst::IBinI(IOp::Add, U64, y, x, 1), Inst::Iconst(z, 5)], Term::Branch(p[0], 1, 2));
        put(&mut f, vec![], Term::Ret1(z));
        put(&mut f, vec![], Term::Branch(y, 1, 1));
        assert_eq!(ret_i(eval(&f, &ints(&[1]))), 5);
        assert_eq!(eval(&f, &ints(&[0])), EvalOutcome::Ub(UbKind::UninitVReg(y)));
    }

    #[test]
    fn slots_track_initialised_bytes_and_bounds() {
        let (mut f, p) = func("slots", 1, &[Cls::I]);
        let [s, v, w] = std::array::from_fn(|_| f.vreg(Cls::I));
        let slot = f.slot(8, 8);
        put(&mut f, vec![
            Inst::SlotAddr(s, slot),
            Inst::Store(Mem::Int(4, false), s, 0, p[0]),
            Inst::Load(Mem::Int(4, true), v, s, 0),
            Inst::Load(Mem::Int(8, false), w, s, 0),
        ], Term::Ret1(v));
        assert_eq!(ret_i(eval(&f, &ints(&[0xffff_fffe]))), (-2i64) as u64);
        // returning the half-written word is returning poison
        f.blocks[0].term = Term::Ret1(w);
        assert_eq!(eval(&f, &ints(&[1])), EvalOutcome::Ub(UbKind::UninitVReg(w)));
        f.blocks.at_mut(0).set(2, Inst::Load(Mem::Int(4, false), v, s, 6));
        f.blocks[0].term = Term::Ret1(v);
        assert!(matches!(eval(&f, &ints(&[1])), EvalOutcome::Ub(UbKind::OutOfBounds { len: 4, .. })));
    }

    #[test]
    fn caller_buffers_unreachable_and_timeout() {
        let (mut f, p) = func("buf", 2, &[]);
        let c = f.vreg(Cls::I);
        put(&mut f, vec![Inst::Store(Mem::Int(2, false), p[0], 1, p[1]), Inst::ICmpI(Cond::Eq, false, c, p[1], 0)], Term::Branch(c, 1, 2));
        put(&mut f, vec![], Term::Unreachable);
        put(&mut f, vec![], Term::Ret0);
        let input = |x| EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(x)], bufs: vec![vec![9; 4]], ro: Vec::new() };
        assert_eq!(eval(&f, &input(0x1234)), EvalOutcome::Return(Vec::new(), MemDigest { bufs: vec![vec![9, 0x34, 0x12, 9]] }));
        assert_eq!(eval(&f, &input(0)), EvalOutcome::Trap(TrapKind::Unreachable));
        f.blocks[2].term = Term::Jump(2);
        assert_eq!(eval(&f, &input(1)), EvalOutcome::Timeout);
    }

    #[test]
    fn nan_results_compare_equal_and_min_max_pick_numbers() {
        let (mut f, p) = func("fmin", 2, &[Cls::F64]);
        let [a, b, m] = std::array::from_fn(|_| f.vreg(Cls::F64));
        put(&mut f, vec![Inst::Conv(Conv::BitsToF(true), a, p[0]), Inst::Conv(Conv::BitsToF(true), b, p[1]), Inst::FBin(FOp::Min, true, m, a, b)], Term::Ret1(m));
        let run = |x: f64, y: f64| match eval(&f, &ints(&[x.to_bits(), y.to_bits()])) {
            EvalOutcome::Return(v, _) => v[0],
            other => panic!("{:?}", other),
        };
        assert_eq!(run(f64::NAN, 2.0), Val::F64(2.0f64.to_bits()));
        assert_eq!(run(-1.0, f64::NAN), Val::F64((-1.0f64).to_bits()));
        assert_eq!(Val::F64(f64::NAN.to_bits()), Val::F64(f64::NAN.to_bits() | 1));
        assert_ne!(Val::F64(0.0f64.to_bits()), Val::F64((-0.0f64).to_bits()));
    }

    #[test]
    fn self_recursive_calls_get_their_own_frames() {
        // fact(n) = n <= 1 ? 1 : n * fact(n - 1), with n kept in a slot across the call
        let (mut f, p) = func("fact", 1, &[Cls::I]);
        let [c, one, s, m, r, k] = std::array::from_fn(|_| f.vreg(Cls::I));
        let slot = f.slot(8, 8);
        put(&mut f, vec![Inst::SlotAddr(s, slot), Inst::Store(Mem::Int(8, false), s, 0, p[0]), Inst::ICmpI(Cond::Le, false, c, p[0], 1)], Term::Branch(c, 1, 2));
        put(&mut f, vec![Inst::Iconst(one, 1)], Term::Ret1(one));
        let call = f.ops.call(Callee::Fn(3), [m], [r]);
        put(&mut f, vec![Inst::IBinI(IOp::Sub, U64, m, p[0], 1), call, Inst::Load(Mem::Int(8, false), k, s, 0), Inst::IBin(IOp::Mul, U64, r, r, k)], Term::Ret1(r));
        let funcs = [(3u32, &f)];
        let env = Env { funcs: &funcs, max_steps: DEFAULT_MAX_STEPS };
        assert_eq!(ret_i(eval_in(&env, &f, &ints(&[10]))), 3_628_800);
        assert!(matches!(eval(&f, &ints(&[3])), EvalOutcome::Unsupported(_)));
    }

    #[test]
    fn vector_lanes() {
        let x: [u8; 16] = std::array::from_fn(|i| i as u8);
        let y: [u8; 16] = std::array::from_fn(|i| (i * 7) as u8);
        let s = vx128(VX::Add(VW::S), &x, &y).unwrap();
        assert_eq!(lane(&s, 32, 1), lane(&x, 32, 1).wrapping_add(lane(&y, 32, 1)) & 0xffff_ffff);
        let z = vx128(VX::ZipLo(VW::B), &x, &y).unwrap();
        assert_eq!(&z[..4], &[0, 0, 1, 7]);
        let w = vx128(VX::WidenLoS(VW::B), &[0xff; 16], &[0; 16]).unwrap();
        assert_eq!(lane(&w, 16, 0), 0xffff);
    }

    /// A body with 256-bit vectors runs unsplit, as a caller and as a callee: 32-byte loads and
    /// stores, a lane-wise add, its halves swapped through Half / Join, a xor. A V256 at an
    /// interface is outside the model.
    #[test]
    fn v256_bodies_run_as_their_halves() {
        for (cls, half) in [(Cls::V256, Cls::V128), (Cls::V512, Cls::V256)] {
            let n = cls.spill_bytes() as usize;
            let (mut f, p) = func("wide", 2, &[]);
            let [a, b, s, j, x] = std::array::from_fn(|_| f.vreg(cls));
            let [lo, hi] = std::array::from_fn(|_| f.vreg(half));
            put(&mut f, vec![
                Inst::VLoad(a, p[0], 0),
                Inst::VLoad(b, p[0], n as i32),
                Inst::VX(VX::Add(VW::S), s, a, b),
                Inst::VX(VX::Half(false), lo, s, s),
                Inst::VX(VX::Half(true), hi, s, s),
                Inst::VX(VX::Join, j, hi, lo),
                Inst::VX(VX::Xor, x, j, a),
                Inst::VStore(p[1], 0, s),
                Inst::VStore(p[1], n as i32, x),
            ], Term::Ret0);
            let src: Vec<u8> = (0..2 * n as u32).map(|i| (i * 37 + 200) as u8).collect();
            let input = EvalInput { args: vec![Arg::Ro { data: 0, off: 0 }, Arg::Buf { buf: 0, off: 0 }], bufs: vec![vec![0; 2 * n]], ro: vec![src.clone()] };
            let word = |k: usize| u32::from_le_bytes(src[4 * k..4 * k + 4].try_into().unwrap());
            let sum: Vec<u8> = (0..n / 4).flat_map(|k| word(k).wrapping_add(word(n / 4 + k)).to_le_bytes()).collect();
            let swapped: Vec<u8> = (0..n).map(|i| sum[(i + n / 2) % n] ^ src[i]).collect();
            let want = EvalOutcome::Return(Vec::new(), MemDigest { bufs: vec![[sum, swapped].concat()] });
            assert_eq!(eval(&f, &input), want, "{cls:?}");
            let (mut g, q) = func("wide_caller", 2, &[]);
            let call = g.ops.call(Callee::Fn(1), [q[0], q[1]], []);
        put(&mut g, vec![call], Term::Ret0);
            let funcs = [(1u32, &f)];
            assert_eq!(eval_in(&Env { funcs: &funcs, max_steps: DEFAULT_MAX_STEPS }, &g, &input), want, "{cls:?}");
            f.set_rets([cls]);
            f.blocks[0].term = Term::Ret1(s);
            assert!(matches!(eval(&f, &input), EvalOutcome::Unsupported(_)), "{cls:?}");
        }
    }
}
