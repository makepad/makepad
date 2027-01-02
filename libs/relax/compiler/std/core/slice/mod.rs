//! Slices: free functions, comparison helpers, indexing, iterators, sorting.
//! The `impl<T> [T]` methods are in inherent.rs and forward to the free functions here.

pub mod memchr;
pub(crate) mod index;
mod inherent;
mod iter;
mod join;
pub mod sort;

pub use index::SliceIndex;
pub use iter::{
    ArrayWindows, ChunkBy, ChunkByMut, Chunks, ChunksExact, ChunksExactMut, ChunksMut, Iter, IterMut,
    RChunks, RChunksExact, RChunksExactMut, RChunksMut, RSplit, RSplitMut, RSplitN, RSplitNMut,
    Split, SplitInclusive, SplitInclusiveMut, SplitMut, SplitN, SplitNMut, Windows,
};
pub use join::{Concat, Join};

use crate::cmp::Ordering;
use crate::fmt::Write as _;
use crate::intrinsics_mem as im;

#[rustc_diagnostic_item = "slice_from_raw_parts"]
pub const unsafe fn from_raw_parts<'a, T>(data: *const T, len: usize) -> &'a [T] {
    im::slice_from_raw(data, len)
}

#[rustc_diagnostic_item = "slice_from_raw_parts_mut"]
pub const unsafe fn from_raw_parts_mut<'a, T>(data: *mut T, len: usize) -> &'a mut [T] {
    im::slice_from_raw_mut(data, len)
}

pub const fn from_ref<T>(s: &T) -> &[T] {
    unsafe { im::slice_from_raw(s as *const T, 1) }
}

pub const fn from_mut<T>(s: &mut T) -> &mut [T] {
    unsafe { im::slice_from_raw_mut(s as *mut T, 1) }
}

#[inline]
unsafe fn byte_slice_eq(x: *const u8, y: *const u8, n: usize) -> bool {
    if n == 0 {
        return true;
    }
    if n == 1 {
        return *x == *y;
    }
    if n < 4 {
        let a0 = im::ptr_read(x as *const u16);
        let b0 = im::ptr_read(y as *const u16);
        let a1 = im::ptr_read(x.add(n - 2) as *const u16);
        let b1 = im::ptr_read(y.add(n - 2) as *const u16);
        return a0 == b0 && a1 == b1;
    }
    if n < 8 {
        let a0 = im::ptr_read(x as *const u32);
        let b0 = im::ptr_read(y as *const u32);
        let a1 = im::ptr_read(x.add(n - 4) as *const u32);
        let b1 = im::ptr_read(y.add(n - 4) as *const u32);
        return a0 == b0 && a1 == b1;
    }
    if n <= 16 {
        let a0 = im::ptr_read(x as *const u64);
        let b0 = im::ptr_read(y as *const u64);
        let a1 = im::ptr_read(x.add(n - 8) as *const u64);
        let b1 = im::ptr_read(y.add(n - 8) as *const u64);
        return a0 == b0 && a1 == b1;
    }
    let mut i = 0;
    while i + 8 <= n {
        if im::ptr_read(x.add(i) as *const u64) != im::ptr_read(y.add(i) as *const u64) {
            return false;
        }
        i += 8;
    }
    im::ptr_read(x.add(n - 8) as *const u64) == im::ptr_read(y.add(n - 8) as *const u64)
}

/// Whether two type arguments are one type, a constant of the instance.
macro_rules! same_type {
    ($a:ty, $b:ty) => {
        im::type_id::<$a>() == im::type_id::<$b>() && im::type_id_hi::<$a>() == im::type_id_hi::<$b>()
    };
}

#[inline]
pub(crate) fn slice_eq<A: PartialEq<B>, B>(a: &[A], b: &[B]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let (x, y) = (im::slice_ptr(a), im::slice_ptr(b));
    // SAFETY: both slices hold a.len() elements. An integer, bool or char is equal exactly when
    // its bytes are; a float is not (NaN, -0.0), and any other type may have padding or an
    // `eq` of its own.
    unsafe {
        if im::is_primitive_scalar::<A>() {
            if same_type!(A, B) && !(same_type!(A, f32)) && !(same_type!(A, f64)) {
                return byte_slice_eq(x as *const u8, y as *const u8, a.len() * crate::mem::size_of::<A>());
            }
        }
        elements_eq(x, y, a.len())
    }
}

/// # Safety: `x` and `y` are readable for `n` elements.
unsafe fn elements_eq<A: PartialEq<B>, B>(x: *const A, y: *const B, n: usize) -> bool {
    let mut i = 0;
    while i < n {
        if *im::ptr_add(x, i) != *im::ptr_add(y, i) {
            return false;
        }
        i += 1;
    }
    true
}

pub(crate) fn slice_partial_cmp<T: PartialOrd>(a: &[T], b: &[T]) -> Option<Ordering> {
    let l = if a.len() < b.len() { a.len() } else { b.len() };
    let mut i = 0;
    while i < l {
        match a[i].partial_cmp(&b[i]) {
            Some(Ordering::Equal) => {}
            non_eq => return non_eq,
        }
        i += 1;
    }
    a.len().partial_cmp(&b.len())
}

pub(crate) fn slice_cmp<T: Ord>(a: &[T], b: &[T]) -> Ordering {
    let l = if a.len() < b.len() { a.len() } else { b.len() };
    let mut i = 0;
    while i < l {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => {}
            non_eq => return non_eq,
        }
        i += 1;
    }
    a.len().cmp(&b.len())
}

/// Binary search with core's exact probe sequence (which index is returned among equal
/// elements is observable).
/// Real core's binary search: a fixed number of halvings (no early exit on Equal), so duplicates
/// resolve to the same index as real std; select_unpredictable as real core (cmov/csel under
/// rustc) and the probes are in bounds by construction.
#[inline]
#[relax(hot)]
pub fn binary_search_by<'a, T, F: FnMut(&'a T) -> Ordering>(s: &'a [T], f: F) -> Result<usize, usize> {
    let mut f = f;
    let mut size = s.len();
    if size == 0 {
        return Err(0);
    }
    let mut base = 0usize;
    while size > 1 {
        let half = size / 2;
        let mid = base + half;
        let cmp = f(unsafe { s.get_unchecked(mid) });
        base = crate::hint::select_unpredictable(cmp == Ordering::Greater, base, mid);
        size -= half;
    }
    let cmp = f(unsafe { s.get_unchecked(base) });
    if cmp == Ordering::Equal {
        Ok(base)
    } else {
        Err(base + (cmp == Ordering::Less) as usize)
    }
}

pub fn partition_point<T, P: FnMut(&T) -> bool>(s: &[T], pred: P) -> usize {
    let mut pred = pred;
    match binary_search_by(s, |x| if pred(x) { Ordering::Less } else { Ordering::Greater }) {
        Ok(i) => i,
        Err(i) => i,
    }
}

pub fn reverse<T>(s: &mut [T]) {
    let n = s.len();
    let mut i = 0;
    while i < n / 2 {
        s.swap(i, n - 1 - i);
        i += 1;
    }
}

pub const fn rotate_left<T>(s: &mut [T], mid: usize) {
    if mid > s.len() {
        crate::panicking::panic_str("assertion failed: mid <= self.len()");
    }
    let k = mid;
    let n = s.len();
    reverse(&mut s[..k]);
    reverse(&mut s[k..]);
    let _ = n;
    reverse(s);
}

pub const fn rotate_right<T>(s: &mut [T], k: usize) {
    if k > s.len() {
        crate::panicking::panic_str("assertion failed: k <= self.len()");
    }
    let n = s.len();
    rotate_left(s, n - k);
}

#[track_caller]
#[relax(hot)]
pub fn copy_from_slice<T: Copy>(dst: &mut [T], src: &[T]) {
    if dst.len() != src.len() {
        len_mismatch_fail(dst.len(), src.len());
    }
    unsafe { im::copy_nonoverlapping(im::slice_ptr(src), dst as *mut [T] as *mut T, src.len()) }
}

#[track_caller]
pub fn clone_from_slice<T: Clone>(dst: &mut [T], src: &[T]) {
    if dst.len() != src.len() {
        crate::panicking::panic_str("destination and source slices have different lengths");
    }
    // T: Copy -- one memcpy (real std's CloneFromSpec)
    if unsafe { im::is_copy::<T>() } {
        unsafe { im::copy_nonoverlapping(im::slice_ptr(src), dst as *mut [T] as *mut T, src.len()) };
        return;
    }
    let mut i = 0;
    while i < dst.len() {
        dst[i].clone_from(&src[i]);
        i += 1;
    }
}

#[inline(never)]
#[cold]
#[track_caller]
const fn len_mismatch_fail(dst_len: usize, src_len: usize) -> ! {
    crate::panicking::panic_fmt(format_args!(
        "copy_from_slice: source slice length ({}) does not match destination slice length ({})",
        src_len, dst_len
    ))
}

#[track_caller]
pub fn copy_within<T: Copy, R: crate::ops::RangeBounds<usize>>(s: &mut [T], src: R, dest: usize) {
    let (start, end) = crate::slice::range(&src, s.len());
    let count = end - start;
    if dest > s.len() - count {
        crate::panicking::panic_str("dest is out of bounds");
    }
    unsafe {
        let p = s as *mut [T] as *mut T;
        im::copy(im::ptr_add(p as *const T, start), im::ptr_add_mut(p, dest), count);
    }
}

#[relax(hot)]
pub fn fill<T: Clone>(s: &mut [T], value: T) {
    let n = s.len();
    if n == 0 {
        return;
    }
    // Primitive byte fills are memset. Type identity is constant per instance,
    // as in Vec's slice-iterator specialization. Size alone is insufficient:
    // a one-byte Copy type can contain uninitialized storage (MaybeUninit<u8>).
    unsafe {
        let id = (im::type_id::<T>(), im::type_id_hi::<T>());
        if id == (im::type_id::<u8>(), im::type_id_hi::<u8>())
            || id == (im::type_id::<i8>(), im::type_id_hi::<i8>())
            || id == (im::type_id::<bool>(), im::type_id_hi::<bool>())
        {
            let byte = *(&value as *const T as *const u8);
            im::write_bytes(s as *mut [T] as *mut T, byte, n);
            return;
        }
    }
    let p = s as *mut [T] as *mut T;
    let mut i = 0;
    // SAFETY: i stays below n. Each assignment drops the element it replaces.
    unsafe {
        while i < n - 1 {
            *im::ptr_add_mut(p, i) = value.clone();
            i += 1;
        }
        *im::ptr_add_mut(p, i) = value;
    }
}

pub fn contains<T: PartialEq>(s: &[T], x: &T) -> bool {
    let mut i = 0;
    while i < s.len() {
        if s[i] == *x {
            return true;
        }
        i += 1;
    }
    false
}

pub fn starts_with<T: PartialEq>(s: &[T], needle: &[T]) -> bool {
    let n = needle.len();
    s.len() >= n && slice_eq(&s[..n], needle)
}

pub fn ends_with<T: PartialEq>(s: &[T], needle: &[T]) -> bool {
    let (m, n) = (s.len(), needle.len());
    m >= n && slice_eq(&s[m - n..], needle)
}

#[track_caller]
pub const fn swap<T>(s: &mut [T], a: usize, b: usize) {
    let len = s.len();
    if a >= len {
        crate::panicking::panic_bounds(a, len);
    }
    if b >= len {
        crate::panicking::panic_bounds(b, len);
    }
    unsafe {
        let p = s as *mut [T] as *mut T;
        crate::ptr::swap(im::ptr_add_mut(p, a), im::ptr_add_mut(p, b));
    }
}

#[track_caller]
pub fn split_at_mut<T>(s: &mut [T], mid: usize) -> (&mut [T], &mut [T]) {
    let len = s.len();
    if mid > len {
        crate::panicking::panic_str("mid > len");
    }
    unsafe {
        let p = s as *mut [T] as *mut T;
        (im::slice_from_raw_mut(p, mid), im::slice_from_raw_mut(im::ptr_add_mut(p, mid), len - mid))
    }
}

/// rustc library/core/src/slice/mod.rs `split_at_unchecked` (stable 1.79): the caller
/// guarantees `mid <= len`.
pub unsafe fn split_at_unchecked<T>(s: &[T], mid: usize) -> (&[T], &[T]) {
    let len = s.len();
    unsafe {
        let p = s as *const [T] as *const T;
        (im::slice_from_raw(p, mid), im::slice_from_raw(im::ptr_add(p, mid), len - mid))
    }
}

/// rustc library/core/src/slice/mod.rs `split_at_mut_unchecked` (stable 1.79): the caller
/// guarantees `mid <= len`.
pub unsafe fn split_at_mut_unchecked<T>(s: &mut [T], mid: usize) -> (&mut [T], &mut [T]) {
    let len = s.len();
    unsafe {
        let p = s as *mut [T] as *mut T;
        (im::slice_from_raw_mut(p, mid), im::slice_from_raw_mut(im::ptr_add_mut(p, mid), len - mid))
    }
}

/// rustc library/core/src/slice/mod.rs (1.97.1) `get_disjoint_unchecked_mut`: the elements (or
/// sub-slices) at `indices`, which the caller guarantees are in bounds and pairwise disjoint.
#[track_caller]
pub unsafe fn get_disjoint_unchecked_mut<T, I, const N: usize>(s: &mut [T], indices: [I; N]) -> [&mut I::Output; N]
where
    I: GetDisjointMutIndex + SliceIndex<[T]>,
{
    let slice: *mut [T] = s;
    crate::array::from_fn(|k| unsafe { &mut *indices[k].clone().get_unchecked_mut(slice) })
}

/// rustc's `get_disjoint_mut`: the elements (or sub-slices) at `indices` when every one is in bounds
/// and no two overlap.
pub fn get_disjoint_mut<T, I, const N: usize>(s: &mut [T], indices: [I; N]) -> Result<[&mut I::Output; N], GetDisjointMutError>
where
    I: GetDisjointMutIndex + SliceIndex<[T]>,
{
    get_disjoint_check_valid(&indices, s.len())?;
    // SAFETY: every index is in bounds and they are pairwise disjoint (checked above)
    unsafe { Ok(get_disjoint_unchecked_mut(s, indices)) }
}

/// rustc's `get_disjoint_check_valid`: every index against `len` and against each earlier one.
fn get_disjoint_check_valid<I: GetDisjointMutIndex, const N: usize>(indices: &[I; N], len: usize) -> Result<(), GetDisjointMutError> {
    for (i, idx) in indices.iter().enumerate() {
        if !idx.is_in_bounds(len) {
            return Err(GetDisjointMutError::IndexOutOfBounds);
        }
        for idx2 in &indices[..i] {
            if idx.is_overlapping(idx2) {
                return Err(GetDisjointMutError::OverlappingIndices);
            }
        }
    }
    Ok(())
}

/// The error of `get_disjoint_mut` (rustc's `GetDisjointMutError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GetDisjointMutError {
    /// An index provided was out-of-bounds for the slice.
    IndexOutOfBounds,
    /// Two indices provided were overlapping.
    OverlappingIndices,
}

impl crate::fmt::Display for GetDisjointMutError {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        let msg = match self {
            GetDisjointMutError::IndexOutOfBounds => "an index is out of bounds",
            GetDisjointMutError::OverlappingIndices => "there were overlapping indices",
        };
        crate::fmt::Display::fmt(msg, f)
    }
}

impl crate::error::Error for GetDisjointMutError {}

/// rustc's `GetDisjointMutIndex`: an index `get_disjoint_mut` takes (usize, `Range<usize>`,
/// `RangeInclusive<usize>`).
pub unsafe trait GetDisjointMutIndex: Clone {
    /// `self` is in bounds for `len` slice elements.
    fn is_in_bounds(&self, len: usize) -> bool;
    /// `self` overlaps `other` (zero-length ranges do not overlap at the ends, only in the middle).
    fn is_overlapping(&self, other: &Self) -> bool;
}

unsafe impl GetDisjointMutIndex for usize {
    #[inline]
    fn is_in_bounds(&self, len: usize) -> bool {
        *self < len
    }
    #[inline]
    fn is_overlapping(&self, other: &Self) -> bool {
        *self == *other
    }
}

unsafe impl GetDisjointMutIndex for crate::ops::Range<usize> {
    #[inline]
    fn is_in_bounds(&self, len: usize) -> bool {
        (self.start <= self.end) & (self.end <= len)
    }
    #[inline]
    fn is_overlapping(&self, other: &Self) -> bool {
        (self.start < other.end) & (other.start < self.end)
    }
}

unsafe impl GetDisjointMutIndex for crate::ops::RangeInclusive<usize> {
    #[inline]
    fn is_in_bounds(&self, len: usize) -> bool {
        (self.start <= self.end) & (self.end < len)
    }
    #[inline]
    fn is_overlapping(&self, other: &Self) -> bool {
        (self.start <= other.end) & (other.start <= self.end)
    }
}

pub fn to_vec<T: Clone>(s: &[T]) -> crate::vec::Vec<T> {
    let mut v = crate::vec::Vec::with_capacity(s.len());
    v.extend_from_slice(s);
    v
}

pub fn to_vec_in<T: Clone, A: crate::heap::Allocator>(s: &[T], alloc: A) -> crate::vec::Vec<T, A> {
    let mut v = crate::vec::Vec::with_capacity_in(s.len(), alloc);
    v.extend_from_slice(s);
    v
}

pub fn repeat<T: Copy>(s: &[T], n: usize) -> crate::vec::Vec<T> {
    let total = match s.len().checked_mul(n) {
        Some(t) => t,
        None => crate::panicking::panic_str("capacity overflow"),
    };
    let mut v = crate::vec::Vec::with_capacity(total);
    let mut i = 0;
    while i < n {
        v.extend_from_slice(s);
        i += 1;
    }
    v
}

/// rustc's `slice::range`: a `usize` range resolved against a length as (start, end), panicking as
/// slice indexing does on a bad one (its into_slice_range).
#[track_caller]
pub fn range<R: crate::ops::RangeBounds<usize>>(r: &R, len: usize) -> (usize, usize) {
    let r = index::into_slice_range(len, (r.start_bound().cloned(), r.end_bound().cloned()));
    (r.start, r.end)
}

// ---------------------------------------------------------------- [u8] ascii helpers

pub const fn is_ascii(s: &[u8]) -> bool {
    ascii_run(s, 0) == s.len()
}

/// The end of the run of ASCII bytes from `i`, a word at a time.
#[inline]
pub(crate) const fn ascii_run(s: &[u8], i: usize) -> usize {
    let word = crate::mem::size_of::<usize>();
    let mut i = i;
    while i < s.len() && s.len() - i >= word {
        // SAFETY: a word is left from i.
        let bytes = unsafe { crate::ptr::read_unaligned(s.as_ptr().add(i) as *const usize) };
        let high = usize::from_le(bytes) & (usize::MAX / 255 * 128);
        if high != 0 {
            return i + high.trailing_zeros() as usize / 8;
        }
        i += word;
    }
    while i < s.len() && s[i] < 128 {
        i += 1;
    }
    i
}

pub fn eq_ignore_ascii_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if ascii_lower(a[i]) != ascii_lower(b[i]) {
            return false;
        }
        i += 1;
    }
    true
}

pub(crate) fn ascii_lower(c: u8) -> u8 {
    if c >= b'A' && c <= b'Z' {
        c + 32
    } else {
        c
    }
}

pub(crate) fn ascii_upper(c: u8) -> u8 {
    if c >= b'a' && c <= b'z' {
        c - 32
    } else {
        c
    }
}

pub fn make_ascii_lowercase(s: &mut [u8]) {
    let mut i = 0;
    while i < s.len() {
        s[i] = ascii_lower(s[i]);
        i += 1;
    }
}

pub fn make_ascii_uppercase(s: &mut [u8]) {
    let mut i = 0;
    while i < s.len() {
        s[i] = ascii_upper(s[i]);
        i += 1;
    }
}

fn is_ascii_ws(c: u8) -> bool {
    c == b'\t' || c == b'\n' || c == 0x0c || c == b'\r' || c == b' '
}

pub fn trim_ascii_start(s: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < s.len() && is_ascii_ws(s[i]) {
        i += 1;
    }
    &s[i..]
}

pub fn trim_ascii_end(s: &[u8]) -> &[u8] {
    let mut n = s.len();
    while n > 0 && is_ascii_ws(s[n - 1]) {
        n -= 1;
    }
    &s[..n]
}

pub fn trim_ascii(s: &[u8]) -> &[u8] {
    trim_ascii_end(trim_ascii_start(s))
}

#[derive(Clone)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct EscapeAscii<'a> {
    inner: Iter<'a, u8>,
    cur: Option<crate::ascii::EscapeDefault>,
}

pub const fn escape_ascii(s: &[u8]) -> EscapeAscii<'_> {
    EscapeAscii { inner: Iter::new(s), cur: None }
}

impl<'a> Iterator for EscapeAscii<'a> {
    type Item = u8;
    fn next(&mut self) -> Option<u8> {
        loop {
            if let Some(ref mut cur) = self.cur {
                if let Some(b) = cur.next() {
                    return Some(b);
                }
            }
            let b = *self.inner.next()?;
            self.cur = Some(crate::ascii::escape_default(b));
        }
    }
}

impl<'a> crate::fmt::Display for EscapeAscii<'a> {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        for b in self.clone() {
            f.write_char(b as char)?;
        }
        Ok(())
    }
}

impl<'a> crate::fmt::Debug for EscapeAscii<'a> {
    fn fmt(&self, f: &mut crate::fmt::Formatter<'_>) -> crate::fmt::Result {
        f.debug_struct("EscapeAscii").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------- comparison impls on [T]

impl<T: PartialEq<U>, U> PartialEq<[U]> for [T] {
    fn eq(&self, other: &[U]) -> bool {
        slice_eq(self, other)
    }
}

impl<T: Eq> Eq for [T] {}

impl<T: PartialOrd> PartialOrd for [T] {
    fn partial_cmp(&self, other: &[T]) -> Option<Ordering> {
        slice_partial_cmp(self, other)
    }
}

impl<T: Ord> Ord for [T] {
    fn cmp(&self, other: &[T]) -> Ordering {
        slice_cmp(self, other)
    }
}

impl<T> Default for &mut [T] {
    fn default() -> Self {
        &mut []
    }
}
