//! Dense linear algebra: vectors, matrices and tensors of exact, symbolic, real or complex entries.
//!
//! An array of one kind of number becomes a [`Tensor`] of that kind, and each method is written once over [`Scalar`] (exact
//! ones too) or [`Num`] (doubles and complex doubles). Exact input gives an exact answer wherever a method ends in one;
//! the orthogonal decompositions (`QR`, singular values) are numeric.

use super::Module;
use crate::cas::simplify::{expand, is_identically_zero, simplify, together, Assumptions};
use crate::cas::{or_unevaluated, poly::Poly, solve};
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, sqrt, times};
use crate::expr::functions::bad;
use crate::expr::collections::pack;
use crate::expr::numeric::{to_complex, to_real};
use crate::expr::{Condition, Env, Expr, Registry};
use crate::num::{BigInt, BigRat, Cx};

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

/// What linear algebra needs of its entries. The environment pays for symbolic work.
pub(crate) trait Scalar: Clone {
    /// Whether the entries carry rounding errors.
    const ROUNDS: bool;
    fn zero() -> Self;
    fn one() -> Self;
    fn add(&self, o: &Self, env: &mut Env) -> Result<Self>;
    fn mul(&self, o: &Self, env: &mut Env) -> Result<Self>;
    fn div(&self, o: &Self, env: &mut Env) -> Result<Self>;
    /// `self - a b`
    fn less_product(&self, a: &Self, b: &Self, env: &mut Env) -> Result<Self>;
    fn dot(a: &[Self], b: &[Self], env: &mut Env) -> Result<Self>;
    /// 0 for a zero, and larger for a better pivot.
    fn size(&self, env: &mut Env) -> Result<f64>;
    /// Notes that an answer holds only where this pivot is not 0.
    fn assume_nonzero(&self, _env: &mut Env) {}
    fn wrap(values: Vec<Self>) -> Data;
}

impl Scalar for BigRat {
    const ROUNDS: bool = false;

    fn zero() -> Self {
        BigRat::zero()
    }
    fn one() -> Self {
        BigRat::one()
    }
    fn add(&self, o: &Self, _: &mut Env) -> Result<Self> {
        Ok(self + o)
    }
    fn mul(&self, o: &Self, _: &mut Env) -> Result<Self> {
        Ok(self * o)
    }
    fn div(&self, o: &Self, _: &mut Env) -> Result<Self> {
        BigRat::div(self, o)
    }
    fn less_product(&self, a: &Self, b: &Self, _: &mut Env) -> Result<Self> {
        Ok(if a.is_zero() || b.is_zero() { self.clone() } else { self - &(a * b) })
    }
    fn dot(a: &[Self], b: &[Self], _: &mut Env) -> Result<Self> {
        Ok(a.iter().zip(b).filter(|p| !p.0.is_zero() && !p.1.is_zero()).fold(BigRat::zero(), |s, (x, y)| &s + &(x * y)))
    }
    /// Short fractions first: they keep the others short.
    fn size(&self, _: &mut Env) -> Result<f64> {
        Ok(if self.is_zero() { 0.0 } else { 1.0 / (1 + self.bit_len()) as f64 })
    }
    fn wrap(values: Vec<Self>) -> Data {
        Data::Exact(values)
    }
}

/// One fraction in lowest terms, so that equal entries are equal expressions.
fn canonical(e: Expr, env: &mut Env) -> Result<Expr> {
    if e.is_number() || matches!(e, Expr::Quantity(_) | Expr::Sym(_)) { Ok(e) } else { Ok(together(env, &e)?.0) }
}

impl Scalar for Expr {
    const ROUNDS: bool = false;

    fn zero() -> Self {
        Expr::zero()
    }
    fn one() -> Self {
        Expr::one()
    }
    fn add(&self, o: &Self, env: &mut Env) -> Result<Self> {
        canonical(plus([self.clone(), o.clone()])?, env)
    }
    fn mul(&self, o: &Self, env: &mut Env) -> Result<Self> {
        canonical(times([self.clone(), o.clone()])?, env)
    }
    fn div(&self, o: &Self, env: &mut Env) -> Result<Self> {
        canonical(divide(self.clone(), o.clone())?, env)
    }
    fn less_product(&self, a: &Self, b: &Self, env: &mut Env) -> Result<Self> {
        if a.is_zero() || b.is_zero() {
            return Ok(self.clone());
        }
        canonical(minus(self.clone(), times([a.clone(), b.clone()])?)?, env)
    }
    /// As written, so quantities and unknown functions multiply too.
    fn dot(a: &[Self], b: &[Self], env: &mut Env) -> Result<Self> {
        env.charge(a.len() as u64)?;
        plus(a.iter().zip(b).map(|(x, y)| times([x.clone(), y.clone()])).collect::<Result<Vec<_>>>()?)
    }
    fn size(&self, env: &mut Env) -> Result<f64> {
        if self.is_zero() || !self.is_number() && is_identically_zero(env, self)? {
            return Ok(0.0);
        }
        // A constant pivot needs no condition.
        Ok(if self.variables().is_empty() { 2.0 } else { 1.0 } / self.leaf_count() as f64)
    }
    fn assume_nonzero(&self, env: &mut Env) {
        if !self.variables().is_empty() {
            env.require(Condition::Neq(self.clone(), Expr::zero()));
        }
    }
    fn wrap(values: Vec<Self>) -> Data {
        Data::Symbolic(values)
    }
}

/// Doubles and complex doubles.
pub(crate) trait Num:
    Scalar + Copy + PartialEq + std::ops::Add<Output = Self> + std::ops::Sub<Output = Self> + std::ops::Mul<Output = Self> + std::ops::Div<Output = Self>
{
    fn real(x: f64) -> Self;
    fn conj(self) -> Self;
    fn abs(self) -> f64;
    fn scale(self, k: f64) -> Self;
    fn re(self) -> f64;
    fn complex(self) -> Cx;
}

macro_rules! numeric_scalar {
    ($t:ty, $kind:ident, $real:expr) => {
        impl Scalar for $t {
            const ROUNDS: bool = true;

            fn zero() -> Self {
                $real(0.0)
            }
            fn one() -> Self {
                $real(1.0)
            }
            fn add(&self, o: &Self, _: &mut Env) -> Result<Self> {
                Ok(*self + *o)
            }
            fn mul(&self, o: &Self, _: &mut Env) -> Result<Self> {
                Ok(*self * *o)
            }
            fn div(&self, o: &Self, _: &mut Env) -> Result<Self> {
                Ok(*self / *o)
            }
            #[inline]
            fn less_product(&self, a: &Self, b: &Self, _: &mut Env) -> Result<Self> {
                Ok(*self - *a * *b)
            }
            fn dot(a: &[Self], b: &[Self], _: &mut Env) -> Result<Self> {
                Ok(a.iter().zip(b).fold($real(0.0), |s, (x, y)| s + *x * *y))
            }
            fn size(&self, _: &mut Env) -> Result<f64> {
                Ok(self.abs())
            }
            fn wrap(values: Vec<Self>) -> Data {
                Data::$kind(values)
            }
        }
    };
}

numeric_scalar!(f64, Real, |x: f64| x);
numeric_scalar!(Cx, Complex, Cx::real);

impl Num for f64 {
    fn real(x: f64) -> Self {
        x
    }
    fn conj(self) -> Self {
        self
    }
    fn abs(self) -> f64 {
        f64::abs(self)
    }
    fn scale(self, k: f64) -> Self {
        self * k
    }
    fn re(self) -> f64 {
        self
    }
    fn complex(self) -> Cx {
        Cx::real(self)
    }
}

impl Num for Cx {
    fn real(x: f64) -> Self {
        Cx::real(x)
    }
    fn conj(self) -> Self {
        Cx::conj(self)
    }
    fn abs(self) -> f64 {
        Cx::abs(self)
    }
    fn scale(self, k: f64) -> Self {
        Cx::scale(self, k)
    }
    fn re(self) -> f64 {
        self.re
    }
    fn complex(self) -> Cx {
        self
    }
}

/// The entries of an array, all of one kind.
#[derive(Clone, Debug)]
pub(crate) enum Data {
    Exact(Vec<BigRat>),
    Real(Vec<f64>),
    Complex(Vec<Cx>),
    Symbolic(Vec<Expr>),
}

macro_rules! with_entries {
    ($data:expr, $v:ident => $body:expr) => {
        match $data {
            Data::Exact($v) => $body,
            Data::Real($v) => $body,
            Data::Complex($v) => $body,
            Data::Symbolic($v) => $body,
        }
    };
}

/// Two arrays of entries as one kind that holds both.
macro_rules! with_both {
    ($a:expr, $b:expr, $x:ident, $y:ident => $body:expr) => {
        match Data::alike($a, $b) {
            (Data::Exact($x), Data::Exact($y)) => $body,
            (Data::Real($x), Data::Real($y)) => $body,
            (Data::Complex($x), Data::Complex($y)) => $body,
            (a, b) => {
                let ($x, $y) = (a.into_exprs(), b.into_exprs());
                $body
            }
        }
    };
}

impl Data {
    pub fn of(values: Vec<Expr>) -> Data {
        if let Some(exact) = values.iter().map(Expr::as_rat).collect::<Option<Vec<_>>>() {
            return Data::Exact(exact);
        }
        let inexact = values.iter().any(|v| matches!(v, Expr::Real(_) | Expr::Complex(..)));
        let data = Data::Symbolic(values);
        if inexact { data.numeric().unwrap_or_else(|d| d) } else { data }
    }

    /// The entries as doubles, or as complex doubles; the entries again when one is no number.
    fn numeric(self) -> std::result::Result<Data, Data> {
        let values = match self {
            Data::Exact(v) => return Ok(Data::Real(v.iter().map(BigRat::to_f64).collect())),
            Data::Symbolic(v) => v,
            number => return Ok(number),
        };
        if values.iter().any(|v| v.is_list() || v.contains_interval()) {
            return Err(Data::Symbolic(values));
        }
        if let Some(real) = values.iter().map(to_real).collect() {
            return Ok(Data::Real(real));
        }
        match values.iter().map(to_complex).collect() {
            Some(complex) => Ok(Data::Complex(complex)),
            None => Err(Data::Symbolic(values)),
        }
    }

    pub fn into_exprs(self) -> Vec<Expr> {
        match self {
            Data::Exact(v) => v.into_iter().map(Expr::rat).collect(),
            Data::Real(v) => v.into_iter().map(Expr::Real).collect(),
            Data::Complex(v) => v.into_iter().map(Expr::complex).collect(),
            Data::Symbolic(v) => v,
        }
    }

    pub fn alike(a: Data, b: Data) -> (Data, Data) {
        let inexact = |d: &Data| matches!(d, Data::Real(_) | Data::Complex(_));
        let (a, b) = match (inexact(&a), inexact(&b)) {
            (true, false) => (a, b.numeric().unwrap_or_else(|d| d)),
            (false, true) => (a.numeric().unwrap_or_else(|d| d), b),
            _ => (a, b),
        };
        let raise = |v: Vec<f64>| Data::Complex(v.into_iter().map(Cx::real).collect());
        match (a, b) {
            (Data::Real(a), b @ Data::Complex(_)) => (raise(a), b),
            (a @ Data::Complex(_), Data::Real(b)) => (a, raise(b)),
            other => other,
        }
    }
}

trait Contains {
    fn contains_interval(&self) -> bool;
}

impl Contains for Expr {
    fn contains_interval(&self) -> bool {
        matches!(self, Expr::Interval(_)) || self.any_child(&mut |c| c.contains_interval())
    }
}

/// A rectangular array of any rank; rank 0 is one value.
#[derive(Clone, Debug)]
pub(crate) struct Tensor {
    pub shape: Vec<usize>,
    pub data: Data,
}

impl Tensor {
    /// `None` for lists that are not rectangular.
    pub fn read(e: &Expr) -> Option<Tensor> {
        fn collect(e: &Expr, shape: &[usize], out: &mut Vec<Expr>) -> bool {
            let Some((n, rest)) = shape.split_first() else {
                out.push(e.clone());
                return !e.is_list();
            };
            e.items().is_some_and(|items| items.len() == *n && items.iter().all(|i| collect(i, rest, out)))
        }
        match e {
            Expr::PackedF64(s, d) => return Some(Tensor { shape: s.to_vec(), data: Data::Real(d.to_vec()) }),
            Expr::PackedI64(s, d) => return Some(Tensor { shape: s.to_vec(), data: Data::Exact(d.iter().map(|&n| BigRat::from_i64(n)).collect()) }),
            Expr::PackedC64(s, d) => return Some(Tensor { shape: s.to_vec(), data: Data::Complex(d.iter().map(|z| Cx::new(z.0, z.1)).collect()) }),
            _ => {}
        }
        let mut shape = Vec::new();
        let mut first = e.clone();
        while let Some(items) = first.items().map(|i| i.into_owned()) {
            shape.push(items.len());
            match items.into_iter().next() {
                Some(next) => first = next,
                None => break,
            }
        }
        let mut leaves = Vec::new();
        collect(e, &shape, &mut leaves).then(|| Tensor { shape, data: Data::of(leaves) })
    }

    /// Packed where every entry is a double, a complex double or a machine integer.
    pub fn into_expr(self) -> Expr {
        fn nested(shape: &[usize], values: &mut std::vec::IntoIter<Expr>) -> Expr {
            match shape.split_first() {
                None => values.next().unwrap_or_else(Expr::zero),
                Some((n, rest)) => pack((0..*n).map(|_| nested(rest, values)).collect()),
            }
        }
        let shape = &self.shape[..];
        if shape.is_empty() || shape.contains(&0) {
            return nested(shape, &mut self.data.into_exprs().into_iter());
        }
        match self.data {
            Data::Real(v) => Expr::PackedF64(shape.into(), v.into()),
            Data::Complex(v) if v.iter().all(|z| z.im == 0.0) => Expr::PackedF64(shape.into(), v.iter().map(|z| z.re).collect()),
            Data::Complex(v) => Expr::PackedC64(shape.into(), v.iter().map(|z| (z.re, z.im)).collect()),
            Data::Exact(v) => match v.iter().map(|r| r.num().to_i64().filter(|_| r.is_integer())).collect::<Option<Vec<_>>>() {
                Some(whole) => Expr::PackedI64(shape.into(), whole.into()),
                None => nested(shape, &mut Data::Exact(v).into_exprs().into_iter()),
            },
            Data::Symbolic(v) => nested(shape, &mut v.into_iter()),
        }
    }

    /// Its doubles or complex doubles; `None` with a symbol in it.
    pub fn numeric(self) -> Option<Tensor> {
        Some(Tensor { shape: self.shape, data: self.data.numeric().ok()? })
    }
}

/// A matrix, row after row.
#[derive(Clone, Debug)]
pub(crate) struct Mat<T> {
    pub rows: usize,
    pub cols: usize,
    pub data: Vec<T>,
}

impl<T: Scalar> Mat<T> {
    pub fn new(rows: usize, cols: usize, data: Vec<T>) -> Self {
        debug_assert_eq!(rows * cols, data.len());
        Mat { rows, cols, data }
    }

    pub fn filled(rows: usize, cols: usize, mut f: impl FnMut(usize, usize) -> T) -> Self {
        Mat { rows, cols, data: (0..rows * cols).map(|k| f(k / cols, k % cols)).collect() }
    }

    pub fn identity(n: usize) -> Self {
        Mat::filled(n, n, |i, j| if i == j { T::one() } else { T::zero() })
    }

    #[inline]
    pub fn at(&self, i: usize, j: usize) -> &T {
        &self.data[i * self.cols + j]
    }

    #[inline]
    pub fn set(&mut self, i: usize, j: usize, v: T) {
        self.data[i * self.cols + j] = v;
    }

    pub fn row(&self, i: usize) -> &[T] {
        &self.data[i * self.cols..(i + 1) * self.cols]
    }

    pub fn transposed(&self) -> Self {
        Mat::filled(self.cols, self.rows, |i, j| self.at(j, i).clone())
    }

    fn swap_rows(&mut self, a: usize, b: usize) {
        if a != b {
            (0..self.cols).for_each(|j| self.data.swap(a * self.cols + j, b * self.cols + j));
        }
    }

    /// The columns of `self`, then those of `o`.
    fn beside(&self, o: &Self) -> Self {
        Mat::filled(self.rows, self.cols + o.cols, |i, j| if j < self.cols { self.at(i, j) } else { o.at(i, j - self.cols) }.clone())
    }

    fn columns(&self, range: std::ops::Range<usize>) -> Self {
        Mat::filled(self.rows, range.len(), |i, j| self.at(i, range.start + j).clone())
    }

    pub fn times(&self, o: &Self, env: &mut Env) -> Result<Self> {
        let across = o.transposed();
        let mut data = Vec::with_capacity(self.rows * o.cols);
        for i in 0..self.rows {
            work(env, self.cols * o.cols)?;
            for j in 0..o.cols {
                data.push(T::dot(self.row(i), across.row(j), env)?);
            }
        }
        Ok(Mat::new(self.rows, o.cols, data))
    }

    fn into_expr(self) -> Expr {
        Tensor { shape: vec![self.rows, self.cols], data: T::wrap(self.data) }.into_expr()
    }
}

impl<T: Num> Mat<T> {
    fn adjoint(&self) -> Self {
        Mat::filled(self.cols, self.rows, |i, j| self.at(j, i).conj())
    }

    fn complex(&self) -> Mat<Cx> {
        Mat::new(self.rows, self.cols, self.data.iter().map(|x| x.complex()).collect())
    }

    fn largest(&self) -> f64 {
        self.data.iter().fold(0.0, |m, x| m.max(x.abs()))
    }

    /// The largest sum of magnitudes in a row.
    fn row_norm(&self) -> f64 {
        (0..self.rows).map(|i| self.row(i).iter().map(|x| x.abs()).sum()).fold(0.0, f64::max)
    }
}

/// Pays for `operations` on doubles: an evaluation step costs about as much as 32 of them.
pub(crate) fn work(env: &mut Env, operations: usize) -> Result<()> {
    env.charge(operations as u64 / 32 + 1)
}

/// A matrix argument with its entries' kind.
struct Matrix {
    rows: usize,
    cols: usize,
    data: Data,
}

impl Matrix {
    fn read(e: &Expr) -> Option<Matrix> {
        let t = Tensor::read(e)?;
        match t.shape[..] {
            [rows, cols] if rows > 0 && cols > 0 => Some(Matrix { rows, cols, data: t.data }),
            _ => None,
        }
    }

    fn numeric(self) -> Option<Matrix> {
        Some(Matrix { data: self.data.numeric().ok()?, ..self })
    }

    fn square(&self) -> Result<usize> {
        if self.rows == self.cols { Ok(self.rows) } else { bad(format!("a square matrix is needed, not one of {} by {}", self.rows, self.cols)) }
    }

    fn is_inexact(&self) -> bool {
        matches!(self.data, Data::Real(_) | Data::Complex(_))
    }

    /// Whether every entry is a number, exact or not.
    fn is_constant(&self) -> bool {
        match &self.data {
            Data::Symbolic(v) => v.iter().all(|e| e.variables().is_empty()),
            _ => true,
        }
    }
}

/// Runs `$body` with `$m` as a matrix of its own kind of entries.
macro_rules! with_matrix {
    ($matrix:expr, $m:ident => $body:expr) => {{
        let Matrix { rows, cols, data } = $matrix;
        with_entries!(data, v => {
            let $m = Mat::new(rows, cols, v);
            $body
        })
    }};
}

/// Like `with_matrix`, over the doubles; `None` from the function when an entry is a symbol.
macro_rules! with_numbers {
    ($matrix:expr, $m:ident => $body:expr) => {
        match $matrix.numeric() {
            Some(Matrix { rows, cols, data: Data::Real(v) }) => {
                finite(&v)?;
                let $m = Mat::new(rows, cols, v);
                $body
            }
            Some(Matrix { rows, cols, data: Data::Complex(v) }) => {
                finite(&v)?;
                let $m = Mat::new(rows, cols, v);
                $body
            }
            _ => return Ok(None),
        }
    };
}

fn finite<T: Num>(v: &[T]) -> Result<()> {
    if v.iter().all(|x| x.abs().is_finite()) { Ok(()) } else { bad("the matrix has an entry that is not finite") }
}

// Elimination

/// Below these a pivot of a column is rounding: 0 for exact entries, which know their zeros.
fn noise<T: Scalar>(m: &Mat<T>, whole: bool, env: &mut Env) -> Result<Vec<f64>> {
    if !T::ROUNDS {
        return Ok(vec![0.0; m.cols]);
    }
    let mut largest = vec![0.0f64; m.cols];
    for (k, x) in m.data.iter().enumerate() {
        largest[k % m.cols] = largest[k % m.cols].max(x.size(env)?);
    }
    if whole {
        largest = vec![largest.iter().copied().fold(0.0, f64::max); m.cols];
    }
    Ok(largest.iter().map(|x| x * m.rows.max(m.cols) as f64 * f64::EPSILON).collect())
}

/// Reduces the first `columns` columns to ones and zeros (Gauss and Jordan, the best pivot first) and gives the columns
/// with a pivot. `generic` notes the pivots that were taken to be other than 0.
fn reduce<T: Scalar>(m: &mut Mat<T>, columns: usize, noise: &[f64], generic: bool, env: &mut Env) -> Result<Vec<usize>> {
    let mut pivots = Vec::new();
    for col in 0..columns {
        let top = pivots.len();
        if top == m.rows {
            break;
        }
        work(env, m.rows * m.cols)?;
        let mut best = (0.0, top);
        for i in top..m.rows {
            let size = m.at(i, col).size(env)?;
            if size > best.0 {
                best = (size, i);
            }
        }
        if best.0 <= noise[col] {
            (top..m.rows).for_each(|i| m.set(i, col, T::zero()));
            continue;
        }
        m.swap_rows(top, best.1);
        let pivot = m.at(top, col).clone();
        if generic {
            pivot.assume_nonzero(env);
        }
        m.set(top, col, T::one());
        for j in col + 1..m.cols {
            let x = m.at(top, j).div(&pivot, env)?;
            m.set(top, j, x);
        }
        for i in (0..m.rows).filter(|&i| i != top) {
            let k = std::mem::replace(&mut m.data[i * m.cols + col], T::zero());
            if k.size(env)? == 0.0 {
                continue;
            }
            for j in col + 1..m.cols {
                let x = m.at(i, j).less_product(&k, m.at(top, j), env)?;
                m.set(i, j, x);
            }
        }
        pivots.push(col);
    }
    Ok(pivots)
}

/// `P m = L U` in one matrix, the order of the rows, and whether it is an odd permutation.
fn lu<T: Scalar>(m: &mut Mat<T>, env: &mut Env) -> Result<(Vec<usize>, bool)> {
    let mut order: Vec<usize> = (0..m.rows).collect();
    let mut odd = false;
    for k in 0..m.rows.min(m.cols) {
        work(env, m.rows * m.cols)?;
        let mut best = (0.0, k);
        for i in k..m.rows {
            let size = m.at(i, k).size(env)?;
            if size > best.0 {
                best = (size, i);
            }
        }
        if best.0 == 0.0 {
            continue;
        }
        if best.1 != k {
            m.swap_rows(k, best.1);
            order.swap(k, best.1);
            odd = !odd;
        }
        for i in k + 1..m.rows {
            let f = m.at(i, k).div(m.at(k, k), env)?;
            for j in k + 1..m.cols {
                let x = m.at(i, j).less_product(&f, m.at(k, j), env)?;
                m.set(i, j, x);
            }
            m.set(i, k, f);
        }
    }
    Ok((order, odd))
}

/// Bareiss's elimination: each division comes out even, so whole numbers and polynomials stay whole.
fn exact_determinant<T: Scalar>(mut m: Mat<T>, env: &mut Env) -> Result<T> {
    let n = m.rows;
    let (mut before, mut odd) = (T::one(), false);
    for k in 0..n {
        env.charge((n * n) as u64)?;
        let mut best = (0.0, k);
        for i in k..n {
            let size = m.at(i, k).size(env)?;
            if size > best.0 {
                best = (size, i);
            }
        }
        if best.0 == 0.0 {
            return Ok(T::zero());
        }
        if best.1 != k {
            m.swap_rows(k, best.1);
            odd = !odd;
        }
        for i in k + 1..n {
            for j in k + 1..n {
                let x = m.at(i, j).mul(m.at(k, k), env)?.less_product(m.at(i, k), m.at(k, j), env)?.div(&before, env)?;
                m.set(i, j, x);
            }
        }
        before = m.at(k, k).clone();
    }
    if odd { T::zero().less_product(&before, &T::one(), env) } else { Ok(before) }
}

/// The solution of `a x = b` for a square `a`; `None` when it is singular.
pub(crate) fn solve_square<T: Scalar>(a: &Mat<T>, b: &Mat<T>, env: &mut Env) -> Result<Option<Mat<T>>> {
    let mut both = a.beside(b);
    let noise = noise(a, false, env)?;
    let full = reduce(&mut both, a.cols, &noise, false, env)?.len() == a.cols;
    Ok(full.then(|| both.columns(a.cols..a.cols + b.cols)))
}

fn inverse<T: Scalar>(m: &Mat<T>, env: &mut Env) -> Result<Mat<T>> {
    match solve_square(m, &Mat::identity(m.rows), env)? {
        Some(x) => Ok(x),
        None => Err(MathsError::Domain(format!("the matrix is singular{}: it has no inverse", if T::ROUNDS { " to working precision" } else { "" }))),
    }
}

/// One solution of `a x = b`, with 0 for what the equations leave free.
fn any_solution<T: Scalar>(a: &Mat<T>, b: &Mat<T>, env: &mut Env) -> Result<Mat<T>> {
    let mut both = a.beside(b);
    let small = noise(a, false, env)?;
    let mut rest = noise(b, true, env)?;
    let pivots = reduce(&mut both, a.cols, &small, a.rows != a.cols, env)?;
    // What elimination left of a right-hand side carries the rounding of all its steps.
    rest.iter_mut().for_each(|x| *x *= 1e3);
    for i in pivots.len()..a.rows {
        for (j, rest) in rest.iter().enumerate() {
            if both.at(i, a.cols + j).size(env)? > *rest {
                return Err(MathsError::NoAnswer("the equations contradict each other: there is no solution".into()));
            }
        }
    }
    let mut x = Mat::filled(a.cols, b.cols, |_, _| T::zero());
    for (i, &col) in pivots.iter().enumerate() {
        (0..b.cols).for_each(|j| x.set(col, j, both.at(i, a.cols + j).clone()));
    }
    Ok(x)
}

/// A basis of the solutions of `m x = 0`, one per free column.
fn null_space<T: Scalar>(mut m: Mat<T>, generic: bool, env: &mut Env) -> Result<Vec<Vec<T>>> {
    let cols = m.cols;
    let pivots = reduce(&mut m, cols, &vec![0.0; cols], generic, env)?;
    let mut out = Vec::new();
    for free in (0..m.cols).filter(|c| !pivots.contains(c)) {
        let mut v = vec![T::zero(); m.cols];
        v[free] = T::one();
        for (i, &p) in pivots.iter().enumerate() {
            v[p] = T::zero().less_product(m.at(i, free), &T::one(), env)?;
        }
        out.push(v);
    }
    Ok(out)
}

// Orthogonal decompositions

/// The length of a vector, without overflow in the squares.
fn length<T: Num>(v: impl Iterator<Item = T> + Clone) -> f64 {
    let largest = v.clone().fold(0.0f64, |m, x| m.max(x.abs()));
    if largest == 0.0 || !largest.is_finite() {
        return largest;
    }
    largest * v.map(|x| (x.abs() / largest).powi(2)).sum::<f64>().sqrt()
}

fn phase<T: Num>(x: T) -> T {
    if x.abs() == 0.0 { T::one() } else { x.scale(1.0 / x.abs()) }
}

/// The reflection that takes `x` to a multiple of the first unit vector, as a vector of length √2; `None` for zeros.
fn reflector<T: Num>(mut x: Vec<T>) -> Option<Vec<T>> {
    let r = length(x.iter().copied());
    if r == 0.0 {
        return None;
    }
    x[0] = x[0] + phase(x[0]).scale(r);
    let k = std::f64::consts::SQRT_2 / length(x.iter().copied());
    x.iter_mut().for_each(|x| *x = x.scale(k));
    Some(x)
}

/// Applies a reflection to rows `at..` of the columns from `from` on.
fn reflect_rows<T: Num>(m: &mut Mat<T>, v: &[T], at: usize, from: usize) {
    for j in from..m.cols {
        let s = v.iter().enumerate().fold(T::zero(), |s, (i, v)| s + v.conj() * *m.at(at + i, j));
        for (i, v) in v.iter().enumerate() {
            let x = *m.at(at + i, j) - *v * s;
            m.set(at + i, j, x);
        }
    }
}

/// Applies a reflection to columns `at..` of every row.
fn reflect_columns<T: Num>(m: &mut Mat<T>, v: &[T], at: usize) {
    for i in 0..m.rows {
        let row = &mut m.data[i * m.cols + at..i * m.cols + at + v.len()];
        let s = row.iter().zip(v).fold(T::zero(), |s, (x, v)| s + *x * *v);
        row.iter_mut().zip(v).for_each(|(x, v)| *x = *x - s * v.conj());
    }
}

/// `m = q r` by Householder's reflections: `q` with orthonormal columns, `r` upper triangular with no negative on its diagonal.
pub(crate) fn qr<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<(Mat<T>, Mat<T>)> {
    let (mut r, k) = (m.clone(), m.rows.min(m.cols));
    let mut reflectors = Vec::with_capacity(k);
    for j in 0..k {
        work(env, 4 * m.rows * m.cols)?;
        let v = reflector((j..m.rows).map(|i| *r.at(i, j)).collect());
        if let Some(v) = &v {
            reflect_rows(&mut r, v, j, j);
        }
        reflectors.push(v);
    }
    let mut q = Mat::filled(m.rows, k, |i, j| if i == j { T::one() } else { T::zero() });
    for (j, v) in reflectors.iter().enumerate().rev() {
        work(env, 4 * m.rows * k)?;
        if let Some(v) = v {
            reflect_rows(&mut q, v, j, j);
        }
    }
    let turns: Vec<T> = (0..k).map(|i| phase(*r.at(i, i))).collect();
    let r = Mat::filled(k, m.cols, |i, j| if j < i { T::zero() } else if i == j { T::real(r.at(i, i).abs()) } else { turns[i].conj() * *r.at(i, j) });
    let q = Mat::filled(m.rows, k, |i, j| *q.at(i, j) * turns[j]);
    Ok((q, r))
}

/// Turns columns `p` and `q` so that they become orthogonal, given their product `g` and squared lengths.
struct Turn<T> {
    c: f64,
    s: f64,
    phase: T,
}

impl<T: Num> Turn<T> {
    fn new(p: f64, q: f64, g: T) -> Self {
        let z = (q - p) / (2.0 * g.abs());
        let t = if z >= 0.0 { 1.0 } else { -1.0 } / (z.abs() + z.hypot(1.0));
        let c = 1.0 / t.hypot(1.0);
        Turn { c, s: c * t, phase: phase(g).conj() }
    }

    fn columns(&self, m: &mut Mat<T>, p: usize, q: usize) {
        for row in m.data.chunks_exact_mut(m.cols) {
            let (x, y) = (row[p], row[q] * self.phase);
            row[p] = x.scale(self.c) - y.scale(self.s);
            row[q] = x.scale(self.s) + y.scale(self.c);
        }
    }

    /// The same from the left, conjugated.
    fn rows(&self, m: &mut Mat<T>, p: usize, q: usize) {
        for j in 0..m.cols {
            let (x, y) = (*m.at(p, j), *m.at(q, j) * self.phase.conj());
            m.set(p, j, x.scale(self.c) - y.scale(self.s));
            m.set(q, j, x.scale(self.s) + y.scale(self.c));
        }
    }
}

/// Sweeps over all pairs of columns before a Jacobi method gives up; ten are many.
const SWEEPS: usize = 60;

pub(crate) struct Svd<T> {
    /// Orthonormal columns, as many as there are singular values.
    pub u: Mat<T>,
    /// The singular values, the largest first.
    pub sigma: Vec<f64>,
    /// Orthonormal columns: `m = u sigma v*`.
    pub v: Mat<T>,
}

/// The singular value decomposition by one-sided Jacobi rotations, which find small singular values to full precision.
pub(crate) fn svd<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<Svd<T>> {
    if m.rows < m.cols {
        let Svd { u, sigma, v } = svd(&m.adjoint(), env)?;
        return Ok(Svd { u: v, sigma, v: u });
    }
    let n = m.cols;
    // By a power of 2, so nothing rounds and the squares stay in range.
    let scale = 2f64.powi(-(m.largest().max(f64::MIN_POSITIVE).log2() as i32));
    let mut u = Mat::new(m.rows, n, m.data.iter().map(|x| x.scale(scale)).collect());
    let mut v = Mat::identity(n);
    let floor = f64::EPSILON * length(u.data.iter().copied());
    // What rounding leaves of a product of orthogonal columns.
    let tight = f64::EPSILON * (m.rows as f64).sqrt().max(2.0);
    let mut settled = false;
    for _ in 0..SWEEPS {
        settled = true;
        for p in 0..n {
            work(env, 12 * (n - p) * m.rows)?;
            for q in p + 1..n {
                let (mut a, mut b, mut g) = (0.0, 0.0, T::zero());
                for row in u.data.chunks_exact(n) {
                    a += row[p].abs().powi(2);
                    b += row[q].abs().powi(2);
                    g = g + row[p].conj() * row[q];
                }
                if g.abs() <= tight * (a * b).sqrt() || a.min(b).sqrt() <= floor * f64::EPSILON {
                    continue;
                }
                settled = false;
                let turn = Turn::new(a, b, g);
                turn.columns(&mut u, p, q);
                turn.columns(&mut v, p, q);
            }
        }
        if settled {
            break;
        }
    }
    if !settled {
        return Err(MathsError::NoAnswer("the singular values did not converge".into()));
    }
    let lengths: Vec<f64> = (0..n).map(|j| length((0..m.rows).map(|i| *u.at(i, j)).collect::<Vec<_>>().into_iter())).collect();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|a, b| lengths[*b].total_cmp(&lengths[*a]));
    let mut columns: Vec<Vec<T>> = Vec::with_capacity(n);
    let mut sigma = Vec::with_capacity(n);
    for &j in &order {
        if lengths[j] > floor {
            columns.push((0..m.rows).map(|i| u.at(i, j).scale(1.0 / lengths[j])).collect());
            sigma.push(lengths[j] / scale);
        } else {
            columns.push(another_direction(&columns, m.rows));
            sigma.push(0.0);
        }
    }
    Ok(Svd { u: Mat::filled(m.rows, n, |i, j| columns[j][i]), sigma, v: Mat::filled(n, n, |i, j| *v.at(i, order[j])) })
}

/// A unit vector at right angles to all of `known`, which are fewer than `n`.
fn another_direction<T: Num>(known: &[Vec<T>], n: usize) -> Vec<T> {
    // The unit vector that is least in the span of the others, made orthogonal twice.
    let left = |i: &usize| 1.0 - known.iter().map(|k| k[*i].abs().powi(2)).sum::<f64>();
    let axis = (0..n).max_by(|a, b| left(a).total_cmp(&left(b))).unwrap_or(0);
    let mut v: Vec<T> = (0..n).map(|i| if i == axis { T::one() } else { T::zero() }).collect();
    for _ in 0..2 {
        for k in known {
            let along = k.iter().zip(&v).fold(T::zero(), |s, (k, v)| s + k.conj() * *v);
            v.iter_mut().zip(k).for_each(|(v, k)| *v = *v - *k * along);
        }
        let r = length(v.iter().copied());
        v.iter_mut().for_each(|v| *v = v.scale(1.0 / r));
    }
    v
}

fn rank_of<T: Num>(m: &Mat<T>, sigma: &[f64]) -> usize {
    let small = m.rows.max(m.cols) as f64 * f64::EPSILON * sigma.first().copied().unwrap_or(0.0);
    sigma.iter().filter(|s| **s > small).count()
}

fn pseudo_inverse<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<Mat<T>> {
    let Svd { u, sigma, v } = svd(m, env)?;
    let rank = rank_of(m, &sigma);
    let scaled = Mat::filled(v.rows, rank, |i, j| v.at(i, j).scale(1.0 / sigma[j]));
    scaled.times(&u.columns(0..rank).adjoint(), env)
}

/// The least-squares solution of `a x = b`, the shortest one where there are several.
pub(crate) fn least_squares<T: Num>(a: &Mat<T>, b: &Mat<T>, env: &mut Env) -> Result<Mat<T>> {
    pseudo_inverse(a, env)?.times(b, env)
}

// Eigenvalues

fn is_hermitian<T: Num>(m: &Mat<T>) -> bool {
    let small = 16.0 * f64::EPSILON * m.largest();
    (0..m.rows).all(|i| (0..=i).all(|j| (*m.at(i, j) - m.at(j, i).conj()).abs() <= small))
}

/// Eigenvalues of a Hermitian matrix with orthonormal eigenvectors as columns, by Jacobi's rotations.
pub(crate) fn hermitian_eigen<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<(Vec<f64>, Mat<T>)> {
    let (mut a, mut v, n) = (m.clone(), Mat::identity(m.rows), m.rows);
    let whole = length(a.data.iter().copied());
    for _ in 0..SWEEPS {
        let mut settled = true;
        for p in 0..n {
            work(env, 18 * n * (n - p))?;
            for q in p + 1..n {
                let g = *a.at(p, q);
                let (x, y) = (a.at(p, p).re(), a.at(q, q).re());
                if g.abs() <= f64::EPSILON * (x.abs() * y.abs()).sqrt() || g.abs() <= f64::EPSILON * 1e-3 * whole {
                    continue;
                }
                settled = false;
                let turn = Turn::new(x, y, g);
                turn.columns(&mut a, p, q);
                turn.rows(&mut a, p, q);
                a.set(p, q, T::zero());
                a.set(q, p, T::zero());
                turn.columns(&mut v, p, q);
            }
        }
        if settled {
            return Ok(((0..n).map(|i| a.at(i, i).re()).collect(), v));
        }
    }
    Err(no_eigenvalues())
}

fn no_eigenvalues() -> MathsError {
    MathsError::NoAnswer("the eigenvalues did not converge".into())
}

/// `q* m q` with zeros below the first subdiagonal, and `q`.
fn hessenberg<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<(Mat<T>, Mat<T>)> {
    let (mut h, mut q) = (m.clone(), Mat::identity(m.rows));
    for k in 0..m.rows.saturating_sub(2) {
        work(env, 12 * m.rows * m.rows)?;
        let Some(v) = reflector((k + 1..m.rows).map(|i| *h.at(i, k)).collect()) else { continue };
        reflect_rows(&mut h, &v, k + 1, k);
        reflect_columns(&mut h, &v, k + 1);
        reflect_columns(&mut q, &v, k + 1);
        (k + 2..m.rows).for_each(|i| h.set(i, k, T::zero()));
    }
    Ok((h, q))
}

/// Where the last block of a Hessenberg matrix that has not split begins, for the block that ends before `end`. An entry
/// is negligible beside its neighbours, and after some steps beside the `whole` matrix: a cluster of equal eigenvalues
/// keeps rounding errors of that size below its diagonal.
fn split<T: Num>(h: &mut Mat<T>, end: usize, whole: f64, steps: usize) -> usize {
    for i in (1..end).rev() {
        let beside = h.at(i - 1, i - 1).abs() + h.at(i, i).abs();
        if h.at(i, i - 1).abs() <= f64::EPSILON * if beside == 0.0 || steps > 15 { whole.max(beside) } else { beside } {
            h.set(i, i - 1, T::zero());
            return i;
        }
    }
    0
}

/// Steps on one block before the method gives up.
const STEPS: usize = 300;

/// The eigenvalues of a real matrix by Francis's double shifts, which keep complex pairs exact conjugates.
fn real_eigenvalues(m: &Mat<f64>, env: &mut Env) -> Result<Vec<Cx>> {
    let (mut h, _) = hessenberg(m, env)?;
    let whole = length(h.data.iter().copied());
    let (mut end, mut steps, mut out) = (m.rows, 0, Vec::new());
    while end > 0 {
        let start = split(&mut h, end, whole, steps);
        if end - start == 1 {
            out.push(Cx::real(*h.at(start, start)));
        }
        let (a, b, c, d) = if end - start >= 2 { (*h.at(end - 2, end - 2), *h.at(end - 2, end - 1), *h.at(end - 1, end - 2), *h.at(end - 1, end - 1)) } else { (0.0, 0.0, 0.0, 0.0) };
        if end - start == 2 {
            let half = 0.5 * (a - d);
            let inside = half * half + b * c;
            if inside < 0.0 {
                let im = (-inside).sqrt();
                out.extend([Cx::new(d + half, im), Cx::new(d + half, -im)]);
            } else {
                // The far root first, the near one from their product.
                let far = half + inside.sqrt().copysign(half);
                out.extend([Cx::real(d + far), Cx::real(if far == 0.0 { d } else { d - b * c / far })]);
            }
        }
        if end - start <= 2 {
            end = start;
            steps = 0;
            continue;
        }
        steps += 1;
        if steps > STEPS {
            return Err(no_eigenvalues());
        }
        work(env, 10 * (end - start) * (end - start))?;
        let (mut sum, mut product) = (a + d, a * d - b * c);
        if steps % 10 == 0 {
            // Another shift, for the matrices that the usual one maps to themselves.
            let w = c.abs() + h.at(end - 2, end - 3).abs();
            (sum, product) = (1.5 * w, w * w);
        }
        let (p, q) = (*h.at(start, start), *h.at(start + 1, start));
        let mut chase = vec![p * p + *h.at(start, start + 1) * q - sum * p + product, q * (p + *h.at(start + 1, start + 1) - sum), q * *h.at(start + 2, start + 1)];
        for k in start..end - 1 {
            chase.truncate(end - k);
            if let Some(v) = reflector(chase) {
                for j in k.max(start + 1) - 1..end {
                    let s: f64 = v.iter().enumerate().map(|(i, v)| v * *h.at(k + i, j)).sum();
                    v.iter().enumerate().for_each(|(i, v)| h.data[(k + i) * m.cols + j] -= v * s);
                }
                for i in start..(k + 4).min(end) {
                    let s: f64 = v.iter().enumerate().map(|(j, v)| v * *h.at(i, k + j)).sum();
                    v.iter().enumerate().for_each(|(j, v)| h.data[i * m.cols + k + j] -= v * s);
                }
            }
            if k > start {
                (k + 1..(k + 3).min(end)).for_each(|i| h.set(i, k - 1, 0.0));
            }
            chase = (k + 1..(k + 4).min(end)).map(|i| *h.at(i, k)).collect();
        }
    }
    Ok(out)
}

/// Schur's form `m = q t q*` with an upper triangular `t`, by single shifts over the complex numbers.
fn schur(m: &Mat<Cx>, env: &mut Env) -> Result<(Mat<Cx>, Mat<Cx>)> {
    let (mut h, mut q) = hessenberg(m, env)?;
    let (whole, n) = (length(h.data.iter().copied()), m.rows);
    let (mut end, mut steps) = (n, 0);
    while end > 1 {
        let start = split(&mut h, end, whole, steps);
        if end - start == 1 {
            end -= 1;
            steps = 0;
            continue;
        }
        steps += 1;
        if steps > STEPS {
            return Err(no_eigenvalues());
        }
        work(env, 24 * n * (end - start))?;
        let (a, b, c, d) = (*h.at(end - 2, end - 2), *h.at(end - 2, end - 1), *h.at(end - 1, end - 2), *h.at(end - 1, end - 1));
        // The eigenvalue of the last corner that is nearer to its last entry.
        let half = (a - d).scale(0.5);
        let root = (half * half + b * c).sqrt();
        let far = if (half + root).abs() >= (half - root).abs() { half + root } else { half - root };
        let shift = match steps % 10 {
            0 => d + Cx::real(c.abs()),
            _ if far.abs() == 0.0 => d,
            _ => d - b * c / far,
        };
        (start..end).for_each(|i| h.set(i, i, *h.at(i, i) - shift));
        let mut turns = Vec::with_capacity(end - start);
        for k in start..end - 1 {
            let (x, y) = (*h.at(k, k), *h.at(k + 1, k));
            let r = x.abs().hypot(y.abs());
            let (c, s) = if r == 0.0 { (Cx::real(1.0), Cx::default()) } else { (x.scale(1.0 / r), y.scale(1.0 / r)) };
            for j in k..n {
                let (x, y) = (*h.at(k, j), *h.at(k + 1, j));
                h.set(k, j, c.conj() * x + s.conj() * y);
                h.set(k + 1, j, c * y - s * x);
            }
            turns.push((c, s));
        }
        for (k, (c, s)) in (start..).zip(turns) {
            for (m, rows) in [(&mut h, (k + 2).min(end)), (&mut q, n)] {
                for i in 0..rows {
                    let (x, y) = (*m.at(i, k), *m.at(i, k + 1));
                    m.set(i, k, x * c + y * s);
                    m.set(i, k + 1, y * c.conj() - x * s.conj());
                }
            }
        }
        (start..end).for_each(|i| h.set(i, i, *h.at(i, i) + shift));
    }
    Ok((h, q))
}

/// Eigenvectors of length 1 by back substitution in Schur's form, each with its eigenvalue.
fn schur_vectors(m: &Mat<Cx>, env: &mut Env) -> Result<Vec<(Cx, Vec<Cx>)>> {
    let (t, q) = schur(m, env)?;
    let (n, small) = (m.rows, f64::EPSILON * t.largest().max(f64::MIN_POSITIVE));
    let mut out = Vec::with_capacity(n);
    for k in 0..n {
        work(env, 12 * n * n)?;
        let value = *t.at(k, k);
        let mut x = vec![Cx::default(); k + 1];
        x[k] = Cx::real(1.0);
        for i in (0..k).rev() {
            let sum = (i + 1..=k).fold(Cx::default(), |s, j| s + *t.at(i, j) * x[j]);
            let gap = *t.at(i, i) - value;
            x[i] = -sum / if gap.abs() < small { Cx::real(small) } else { gap };
        }
        let mut v: Vec<Cx> = (0..n).map(|i| (0..=k).fold(Cx::default(), |s, j| s + *q.at(i, j) * x[j])).collect();
        let r = length(v.iter().copied());
        v.iter_mut().for_each(|x| *x = x.scale(1.0 / r));
        out.push((value, v));
    }
    Ok(out)
}

/// Larger magnitudes first; of equal ones the smaller real part, and of a pair the one above the axis.
fn sort_spectrum<V>(items: &mut [V], value: impl Fn(&V) -> Cx) {
    items.sort_by(|a, b| value(b).abs().total_cmp(&value(a).abs()));
    let mut start = 0;
    while start < items.len() {
        let size = value(&items[start]).abs();
        let end = start + items[start..].iter().take_while(|v| size - value(v).abs() <= 1e-13 * size).count().max(1);
        items[start..end].sort_by(|a, b| (value(a).re + 0.0).total_cmp(&(value(b).re + 0.0)).then(value(b).im.total_cmp(&value(a).im)));
        start = end;
    }
}

/// The eigenvalues, and the eigenvectors when asked for.
fn eigen<T: Num>(m: &Mat<T>, vectors: bool, env: &mut Env) -> Result<Vec<(Cx, Vec<Cx>)>> {
    let mut out: Vec<(Cx, Vec<Cx>)>;
    let real = m.data.iter().all(|x| x.complex().im == 0.0);
    if is_hermitian(m) {
        let (values, v) = hermitian_eigen(m, env)?;
        out = values.into_iter().enumerate().map(|(j, x)| (Cx::real(x), (0..m.rows).map(|i| v.at(i, j).complex()).collect())).collect();
    } else if vectors {
        out = schur_vectors(&m.complex(), env)?;
    } else if !real {
        let (t, _) = schur(&m.complex(), env)?;
        out = (0..m.rows).map(|i| (*t.at(i, i), Vec::new())).collect();
    } else {
        out = Vec::new();
    }
    if real && !is_hermitian(m) {
        // The values of the real method, which pairs conjugates, each with the vector of the value nearest to it.
        let mut known = std::mem::take(&mut out);
        for value in real_eigenvalues(&Mat::new(m.rows, m.cols, m.data.iter().map(|x| x.re()).collect()), env)? {
            if known.is_empty() {
                out.push((value, Vec::new()));
                continue;
            }
            let near = (0..known.len()).min_by(|a, b| (known[*a].0 - value).abs().total_cmp(&(known[*b].0 - value).abs())).unwrap_or(0);
            let (_, mut v) = known.swap_remove(near);
            // Its largest entry real, so a real value has a real vector.
            let turn = v.iter().fold(Cx::default(), |m, x| if x.abs() > m.abs() * (1.0 + 1e-9) { *x } else { m });
            v.iter_mut().for_each(|x| *x = *x * phase(turn).conj());
            if value.im == 0.0 {
                v.iter_mut().for_each(|x| x.im = 0.0);
            }
            if let Some(last) = out.last().filter(|_| value.im < 0.0) {
                v = last.1.iter().map(|x| x.conj()).collect();
            }
            out.push((value, v));
        }
    }
    sort_spectrum(&mut out, |p| p.0);
    Ok(out)
}

/// `f` of a matrix through its eigenvalues.
fn through_eigenvalues<T: Num>(m: &Mat<T>, f: impl Fn(Cx) -> Cx, env: &mut Env) -> Result<Expr> {
    let pairs = eigen(m, true, env)?;
    let v = Mat::filled(m.rows, m.rows, |i, j| pairs[j].1[i]);
    let Some(back) = solve_square(&v, &Mat::identity(m.rows), env)? else {
        return Err(MathsError::NoAnswer("the matrix has too few eigenvectors for this".into()));
    };
    let out = Mat::filled(m.rows, m.rows, |i, j| *v.at(i, j) * f(pairs[j].0)).times(&back, env)?;
    // What the doubles cannot tell from a real result is one.
    let small = 1e-13 * out.largest();
    let real = out.data.iter().all(|z| z.im.abs() <= small);
    Ok(Mat::new(out.rows, out.cols, out.data.iter().map(|z| if real { Cx::real(z.re) } else { *z }).collect()).into_expr())
}

/// The coefficients of `det(x - m)` from the constant up, by Faddeev and LeVerrier.
fn characteristic<T: Scalar>(m: &Mat<T>, whole: fn(i64) -> T, env: &mut Env) -> Result<Vec<T>> {
    let n = m.rows;
    let mut c = vec![T::one(); n + 1];
    let mut a = Mat::identity(n);
    for k in 1..=n {
        let mut next = m.times(&a, env)?;
        let mut trace = T::zero();
        for i in 0..n {
            trace = trace.add(next.at(i, i), env)?;
        }
        c[n - k] = trace.div(&whole(-(k as i64)), env)?;
        for i in 0..n {
            let x = next.at(i, i).add(&c[n - k], env)?;
            next.set(i, i, x);
        }
        a = next;
    }
    Ok(c)
}

fn whole_rat(n: i64) -> BigRat {
    BigRat::from_i64(n)
}

/// Beyond this size the exact characteristic polynomial has coefficients no reader wants, and doubles take over.
const EXACT_SPECTRUM: usize = 16;

/// The exact eigenvalues with their multiplicities, the largest first; `None` where they have no short form.
fn exact_eigenvalues(m: &Matrix, env: &mut Env) -> Result<Option<Vec<(Expr, usize)>>> {
    let n = m.rows;
    let triangular = |lower: bool, entries: &[Expr]| (0..n * n).all(|k| entries[k].is_zero() || if lower { k % n <= k / n } else { k % n >= k / n });
    let entries = m.data.clone().into_exprs();
    let mut out: Vec<(Expr, usize)> = Vec::new();
    if triangular(true, &entries) || triangular(false, &entries) {
        for i in 0..n {
            let x = &entries[i * n + i];
            match out.iter_mut().find(|v| v.0 == *x) {
                Some(v) => v.1 += 1,
                None => out.push((x.clone(), 1)),
            }
        }
    } else if n > EXACT_SPECTRUM {
        return Ok(None);
    } else {
        let x = env.unique("x");
        let coefficients = match &m.data {
            Data::Exact(v) => {
                let c = characteristic(&Mat::new(n, n, v.clone()), whole_rat, env)?;
                let p = Poly::from_coefficients(&c.iter().cloned().map(Poly::constant).collect::<Vec<_>>(), 0);
                // Roots of a cubic by radicals tell a reader less than their doubles.
                if p.factor(env)?.1.iter().any(|f| f.0.degree(0) > 2) {
                    return Ok(None);
                }
                c.into_iter().map(Expr::rat).collect()
            }
            _ => characteristic(&Mat::new(n, n, entries), Expr::int, env)?,
        };
        let at = |c: &[Expr], x: &Expr| plus(c.iter().enumerate().map(|(k, c)| times([c.clone(), power(x.clone(), Expr::int(k as i64))?])).collect::<Result<Vec<_>>>()?);
        let roots = match solve::roots(env, &at(&coefficients, &Expr::Sym(x))?, x) {
            Err(MathsError::NoAnswer(_)) => return Ok(None),
            other => other?,
        };
        for root in roots {
            let (mut c, mut multiplicity) = (coefficients.clone(), 0);
            while c.len() > 1 && (multiplicity == 0 || is_identically_zero(env, &at(&c, &root)?)?) {
                multiplicity += 1;
                c = c.iter().enumerate().skip(1).map(|(k, c)| times([Expr::int(k as i64), c.clone()])).collect::<Result<_>>()?;
            }
            out.push((root, multiplicity));
        }
        if out.iter().map(|v| v.1).sum::<usize>() != n {
            return Ok(None);
        }
    }
    if out.iter().all(|v| to_complex(&v.0).is_some()) {
        sort_spectrum(&mut out, |v| to_complex(&v.0).unwrap_or_default());
    }
    Ok(Some(out))
}

fn eigenvalues(m: Matrix, env: &mut Env) -> Outcome {
    m.square()?;
    if !m.is_inexact() {
        if let Some(values) = exact_eigenvalues(&m, env)? {
            return Ok(Some(Expr::list(values.into_iter().flat_map(|(x, k)| std::iter::repeat_n(x, k)).collect::<Vec<_>>())));
        }
    }
    with_numbers!(m, m => Ok(Some(pack(eigen(&m, false, env)?.into_iter().map(|p| Expr::complex(p.0)).collect()))))
}

/// Eigenvalues and eigenvectors in one order. Exact vectors have a 1 at the last of their free entries, numeric ones length 1;
/// a matrix with too few has zeros in their place.
fn eigensystem(m: Matrix, env: &mut Env) -> Result<Option<(Expr, Expr)>> {
    let n = m.square()?;
    if !m.is_inexact() {
        if let Some(values) = exact_eigenvalues(&m, env)? {
            let entries = m.data.into_exprs();
            let (mut all, mut vectors) = (Vec::new(), Vec::new());
            for (x, k) in values {
                let mut shifted = Mat::new(n, n, entries.clone());
                for i in 0..n {
                    let d = shifted.at(i, i).less_product(&x, &Expr::one(), env)?;
                    shifted.set(i, i, d);
                }
                let mut own = null_space(shifted, false, env)?;
                own.resize(k, vec![Expr::zero(); n]);
                for v in own {
                    let v = v.iter().map(|e| Ok(simplify(env, e, &Assumptions::default(), false)?.0)).collect::<Result<Vec<_>>>()?;
                    vectors.push(Expr::list(v));
                    all.push(x.clone());
                }
            }
            return Ok(Some((Expr::list(all), Expr::list(vectors))));
        }
    }
    with_numbers!(m, m => {
        let pairs = eigen(&m, true, env)?;
        let values = pack(pairs.iter().map(|p| Expr::complex(p.0)).collect());
        let vectors = Mat::new(n, n, pairs.into_iter().flat_map(|p| p.1).collect());
        Ok(Some((values, vectors.into_expr())))
    })
}

// Functions of matrices

/// `E^m` by scaling, the [13/13] approximant of Padé, and squaring.
fn exponential<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<Mat<T>> {
    const ORDER: usize = 13;
    // Within this norm the approximant is exact to the last bit of a double.
    const REACH: f64 = 5.37;
    let n = m.rows;
    let norm = m.transposed().row_norm();
    let halvings = if norm > REACH { (norm / REACH).log2().ceil() as i32 } else { 0 };
    let a = Mat::new(n, n, m.data.iter().map(|x| x.scale(2f64.powi(-halvings))).collect());
    let square = a.times(&a, env)?;
    // Numerator and denominator differ in the sign of the odd terms.
    let (mut even, mut odd) = (Mat::identity(n), Mat::identity(n));
    odd.data.iter_mut().for_each(|x: &mut T| *x = x.scale(0.5));
    let (mut c, mut term) = (0.5, square.clone());
    for k in 2..=ORDER {
        c *= (ORDER - k + 1) as f64 / ((2 * ORDER - k + 1) * k) as f64;
        let side = if k % 2 == 0 { &mut even } else { &mut odd };
        side.data.iter_mut().zip(&term.data).for_each(|(s, t)| *s = *s + t.scale(c));
        if k % 2 == 1 && k < ORDER {
            term = term.times(&square, env)?;
        }
    }
    let odd = a.times(&odd, env)?;
    let top = Mat::new(n, n, even.data.iter().zip(&odd.data).map(|(e, o)| *e + *o).collect());
    let below = Mat::new(n, n, even.data.iter().zip(&odd.data).map(|(e, o)| *e - *o).collect());
    let Some(mut out) = solve_square(&below, &top, env)? else { return Err(MathsError::NoAnswer("the exponential did not converge".into())) };
    for _ in 0..halvings {
        out = out.times(&out, env)?;
    }
    Ok(out)
}

/// The exponential of an exact matrix: of a diagonal one, of one whose powers end, or through exact eigenvectors where
/// symbols leave no other way.
fn exact_exponential(m: &Matrix, env: &mut Env) -> Outcome {
    let (n, constant) = (m.rows, m.is_constant());
    let m = Mat::new(n, n, m.data.clone().into_exprs());
    let exp = |x: &Expr| power(Expr::sym("E"), x.clone());
    if (0..n * n).all(|k| k / n == k % n || m.data[k].is_zero()) {
        let data = (0..n * n).map(|k| if k / n == k % n { exp(&m.data[k]) } else { Ok(Expr::zero()) }).collect::<Result<_>>()?;
        return Ok(Some(Mat::new(n, n, data).into_expr()));
    }
    let (mut sum, mut term) = (Mat::<Expr>::identity(n), Mat::<Expr>::identity(n));
    for k in 1..=n {
        term = term.times(&m, env)?;
        for x in &mut term.data {
            *x = x.div(&Expr::int(k as i64), env)?;
        }
        if term.data.iter().all(Expr::is_zero) {
            return Ok(Some(sum.into_expr()));
        }
        for (s, t) in sum.data.iter_mut().zip(&term.data) {
            *s = s.add(t, env)?;
        }
    }
    if constant {
        return Ok(None);
    }
    let Some((values, vectors)) = eigensystem(Matrix { rows: n, cols: n, data: Data::Symbolic(m.data) }, env)? else { return Ok(None) };
    let (Some(values), Some(vectors)) = (values.items(), Tensor::read(&vectors)) else { return Ok(None) };
    let v = Mat::new(n, n, vectors.data.into_exprs()).transposed();
    let Some(back) = solve_square(&v, &Mat::identity(n), env)? else { return Ok(None) };
    let grown = values.iter().map(exp).collect::<Result<Vec<_>>>()?;
    let mut out = Mat::filled(n, n, |i, j| Expr::call("Times", [v.at(i, j).clone(), grown[j].clone()]));
    for x in &mut out.data {
        *x = env.evaluate(x)?;
    }
    let mut out = out.times(&back, env)?;
    for x in &mut out.data {
        *x = simplify(env, x, &Assumptions::default(), false)?.0;
    }
    Ok(Some(out.into_expr()))
}

fn whole_power<T: Scalar>(m: Mat<T>, k: i64, env: &mut Env) -> Result<Mat<T>> {
    let mut base = if k < 0 { inverse(&m, env)? } else { m };
    let (mut left, mut out) = (k.unsigned_abs(), Mat::identity(base.rows));
    while left > 0 {
        if left & 1 == 1 {
            out = out.times(&base, env)?;
        }
        left >>= 1;
        if left > 0 {
            base = base.times(&base, env)?;
        }
    }
    Ok(out)
}

/// `u` with `u* u = m` and a positive diagonal.
fn cholesky<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<Option<Mat<T>>> {
    let n = m.rows;
    let mut u = Mat::filled(n, n, |_, _| T::zero());
    for i in 0..n {
        work(env, 2 * n * n)?;
        for j in i..n {
            let rest = (0..i).fold(*m.at(i, j), |s, k| s - u.at(k, i).conj() * *u.at(k, j));
            if i == j {
                if rest.re().is_nan() || rest.re() <= 0.0 {
                    return Ok(None);
                }
                u.set(i, i, T::real(rest.re().sqrt()));
            } else {
                u.set(i, j, rest.scale(1.0 / u.at(i, i).re()));
            }
        }
    }
    Ok(Some(u))
}

/// The same with exact roots, of a real matrix.
fn exact_cholesky(m: &Mat<Expr>, env: &mut Env) -> Result<Option<Mat<Expr>>> {
    let n = m.rows;
    let mut u = Mat::filled(n, n, |_, _| Expr::zero());
    for i in 0..n {
        for j in i..n {
            let mut rest = m.at(i, j).clone();
            for k in 0..i {
                rest = rest.less_product(u.at(k, i), u.at(k, j), env)?;
            }
            if i == j {
                match to_real(&rest) {
                    Some(x) if x <= 0.0 => return Ok(None),
                    Some(_) => {}
                    None => env.require(Condition::Gt(rest.clone(), Expr::zero())),
                }
                rest = sqrt(rest)?;
            } else {
                rest = rest.div(u.at(i, i), env)?;
            }
            u.set(i, j, rest);
        }
    }
    Ok(Some(u))
}

/// Penrose's inverse of a matrix of rationals, from its pivot columns `c` and reduced rows `f`: `m = c f`.
fn exact_pseudo_inverse(m: &Mat<BigRat>, env: &mut Env) -> Result<Mat<BigRat>> {
    let mut reduced = m.clone();
    let pivots = reduce(&mut reduced, m.cols, &vec![0.0; m.cols], false, env)?;
    if pivots.is_empty() {
        return Ok(Mat::filled(m.cols, m.rows, |_, _| BigRat::zero()));
    }
    let c = Mat::filled(m.rows, pivots.len(), |i, j| m.at(i, pivots[j]).clone());
    let f = Mat::filled(pivots.len(), m.cols, |i, j| reduced.at(i, j).clone());
    let (ct, ft) = (c.transposed(), f.transposed());
    let left = inverse(&ct.times(&c, env)?, env)?.times(&ct, env)?;
    ft.times(&inverse(&f.times(&ft, env)?, env)?, env)?.times(&left, env)
}

// Tensors

/// Sums over the last index of `a` and the first of `b`.
fn dot(a: Tensor, b: Tensor, env: &mut Env) -> Result<Tensor> {
    let (Some((&n, left)), Some((&m, right))) = (a.shape.split_last(), b.shape.split_first()) else { return bad("Dot takes lists") };
    if n != m {
        return bad(format!("Dot: a last length of {n} does not fit a first length of {m}"));
    }
    if n == 0 {
        return bad("Dot takes lists that are not empty");
    }
    let shape = [left, right].concat();
    let (rows, cols) = (left.iter().product(), right.iter().product());
    let data = with_both!(a.data, b.data, x, y => Scalar::wrap(Mat::new(rows, n, x).times(&Mat::new(n, cols, y), env)?.data));
    Ok(Tensor { shape, data })
}

/// Sums over pairs of equal indices, counted from 1.
fn contract(t: Tensor, pairs: &[(usize, usize)], env: &mut Env) -> Result<Tensor> {
    let rank = t.shape.len();
    let mut partner = vec![None; rank];
    for &(i, j) in pairs {
        if i == j || i == 0 || j == 0 || i > rank || j > rank || partner[i - 1].is_some() || partner[j - 1].is_some() || t.shape[i - 1] != t.shape[j - 1] {
            return bad(format!("the indices {i} and {j} do not contract"));
        }
        (partner[i - 1], partner[j - 1]) = (Some(j - 1), Some(i - 1));
    }
    let free: Vec<usize> = (0..rank).filter(|&i| partner[i].is_none()).collect();
    let shape: Vec<usize> = free.iter().map(|&i| t.shape[i]).collect();
    let mut target = vec![None; t.shape.iter().product()];
    env.charge(target.len() as u64)?;
    for (k, target) in target.iter_mut().enumerate() {
        let (mut index, mut left) = (vec![0; rank], k);
        for i in (0..rank).rev() {
            index[i] = left % t.shape[i];
            left /= t.shape[i];
        }
        if (0..rank).all(|i| partner[i].is_none_or(|p| index[p] == index[i])) {
            *target = Some(free.iter().fold(0, |at, &i| at * t.shape[i] + index[i]));
        }
    }
    fn sums<T: Scalar>(values: &[T], target: &[Option<usize>], n: usize, env: &mut Env) -> Result<Data> {
        let mut out = vec![Vec::new(); n];
        for (x, at) in values.iter().zip(target) {
            if let Some(at) = at {
                out[*at].push(x.clone());
            }
        }
        Ok(T::wrap(out.iter().map(|v| T::dot(v, &vec![T::one(); v.len()], env)).collect::<Result<_>>()?))
    }
    let n = shape.iter().product();
    let data = with_entries!(&t.data, v => sums(v, &target, n, env)?);
    Ok(Tensor { shape, data })
}

fn kronecker(a: Tensor, b: Tensor, env: &mut Env) -> Result<Tensor> {
    let as_matrix = |t: &Tensor| match t.shape[..] {
        [n] => Ok((1, n)),
        [m, n] => Ok((m, n)),
        _ => bad("kronecker_product takes vectors and matrices"),
    };
    let ((p, q), (r, s)) = (as_matrix(&a)?, as_matrix(&b)?);
    let shape = if a.shape.len() == 1 && b.shape.len() == 1 { vec![q * s] } else { vec![p * r, q * s] };
    env.charge((p * q * r * s) as u64)?;
    fn products<T: Scalar>(x: &[T], y: &[T], (p, q, r, s): (usize, usize, usize, usize), env: &mut Env) -> Result<Data> {
        let mut out = Vec::with_capacity(p * q * r * s);
        for k in 0..p * r {
            for l in 0..q * s {
                out.push(x[k / r * q + l / s].mul(&y[k % r * s + l % s], env)?);
            }
        }
        Ok(T::wrap(out))
    }
    let data = with_both!(a.data, b.data, x, y => products(&x, &y, (p, q, r, s), env)?);
    Ok(Tensor { shape, data })
}

fn conjugated(data: Data, env: &mut Env) -> Result<Data> {
    Ok(match data {
        Data::Complex(v) => Data::Complex(v.into_iter().map(Cx::conj).collect()),
        Data::Symbolic(v) => Data::Symbolic(v.into_iter().map(|x| if matches!(x, Expr::Quantity(_)) { Ok(x) } else { env.apply(&Expr::sym("Conjugate"), vec![x]) }).collect::<Result<_>>()?),
        real => real,
    })
}

/// The matrix with rows and columns exchanged.
fn transposed(m: Matrix) -> Matrix {
    let (rows, cols) = (m.cols, m.rows);
    Matrix { rows, cols, data: with_matrix!(m, m => Scalar::wrap(m.transposed().data)) }
}

fn matrix_expr(m: Matrix) -> Expr {
    Tensor { shape: vec![m.rows, m.cols], data: m.data }.into_expr()
}

/// The square of a magnitude, `x^2` for what is known to be real.
fn squared_magnitude(x: &Expr, env: &mut Env) -> Result<Expr> {
    let real = matches!(x, Expr::Quantity(_)) || to_real(x).is_some();
    let base = if real { x.clone() } else { env.apply(&Expr::sym("Abs"), vec![x.clone()])? };
    power(base, Expr::int(2))
}

fn sum_of_squares(values: Vec<Expr>, env: &mut Env) -> Result<Expr> {
    plus(values.iter().map(|x| squared_magnitude(x, env)).collect::<Result<Vec<_>>>()?)
}

fn norm(e: &Expr, kind: Option<&Expr>, env: &mut Env) -> Outcome {
    let abs = |x: &Expr, env: &mut Env| env.apply(&Expr::sym("Abs"), vec![x.clone()]);
    let Some(t) = Tensor::read(e) else { return Ok(None) };
    let infinite = kind.is_some_and(|k| k.is_sym("Infinity"));
    match (&t.shape[..], kind) {
        ([], _) => abs(e, env).map(Some),
        ([_], None) => match t.data {
            Data::Real(v) => Ok(Some(Expr::Real(length(v.into_iter())))),
            Data::Complex(v) => Ok(Some(Expr::Real(length(v.into_iter())))),
            other => sqrt(sum_of_squares(other.into_exprs(), env)?).map(Some),
        },
        ([_], Some(p)) => {
            if p.as_i64() == Some(2) {
                return norm(e, None, env);
            }
            let sizes = t.data.into_exprs().iter().map(|x| abs(x, env)).collect::<Result<Vec<_>>>()?;
            if infinite {
                return env.apply(&Expr::sym("Max"), sizes).map(Some);
            }
            if to_real(p).is_some_and(|p| p < 1.0) {
                return bad("norm(v, p) needs p of at least 1");
            }
            power(plus(sizes.into_iter().map(|x| power(x, p.clone())).collect::<Result<Vec<_>>>()?)?, power(p.clone(), Expr::int(-1))?).map(Some)
        }
        (_, Some(Expr::Str(s))) if &**s == "Frobenius" => match t.data {
            Data::Real(v) => Ok(Some(Expr::Real(length(v.into_iter())))),
            other => sqrt(sum_of_squares(other.into_exprs(), env)?).map(Some),
        },
        ([_, _], Some(p)) if infinite || p.is_one() => {
            let Some(m) = Matrix::read(e) else { return Ok(None) };
            let m = if infinite { m } else { transposed(m) };
            let (cols, sizes) = (m.cols, m.data.into_exprs().iter().map(|x| abs(x, env)).collect::<Result<Vec<_>>>()?);
            let sums = sizes.chunks(cols).map(|r| plus(r.to_vec())).collect::<Result<Vec<_>>>()?;
            env.apply(&Expr::sym("Max"), sums).map(Some)
        }
        ([_, _], p) if p.is_none_or(|p| p.as_i64() == Some(2)) => {
            let Some(m) = Matrix::read(e) else { return Ok(None) };
            with_numbers!(m, m => Ok(svd(&m, env)?.sigma.first().map(|s| Expr::Real(*s))))
        }
        _ => bad("Norm takes 1, 2, a larger p, Infinity or \"Frobenius\""),
    }
}

fn cross(args: &[Expr]) -> Outcome {
    let items = args.iter().map(|a| a.items().map(|i| i.into_owned())).collect::<Option<Vec<_>>>();
    let Some(items) = items else { return Ok(None) };
    match &items[..] {
        [v] if v.len() == 2 => Ok(Some(pack(vec![negate(v[1].clone()), v[0].clone()]))),
        [a, b] if a.len() == 3 && b.len() == 3 => {
            let part = |i: usize, j: usize| minus(times([a[i].clone(), b[j].clone()])?, times([a[j].clone(), b[i].clone()])?);
            Ok(Some(pack(vec![part(1, 2)?, part(2, 0)?, part(0, 1)?])))
        }
        _ => bad("Cross takes two vectors in space, or one in the plane"),
    }
}

/// A size of a matrix or a list to build, paid for.
pub(crate) fn dimension(e: &Expr, env: &mut Env) -> Result<usize> {
    match e.as_i64().and_then(|n| usize::try_from(n).ok()) {
        Some(n) if n > 0 => {
            env.charge(n as u64)?;
            Ok(n)
        }
        _ => bad(format!("{e} is not a size")),
    }
}

/// The matrix argument of a call, or `None` from the builtin to leave the call as it is.
macro_rules! matrix_argument {
    ($e:expr) => {
        match Matrix::read($e) {
            Some(m) => m,
            None => return Ok(None),
        }
    };
}

fn register(r: &mut Registry) {
    products(r);
    building(r);
    solving(r);
    decompositions(r);
    spectra(r);
}

fn products(r: &mut Registry) {
    r.function("Dot", "dot(a, b, ...): the product of vectors, matrices and tensors", |env, args| {
        let Some(tensors) = args.iter().map(|a| Tensor::read(a).filter(|t| !t.shape.is_empty())).collect::<Option<Vec<_>>>() else { return Ok(None) };
        let mut tensors = tensors.into_iter();
        let Some(mut out) = tensors.next() else { return Ok(None) };
        for t in tensors {
            out = dot(out, t, env)?;
        }
        Ok(Some(out.into_expr()))
    });
    r.function("Cross", "cross(a, b): the vector product in space; cross(v): v turned a quarter in the plane", |_, args| cross(args));
    r.function("Norm", "norm(v), norm(v, p), norm(m, \"Frobenius\"): the length; of a matrix, its largest singular value", |env, args| match args {
        [e] => norm(e, None, env),
        [e, p] => norm(e, Some(p), env),
        _ => Ok(None),
    });
    r.function("Normalize", "normalize(v): v with length 1", |env, args| {
        let [v] = args else { return Ok(None) };
        match norm(v, None, env)? {
            Some(n) if n.is_zero() => Ok(Some(v.clone())),
            Some(n) => divide(v.clone(), n).map(Some),
            None => Ok(None),
        }
    });
    r.function("ConjugateTranspose", "conjugate_transpose(m): columns as rows, conjugated", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = transposed(matrix_argument!(m));
        Ok(Some(matrix_expr(Matrix { data: conjugated(m.data, env)?, ..m })))
    });
    r.function("Tr", "tr(m): the sum of the diagonal", |env, args| {
        let Some(t) = args.first().filter(|_| args.len() == 1).and_then(Tensor::read) else { return Ok(None) };
        let Some(n) = t.shape.iter().copied().min() else { return Ok(None) };
        // One step along every index at once.
        let step = t.shape.iter().fold(0, |s, k| s * k + 1);
        with_entries!(t.data, v => {
            let d: Vec<_> = (0..n).map(|i| v[i * step].clone()).collect();
            let ones = vec![Scalar::one(); n];
            Ok(Some(Tensor { shape: Vec::new(), data: Scalar::wrap(vec![Scalar::dot(&d, &ones, env)?]) }.into_expr()))
        })
    });
    r.function("TensorContract", "tensor_contract(t, [[i, j], ...]): sums over pairs of indices", |env, args| {
        let [t, pairs] = args else { return Ok(None) };
        let (Some(t), Some(pairs)) = (Tensor::read(t), pairs.items()) else { return Ok(None) };
        let pair = |p: &Expr| match p.items().as_deref() {
            Some([i, j]) => Some((usize::try_from(i.as_i64()?).ok()?, usize::try_from(j.as_i64()?).ok()?)),
            _ => None,
        };
        match pairs.iter().map(pair).collect::<Option<Vec<_>>>() {
            Some(pairs) => Ok(Some(contract(t, &pairs, env)?.into_expr())),
            None => bad("tensor_contract takes pairs of indices, as [[1, 2]]"),
        }
    });
    r.function("KroneckerProduct", "kronecker_product(a, b, ...): every entry of a times the whole of b", |env, args| {
        let Some(tensors) = args.iter().map(|a| Tensor::read(a).filter(|t| !t.shape.is_empty())).collect::<Option<Vec<_>>>() else { return Ok(None) };
        let mut tensors = tensors.into_iter();
        let Some(mut out) = tensors.next() else { return Ok(None) };
        for t in tensors {
            out = kronecker(out, t, env)?;
        }
        Ok(Some(out.into_expr()))
    });
}

fn building(r: &mut Registry) {
    r.function("IdentityMatrix", "identity_matrix(n)", |env, args| {
        let [n] = args else { return Ok(None) };
        let n = dimension(n, env)?;
        env.charge((n * n) as u64)?;
        Ok(Some(Expr::PackedI64([n, n].into(), (0..n * n).map(|k| i64::from(k / n == k % n)).collect())))
    });
    r.function("DiagonalMatrix", "diagonal_matrix(list), diagonal_matrix(list, k): the list on the diagonal, or on the k-th above it", |env, args| {
        let (list, k) = match args {
            [list] => (list, 0),
            [list, k] => (list, k.as_i64().filter(|k| k.unsigned_abs() < 1 << 20).ok_or_else(|| MathsError::Argument(format!("{k} is not a diagonal")))?),
            _ => return Ok(None),
        };
        let Some(t) = Tensor::read(list).filter(|t| t.shape.len() == 1) else { return Ok(None) };
        let (below, above) = ((-k).max(0) as usize, k.max(0) as usize);
        let n = t.shape[0] + below + above;
        env.charge((n * n) as u64)?;
        Ok(Some(with_entries!(t.data, v => Mat::filled(n, n, |i, j| if i >= below && j >= above && i - below == j - above { v.get(i - below).cloned().unwrap_or_else(Scalar::zero) } else { Scalar::zero() }).into_expr())))
    });
    r.function("Diagonal", "diagonal(m), diagonal(m, k): the entries of a diagonal", |_, args| {
        let (m, k) = match args {
            [m] => (m, 0),
            [m, k] => (m, k.as_i64().ok_or_else(|| MathsError::Argument(format!("{k} is not a diagonal")))?),
            _ => return Ok(None),
        };
        let m = matrix_argument!(m);
        let (rows, cols) = (m.rows, m.cols as i64);
        let at = |i: usize| (0..cols).contains(&(i as i64).saturating_add(k)).then(|| i * cols as usize + (i as i64 + k) as usize);
        let places: Vec<usize> = (0..rows).filter_map(at).collect();
        Ok(Some(with_entries!(m.data, v => Tensor { shape: vec![places.len()], data: Scalar::wrap(places.iter().map(|&p| v[p].clone()).collect()) }.into_expr())))
    });
    r.function("FourierMatrix", "fourier_matrix(n): the matrix whose product with a list is its Fourier transform", |env, args| {
        let [n] = args else { return Ok(None) };
        let n = dimension(n, env)?;
        env.charge((n * n) as u64)?;
        let (size, turn) = (1.0 / (n as f64).sqrt(), 2.0 * std::f64::consts::PI / n as f64);
        let roots: Vec<Cx> = (0..n).map(|k| Cx::polar(size, turn * k as f64)).collect();
        Ok(Some(Mat::filled(n, n, |i, j| roots[i * j % n]).into_expr()))
    });
}

fn solving(r: &mut Registry) {
    r.function("Det", "det(m): the determinant", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        let n = m.square()?;
        fn from_pivots<T: Num>(mut m: Mat<T>, env: &mut Env) -> Result<Expr> {
            let (_, odd) = lu(&mut m, env)?;
            let product = (0..m.rows).fold(T::real(if odd { -1.0 } else { 1.0 }), |p, i| p * *m.at(i, i));
            Ok(Expr::complex(product.complex()))
        }
        Ok(Some(match m.data {
            Data::Real(v) => from_pivots(Mat::new(n, n, v), env)?,
            Data::Complex(v) => from_pivots(Mat::new(n, n, v), env)?,
            Data::Exact(v) => Expr::rat(exact_determinant(Mat::new(n, n, v), env)?),
            Data::Symbolic(v) => exact_determinant(Mat::new(n, n, v), env)?,
        }))
    });
    r.function("Inverse", "inverse(m)", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        m.square()?;
        with_matrix!(m, m => Ok(Some(inverse(&m, env)?.into_expr())))
    });
    r.function("LinearSolve", "linear_solve(a, b): an x with dot(a, x) == b, for a vector or a matrix b", |env, args| {
        let [a, b] = args else { return Ok(None) };
        let (a, Some(b)) = (matrix_argument!(a), Tensor::read(b)) else { return Ok(None) };
        let columns = match b.shape[..] {
            [n] if n == a.rows => 1,
            [n, k] if n == a.rows && k > 0 => k,
            _ => return bad(format!("LinearSolve: the right side needs {} rows", a.rows)),
        };
        let shape = if b.shape.len() == 1 { vec![a.cols] } else { vec![a.cols, columns] };
        let (rows, cols) = (a.rows, a.cols);
        let x = with_both!(a.data, b.data, x, y => any_solution(&Mat::new(rows, cols, x), &Mat::new(rows, columns, y), env).map(|x| Scalar::wrap(x.data)));
        or_unevaluated(env, x.map(|data| Tensor { shape, data }.into_expr()))
    });
    r.function("RowReduce", "row_reduce(m): the reduced row echelon form", |env, args| {
        let [m] = args else { return Ok(None) };
        with_matrix!(matrix_argument!(m), m => {
            let (cols, mut m) = (m.cols, m);
            let small = noise(&m, true, env)?;
            reduce(&mut m, cols, &small, true, env)?;
            Ok(Some(m.into_expr()))
        })
    });
    r.function("NullSpace", "null_space(m): a basis of the vectors that m takes to 0", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        if !m.is_inexact() {
            let cols = m.cols;
            return Ok(Some(with_matrix!(m, m => {
                let basis = null_space(m, true, env)?;
                Tensor { shape: vec![basis.len(), cols], data: Scalar::wrap(basis.concat()) }.into_expr()
            })));
        }
        with_numbers!(m, m => {
            // Rows of zeros give a wide matrix all its right singular vectors.
            let rows = m.rows.max(m.cols);
            let tall = Mat::filled(rows, m.cols, |i, j| if i < m.rows { *m.at(i, j) } else { Scalar::zero() });
            let Svd { sigma, v, .. } = svd(&tall, env)?;
            let rank = rank_of(&m, &sigma);
            if rank == m.cols {
                return Ok(Some(Expr::list([])));
            }
            Ok(Some(v.columns(rank..m.cols).transposed().into_expr()))
        })
    });
    r.function("MatrixRank", "matrix_rank(m): how many rows are independent", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        if !m.is_inexact() {
            return with_matrix!(m, m => {
                let (cols, mut m) = (m.cols, m);
                let pivots = reduce(&mut m, cols, &vec![0.0; cols], true, env)?;
                Ok(Some(Expr::int(pivots.len() as i64)))
            });
        }
        with_numbers!(m, m => {
            let sigma = svd(&m, env)?.sigma;
            Ok(Some(Expr::int(rank_of(&m, &sigma) as i64)))
        })
    });
    r.function("LeastSquares", "least_squares(a, b): the x that brings dot(a, x) nearest to b", |env, args| {
        let [a, b] = args else { return Ok(None) };
        let (a, Some(b)) = (matrix_argument!(a), Tensor::read(b)) else { return Ok(None) };
        let columns = match b.shape[..] {
            [n] if n == a.rows => 1,
            [n, k] if n == a.rows && k > 0 => k,
            _ => return bad(format!("LeastSquares: the right side needs {} rows", a.rows)),
        };
        let shape = if b.shape.len() == 1 { vec![a.cols] } else { vec![a.cols, columns] };
        let (rows, cols) = (a.rows, a.cols);
        let (x, y) = match Data::alike(a.data, b.data) {
            (Data::Exact(x), Data::Exact(y)) => {
                let x = exact_pseudo_inverse(&Mat::new(rows, cols, x), env)?.times(&Mat::new(rows, columns, y), env)?;
                return Ok(Some(Tensor { shape, data: Data::Exact(x.data) }.into_expr()));
            }
            (x, y) => match (x.numeric(), y.numeric()) {
                (Ok(x), Ok(y)) => Data::alike(x, y),
                _ => return Ok(None),
            },
        };
        let data = match (x, y) {
            (Data::Real(x), Data::Real(y)) => Data::Real(least_squares(&Mat::new(rows, cols, x), &Mat::new(rows, columns, y), env)?.data),
            (Data::Complex(x), Data::Complex(y)) => Data::Complex(least_squares(&Mat::new(rows, cols, x), &Mat::new(rows, columns, y), env)?.data),
            _ => return Ok(None),
        };
        Ok(Some(Tensor { shape, data }.into_expr()))
    });
    r.function("PseudoInverse", "pseudo_inverse(m): the inverse in the sense of least squares", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        if let Data::Exact(v) = m.data {
            return Ok(Some(exact_pseudo_inverse(&Mat::new(m.rows, m.cols, v), env)?.into_expr()));
        }
        with_numbers!(m, m => Ok(Some(pseudo_inverse(&m, env)?.into_expr())))
    });
}

fn decompositions(r: &mut Registry) {
    r.function("LUDecomposition", "lu_decomposition(m): [lu, p, c]: the rows p of m are L.U, both in lu; c estimates the condition number, 0 for exact entries", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        fn condition<T: Num>(m: &Mat<T>, env: &mut Env) -> Result<Expr> {
            Ok(match solve_square(m, &Mat::identity(m.rows), env)? {
                Some(back) => Expr::Real(m.row_norm() * back.row_norm()),
                None => Expr::sym("Infinity"),
            })
        }
        let c = match (&m.data, m.rows == m.cols) {
            (Data::Real(v), true) => condition(&Mat::new(m.rows, m.cols, v.clone()), env)?,
            (Data::Complex(v), true) => condition(&Mat::new(m.rows, m.cols, v.clone()), env)?,
            _ => Expr::zero(),
        };
        with_matrix!(m, m => {
            let mut m = m;
            let (order, _) = lu(&mut m, env)?;
            Ok(Some(Expr::list([m.into_expr(), Expr::PackedI64([order.len()].into(), order.iter().map(|&i| i as i64 + 1).collect()), c])))
        })
    });
    r.function("QRDecomposition", "qr_decomposition(m): [q, r] with orthonormal rows in q, an upper triangular r, and m == dot(conjugate_transpose(q), r)", |env, args| {
        let [m] = args else { return Ok(None) };
        with_numbers!(matrix_argument!(m), m => {
            let (q, r) = qr(&m, env)?;
            Ok(Some(Expr::list([q.adjoint().into_expr(), r.into_expr()])))
        })
    });
    r.function("CholeskyDecomposition", "cholesky_decomposition(m): the upper triangular u with dot(conjugate_transpose(u), u) == m", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        let n = m.square()?;
        let not_positive = || Err(MathsError::Domain("the matrix is not symmetric and positive definite".into()));
        if !m.is_inexact() && !matches!(&m.data, Data::Symbolic(v) if v.iter().any(|e| e.contains(&Expr::sym("I")))) {
            let m = Mat::new(n, n, m.data.into_exprs());
            for k in 0..n * n {
                if k % n > k / n && m.at(k / n, k % n).less_product(m.at(k % n, k / n), &Expr::one(), env)?.size(env)? != 0.0 {
                    return not_positive();
                }
            }
            return match exact_cholesky(&m, env)? {
                Some(u) => Ok(Some(u.into_expr())),
                None => not_positive(),
            };
        }
        with_numbers!(m, m => match cholesky(&m, env)?.filter(|_| is_hermitian(&m)) {
            Some(u) => Ok(Some(u.into_expr())),
            None => not_positive(),
        })
    });
    r.function("SingularValueDecomposition", "singular_value_decomposition(m): [u, s, v] with orthonormal columns in u and v, and m == dot(u, s, conjugate_transpose(v))", |env, args| {
        let [m] = args else { return Ok(None) };
        with_numbers!(matrix_argument!(m), m => {
            let Svd { u, sigma, v } = svd(&m, env)?;
            let k = sigma.len();
            Ok(Some(Expr::list([u.into_expr(), Mat::filled(k, k, |i, j| if i == j { sigma[i] } else { 0.0 }).into_expr(), v.into_expr()])))
        })
    });
    r.function("SingularValueList", "singular_value_list(m): the singular values other than 0, the largest first", |env, args| {
        let [m] = args else { return Ok(None) };
        with_numbers!(matrix_argument!(m), m => {
            let mut sigma = svd(&m, env)?.sigma;
            sigma.truncate(rank_of(&m, &sigma));
            Ok(Some(Expr::vector(sigma)))
        })
    });
}

fn spectra(r: &mut Registry) {
    r.function("Eigenvalues", "eigenvalues(m): the largest in magnitude first", |env, args| {
        let [m] = args else { return Ok(None) };
        let values = eigenvalues(matrix_argument!(m), env);
        values.or_else(|e| or_unevaluated(env, Err(e)))
    });
    r.function("Eigenvectors", "eigenvectors(m): a row for each of eigenvalues(m)", |env, args| {
        let [m] = args else { return Ok(None) };
        let found = eigensystem(matrix_argument!(m), env).map(|s| s.map(|s| s.1));
        found.or_else(|e| or_unevaluated(env, Err(e)))
    });
    r.function("Eigensystem", "eigensystem(m): [eigenvalues, eigenvectors]", |env, args| {
        let [m] = args else { return Ok(None) };
        let found = eigensystem(matrix_argument!(m), env).map(|s| s.map(|s| Expr::list([s.0, s.1])));
        found.or_else(|e| or_unevaluated(env, Err(e)))
    });
    r.function("CharacteristicPolynomial", "characteristic_polynomial(m, x): det(m - x*identity_matrix(n))", |env, args| {
        let [m, x] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        let n = m.square()?;
        let c: Vec<Expr> = if m.is_inexact() {
            let real = matches!(m.data, Data::Real(_));
            let values = with_numbers!(m, m => eigen(&m, false, env)?);
            let mut c = vec![Cx::real(1.0)];
            for (z, _) in values {
                c.insert(0, Cx::default());
                (0..c.len() - 1).for_each(|k| c[k] = c[k] - z * c[k + 1]);
            }
            c.into_iter().map(|z| if real { Expr::Real(z.re) } else { Expr::complex(z) }).collect()
        } else if let Data::Exact(v) = m.data {
            characteristic(&Mat::new(n, n, v), whole_rat, env)?.into_iter().map(Expr::rat).collect()
        } else {
            characteristic(&Mat::new(n, n, m.data.into_exprs()), Expr::int, env)?
        };
        let sign = Expr::int(if n % 2 == 0 { 1 } else { -1 });
        let terms = c.into_iter().enumerate().map(|(k, c)| times([sign.clone(), c, power(x.clone(), Expr::int(k as i64))?])).collect::<Result<Vec<_>>>()?;
        let sum = plus(terms)?;
        expand(env, &sum).map(Some)
    });
    r.function("MatrixExp", "matrix_exp(m): e**m as a power series", |env, args| {
        let [m] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        m.square()?;
        if !m.is_inexact() {
            if let Some(e) = exact_exponential(&m, env)? {
                return Ok(Some(e));
            }
        }
        with_numbers!(m, m => Ok(Some(exponential(&m, env)?.into_expr())))
    });
    r.function("MatrixPower", "matrix_power(m, k): m multiplied k times; its inverse for a negative k", |env, args| {
        let [m, k] = args else { return Ok(None) };
        let m = matrix_argument!(m);
        m.square()?;
        if let Expr::Int(k) = k {
            let Some(k) = BigInt::to_i64(k) else { return Err(MathsError::OutOfFuel) };
            return with_matrix!(m, m => Ok(Some(whole_power(m, k, env)?.into_expr())));
        }
        let Some(k) = to_real(k) else { return Ok(None) };
        let power = with_numbers!(m, m => through_eigenvalues(&m, |z| if z.abs() == 0.0 && k > 0.0 { z } else { z.powc(Cx::real(k)) }, env));
        or_unevaluated(env, power)
    });
}
