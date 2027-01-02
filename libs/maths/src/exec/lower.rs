//! [`NumProg`] to AIR: one loop over the elements, its numbers in word pairs.

use crate::expr::numeric::{NumOp, NumProg, F1, F2};
use makepad_script_compute::ir::{Bin, Cmp, Op, Program, Region, Stmt, Ty, Un, Val};
use makepad_script_compute::kernel::{ELEMENT_CAP, K_BASE};
use makepad_script_compute::lower::kernel::MAX_BUFFERS;
use makepad_script_compute::lower::{AirBuilder, MathFn};

/// Whether every operation has a kernel form.
pub(super) fn has_kernel(p: &NumProg, variables: usize) -> bool {
    2 + variables + p.outputs.len() <= MAX_BUFFERS && !p.outputs.is_empty() && !p.uses_external() && !p.uses_imaginary()
}

/// The operations as words, without the values of constants: programs with equal words are one kernel.
pub(super) fn shape(p: &NumProg) -> Vec<u64> {
    let mut out = Vec::with_capacity(3 * p.ops.len());
    for op in &p.ops {
        match op {
            NumOp::Const { .. } => out.push(0),
            NumOp::Input(i) => out.extend([1, u64::from(*i)]),
            NumOp::F1(f, a) => out.extend([2 | (*f as u64) << 8, u64::from(*a)]),
            NumOp::F2(f, a, b) => out.extend([3 | (*f as u64) << 8, u64::from(*a), u64::from(*b)]),
            NumOp::PowInt(a, n) => out.extend([4, u64::from(*a), *n as u64]),
            NumOp::Select(c, a, b) => out.extend([5, u64::from(*c), u64::from(*a), u64::from(*b)]),
            NumOp::ImaginaryUnit | NumOp::External(..) | NumOp::Closure(..) => unreachable!("not a kernel operation"),
        }
    }
    out
}

struct Lower {
    b: AirBuilder,
}

/// `p` over elements: buffer 0 is the control word, 1 the parameters and then the constants, then one buffer per variable
/// and one per output.
pub(super) fn lower(p: &NumProg, variables: usize, params: usize) -> Program {
    let mut l = Lower { b: AirBuilder::new() };
    let n = l.b.def(Ty::I32, Op::FrameCount);
    let first = l.b.load(Ty::I32, Region::Ctx, K_BASE, 1, None);
    let table: Vec<Val> = {
        let constants = p.ops.iter().filter(|op| matches!(op, NumOp::Const { .. })).count();
        (0..params + constants).map(|i| l.number(1, 2 + 2 * i as u32, None)).collect()
    };
    let i = l.b.var(Ty::I32);
    let zero = l.b.i32c(0);
    l.b.set(i, zero);
    l.b.open_loop();
    let at = l.b.get(i);
    let done = l.b.def(Ty::Bool, Op::CmpI(Cmp::Ge, at, n));
    l.b.push(Stmt::If(done, vec![Stmt::Break(0)], vec![]));
    let cancel = l.b.load(Ty::I32, Region::Buf(0), 0, 1, None);
    let zero = l.b.i32c(0);
    let stop = l.b.def(Ty::Bool, Op::CmpI(Cmp::Ne, cancel, zero));
    l.b.push(Stmt::If(stop, vec![Stmt::Break(0)], vec![]));
    let element = l.b.def(Ty::I32, Op::Bin(Bin::AddI, first, at));
    let two = l.b.i32c(2);
    let word = l.b.def(Ty::I32, Op::Bin(Bin::MulI, element, two));

    let mut values: Vec<Val> = Vec::with_capacity(p.ops.len());
    let mut constants = table[params..].iter();
    for op in &p.ops {
        let at = |i: &u32| values[*i as usize];
        let value = match op {
            NumOp::Const { .. } => *constants.next().expect("a table entry per constant"),
            NumOp::Input(i) if (*i as usize) < variables => l.number(2 + *i as u8, 0, Some(word)),
            NumOp::Input(i) => table[*i as usize - variables],
            NumOp::F1(f, a) => l.f1(*f, at(a)),
            NumOp::F2(f, a, b) => l.f2(*f, at(a), at(b)),
            NumOp::PowInt(a, n) => l.pow_int(at(a), *n),
            NumOp::Select(c, a, b) => {
                let (c, a, b) = (at(c), at(a), at(b));
                let yes = l.nonzero(c);
                let v = l.b.sel(yes, a, b);
                l.unless_nan(c, v)
            }
            NumOp::ImaginaryUnit | NumOp::External(..) | NumOp::Closure(..) => unreachable!("not a kernel operation"),
        };
        values.push(value);
    }
    for (k, out) in p.outputs.iter().enumerate() {
        // One NaN leaves the kernel, whichever the processor made.
        let v = values[*out as usize];
        let nan = l.b.f64c(f64::NAN);
        let is_nan = l.compare(Cmp::Ne, v, v);
        let v = l.b.sel(is_nan, nan, v);
        let region = Region::Buf((2 + variables + k) as u8);
        for (half, un) in [(0, Un::LoD), (1, Un::HiD)] {
            let w = l.b.def(Ty::I32, Op::Un(un, v));
            l.b.store(region, half, u32::MAX, Some(word), w);
        }
    }
    let one = l.b.i32c(1);
    let next = l.b.def(Ty::I32, Op::Bin(Bin::AddI, at, one));
    l.b.set(i, next);
    let body = l.b.close();
    l.b.push(Stmt::Loop { cap: ELEMENT_CAP, body });
    l.b.finish(0)
}

impl Lower {
    fn number(&mut self, buffer: u8, base: u32, word: Option<Val>) -> Val {
        let extent = if word.is_some() { u32::MAX } else { 1 };
        let lo = self.b.load(Ty::I32, Region::Buf(buffer), base, extent, word);
        let hi = self.b.load(Ty::I32, Region::Buf(buffer), base + 1, extent, word);
        self.b.def(Ty::F64, Op::Bin(Bin::MakeD, hi, lo))
    }

    fn un(&mut self, f: Un, a: Val) -> Val {
        self.b.def(Ty::F64, Op::Un(f, a))
    }

    fn bin(&mut self, f: Bin, a: Val, b: Val) -> Val {
        self.b.def(Ty::F64, Op::Bin(f, a, b))
    }

    /// `a f c`.
    fn by(&mut self, f: Bin, a: Val, c: f64) -> Val {
        let c = self.b.f64c(c);
        self.bin(f, a, c)
    }

    fn compare(&mut self, c: Cmp, a: Val, b: Val) -> Val {
        self.b.def(Ty::Bool, Op::CmpD(c, a, b))
    }

    fn against(&mut self, c: Cmp, a: Val, b: f64) -> Val {
        let b = self.b.f64c(b);
        self.compare(c, a, b)
    }

    fn nonzero(&mut self, a: Val) -> Val {
        self.against(Cmp::Ne, a, 0.0)
    }

    fn truth(&mut self, c: Val) -> Val {
        let (one, zero) = (self.b.f64c(1.0), self.b.f64c(0.0));
        self.b.sel(c, one, zero)
    }

    /// `v`, or `a` where `a` is NaN.
    fn unless_nan(&mut self, a: Val, v: Val) -> Val {
        let is_nan = self.compare(Cmp::Ne, a, a);
        self.b.sel(is_nan, a, v)
    }

    fn unless_either_nan(&mut self, a: Val, b: Val, v: Val) -> Val {
        let v = self.unless_nan(b, v);
        self.unless_nan(a, v)
    }

    /// Repeated squaring, as `arith::powi`.
    fn pow_int(&mut self, a: Val, n: i32) -> Val {
        let mut acc = self.b.f64c(1.0);
        let (mut base, mut k) = (a, n.unsigned_abs());
        while k > 0 {
            if k & 1 == 1 {
                acc = self.bin(Bin::MulD, acc, base);
            }
            k >>= 1;
            if k > 0 {
                base = self.bin(Bin::MulD, base, base);
            }
        }
        if n < 0 {
            let one = self.b.f64c(1.0);
            self.bin(Bin::DivD, one, acc)
        } else {
            acc
        }
    }

    /// `sinh x` by its Taylor series, for `|x| < 1/2` where the exponentials cancel.
    fn small_sinh(&mut self, x: Val) -> Val {
        let t = self.bin(Bin::MulD, x, x);
        let mut sum = self.b.f64c(1.0);
        for k in [156.0, 110.0, 72.0, 42.0, 20.0, 6.0] {
            // sum = 1 + t / k * sum
            let q = self.by(Bin::DivD, t, k);
            let q = self.bin(Bin::MulD, q, sum);
            sum = self.by(Bin::AddD, q, 1.0);
        }
        self.bin(Bin::MulD, x, sum)
    }

    /// `(e^x + sign e^-x) / 2`, halved first so it overflows only where the result does.
    fn exponentials(&mut self, x: Val, f: Bin) -> Val {
        let mx = self.un(Un::NegD, x);
        let half = |l: &mut Self, x: Val| {
            // e^x / 2 = (e^(x/2) / 2) e^(x/2) past the range of e^x.
            let whole = l.b.math(MathFn::Exp, &[x]);
            let whole = l.by(Bin::MulD, whole, 0.5);
            let h = l.by(Bin::MulD, x, 0.5);
            let root = l.b.math(MathFn::Exp, &[h]);
            let split = l.by(Bin::MulD, root, 0.5);
            let split = l.bin(Bin::MulD, split, root);
            let large = l.against(Cmp::Gt, x, 709.0);
            l.b.sel(large, split, whole)
        };
        let (a, b) = (half(self, x), half(self, mx));
        self.bin(f, a, b)
    }

    fn f1(&mut self, f: F1, a: Val) -> Val {
        let math = |l: &mut Self, f: MathFn| l.b.math(f, &[a]);
        match f {
            F1::Neg => self.un(Un::NegD, a),
            F1::Sqrt => self.un(Un::SqrtD, a),
            F1::Exp => math(self, MathFn::Exp),
            F1::Ln => math(self, MathFn::Ln),
            F1::Sin => math(self, MathFn::Sin),
            F1::Cos => math(self, MathFn::Cos),
            F1::Tan => math(self, MathFn::Tan),
            F1::Asin => math(self, MathFn::Asin),
            F1::Acos => math(self, MathFn::Acos),
            F1::Atan => math(self, MathFn::Atan),
            F1::Cbrt => math(self, MathFn::Cbrt),
            F1::Sinh => {
                let (near, far) = (self.small_sinh(a), self.exponentials(a, Bin::SubD));
                self.near_zero(a, near, far)
            }
            F1::Cosh => self.exponentials(a, Bin::AddD),
            F1::Tanh => {
                let (sinh, cosh) = (self.small_sinh(a), self.exponentials(a, Bin::AddD));
                let near = self.bin(Bin::DivD, sinh, cosh);
                // 1 - 2 / (e^(2|x|) + 1), with the sign of x.
                let size = self.un(Un::AbsD, a);
                let twice = self.by(Bin::MulD, size, 2.0);
                let e = self.b.math(MathFn::Exp, &[twice]);
                let below = self.by(Bin::AddD, e, 1.0);
                let (one, two) = (self.b.f64c(1.0), self.b.f64c(2.0));
                let rest = self.bin(Bin::DivD, two, below);
                let up = self.bin(Bin::SubD, one, rest);
                let down = self.un(Un::NegD, up);
                let negative = self.against(Cmp::Lt, a, 0.0);
                let far = self.b.sel(negative, down, up);
                self.near_zero(a, near, far)
            }
            F1::Abs => self.un(Un::AbsD, a),
            F1::Floor => self.un(Un::FloorD, a),
            F1::Ceil => self.un(Un::CeilD, a),
            F1::Round => {
                // To the nearest whole number, a half to the even one.
                let below = self.un(Un::FloorD, a);
                let above = self.by(Bin::AddD, below, 1.0);
                let part = self.bin(Bin::SubD, a, below);
                let half = self.by(Bin::MulD, below, 0.5);
                let floor = self.un(Un::FloorD, half);
                let even = self.compare(Cmp::Eq, half, floor);
                let tie = self.b.sel(even, below, above);
                let up = self.against(Cmp::Gt, part, 0.5);
                let v = self.b.sel(up, above, tie);
                let down = self.against(Cmp::Lt, part, 0.5);
                let v = self.b.sel(down, below, v);
                // Whole numbers and infinities as they are.
                let whole = self.compare(Cmp::Eq, a, below);
                self.b.sel(whole, a, v)
            }
            F1::Sign => {
                let (one, minus) = (self.b.f64c(1.0), self.b.f64c(-1.0));
                let positive = self.against(Cmp::Gt, a, 0.0);
                let v = self.b.sel(positive, one, minus);
                let zero = self.against(Cmp::Eq, a, 0.0);
                let v = self.b.sel(zero, a, v);
                self.unless_nan(a, v)
            }
            F1::Re | F1::Conj => a,
            F1::Im => self.b.f64c(0.0),
            F1::Arg => {
                let hi = self.b.def(Ty::I32, Op::Un(Un::HiD, a));
                let none = self.b.i32c(0);
                let negative = self.b.def(Ty::Bool, Op::CmpI(Cmp::Lt, hi, none));
                let (pi, zero) = (self.b.f64c(std::f64::consts::PI), self.b.f64c(0.0));
                let v = self.b.sel(negative, pi, zero);
                self.unless_nan(a, v)
            }
            F1::Not => {
                let zero = self.against(Cmp::Eq, a, 0.0);
                self.truth(zero)
            }
        }
    }

    /// `near` where `|x| < 1/2`, else `far`.
    fn near_zero(&mut self, x: Val, near: Val, far: Val) -> Val {
        let size = self.un(Un::AbsD, x);
        let small = self.against(Cmp::Lt, size, 0.5);
        self.b.sel(small, near, far)
    }

    fn f2(&mut self, f: F2, a: Val, b: Val) -> Val {
        let ordered = |l: &mut Self, c: Cmp| {
            let c = l.compare(c, a, b);
            let v = l.truth(c);
            l.unless_either_nan(a, b, v)
        };
        match f {
            F2::Add => self.bin(Bin::AddD, a, b),
            F2::Sub => self.bin(Bin::SubD, a, b),
            F2::Mul => self.bin(Bin::MulD, a, b),
            F2::Div => self.bin(Bin::DivD, a, b),
            F2::Pow => self.b.math(MathFn::Pow, &[a, b]),
            F2::Atan2 => self.b.math(MathFn::Atan2, &[a, b]),
            F2::Hypot => self.b.math(MathFn::Hypot, &[a, b]),
            F2::Min | F2::Max => {
                let v = self.bin(if f == F2::Min { Bin::MinD } else { Bin::MaxD }, a, b);
                self.unless_either_nan(a, b, v)
            }
            F2::Mod => {
                let q = self.bin(Bin::DivD, a, b);
                let q = self.un(Un::FloorD, q);
                let q = self.bin(Bin::MulD, b, q);
                self.bin(Bin::SubD, a, q)
            }
            F2::Lt => ordered(self, Cmp::Lt),
            F2::Le => ordered(self, Cmp::Le),
            F2::Eq => ordered(self, Cmp::Eq),
            F2::And | F2::Or => {
                let (a, b) = (self.nonzero(a), self.nonzero(b));
                let both = self.b.def(Ty::Bool, Op::Bin(if f == F2::And { Bin::AndB } else { Bin::OrB }, a, b));
                self.truth(both)
            }
        }
    }
}
