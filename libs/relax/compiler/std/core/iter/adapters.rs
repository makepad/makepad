//! Iterator adapters (general path).

use super::{DoubleEndedIterator, ExactSizeIterator, FusedIterator, IntoIterator, Iterator, TrustedRandomAccess, TrustedRandomAccessNoCoerce};
use crate::cmp;
use crate::fmt;
use crate::intrinsics_mem as im;

// ---------------------------------------------------------------- Map

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct Map<I, F> {
    iter: I,
    f: F,
}

impl<I, F> Map<I, F> {
    #[inline(always)]
    pub(crate) const fn new(iter: I, f: F) -> Map<I, F> {
        Map { iter, f }
    }
}

impl<B, I: Iterator, F: FnMut(I::Item) -> B> Iterator for Map<I, F> {
    type Item = B;
    #[inline]
    fn next(&mut self) -> Option<B> {
        match self.iter.next() {
            Some(x) => Some((self.f)(x)),
            None => None,
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
    #[doc(hidden)]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> B {
        // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract
        unsafe { (self.f)(try_get_unchecked(&mut self.iter, idx)) }
    }
}

impl<B, I: DoubleEndedIterator, F: FnMut(I::Item) -> B> DoubleEndedIterator for Map<I, F> {
    fn next_back(&mut self) -> Option<B> {
        match self.iter.next_back() {
            Some(x) => Some((self.f)(x)),
            None => None,
        }
    }
}

impl<B, I: ExactSizeIterator, F: FnMut(I::Item) -> B> ExactSizeIterator for Map<I, F> {}
unsafe impl<B, I: super::TrustedLen, F: FnMut(I::Item) -> B> super::TrustedLen for Map<I, F> {}
impl<B, I: FusedIterator, F: FnMut(I::Item) -> B> FusedIterator for Map<I, F> {}
unsafe impl<I: TrustedRandomAccess, F> TrustedRandomAccess for Map<I, F> {}
unsafe impl<I: TrustedRandomAccessNoCoerce, F> TrustedRandomAccessNoCoerce for Map<I, F> {
    const MAY_HAVE_SIDE_EFFECT: bool = true;
}

// ---------------------------------------------------------------- Filter

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct Filter<I, P> {
    iter: I,
    predicate: P,
}

impl<I, P> Filter<I, P> {
    pub(crate) const fn new(iter: I, predicate: P) -> Filter<I, P> {
        Filter { iter, predicate }
    }
}

impl<I: Iterator, P: FnMut(&I::Item) -> bool> Iterator for Filter<I, P> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        while let Some(x) = self.iter.next() {
            if (self.predicate)(&x) {
                return Some(x);
            }
        }
        None
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.iter.size_hint();
        (0, upper)
    }
    // as core: the predicate's result added up, no branch per item
    #[rustc_inherit_overflow_checks]
    fn count(self) -> usize {
        let Filter { mut iter, mut predicate } = self;
        let mut n = 0;
        while let Some(x) = iter.next() {
            n += predicate(&x) as usize;
        }
        n
    }
}

impl<I: DoubleEndedIterator, P: FnMut(&I::Item) -> bool> DoubleEndedIterator for Filter<I, P> {
    fn next_back(&mut self) -> Option<I::Item> {
        while let Some(x) = self.iter.next_back() {
            if (self.predicate)(&x) {
                return Some(x);
            }
        }
        None
    }
}

impl<I: FusedIterator, P: FnMut(&I::Item) -> bool> FusedIterator for Filter<I, P> {}

// ---------------------------------------------------------------- FilterMap

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct FilterMap<I, F> {
    iter: I,
    f: F,
}

impl<I, F> FilterMap<I, F> {
    pub(crate) const fn new(iter: I, f: F) -> FilterMap<I, F> {
        FilterMap { iter, f }
    }
}

impl<B, I: Iterator, F: FnMut(I::Item) -> Option<B>> Iterator for FilterMap<I, F> {
    type Item = B;
    fn next(&mut self) -> Option<B> {
        while let Some(x) = self.iter.next() {
            if let Some(y) = (self.f)(x) {
                return Some(y);
            }
        }
        None
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.iter.size_hint();
        (0, upper)
    }
}

impl<B, I: DoubleEndedIterator, F: FnMut(I::Item) -> Option<B>> DoubleEndedIterator for FilterMap<I, F> {
    fn next_back(&mut self) -> Option<B> {
        while let Some(x) = self.iter.next_back() {
            if let Some(y) = (self.f)(x) {
                return Some(y);
            }
        }
        None
    }
}

// ---------------------------------------------------------------- Enumerate

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Enumerate<I> {
    iter: I,
    count: usize,
}

impl<I> Enumerate<I> {
    pub(crate) const fn new(iter: I) -> Enumerate<I> {
        Enumerate { iter, count: 0 }
    }
}

impl<I: Iterator> Iterator for Enumerate<I> {
    type Item = (usize, I::Item);
    #[rustc_inherit_overflow_checks]
    #[inline]
    fn next(&mut self) -> Option<(usize, I::Item)> {
        let a = self.iter.next()?;
        let i = self.count;
        self.count += 1;
        Some((i, a))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
    #[rustc_inherit_overflow_checks]
    fn nth(&mut self, n: usize) -> Option<(usize, I::Item)> {
        let a = self.iter.nth(n)?;
        let i = self.count + n;
        self.count = i + 1;
        Some((i, a))
    }
    fn try_fold<Acc, Fold, R>(&mut self, init: Acc, fold: Fold) -> R
    where
        Self: Sized,
        Fold: FnMut(Acc, Self::Item) -> R,
        R: crate::ops::Try<Output = Acc>,
    {
        #[inline]
        fn enumerate<'a, T, Acc, R>(
            count: &'a mut usize,
            mut fold: impl FnMut(Acc, (usize, T)) -> R + 'a,
        ) -> impl FnMut(Acc, T) -> R + 'a {
            #[rustc_inherit_overflow_checks]
            move |acc, item| {
                let acc = fold(acc, (*count, item));
                *count += 1;
                acc
            }
        }

        self.iter.try_fold(init, enumerate(&mut self.count, fold))
    }

    #[inline]
    fn fold<Acc, Fold>(self, init: Acc, fold: Fold) -> Acc
    where
        Fold: FnMut(Acc, Self::Item) -> Acc,
    {
        #[inline]
        fn enumerate<T, Acc>(
            mut count: usize,
            mut fold: impl FnMut(Acc, (usize, T)) -> Acc,
        ) -> impl FnMut(Acc, T) -> Acc {
            #[rustc_inherit_overflow_checks]
            move |acc, item| {
                let acc = fold(acc, (count, item));
                count += 1;
                acc
            }
        }

        self.iter.fold(init, enumerate(self.count, fold))
    }
    // core enumerate.rs: the count goes on by the items the inner iterator advanced
    #[rustc_inherit_overflow_checks]
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        let remaining = self.iter.advance_by(n);
        self.count += match remaining {
            Ok(()) => n,
            Err(rem) => n - rem,
        };
        remaining
    }
    #[doc(hidden)]
    #[rustc_inherit_overflow_checks]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> (usize, I::Item) {
        // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract
        let value = unsafe { try_get_unchecked(&mut self.iter, idx) };
        (self.count + idx, value)
    }
}

impl<I: ExactSizeIterator + DoubleEndedIterator> DoubleEndedIterator for Enumerate<I> {
    fn next_back(&mut self) -> Option<(usize, I::Item)> {
        let a = self.iter.next_back()?;
        let len = self.iter.len();
        Some((self.count + len, a))
    }
}

impl<I: ExactSizeIterator> ExactSizeIterator for Enumerate<I> {}
unsafe impl<I: super::TrustedLen> super::TrustedLen for Enumerate<I> {}
impl<I: FusedIterator> FusedIterator for Enumerate<I> {}
unsafe impl<I: TrustedRandomAccess> TrustedRandomAccess for Enumerate<I> {}
unsafe impl<I: TrustedRandomAccessNoCoerce> TrustedRandomAccessNoCoerce for Enumerate<I> {
    const MAY_HAVE_SIDE_EFFECT: bool = I::MAY_HAVE_SIDE_EFFECT;
}

// ---------------------------------------------------------------- Zip

// Real core's iter/adapters/zip.rs: the general Zip and its specializations for sides that are
// TrustedRandomAccess, which take both sides' items by index (one bound test per pair, no
// Option test of either side). Real core picks the impl by specialization (ZipImpl, SpecFold,
// ZipFmt); Relax's std has none, so each method asks the per-instance intrinsics and runs the
// body of the impl real core would pick. `index`, `len` and `a_len` are only used by the
// TrustedRandomAccess path.
#[derive(Clone)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Zip<A, B> {
    a: A,
    b: B,
    index: usize,
    len: usize,
    a_len: usize,
}

/// Both sides TrustedRandomAccess: real core's `ZipImpl` for `A: TrustedRandomAccess, B:
/// TrustedRandomAccess`.
#[inline]
fn zip_tra<A, B>() -> bool {
    unsafe { im::is_trusted_random_access::<A>() && im::is_trusted_random_access::<B>() }
}

/// Both sides TrustedRandomAccessNoCoerce: the impl real core layers under the one above.
#[inline]
fn zip_tranc<A, B>() -> bool {
    unsafe { im::is_trusted_random_access_no_coerce::<A>() && im::is_trusted_random_access_no_coerce::<B>() }
}

/// `Iterator::__iterator_get_unchecked` of a generic iterator (real core's try_get_unchecked: it
/// panics unless `I: TrustedRandomAccessNoCoerce`).
///
/// # Safety
/// As `Iterator::__iterator_get_unchecked`.
#[inline]
pub(crate) unsafe fn try_get_unchecked<I: Iterator>(it: &mut I, idx: usize) -> I::Item {
    unsafe { it.__iterator_get_unchecked(idx) }
}

impl<A: Iterator, B: Iterator> Zip<A, B> {
    #[inline(always)]
    pub(crate) fn new(a: A, b: B) -> Zip<A, B> {
        if zip_tra::<A, B>() {
            // TrustedRandomAccessNoCoerce::size, which is the lower size hint
            let a_len = a.size_hint().0;
            let len = cmp::min(a_len, b.size_hint().0);
            Zip { a, b, index: 0, len, a_len }
        } else {
            Zip { a, b, index: 0, len: 0, a_len: 0 }
        }
    }

    fn super_nth(&mut self, mut n: usize) -> Option<(A::Item, B::Item)> {
        while let Some(x) = Iterator::next(self) {
            if n == 0 {
                return Some(x);
            }
            n -= 1;
        }
        None
    }

    /// ZipImpl::get_unchecked of TrustedRandomAccessNoCoerce sides: the pair `idx` past `index`.
    ///
    /// # Safety
    /// As `Iterator::__iterator_get_unchecked`.
    #[inline]
    unsafe fn get_unchecked(&mut self, idx: usize) -> (A::Item, B::Item) {
        let idx = self.index + idx;
        unsafe { (try_get_unchecked(&mut self.a, idx), try_get_unchecked(&mut self.b, idx)) }
    }
}

impl<A: Iterator, B: Iterator> Iterator for Zip<A, B> {
    type Item = (A::Item, B::Item);

    #[inline(always)]
    fn next(&mut self) -> Option<(A::Item, B::Item)> {
        if zip_tra::<A, B>() {
            if self.index < self.len {
                let i = self.index;
                // get_unchecked runs code that may panic: the counter moves first, so no index
                // is taken twice (TrustedRandomAccess's contract)
                self.index += 1;
                // SAFETY: i < len, which is at most either side's size
                unsafe { Some((try_get_unchecked(&mut self.a, i), try_get_unchecked(&mut self.b, i))) }
            } else if unsafe { im::may_have_side_effect::<A>() } && self.index < self.a_len {
                let i = self.index;
                // as above, the counters move before code that may panic
                self.index += 1;
                self.len += 1;
                // the general path's side effect: `a` yields one more item before `b` ends it
                // SAFETY: i < a_len, a's size
                unsafe {
                    try_get_unchecked(&mut self.a, i);
                }
                None
            } else {
                None
            }
        } else {
            let x = self.a.next()?;
            let y = self.b.next()?;
            Some((x, y))
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        if zip_tra::<A, B>() {
            let len = self.len - self.index;
            (len, Some(len))
        } else if zip_tranc::<A, B>() {
            let size = cmp::min(self.a.size_hint().0, self.b.size_hint().0);
            (size, Some(size))
        } else {
            let (a_lower, a_upper) = self.a.size_hint();
            let (b_lower, b_upper) = self.b.size_hint();
            let lower = cmp::min(a_lower, b_lower);
            let upper = match (a_upper, b_upper) {
                (Some(x), Some(y)) => Some(cmp::min(x, y)),
                (Some(x), None) => Some(x),
                (None, Some(y)) => Some(y),
                (None, None) => None,
            };
            (lower, upper)
        }
    }

    #[inline]
    fn nth(&mut self, n: usize) -> Option<(A::Item, B::Item)> {
        if zip_tra::<A, B>() {
            let delta = cmp::min(n, self.len - self.index);
            let end = self.index + delta;
            while self.index < end {
                let i = self.index;
                // as in next: the counter moves before code that may panic
                self.index += 1;
                if unsafe { im::may_have_side_effect::<A>() } {
                    // SAFETY: end <= len, so i < len
                    unsafe {
                        try_get_unchecked(&mut self.a, i);
                    }
                }
                if unsafe { im::may_have_side_effect::<B>() } {
                    // SAFETY: as above
                    unsafe {
                        try_get_unchecked(&mut self.b, i);
                    }
                }
            }
            self.super_nth(n - delta)
        } else {
            self.super_nth(n)
        }
    }

    #[inline]
    fn fold<Acc, F: FnMut(Acc, (A::Item, B::Item)) -> Acc>(self, init: Acc, f: F) -> Acc {
        let mut f = f;
        let mut s = self;
        let mut accum = init;
        if zip_tranc::<A, B>() {
            // SAFETY: TrustedRandomAccessNoCoerce sides make the size hint exact; fold consumes
            // the iterator, so no state needs fixing up afterwards
            let len = s.size_hint().0;
            for i in 0..len {
                unsafe {
                    accum = f(accum, s.get_unchecked(i));
                }
            }
        } else if unsafe { im::is_trusted_len::<A>() && im::is_trusted_len::<B>() } {
            // SpecFold for TrustedLen sides: as many pairs as the upper hint, with no end test
            loop {
                let (upper, more) = match s.size_hint().1 {
                    Some(upper) => (upper, false),
                    // TrustedLen: no upper bound means more than usize::MAX items
                    None => (usize::MAX, true),
                };
                for _ in 0..upper {
                    // SAFETY: TrustedLen sides hold at least `upper` items each
                    let pair = unsafe { (s.a.next().unwrap_unchecked(), s.b.next().unwrap_unchecked()) };
                    accum = f(accum, pair);
                }
                if !more {
                    break;
                }
            }
        } else {
            while let Some(x) = s.next() {
                accum = f(accum, x);
            }
        }
        accum
    }

    #[doc(hidden)]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> (A::Item, B::Item) {
        if zip_tranc::<A, B>() {
            // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract
            unsafe { self.get_unchecked(idx) }
        } else {
            crate::panicking::panic_str("Should only be called on TrustedRandomAccess iterators")
        }
    }
}

impl<A, B> DoubleEndedIterator for Zip<A, B>
where
    A: DoubleEndedIterator + ExactSizeIterator,
    B: DoubleEndedIterator + ExactSizeIterator,
{
    #[inline]
    fn next_back(&mut self) -> Option<(A::Item, B::Item)> {
        if zip_tra::<A, B>() {
            let a_effect = unsafe { im::may_have_side_effect::<A>() };
            let b_effect = unsafe { im::may_have_side_effect::<B>() };
            if a_effect || b_effect {
                let sz_a = self.a.size_hint().0;
                let sz_b = self.b.size_hint().0;
                // Trim a and b to the same length, on the first call only: later calls would
                // break the rule on next_back after get_unchecked.
                if sz_a != sz_b {
                    if a_effect && sz_a > self.len {
                        for _ in 0..sz_a - self.len {
                            // next_back may panic: the counter moves first, to keep Zip's
                            // state in step with the side it walks
                            self.a_len -= 1;
                            self.a.next_back();
                        }
                    }
                    let sz_b = self.b.size_hint().0;
                    if b_effect && sz_b > self.len {
                        for _ in 0..sz_b - self.len {
                            self.b.next_back();
                        }
                    }
                }
            }
            if self.index < self.len {
                // as in next: the counters move before code that may panic
                self.len -= 1;
                self.a_len -= 1;
                let i = self.len;
                // SAFETY: i is below the previous len, which is at most either side's size
                unsafe { Some((try_get_unchecked(&mut self.a, i), try_get_unchecked(&mut self.b, i))) }
            } else {
                None
            }
        } else {
            let a_sz = self.a.len();
            let b_sz = self.b.len();
            if a_sz != b_sz {
                // trim a and b to the same length
                if a_sz > b_sz {
                    for _ in 0..a_sz - b_sz {
                        self.a.next_back();
                    }
                } else {
                    for _ in 0..b_sz - a_sz {
                        self.b.next_back();
                    }
                }
            }
            match (self.a.next_back(), self.b.next_back()) {
                (Some(x), Some(y)) => Some((x, y)),
                (None, None) => None,
                _ => crate::panicking::panic_str("internal error: entered unreachable code"),
            }
        }
    }
}

impl<A: ExactSizeIterator, B: ExactSizeIterator> ExactSizeIterator for Zip<A, B> {}
unsafe impl<A: super::TrustedLen, B: super::TrustedLen> super::TrustedLen for Zip<A, B> {}
impl<A: FusedIterator, B: FusedIterator> FusedIterator for Zip<A, B> {}
unsafe impl<A: TrustedRandomAccess, B: TrustedRandomAccess> TrustedRandomAccess for Zip<A, B> {}
unsafe impl<A: TrustedRandomAccessNoCoerce, B: TrustedRandomAccessNoCoerce> TrustedRandomAccessNoCoerce for Zip<A, B> {
    const MAY_HAVE_SIDE_EFFECT: bool = A::MAY_HAVE_SIDE_EFFECT || B::MAY_HAVE_SIDE_EFFECT;
}

// real core's ZipFmt: the sides of an indexed Zip do not show its position, so it prints none
impl<A: fmt::Debug, B: fmt::Debug> fmt::Debug for Zip<A, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if zip_tranc::<A, B>() {
            f.debug_struct("Zip").finish()
        } else {
            f.debug_struct("Zip").field("a", &self.a).field("b", &self.b).finish()
        }
    }
}

// ---------------------------------------------------------------- Rev

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Rev<I> {
    iter: I,
}

impl<I> Rev<I> {
    pub(crate) const fn new(iter: I) -> Rev<I> {
        Rev { iter }
    }
}

impl<I: DoubleEndedIterator> Iterator for Rev<I> {
    type Item = I::Item;
    #[inline]
    fn next(&mut self) -> Option<I::Item> {
        self.iter.next_back()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
    fn nth(&mut self, n: usize) -> Option<I::Item> {
        self.iter.nth_back(n)
    }
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        self.iter.advance_back_by(n)
    }
}

impl<I: DoubleEndedIterator> DoubleEndedIterator for Rev<I> {
    fn next_back(&mut self) -> Option<I::Item> {
        self.iter.next()
    }
    fn nth_back(&mut self, n: usize) -> Option<I::Item> {
        self.iter.nth(n)
    }
    fn advance_back_by(&mut self, n: usize) -> Result<(), usize> {
        self.iter.advance_by(n)
    }
}

impl<I: DoubleEndedIterator + ExactSizeIterator> ExactSizeIterator for Rev<I> {}
unsafe impl<I: super::TrustedLen + DoubleEndedIterator> super::TrustedLen for Rev<I> {}
impl<I: DoubleEndedIterator + FusedIterator> FusedIterator for Rev<I> {}

// ---------------------------------------------------------------- Take / Skip

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Take<I> {
    iter: I,
    n: usize,
}

impl<I> Take<I> {
    #[inline(always)]
    pub(crate) const fn new(iter: I, n: usize) -> Take<I> {
        Take { iter, n }
    }
}

impl<I: Iterator> Iterator for Take<I> {
    type Item = I::Item;
    #[inline(always)]
    fn next(&mut self) -> Option<I::Item> {
        if self.n != 0 {
            self.n -= 1;
            self.iter.next()
        } else {
            None
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.n == 0 {
            return (0, Some(0));
        }
        let (lower, upper) = self.iter.size_hint();
        let lower = if lower < self.n { lower } else { self.n };
        let upper = match upper {
            Some(x) if x < self.n => Some(x),
            _ => Some(self.n),
        };
        (lower, upper)
    }
    fn nth(&mut self, n: usize) -> Option<I::Item> {
        if self.n > n {
            self.n -= n + 1;
            self.iter.nth(n)
        } else {
            if self.n > 0 {
                self.iter.nth(self.n - 1);
                self.n = 0;
            }
            None
        }
    }
    // core take.rs: at most the items left to take, in one advance_by of the inner iterator
    #[rustc_inherit_overflow_checks]
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        let min = if self.n < n { self.n } else { n };
        let rem = match self.iter.advance_by(min) {
            Ok(()) => 0,
            Err(rem) => rem,
        };
        let advanced = min - rem;
        self.n -= advanced;
        if advanced < n { Err(n - advanced) } else { Ok(()) }
    }
}

impl<I: DoubleEndedIterator + ExactSizeIterator> DoubleEndedIterator for Take<I> {
    fn next_back(&mut self) -> Option<I::Item> {
        if self.n == 0 {
            return None;
        }
        let n = self.n;
        self.n -= 1;
        let skip = self.iter.len().saturating_sub(n);
        self.iter.nth_back(skip)
    }
    #[rustc_inherit_overflow_checks]
    fn advance_back_by(&mut self, n: usize) -> Result<(), usize> {
        // The amount by which the inner iterator needs to be shortened for it to be
        // at most as long as the take() amount.
        let trim_inner = self.iter.len().saturating_sub(self.n);
        // The amount we need to advance inner to fulfill the caller's request.
        // take(), advance_by() and len() all can be at most usize, so we don't have to worry
        // about having to advance more than usize::MAX here.
        let advance_by = trim_inner.saturating_add(n);

        let remainder = match self.iter.advance_back_by(advance_by) {
            Ok(()) => 0,
            Err(rem) => rem,
        };
        let advanced_by_inner = advance_by - remainder;
        let advanced_by = advanced_by_inner - trim_inner;
        self.n -= advanced_by;
        if n == advanced_by { Ok(()) } else { Err(n - advanced_by) }
    }
}

impl<I: ExactSizeIterator> ExactSizeIterator for Take<I> {}
unsafe impl<I: super::TrustedLen> super::TrustedLen for Take<I> {}
impl<I: FusedIterator> FusedIterator for Take<I> {}

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Skip<I> {
    iter: I,
    n: usize,
}

impl<I> Skip<I> {
    pub(crate) const fn new(iter: I, n: usize) -> Skip<I> {
        Skip { iter, n }
    }
}

impl<I: Iterator> Iterator for Skip<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        if self.n > 0 {
            let n = self.n;
            self.n = 0;
            self.iter.nth(n)
        } else {
            self.iter.next()
        }
    }
    // core skip.rs: the skip and `n` go to the inner iterator as one nth (O(1) on a slice); the
    // default took `n` steps, so a `step_by` over a `skip` of a slice was quadratic
    fn nth(&mut self, n: usize) -> Option<I::Item> {
        let skip = crate::mem::take(&mut self.n);
        let n = match skip.checked_add(n) {
            Some(nth) => nth,
            None => {
                // more than usize::MAX items: the skip first, as an nth of its own (skip > 0 here)
                self.iter.nth(skip - 1)?;
                n
            }
        };
        self.iter.nth(n)
    }
    // core skip.rs: the skip and `n` in one advance_by of the inner iterator (their sum saturates:
    // the rest of `n` then goes in a second); a skip the inner iterator did not reach stays
    #[rustc_inherit_overflow_checks]
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        let mut n = n;
        let skip_inner = self.n;
        let skip_and_advance = skip_inner.saturating_add(n);
        let remainder = match self.iter.advance_by(skip_and_advance) {
            Ok(()) => 0,
            Err(r) => r,
        };
        let advanced_inner = skip_and_advance - remainder;
        n -= advanced_inner.saturating_sub(skip_inner);
        self.n = self.n.saturating_sub(advanced_inner);
        if remainder == 0 && n > 0 {
            n = match self.iter.advance_by(n) {
                Ok(()) => 0,
                Err(r) => r,
            };
        }
        if n == 0 { Ok(()) } else { Err(n) }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (lower, upper) = self.iter.size_hint();
        let lower = lower.saturating_sub(self.n);
        let upper = match upper {
            Some(x) => Some(x.saturating_sub(self.n)),
            None => None,
        };
        (lower, upper)
    }
    #[doc(hidden)]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> I::Item {
        // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract. Index 0 is taken
        // first and only once, and only when the inner iterator holds more than `n` items: the
        // skipped prefix goes then, with the side effects the general path's nth would have
        unsafe {
            if im::may_have_side_effect::<I>() && idx == 0 {
                for skipped in 0..self.n {
                    crate::mem::drop(try_get_unchecked(&mut self.iter, skipped));
                }
            }
            try_get_unchecked(&mut self.iter, idx + self.n)
        }
    }
}

impl<I: DoubleEndedIterator + ExactSizeIterator> DoubleEndedIterator for Skip<I> {
    fn next_back(&mut self) -> Option<I::Item> {
        if self.len() > 0 {
            self.iter.next_back()
        } else {
            None
        }
    }
}

impl<I: ExactSizeIterator> ExactSizeIterator for Skip<I> {}
impl<I: FusedIterator> FusedIterator for Skip<I> {}
unsafe impl<I: TrustedRandomAccess> TrustedRandomAccess for Skip<I> {}
unsafe impl<I: TrustedRandomAccessNoCoerce> TrustedRandomAccessNoCoerce for Skip<I> {
    const MAY_HAVE_SIDE_EFFECT: bool = I::MAY_HAVE_SIDE_EFFECT;
}

// ---------------------------------------------------------------- StepBy

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone, Debug)]
pub struct StepBy<I> {
    iter: I,
    step_minus_one: usize,
    first_take: bool,
}

impl<I> StepBy<I> {
    pub(crate) fn new(iter: I, step: usize) -> StepBy<I> {
        if step == 0 {
            crate::panicking::panic_str("assertion failed: step != 0");
        }
        StepBy { iter, step_minus_one: step - 1, first_take: true }
    }
}

impl<I: Iterator> Iterator for StepBy<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        let step = if self.first_take { 0 } else { self.step_minus_one };
        self.first_take = false;
        self.iter.nth(step)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let step = self.step_minus_one + 1;
        let (lower, upper) = self.iter.size_hint();
        if self.first_take {
            let f = |n: usize| if n == 0 { 0 } else { 1 + (n - 1) / step };
            (f(lower), upper.map(f))
        } else {
            let f = |n: usize| n / step;
            (f(lower), upper.map(f))
        }
    }
    // core step_by.rs spec_nth: the `n` steps go to the inner iterator as one nth (O(1) on a
    // slice), in several when `n` times the step overflows
    fn nth(&mut self, mut n: usize) -> Option<I::Item> {
        if self.first_take {
            self.first_take = false;
            let first = self.iter.next();
            if n == 0 {
                return first;
            }
            n -= 1;
        }
        // n and the step are counts from here: one more than the indices nth takes
        let mut step = self.step_minus_one + 1;
        if n == usize::MAX {
            self.iter.nth(step - 1);
        } else {
            n += 1;
        }
        loop {
            if let Some(m) = n.checked_mul(step) {
                return self.iter.nth(m - 1);
            }
            let div_n = usize::MAX / n;
            let div_step = usize::MAX / step;
            let nth_n = div_n * n;
            let nth_step = div_step * step;
            let nth = if nth_n > nth_step {
                step -= div_n;
                nth_n
            } else {
                n -= div_step;
                nth_step
            };
            self.iter.nth(nth - 1);
        }
    }
}

impl<I: ExactSizeIterator> ExactSizeIterator for StepBy<I> {}

impl<I: ExactSizeIterator> StepBy<I> {
    /// How many elements of `iter` to skip from the back to reach the last one this yields (core
    /// step_by.rs next_back_index).
    fn next_back_index(&self) -> usize {
        let rem = self.iter.len() % (self.step_minus_one + 1);
        if self.first_take {
            if rem == 0 { self.step_minus_one } else { rem - 1 }
        } else {
            rem
        }
    }
}

impl<I: DoubleEndedIterator + ExactSizeIterator> DoubleEndedIterator for StepBy<I> {
    fn next_back(&mut self) -> Option<I::Item> {
        self.iter.nth_back(self.next_back_index())
    }
    fn nth_back(&mut self, n: usize) -> Option<I::Item> {
        // an out-of-range `n` saturates: `iter.nth_back(usize::MAX)` is past the end of any
        // exact-size iterator
        let n = n.saturating_mul(self.step_minus_one + 1).saturating_add(self.next_back_index());
        self.iter.nth_back(n)
    }
}

// ---------------------------------------------------------------- Chain

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Chain<A, B> {
    a: Option<A>,
    b: Option<B>,
}

impl<A, B> Chain<A, B> {
    pub(crate) const fn new(a: A, b: B) -> Chain<A, B> {
        Chain { a: Some(a), b: Some(b) }
    }
}

impl<A: Iterator, B: Iterator<Item = A::Item>> Iterator for Chain<A, B> {
    type Item = A::Item;
    #[inline]
    fn next(&mut self) -> Option<A::Item> {
        if let Some(a) = &mut self.a {
            match a.next() {
                None => self.a = None,
                item => return item,
            }
        }
        match &mut self.b {
            Some(b) => b.next(),
            None => None,
        }
    }
    #[rustc_inherit_overflow_checks]
    fn count(self) -> usize {
        let a_count = match self.a {
            Some(a) => a.count(),
            None => 0,
        };
        let b_count = match self.b {
            Some(b) => b.count(),
            None => 0,
        };
        a_count + b_count
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (al, au) = match &self.a {
            Some(a) => a.size_hint(),
            None => (0, Some(0)),
        };
        let (bl, bu) = match &self.b {
            Some(b) => b.size_hint(),
            None => (0, Some(0)),
        };
        let lower = al.saturating_add(bl);
        let upper = match (au, bu) {
            (Some(x), Some(y)) => x.checked_add(y),
            _ => None,
        };
        (lower, upper)
    }
    // core chain.rs: `a` advances as far as it goes, the rest goes to `b` (which is not fused)
    fn advance_by(&mut self, mut n: usize) -> Result<(), usize> {
        if let Some(a) = &mut self.a {
            n = match a.advance_by(n) {
                Ok(()) => return Ok(()),
                Err(k) => k,
            };
            self.a = None;
        }
        match &mut self.b {
            Some(b) => b.advance_by(n),
            None => if n == 0 { Ok(()) } else { Err(n) },
        }
    }
    // core chain.rs: `a` advances by `n` in one advance_by (O(1) on a slice), the rest is `b`'s nth
    fn nth(&mut self, mut n: usize) -> Option<A::Item> {
        if let Some(a) = &mut self.a {
            n = match a.advance_by(n) {
                Ok(()) => match a.next() {
                    None => 0,
                    x => return x,
                },
                Err(k) => k,
            };
            self.a = None;
        }
        match &mut self.b {
            Some(b) => b.nth(n),
            None => None,
        }
    }
}

impl<A: DoubleEndedIterator, B: DoubleEndedIterator<Item = A::Item>> DoubleEndedIterator for Chain<A, B> {
    fn next_back(&mut self) -> Option<A::Item> {
        if let Some(b) = &mut self.b {
            match b.next_back() {
                None => self.b = None,
                item => return item,
            }
        }
        match &mut self.a {
            Some(a) => a.next_back(),
            None => None,
        }
    }
    // core chain.rs: advance_by and nth mirrored, `b` first
    fn advance_back_by(&mut self, mut n: usize) -> Result<(), usize> {
        if let Some(b) = &mut self.b {
            n = match b.advance_back_by(n) {
                Ok(()) => return Ok(()),
                Err(k) => k,
            };
            self.b = None;
        }
        match &mut self.a {
            Some(a) => a.advance_back_by(n),
            None => if n == 0 { Ok(()) } else { Err(n) },
        }
    }
    fn nth_back(&mut self, mut n: usize) -> Option<A::Item> {
        if let Some(b) = &mut self.b {
            n = match b.advance_back_by(n) {
                Ok(()) => match b.next_back() {
                    None => 0,
                    x => return x,
                },
                Err(k) => k,
            };
            self.b = None;
        }
        match &mut self.a {
            Some(a) => a.nth_back(n),
            None => None,
        }
    }
}

impl<A: FusedIterator, B: FusedIterator<Item = A::Item>> FusedIterator for Chain<A, B> {}
unsafe impl<A: super::TrustedLen, B: super::TrustedLen<Item = A::Item>> super::TrustedLen for Chain<A, B> {}

// ---------------------------------------------------------------- Cloned / Copied

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone, Debug)]
pub struct Cloned<I> {
    it: I,
}

impl<I> Cloned<I> {
    pub(crate) const fn new(it: I) -> Cloned<I> {
        Cloned { it }
    }
}

impl<'a, T: 'a + Clone, I: Iterator<Item = &'a T>> Iterator for Cloned<I> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.it.next().cloned()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.it.size_hint()
    }
    #[doc(hidden)]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> T {
        // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract
        unsafe { try_get_unchecked(&mut self.it, idx).clone() }
    }
}

impl<'a, T: 'a + Clone, I: DoubleEndedIterator<Item = &'a T>> DoubleEndedIterator for Cloned<I> {
    fn next_back(&mut self) -> Option<T> {
        self.it.next_back().cloned()
    }
}

impl<'a, T: 'a + Clone, I: ExactSizeIterator<Item = &'a T>> ExactSizeIterator for Cloned<I> {}
unsafe impl<'a, T: 'a + Clone, I: super::TrustedLen<Item = &'a T>> super::TrustedLen for Cloned<I> {}
unsafe impl<I: TrustedRandomAccess> TrustedRandomAccess for Cloned<I> {}
unsafe impl<I: TrustedRandomAccessNoCoerce> TrustedRandomAccessNoCoerce for Cloned<I> {
    const MAY_HAVE_SIDE_EFFECT: bool = true;
}

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone, Debug)]
pub struct Copied<I> {
    it: I,
}

impl<I> Copied<I> {
    pub(crate) const fn new(it: I) -> Copied<I> {
        Copied { it }
    }
}

impl<'a, T: 'a + Copy, I: Iterator<Item = &'a T>> Iterator for Copied<I> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.it.next().copied()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.it.size_hint()
    }
    fn nth(&mut self, n: usize) -> Option<T> {
        self.it.nth(n).copied()
    }
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        self.it.advance_by(n)
    }
    #[doc(hidden)]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> T {
        // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract
        unsafe { *try_get_unchecked(&mut self.it, idx) }
    }
}

impl<'a, T: 'a + Copy, I: DoubleEndedIterator<Item = &'a T>> DoubleEndedIterator for Copied<I> {
    fn next_back(&mut self) -> Option<T> {
        self.it.next_back().copied()
    }
    fn advance_back_by(&mut self, n: usize) -> Result<(), usize> {
        self.it.advance_back_by(n)
    }
}

impl<'a, T: 'a + Copy, I: ExactSizeIterator<Item = &'a T>> ExactSizeIterator for Copied<I> {}
unsafe impl<'a, T: 'a + Copy, I: super::TrustedLen<Item = &'a T>> super::TrustedLen for Copied<I> {}
unsafe impl<I: TrustedRandomAccess> TrustedRandomAccess for Copied<I> {}
unsafe impl<I: TrustedRandomAccessNoCoerce> TrustedRandomAccessNoCoerce for Copied<I> {
    const MAY_HAVE_SIDE_EFFECT: bool = I::MAY_HAVE_SIDE_EFFECT;
}

// ---------------------------------------------------------------- Peekable

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Peekable<I: Iterator> {
    iter: I,
    /// Some(None) = peeked the end
    peeked: Option<Option<I::Item>>,
}

impl<I: Iterator> Peekable<I> {
    pub(crate) const fn new(iter: I) -> Peekable<I> {
        Peekable { iter, peeked: None }
    }
    pub fn peek(&mut self) -> Option<&I::Item> {
        if self.peeked.is_none() {
            self.peeked = Some(self.iter.next());
        }
        match &self.peeked {
            Some(Some(v)) => Some(v),
            _ => None,
        }
    }
    pub fn peek_mut(&mut self) -> Option<&mut I::Item> {
        if self.peeked.is_none() {
            self.peeked = Some(self.iter.next());
        }
        match &mut self.peeked {
            Some(Some(v)) => Some(v),
            _ => None,
        }
    }
    pub fn next_if<F: FnOnce(&I::Item) -> bool>(&mut self, func: F) -> Option<I::Item> {
        let next = match self.peeked.take() {
            Some(v) => v,
            None => self.iter.next(),
        };
        match next {
            Some(matched) => {
                if func(&matched) {
                    Some(matched)
                } else {
                    self.peeked = Some(Some(matched));
                    None
                }
            }
            None => {
                self.peeked = Some(None);
                None
            }
        }
    }
    /// rustc 1.94.0 (peekable_next_if_map): consumes the mapped value or puts the returned item back.
    pub fn next_if_map<R>(&mut self, f: impl FnOnce(I::Item) -> Result<R, I::Item>) -> Option<R> {
        let unpeek = if let Some(item) = self.next() {
            match f(item) {
                Ok(result) => return Some(result),
                Err(item) => Some(item),
            }
        } else {
            None
        };
        self.peeked = Some(unpeek);
        None
    }
    /// rustc 1.94.0 (peekable_next_if_map): consumes the mapped value or retains the modified item.
    pub fn next_if_map_mut<R>(&mut self, f: impl FnOnce(&mut I::Item) -> Option<R>) -> Option<R> {
        let unpeek = if let Some(mut item) = self.next() {
            match f(&mut item) {
                Some(result) => return Some(result),
                None => Some(item),
            }
        } else {
            None
        };
        self.peeked = Some(unpeek);
        None
    }
    pub fn next_if_eq<T: ?Sized>(&mut self, expected: &T) -> Option<I::Item>
    where
        I::Item: PartialEq<T>,
    {
        self.next_if(|next| next == expected)
    }
}

impl<I: Iterator> Iterator for Peekable<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        match self.peeked.take() {
            Some(v) => v,
            None => self.iter.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let peek_len = match self.peeked {
            Some(None) => return (0, Some(0)),
            Some(Some(_)) => 1,
            None => 0,
        };
        let (lo, hi) = self.iter.size_hint();
        let lo = lo.saturating_add(peek_len);
        let hi = match hi {
            Some(x) => x.checked_add(peek_len),
            None => None,
        };
        (lo, hi)
    }
    #[rustc_inherit_overflow_checks]
    fn count(self) -> usize {
        match self.peeked {
            Some(None) => 0,
            Some(Some(_)) => 1 + self.iter.count(),
            None => self.iter.count(),
        }
    }
    // core peekable.rs: the peeked item is the first, the rest one nth of the inner iterator
    fn nth(&mut self, n: usize) -> Option<I::Item> {
        match self.peeked.take() {
            Some(None) => None,
            Some(v @ Some(_)) if n == 0 => v,
            Some(Some(_)) => self.iter.nth(n - 1),
            None => self.iter.nth(n),
        }
    }
    fn last(self) -> Option<I::Item> {
        let peek_opt = match self.peeked {
            Some(None) => return None,
            Some(v) => v,
            None => None,
        };
        match self.iter.last() {
            Some(x) => Some(x),
            None => peek_opt,
        }
    }
}

impl<I: DoubleEndedIterator> DoubleEndedIterator for Peekable<I> {
    fn next_back(&mut self) -> Option<I::Item> {
        match &mut self.peeked {
            Some(None) => None,
            Some(Some(_)) => match self.iter.next_back() {
                Some(x) => Some(x),
                None => match self.peeked.take() {
                    Some(v) => v,
                    None => None,
                },
            },
            None => self.iter.next_back(),
        }
    }
}

impl<I: ExactSizeIterator> ExactSizeIterator for Peekable<I> {}
impl<I: FusedIterator> FusedIterator for Peekable<I> {}

// ---------------------------------------------------------------- SkipWhile / TakeWhile / MapWhile

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct SkipWhile<I, P> {
    iter: I,
    flag: bool,
    predicate: P,
}

impl<I, P> SkipWhile<I, P> {
    pub(crate) const fn new(iter: I, predicate: P) -> SkipWhile<I, P> {
        SkipWhile { iter, flag: false, predicate }
    }
}

impl<I: Iterator, P: FnMut(&I::Item) -> bool> Iterator for SkipWhile<I, P> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        while let Some(x) = self.iter.next() {
            if self.flag || !(self.predicate)(&x) {
                self.flag = true;
                return Some(x);
            }
        }
        None
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.iter.size_hint();
        (0, upper)
    }
}

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct TakeWhile<I, P> {
    iter: I,
    flag: bool,
    predicate: P,
}

impl<I, P> TakeWhile<I, P> {
    pub(crate) const fn new(iter: I, predicate: P) -> TakeWhile<I, P> {
        TakeWhile { iter, flag: false, predicate }
    }
}

impl<I: Iterator, P: FnMut(&I::Item) -> bool> Iterator for TakeWhile<I, P> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        if self.flag {
            return None;
        }
        let x = self.iter.next()?;
        if (self.predicate)(&x) {
            Some(x)
        } else {
            self.flag = true;
            None
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.flag {
            (0, Some(0))
        } else {
            let (_, upper) = self.iter.size_hint();
            (0, upper)
        }
    }
}

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct MapWhile<I, P> {
    iter: I,
    predicate: P,
}

impl<I, P> MapWhile<I, P> {
    pub(crate) const fn new(iter: I, predicate: P) -> MapWhile<I, P> {
        MapWhile { iter, predicate }
    }
}

impl<B, I: Iterator, P: FnMut(I::Item) -> Option<B>> Iterator for MapWhile<I, P> {
    type Item = B;
    fn next(&mut self) -> Option<B> {
        let x = self.iter.next()?;
        (self.predicate)(x)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.iter.size_hint();
        (0, upper)
    }
}

// ---------------------------------------------------------------- Scan

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct Scan<I, St, F> {
    iter: I,
    f: F,
    state: St,
}

impl<I, St, F> Scan<I, St, F> {
    pub(crate) const fn new(iter: I, state: St, f: F) -> Scan<I, St, F> {
        Scan { iter, f, state }
    }
}

impl<B, I: Iterator, St, F: FnMut(&mut St, I::Item) -> Option<B>> Iterator for Scan<I, St, F> {
    type Item = B;
    fn next(&mut self) -> Option<B> {
        let a = self.iter.next()?;
        (self.f)(&mut self.state, a)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.iter.size_hint();
        (0, upper)
    }
}

// ---------------------------------------------------------------- FlatMap / Flatten

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct FlatMap<I, U: IntoIterator, F> {
    iter: Fuse<Map<I, F>>,
    front: Option<U::IntoIter>,
    back: Option<U::IntoIter>,
}

impl<I: Iterator, U: IntoIterator, F: FnMut(I::Item) -> U> FlatMap<I, U, F> {
    pub(crate) fn new(iter: I, f: F) -> FlatMap<I, U, F> {
        FlatMap { iter: Fuse::new(Map::new(iter, f)), front: None, back: None }
    }
}

impl<I: Clone, U: IntoIterator, F: Clone> Clone for FlatMap<I, U, F>
where
    U::IntoIter: Clone,
{
    fn clone(&self) -> FlatMap<I, U, F> {
        FlatMap { iter: self.iter.clone(), front: self.front.clone(), back: self.back.clone() }
    }
}

impl<I: Iterator, U: IntoIterator, F: FnMut(I::Item) -> U> Iterator for FlatMap<I, U, F> {
    type Item = U::Item;
    fn next(&mut self) -> Option<U::Item> {
        loop {
            if let Some(inner) = &mut self.front {
                match inner.next() {
                    None => self.front = None,
                    item => return item,
                }
            }
            match self.iter.next() {
                Some(next) => self.front = Some(next.into_iter()),
                None => {
                    return match &mut self.back {
                        Some(b) => {
                            let r = b.next();
                            if r.is_none() {
                                self.back = None;
                            }
                            r
                        }
                        None => None,
                    }
                }
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (flo, fhi) = match &self.front {
            Some(f) => f.size_hint(),
            None => (0, Some(0)),
        };
        let (blo, bhi) = match &self.back {
            Some(b) => b.size_hint(),
            None => (0, Some(0)),
        };
        let lo = flo.saturating_add(blo);
        match (self.iter.size_hint(), fhi, bhi) {
            ((0, Some(0)), Some(a), Some(b)) => (lo, a.checked_add(b)),
            _ => (lo, None),
        }
    }
}

impl<I: DoubleEndedIterator, U: IntoIterator, F: FnMut(I::Item) -> U> DoubleEndedIterator for FlatMap<I, U, F>
where
    U::IntoIter: DoubleEndedIterator,
{
    fn next_back(&mut self) -> Option<U::Item> {
        loop {
            if let Some(inner) = &mut self.back {
                match inner.next_back() {
                    None => self.back = None,
                    item => return item,
                }
            }
            match self.iter.next_back() {
                Some(next) => self.back = Some(next.into_iter()),
                None => {
                    return match &mut self.front {
                        Some(f) => {
                            let r = f.next_back();
                            if r.is_none() {
                                self.front = None;
                            }
                            r
                        }
                        None => None,
                    }
                }
            }
        }
    }
}

impl<I: Iterator, U: IntoIterator, F: FnMut(I::Item) -> U> FusedIterator for FlatMap<I, U, F> {}

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Flatten<I: Iterator>
where
    I::Item: IntoIterator,
{
    iter: Fuse<I>,
    front: Option<<I::Item as IntoIterator>::IntoIter>,
    back: Option<<I::Item as IntoIterator>::IntoIter>,
}

impl<I: Iterator> Flatten<I>
where
    I::Item: IntoIterator,
{
    pub(crate) fn new(iter: I) -> Flatten<I> {
        Flatten { iter: Fuse::new(iter), front: None, back: None }
    }
}

impl<I: Iterator + Clone> Clone for Flatten<I>
where
    I::Item: IntoIterator,
    <I::Item as IntoIterator>::IntoIter: Clone,
{
    fn clone(&self) -> Flatten<I> {
        Flatten { iter: self.iter.clone(), front: self.front.clone(), back: self.back.clone() }
    }
}

impl<I: Iterator> Iterator for Flatten<I>
where
    I::Item: IntoIterator,
{
    type Item = <I::Item as IntoIterator>::Item;
    fn next(&mut self) -> Option<<I::Item as IntoIterator>::Item> {
        loop {
            if let Some(inner) = &mut self.front {
                match inner.next() {
                    None => self.front = None,
                    item => return item,
                }
            }
            match self.iter.next() {
                Some(next) => self.front = Some(next.into_iter()),
                None => {
                    return match &mut self.back {
                        Some(b) => {
                            let r = b.next();
                            if r.is_none() {
                                self.back = None;
                            }
                            r
                        }
                        None => None,
                    }
                }
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let (flo, fhi) = match &self.front {
            Some(f) => f.size_hint(),
            None => (0, Some(0)),
        };
        let (blo, bhi) = match &self.back {
            Some(b) => b.size_hint(),
            None => (0, Some(0)),
        };
        let lo = flo.saturating_add(blo);
        match (self.iter.size_hint(), fhi, bhi) {
            ((0, Some(0)), Some(a), Some(b)) => (lo, a.checked_add(b)),
            _ => (lo, None),
        }
    }
}

impl<I: DoubleEndedIterator> DoubleEndedIterator for Flatten<I>
where
    I::Item: IntoIterator,
    <I::Item as IntoIterator>::IntoIter: DoubleEndedIterator,
{
    fn next_back(&mut self) -> Option<<I::Item as IntoIterator>::Item> {
        loop {
            if let Some(inner) = &mut self.back {
                match inner.next_back() {
                    None => self.back = None,
                    item => return item,
                }
            }
            match self.iter.next_back() {
                Some(next) => self.back = Some(next.into_iter()),
                None => {
                    return match &mut self.front {
                        Some(f) => {
                            let r = f.next_back();
                            if r.is_none() {
                                self.front = None;
                            }
                            r
                        }
                        None => None,
                    }
                }
            }
        }
    }
}

impl<I: Iterator> FusedIterator for Flatten<I> where I::Item: IntoIterator {}

// ---------------------------------------------------------------- Fuse / Inspect / Cycle

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Fuse<I> {
    iter: Option<I>,
}

impl<I> Fuse<I> {
    pub(crate) const fn new(iter: I) -> Fuse<I> {
        Fuse { iter: Some(iter) }
    }
}

impl<I: Iterator> Iterator for Fuse<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        match &mut self.iter {
            Some(it) => match it.next() {
                None => {
                    self.iter = None;
                    None
                }
                item => item,
            },
            None => None,
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.iter {
            Some(it) => it.size_hint(),
            None => (0, Some(0)),
        }
    }
    // core fuse.rs: one nth of the inner iterator (O(1) on a slice), not `n` nexts; a None fuses
    fn nth(&mut self, n: usize) -> Option<I::Item> {
        match &mut self.iter {
            Some(it) => match it.nth(n) {
                None => {
                    self.iter = None;
                    None
                }
                item => item,
            },
            None => None,
        }
    }
    // one advance_by of the inner iterator; one that ran out (it returned None) fuses, as core's
    // default advance_by through `next` does
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        match &mut self.iter {
            Some(it) => match it.advance_by(n) {
                Ok(()) => Ok(()),
                Err(k) => {
                    self.iter = None;
                    Err(k)
                }
            },
            None => if n == 0 { Ok(()) } else { Err(n) },
        }
    }
    #[doc(hidden)]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> I::Item {
        match &mut self.iter {
            // SAFETY: the caller keeps Iterator::__iterator_get_unchecked's contract
            Some(it) => unsafe { try_get_unchecked(it, idx) },
            // SAFETY: the caller says there is an item at `idx`, so the iterator is not exhausted
            None => unsafe { crate::hint::unreachable_unchecked() },
        }
    }
}

impl<I: DoubleEndedIterator> DoubleEndedIterator for Fuse<I> {
    fn next_back(&mut self) -> Option<I::Item> {
        match &mut self.iter {
            Some(it) => match it.next_back() {
                None => {
                    self.iter = None;
                    None
                }
                item => item,
            },
            None => None,
        }
    }
}

impl<I: ExactSizeIterator> ExactSizeIterator for Fuse<I> {}
impl<I: Iterator> FusedIterator for Fuse<I> {}
unsafe impl<I: TrustedRandomAccess> TrustedRandomAccess for Fuse<I> {}
unsafe impl<I: TrustedRandomAccessNoCoerce> TrustedRandomAccessNoCoerce for Fuse<I> {
    const MAY_HAVE_SIDE_EFFECT: bool = I::MAY_HAVE_SIDE_EFFECT;
}

#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Clone)]
pub struct Inspect<I, F> {
    iter: I,
    f: F,
}

impl<I, F> Inspect<I, F> {
    pub(crate) const fn new(iter: I, f: F) -> Inspect<I, F> {
        Inspect { iter, f }
    }
}

impl<I: Iterator, F: FnMut(&I::Item)> Iterator for Inspect<I, F> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        let x = self.iter.next()?;
        (self.f)(&x);
        Some(x)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl<I: DoubleEndedIterator, F: FnMut(&I::Item)> DoubleEndedIterator for Inspect<I, F> {
    fn next_back(&mut self) -> Option<I::Item> {
        let x = self.iter.next_back()?;
        (self.f)(&x);
        Some(x)
    }
}

impl<I: ExactSizeIterator, F: FnMut(&I::Item)> ExactSizeIterator for Inspect<I, F> {}
impl<I: FusedIterator, F: FnMut(&I::Item)> FusedIterator for Inspect<I, F> {}

#[derive(Clone, Debug)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Cycle<I> {
    orig: I,
    iter: I,
}

impl<I: Clone> Cycle<I> {
    pub(crate) fn new(iter: I) -> Cycle<I> {
        Cycle { orig: iter.clone(), iter }
    }
}

impl<I: Clone + Iterator> Iterator for Cycle<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        match self.iter.next() {
            None => {
                self.iter = self.orig.clone();
                self.iter.next()
            }
            y => y,
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self.orig.size_hint() {
            (0, Some(0)) => (0, Some(0)),
            (0, _) => (0, None),
            _ => (usize::MAX, None),
        }
    }
    #[rustc_inherit_overflow_checks]
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        let mut n = match self.iter.advance_by(n) {
            Ok(()) => return Ok(()),
            Err(rem) => rem,
        };

        while n > 0 {
            self.iter = self.orig.clone();
            n = match self.iter.advance_by(n) {
                Ok(()) => return Ok(()),
                e @ Err(rem) if rem == n => return e,
                Err(rem) => rem,
            };
        }

        Ok(())
    }
}

// ---------------------------------------------------------------- Debug (real core: closures are not shown)

impl<I: fmt::Debug, F> fmt::Debug for Map<I, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Map").field("iter", &self.iter).finish()
    }
}
impl<I: fmt::Debug, P> fmt::Debug for Filter<I, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Filter").field("iter", &self.iter).finish()
    }
}
impl<I: fmt::Debug, F> fmt::Debug for FilterMap<I, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterMap").field("iter", &self.iter).finish()
    }
}
impl<I: fmt::Debug, P> fmt::Debug for SkipWhile<I, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkipWhile").field("iter", &self.iter).field("flag", &self.flag).finish()
    }
}
impl<I: fmt::Debug, P> fmt::Debug for TakeWhile<I, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TakeWhile").field("iter", &self.iter).field("flag", &self.flag).finish()
    }
}
impl<I: fmt::Debug, P> fmt::Debug for MapWhile<I, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MapWhile").field("iter", &self.iter).finish()
    }
}
impl<I: fmt::Debug, St: fmt::Debug, F> fmt::Debug for Scan<I, St, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scan").field("iter", &self.iter).field("state", &self.state).finish()
    }
}
impl<I: fmt::Debug, F> fmt::Debug for Inspect<I, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inspect").field("iter", &self.iter).finish()
    }
}

/// Real core's FlatMap / Flatten hold a FlattenCompat { iter, frontiter, backiter }; printed the same way.
struct FlattenCompatDbg<'a, A, B> {
    iter: &'a A,
    front: &'a B,
    back: &'a B,
}
impl<'a, A: fmt::Debug, B: fmt::Debug> fmt::Debug for FlattenCompatDbg<'a, A, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlattenCompat").field("iter", self.iter).field("frontiter", self.front).field("backiter", self.back).finish()
    }
}
impl<I: fmt::Debug, U: IntoIterator, F> fmt::Debug for FlatMap<I, U, F>
where
    U::IntoIter: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = FlattenCompatDbg { iter: &self.iter, front: &self.front, back: &self.back };
        f.debug_struct("FlatMap").field("inner", &inner).finish()
    }
}
impl<I: Iterator + fmt::Debug> fmt::Debug for Flatten<I>
where
    I::Item: IntoIterator,
    <I::Item as IntoIterator>::IntoIter: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = FlattenCompatDbg { iter: &self.iter, front: &self.front, back: &self.back };
        f.debug_struct("Flatten").field("inner", &inner).finish()
    }
}
