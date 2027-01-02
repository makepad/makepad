//! Arrays `[T; N]`: trait impls (const generic over N), by-value iteration, from_fn, map.
//! Indexing is in slice/index.rs; Hash in hash/mod.rs.

use crate::borrow::{Borrow, BorrowMut};
use crate::cmp::Ordering;
use crate::fmt;
use crate::intrinsics_mem as im;
use crate::mem::{ManuallyDrop, MaybeUninit};


/// The elements `from_fn` made so far: dropped if `f` panics (core's array::Guard).
struct InitGuard<T> {
    p: *mut T,
    n: usize,
}

impl<T> Drop for InitGuard<T> {
    fn drop(&mut self) {
        let mut i = 0;
        while i < self.n {
            unsafe { im::drop_in_place(im::ptr_add_mut(self.p, i)) };
            i += 1;
        }
    }
}

/// `[f(0), f(1), ..., f(N-1)]`
pub fn from_fn<T, const N: usize, F: FnMut(usize) -> T>(f: F) -> [T; N] {
    let mut f = f;
    let mut out: MaybeUninit<[T; N]> = MaybeUninit::uninit();
    let array = out.as_mut_ptr();
    let p = array as *mut T;
    // SAFETY: this type query has no preconditions. Fold the branch even
    // in code that does not inline core library calls.
    if unsafe { im::needs_drop::<T>() } {
        let mut guard = InitGuard { p, n: 0 };
        while guard.n < N {
            unsafe { im::ptr_write(im::ptr_add_mut(p, guard.n), f(guard.n)) };
            guard.n += 1;
        }
        // A captured value can panic on drop. Keep all N elements guarded until then.
        crate::mem::drop(f);
        crate::mem::forget(guard);
    } else {
        // With no cleanup the address need not escape into an unwind block.
        let mut n = 0;
        while n < N {
            unsafe { im::ptr_write(im::ptr_add_mut(p, n), f(n)) };
            n += 1;
        }
    }
    // SAFETY: all N elements are initialized and the guard is disarmed.
    // Move them out once, without a by-value copy of the entire array
    // for the receiver of MaybeUninit::assume_init.
    unsafe { im::ptr_read(array as *const [T; N]) }
}

/// rustc 1.91.0 (array_repeat): fills an array with clones and moves the original into the last slot.
#[must_use = "cloning is often expensive and is not expected to have side effects"]
pub fn repeat<T: Clone, const N: usize>(val: T) -> [T; N] {
    let mut iter = crate::iter::repeat_n(val, N);
    // SAFETY: from_fn calls the closure N times, exactly the length of the iterator.
    from_fn(move |_| unsafe { iter.next().unwrap_unchecked() })
}

pub const fn from_ref<T>(s: &T) -> &[T; 1] {
    unsafe { &*(s as *const T as *const [T; 1]) }
}

pub const fn from_mut<T>(s: &mut T) -> &mut [T; 1] {
    unsafe { &mut *(s as *mut T as *mut [T; 1]) }
}

/// Error of `<[T; N]>::try_from(&[T])` when the length differs.
#[derive(Debug, Copy, Clone)]
pub struct TryFromSliceError(());

impl TryFromSliceError {
    pub(crate) fn new() -> TryFromSliceError {
        TryFromSliceError(())
    }
}

impl fmt::Display for TryFromSliceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt("could not convert slice to array", f)
    }
}

impl crate::error::Error for TryFromSliceError {}

impl<T, const N: usize> [T; N] {
    pub const fn map<U, F: FnMut(T) -> U>(self, f: F) -> [U; N] {
        let mut f = f;
        let src = ManuallyDrop::new(self);
        let sp = &*src as *const [T; N] as *const T;
        from_fn(|i| f(unsafe { im::ptr_read(im::ptr_add(sp, i)) }))
    }
    pub const fn as_slice(&self) -> &[T] {
        self
    }
    pub const fn as_mut_slice(&mut self) -> &mut [T] {
        self
    }
    pub const fn each_ref(&self) -> [&T; N] {
        from_fn(|i| &self[i])
    }
    pub const fn each_mut(&mut self) -> [&mut T; N] {
        let p = self as *mut [T; N] as *mut T;
        from_fn(|i| unsafe { &mut *im::ptr_add_mut(p, i) })
    }
}

// library/core/src/array/mod.rs:461
unsafe impl<T: crate::clone::TrivialClone, const N: usize> crate::clone::TrivialClone for [T; N] {}

impl<T: Clone, const N: usize> Clone for [T; N] {
    fn clone(&self) -> [T; N] {
        from_fn(|i| self[i].clone())
    }
}

impl<T: Copy, const N: usize> Copy for [T; N] {}

impl<T: Default, const N: usize> Default for [T; N] {
    fn default() -> [T; N] {
        from_fn(|_| T::default())
    }
}

impl<T: fmt::Debug, const N: usize> fmt::Debug for [T; N] {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self[..], f)
    }
}

impl<T: PartialEq<U>, U, const N: usize> PartialEq<[U; N]> for [T; N] {
    fn eq(&self, other: &[U; N]) -> bool {
        crate::slice::slice_eq(&self[..], &other[..])
    }
}
impl<T: PartialEq<U>, U, const N: usize> PartialEq<[U]> for [T; N] {
    fn eq(&self, other: &[U]) -> bool {
        crate::slice::slice_eq(&self[..], other)
    }
}
impl<T: PartialEq<U>, U, const N: usize> PartialEq<[U; N]> for [T] {
    fn eq(&self, other: &[U; N]) -> bool {
        crate::slice::slice_eq(self, &other[..])
    }
}
impl<'b, T: PartialEq<U>, U, const N: usize> PartialEq<&'b [U]> for [T; N] {
    fn eq(&self, other: &&'b [U]) -> bool {
        crate::slice::slice_eq(&self[..], *other)
    }
}
impl<'b, T: PartialEq<U>, U, const N: usize> PartialEq<[U; N]> for &'b [T] {
    fn eq(&self, other: &[U; N]) -> bool {
        crate::slice::slice_eq(*self, &other[..])
    }
}
impl<'b, T: PartialEq<U>, U, const N: usize> PartialEq<&'b mut [U]> for [T; N] {
    fn eq(&self, other: &&'b mut [U]) -> bool {
        crate::slice::slice_eq(&self[..], &**other)
    }
}
impl<'b, T: PartialEq<U>, U, const N: usize> PartialEq<[U; N]> for &'b mut [T] {
    fn eq(&self, other: &[U; N]) -> bool {
        crate::slice::slice_eq(&**self, &other[..])
    }
}
impl<T: Eq, const N: usize> Eq for [T; N] {}

/// real core array/mod.rs: an array hashes as its slice (length prefix included)
impl<T: crate::hash::Hash, const N: usize> crate::hash::Hash for [T; N] {
    fn hash<H: crate::hash::Hasher>(&self, state: &mut H) {
        crate::hash::Hash::hash(&self[..], state)
    }
}

impl<T: PartialOrd, const N: usize> PartialOrd for [T; N] {
    fn partial_cmp(&self, other: &[T; N]) -> Option<Ordering> {
        crate::slice::slice_partial_cmp(&self[..], &other[..])
    }
}
impl<T: Ord, const N: usize> Ord for [T; N] {
    fn cmp(&self, other: &[T; N]) -> Ordering {
        crate::slice::slice_cmp(&self[..], &other[..])
    }
}

impl<T, const N: usize> AsRef<[T]> for [T; N] {
    fn as_ref(&self) -> &[T] {
        &self[..]
    }
}
impl<T, const N: usize> AsMut<[T]> for [T; N] {
    fn as_mut(&mut self) -> &mut [T] {
        &mut self[..]
    }
}
impl<T, const N: usize> Borrow<[T]> for [T; N] {
    fn borrow(&self) -> &[T] {
        self
    }
}
impl<T, const N: usize> BorrowMut<[T]> for [T; N] {
    fn borrow_mut(&mut self) -> &mut [T] {
        self
    }
}

impl<'a, T: Copy, const N: usize> TryFrom<&'a [T]> for [T; N] {
    type Error = TryFromSliceError;
    fn try_from(slice: &'a [T]) -> Result<[T; N], TryFromSliceError> {
        if slice.len() == N {
            Ok(unsafe { im::ptr_read(slice.as_ptr() as *const [T; N]) })
        } else {
            Err(TryFromSliceError(()))
        }
    }
}
impl<'a, T: Copy, const N: usize> TryFrom<&'a mut [T]> for [T; N] {
    type Error = TryFromSliceError;
    fn try_from(slice: &'a mut [T]) -> Result<[T; N], TryFromSliceError> {
        if slice.len() == N {
            Ok(unsafe { im::ptr_read(slice.as_ptr() as *const [T; N]) })
        } else {
            Err(TryFromSliceError(()))
        }
    }
}
impl<'a, T, const N: usize> TryFrom<&'a [T]> for &'a [T; N] {
    type Error = TryFromSliceError;
    fn try_from(slice: &'a [T]) -> Result<&'a [T; N], TryFromSliceError> {
        if slice.len() == N {
            Ok(unsafe { &*(slice.as_ptr() as *const [T; N]) })
        } else {
            Err(TryFromSliceError(()))
        }
    }
}
impl<'a, T, const N: usize> TryFrom<&'a mut [T]> for &'a mut [T; N] {
    type Error = TryFromSliceError;
    fn try_from(slice: &'a mut [T]) -> Result<&'a mut [T; N], TryFromSliceError> {
        if slice.len() == N {
            Ok(unsafe { &mut *(slice.as_mut_ptr() as *mut [T; N]) })
        } else {
            Err(TryFromSliceError(()))
        }
    }
}

impl<'a, T, const N: usize> IntoIterator for &'a [T; N] {
    type Item = &'a T;
    type IntoIter = crate::slice::Iter<'a, T>;
    fn into_iter(self) -> crate::slice::Iter<'a, T> {
        crate::slice::Iter::new(&self[..])
    }
}

impl<'a, T, const N: usize> IntoIterator for &'a mut [T; N] {
    type Item = &'a mut T;
    type IntoIter = crate::slice::IterMut<'a, T>;
    fn into_iter(self) -> crate::slice::IterMut<'a, T> {
        crate::slice::IterMut::new(&mut self[..])
    }
}

impl<T, const N: usize> IntoIterator for [T; N] {
    type Item = T;
    type IntoIter = IntoIter<T, N>;
    #[inline(always)]
    fn into_iter(self) -> IntoIter<T, N> {
        IntoIter { data: ManuallyDrop::new(self), start: 0, end: N }
    }
}

/// By-value array iterator.
#[rustc_insignificant_dtor]
pub struct IntoIter<T, const N: usize> {
    data: ManuallyDrop<[T; N]>,
    start: usize,
    end: usize,
}

impl<T, const N: usize> IntoIter<T, N> {
    /// rustc 1.51.0 (array_value_iter): creates an iterator that owns the array's elements.
    #[deprecated(since = "1.59.0", note = "use `IntoIterator::into_iter` instead")]
    pub fn new(array: [T; N]) -> Self {
        IntoIterator::into_iter(array)
    }
    fn base(&self) -> *const T {
        &*self.data as *const [T; N] as *const T
    }
    /// the items' pointer for drops (from the unique borrow, as Drop's)
    fn base_mut(&mut self) -> *mut T {
        &mut *self.data as *mut [T; N] as *mut T
    }
    pub fn as_slice(&self) -> &[T] {
        unsafe { im::slice_from_raw(im::ptr_add(self.base(), self.start), self.end - self.start) }
    }
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        let (start, len) = (self.start, self.end - self.start);
        unsafe { im::slice_from_raw_mut(im::ptr_add_mut(self.base_mut(), start), len) }
    }
}

impl<T, const N: usize> Iterator for IntoIter<T, N> {
    type Item = T;
    #[inline(always)]
    fn next(&mut self) -> Option<T> {
        if self.start == self.end {
            None
        } else {
            let v = unsafe { im::ptr_read(im::ptr_add(self.base(), self.start)) };
            self.start += 1;
            Some(v)
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.end - self.start;
        (n, Some(n))
    }
    // core array iter.rs: the skipped items leave the live range first, then drop as one slice,
    // so a panicking drop neither drops one twice (the iterator's Drop no longer has them) nor
    // leaks the others (a slice's drop goes on past a panicking element)
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        let len = self.end - self.start;
        let k = if n < len { n } else { len };
        let from = self.start;
        self.start += k;
        if crate::mem::needs_drop::<T>() {
            // SAFETY: from..from + k were alive and are out of the live range now: dropped once
            unsafe { crate::ptr::drop_in_place(crate::ptr::slice_from_raw_parts_mut(im::ptr_add_mut(self.base_mut(), from), k)) };
        }
        if k < n { Err(n - k) } else { Ok(()) }
    }
}

impl<T, const N: usize> DoubleEndedIterator for IntoIter<T, N> {
    fn next_back(&mut self) -> Option<T> {
        if self.start == self.end {
            None
        } else {
            self.end -= 1;
            Some(unsafe { im::ptr_read(im::ptr_add(self.base(), self.end)) })
        }
    }
}

impl<T, const N: usize> ExactSizeIterator for IntoIter<T, N> {}
unsafe impl<T, const N: usize> crate::iter::TrustedLen for IntoIter<T, N> {}
impl<T, const N: usize> crate::iter::FusedIterator for IntoIter<T, N> {}

impl<T: Clone, const N: usize> Clone for IntoIter<T, N> {
    fn clone(&self) -> IntoIter<T, N> {
        // clones the remaining elements into a fresh array position-for-position
        let base = self.base();
        let start = self.start;
        let end = self.end;
        let data: [T; N] = from_fn(|i| {
            let j = if i >= start && i < end { i } else { start };
            unsafe { (*im::ptr_add(base, j)).clone() }
        });
        // the slots outside start..end hold extra clones; drop them now
        let data = ManuallyDrop::new(data);
        let p = &*data as *const [T; N] as *mut T;
        let mut i = 0;
        while i < N {
            if i < start || i >= end {
                unsafe { im::drop_in_place(im::ptr_add_mut(p, i)) };
            }
            i += 1;
        }
        IntoIter { data, start, end }
    }
}

impl<T: fmt::Debug, const N: usize> fmt::Debug for IntoIter<T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("IntoIter").field(&self.as_slice()).finish()
    }
}

impl<T, const N: usize> Drop for IntoIter<T, N> {
    fn drop(&mut self) {
        // nothing to drop for plain data (rustc's drop_in_place of the alive slice is a no-op
        // then): no loop walking `start` to `end` after every array iteration
        if !crate::mem::needs_drop::<T>() {
            return;
        }
        // core: the alive items as one slice (a panicking drop leaves the others to the slice's
        // drop, which goes on with them)
        let (from, k) = (self.start, self.end - self.start);
        self.start = self.end;
        // SAFETY: from..from + k are the alive items, dropped here once
        unsafe { crate::ptr::drop_in_place(crate::ptr::slice_from_raw_parts_mut(im::ptr_add_mut(self.base_mut(), from), k)) };
    }
}

impl<T> From<(T,)> for [T; 1] { fn from(t: (T,)) -> [T; 1] { [t.0] } }
impl<T> From<(T, T)> for [T; 2] { fn from(t: (T, T)) -> [T; 2] { [t.0, t.1] } }
impl<T> From<(T, T, T)> for [T; 3] { fn from(t: (T, T, T)) -> [T; 3] { [t.0, t.1, t.2] } }
impl<T> From<(T, T, T, T)> for [T; 4] { fn from(t: (T, T, T, T)) -> [T; 4] { [t.0, t.1, t.2, t.3] } }
impl<T> From<(T, T, T, T, T)> for [T; 5] { fn from(t: (T, T, T, T, T)) -> [T; 5] { [t.0, t.1, t.2, t.3, t.4] } }
impl<T> From<(T, T, T, T, T, T)> for [T; 6] { fn from(t: (T, T, T, T, T, T)) -> [T; 6] { [t.0, t.1, t.2, t.3, t.4, t.5] } }
impl<T> From<(T, T, T, T, T, T, T)> for [T; 7] { fn from(t: (T, T, T, T, T, T, T)) -> [T; 7] { [t.0, t.1, t.2, t.3, t.4, t.5, t.6] } }
impl<T> From<(T, T, T, T, T, T, T, T)> for [T; 8] { fn from(t: (T, T, T, T, T, T, T, T)) -> [T; 8] { [t.0, t.1, t.2, t.3, t.4, t.5, t.6, t.7] } }
impl<T> From<(T, T, T, T, T, T, T, T, T)> for [T; 9] { fn from(t: (T, T, T, T, T, T, T, T, T)) -> [T; 9] { [t.0, t.1, t.2, t.3, t.4, t.5, t.6, t.7, t.8] } }
impl<T> From<(T, T, T, T, T, T, T, T, T, T)> for [T; 10] { fn from(t: (T, T, T, T, T, T, T, T, T, T)) -> [T; 10] { [t.0, t.1, t.2, t.3, t.4, t.5, t.6, t.7, t.8, t.9] } }
impl<T> From<(T, T, T, T, T, T, T, T, T, T, T)> for [T; 11] { fn from(t: (T, T, T, T, T, T, T, T, T, T, T)) -> [T; 11] { [t.0, t.1, t.2, t.3, t.4, t.5, t.6, t.7, t.8, t.9, t.10] } }
impl<T> From<(T, T, T, T, T, T, T, T, T, T, T, T)> for [T; 12] { fn from(t: (T, T, T, T, T, T, T, T, T, T, T, T)) -> [T; 12] { [t.0, t.1, t.2, t.3, t.4, t.5, t.6, t.7, t.8, t.9, t.10, t.11] } }
impl<T> From<[T; 1]> for (T,) { fn from([a]: [T; 1]) -> (T,) { (a,) } }
impl<T> From<[T; 2]> for (T, T) { fn from([a, b]: [T; 2]) -> (T, T) { (a, b) } }
impl<T> From<[T; 3]> for (T, T, T) { fn from([a, b, c]: [T; 3]) -> (T, T, T) { (a, b, c) } }
impl<T> From<[T; 4]> for (T, T, T, T) { fn from([a, b, c, d]: [T; 4]) -> (T, T, T, T) { (a, b, c, d) } }
impl<T> From<[T; 5]> for (T, T, T, T, T) { fn from([a, b, c, d, e]: [T; 5]) -> (T, T, T, T, T) { (a, b, c, d, e) } }
impl<T> From<[T; 6]> for (T, T, T, T, T, T) { fn from([a, b, c, d, e, f]: [T; 6]) -> (T, T, T, T, T, T) { (a, b, c, d, e, f) } }
impl<T> From<[T; 7]> for (T, T, T, T, T, T, T) { fn from([a, b, c, d, e, f, g]: [T; 7]) -> (T, T, T, T, T, T, T) { (a, b, c, d, e, f, g) } }
impl<T> From<[T; 8]> for (T, T, T, T, T, T, T, T) { fn from([a, b, c, d, e, f, g, h]: [T; 8]) -> (T, T, T, T, T, T, T, T) { (a, b, c, d, e, f, g, h) } }
impl<T> From<[T; 9]> for (T, T, T, T, T, T, T, T, T) { fn from([a, b, c, d, e, f, g, h, i]: [T; 9]) -> (T, T, T, T, T, T, T, T, T) { (a, b, c, d, e, f, g, h, i) } }
impl<T> From<[T; 10]> for (T, T, T, T, T, T, T, T, T, T) { fn from([a, b, c, d, e, f, g, h, i, j]: [T; 10]) -> (T, T, T, T, T, T, T, T, T, T) { (a, b, c, d, e, f, g, h, i, j) } }
impl<T> From<[T; 11]> for (T, T, T, T, T, T, T, T, T, T, T) { fn from([a, b, c, d, e, f, g, h, i, j, k]: [T; 11]) -> (T, T, T, T, T, T, T, T, T, T, T) { (a, b, c, d, e, f, g, h, i, j, k) } }
impl<T> From<[T; 12]> for (T, T, T, T, T, T, T, T, T, T, T, T) { fn from([a, b, c, d, e, f, g, h, i, j, k, l]: [T; 12]) -> (T, T, T, T, T, T, T, T, T, T, T, T) { (a, b, c, d, e, f, g, h, i, j, k, l) } }
