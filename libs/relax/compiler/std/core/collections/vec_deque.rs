//! VecDeque: a growable ring buffer.

use crate::vec::{self, Cap, Vec};
use crate::heap::{self, Global, Layout};
use super::resolve_range;
use crate::cmp::Ordering;
use crate::fmt;
use crate::hash::{Hash, Hasher};
use crate::iter::{FromIterator, FusedIterator};
use crate::marker::PhantomData;
use crate::ops::{Index, IndexMut, RangeBounds};
use crate::ptr;

#[rustc_insignificant_dtor]
pub struct VecDeque<T> {
    buf: RawDeque,
    head: usize,
    len: usize,
    _m: PhantomData<T>,
}

unsafe impl<T: Send> Send for VecDeque<T> {}
unsafe impl<T: Sync> Sync for VecDeque<T> {}

/// The allocation is independent of T. Its owner supplies the same element
/// layout for every operation and drops the initialized elements.
struct RawDeque {
    ptr: ptr::NonNull<u8>,
    cap: Cap,
}

impl RawDeque {
    const fn new(elem: Layout) -> Self {
        RawDeque { ptr: elem.dangling_ptr(), cap: Cap::ZERO }
    }

    fn dealloc_guard(&self, elem: Layout) -> heap::DeallocGuard<'static, Global> {
        // SAFETY: this layout was checked on allocation, including when
        // transferring a Vec's buffer. An empty buffer has a zero layout.
        let layout = unsafe { Layout::from_size_align_unchecked(self.cap.get() * elem.size(), elem.align()) };
        heap::DeallocGuard { ptr: self.ptr, layout, alloc: &Global }
    }

    #[inline(never)]
    fn try_reserve(&mut self, head: &mut usize, len: usize, additional: usize, elem: Layout, exact: bool) -> Result<(), super::TryReserveError> {
        let required = match len.checked_add(additional) {
            Some(r) => r,
            None => return Err(super::TryReserveError::capacity_overflow()),
        };
        if elem.size() == 0 || required <= self.cap.get() {
            return Ok(());
        }
        let target = if exact { required } else { vec::amortized_cap(self.cap, required, elem.size()) };
        self.try_realloc(head, len, target, elem)
    }

    /// Move the ring to a contiguous buffer. On failure it is untouched.
    #[inline(never)]
    fn try_realloc(&mut self, head: &mut usize, len: usize, target: usize, elem: Layout) -> Result<(), super::TryReserveError> {
        let mut next = Self::new(elem);
        if target != 0 {
            // SAFETY: fresh empty buffer, positive target and non-ZST elements.
            unsafe { vec::raw_grow_to(&mut next.ptr, &mut next.cap, target, elem, &Global)? };
        }
        if len != 0 {
            let front = crate::cmp::min(len, self.cap.get() - *head);
            let first = front * elem.size();
            let src = self.ptr.as_ptr();
            let dst = next.ptr.as_ptr();
            // SAFETY: both checked layouts fit len elements. The ring starts
            // at head and wraps to zero. The new allocation is disjoint.
            unsafe {
                ptr::copy_nonoverlapping(src.add(*head * elem.size()), dst, first);
                ptr::copy_nonoverlapping(src, dst.add(first), (len - front) * elem.size());
            }
        }
        let _old = self.dealloc_guard(elem);
        *self = next;
        *head = 0;
        Ok(())
    }
}

impl<T> VecDeque<T> {
    pub const fn new() -> VecDeque<T> {
        VecDeque { buf: RawDeque::new(Layout::new::<T>()), head: 0, len: 0, _m: PhantomData }
    }

    pub fn with_capacity(capacity: usize) -> VecDeque<T> {
        let mut d = VecDeque::new();
        d.reserve_exact(capacity);
        d
    }

    fn is_zst() -> bool {
        crate::mem::size_of::<T>() == 0
    }

    /// Physical index of logical index `idx` (idx < cap).
    #[inline]
    fn phys(&self, idx: usize) -> usize {
        let i = self.head.wrapping_add(idx);
        if i >= self.capacity() {
            i.wrapping_sub(self.capacity())
        } else {
            i
        }
    }

    #[inline]
    fn slot(&self, logical: usize) -> *mut T {
        // SAFETY: callers pass logical < capacity, so phys stays inside the buffer.
        unsafe { self.buf_or_dangling().add(self.phys(logical)) }
    }

    /// Physical [start, end) ranges of the first and second contiguous parts.
    fn slice_ranges(&self) -> ((usize, usize), (usize, usize)) {
        if self.len == 0 {
            return ((0, 0), (0, 0));
        }
        let tail_room = self.capacity() - self.head;
        if self.len <= tail_room {
            ((self.head, self.head + self.len), (0, 0))
        } else {
            ((self.head, self.capacity()), (0, self.len - tail_room))
        }
    }

    #[relax(keep_reachable)]
    fn grow_for(&mut self, additional: usize) {
        if let Err(e) = self.try_reserve(additional) {
            vec::handle_error(e);
        }
    }

    pub fn capacity(&self) -> usize {
        if Self::is_zst() { usize::MAX } else { self.buf.cap.get() }
    }
    pub fn reserve(&mut self, additional: usize) {
        if additional > self.capacity() - self.len {
            self.grow_for(additional);
        }
    }
    pub fn reserve_exact(&mut self, additional: usize) {
        if let Err(e) = self.try_reserve_exact(additional) {
            vec::handle_error(e);
        }
    }
    pub fn try_reserve(&mut self, additional: usize) -> Result<(), super::TryReserveError> {
        self.buf.try_reserve(&mut self.head, self.len, additional, Layout::new::<T>(), false)
    }
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<(), super::TryReserveError> {
        self.buf.try_reserve(&mut self.head, self.len, additional, Layout::new::<T>(), true)
    }
    pub fn shrink_to_fit(&mut self) {
        self.shrink_to(0);
    }
    pub fn shrink_to(&mut self, min_capacity: usize) {
        let target = crate::cmp::max(min_capacity, self.len);
        if target < self.buf.cap.get() {
            if let Err(e) = self.buf.try_realloc(&mut self.head, self.len, target, Layout::new::<T>()) {
                vec::handle_error(e);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<&T> {
        if index < self.len {
            Some(unsafe { &*self.slot(index) })
        } else {
            None
        }
    }
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        if index < self.len {
            Some(unsafe { &mut *self.slot(index) })
        } else {
            None
        }
    }
    pub fn front(&self) -> Option<&T> {
        self.get(0)
    }
    pub fn front_mut(&mut self) -> Option<&mut T> {
        self.get_mut(0)
    }
    pub fn back(&self) -> Option<&T> {
        if self.len == 0 {
            None
        } else {
            self.get(self.len - 1)
        }
    }
    pub fn back_mut(&mut self) -> Option<&mut T> {
        if self.len == 0 {
            None
        } else {
            let i = self.len - 1;
            self.get_mut(i)
        }
    }

    pub fn push_back(&mut self, value: T) {
        if self.len == self.capacity() {
            self.grow_for(1);
        }
        unsafe { ptr::write(self.slot(self.len), value) };
        self.len += 1;
    }
    pub fn push_back_mut(&mut self, value: T) -> &mut T {
        self.push_back(value);
        let idx = self.len - 1;
        unsafe { &mut *self.slot(idx) }
    }
    pub fn push_front(&mut self, value: T) {
        if self.len == self.capacity() {
            self.grow_for(1);
        }
        self.head = if self.head == 0 { self.capacity() - 1 } else { self.head - 1 };
        // SAFETY: the ring had a free slot and head now names it.
        unsafe { ptr::write(self.buf_or_dangling().add(self.head), value) };
        self.len += 1;
    }
    pub fn push_front_mut(&mut self, value: T) -> &mut T {
        self.push_front(value);
        // SAFETY: push_front just initialized the element at head.
        unsafe { &mut *self.buf_or_dangling().add(self.head) }
    }
    pub fn pop_front(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        // SAFETY: len > 0, so head holds an initialized element that leaves the ring here.
        let v = unsafe { ptr::read(self.buf_or_dangling().add(self.head)) };
        self.head = self.phys(1);
        self.len -= 1;
        Some(v)
    }
    pub fn pop_back(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(unsafe { ptr::read(self.slot(self.len)) })
    }
    pub fn pop_front_if<F: FnOnce(&mut T) -> bool>(&mut self, predicate: F) -> Option<T> {
        let first = self.front_mut()?;
        if predicate(first) {
            self.pop_front()
        } else {
            None
        }
    }
    pub fn pop_back_if<F: FnOnce(&mut T) -> bool>(&mut self, predicate: F) -> Option<T> {
        let last = self.back_mut()?;
        if predicate(last) {
            self.pop_back()
        } else {
            None
        }
    }

    pub fn swap(&mut self, i: usize, j: usize) {
        if !(i < self.len) {
            crate::panicking::panic_str("assertion failed: i < self.len()");
        }
        if !(j < self.len) {
            crate::panicking::panic_str("assertion failed: j < self.len()");
        }
        if i != j {
            unsafe { ptr::swap(self.slot(i), self.slot(j)) };
        }
    }

    pub fn swap_remove_back(&mut self, index: usize) -> Option<T> {
        let length = self.len;
        if index < length && index != length - 1 {
            self.swap(index, length - 1);
        } else if index >= length {
            return None;
        }
        self.pop_back()
    }

    pub fn swap_remove_front(&mut self, index: usize) -> Option<T> {
        let length = self.len;
        if index < length && index != 0 {
            self.swap(index, 0);
        } else if index >= length {
            return None;
        }
        self.pop_front()
    }

    pub fn insert(&mut self, index: usize, value: T) {
        let _ = self.insert_mut(index, value);
    }

    /// rustc 1.95.0 (push_mut): inserts at `index` and returns a mutable reference to the new element.
    #[must_use = "if you don't need a reference to the value, use `VecDeque::insert` instead"]
    pub fn insert_mut(&mut self, index: usize, value: T) -> &mut T {
        if index > self.len {
            crate::panicking::panic_str("index out of bounds");
        }
        if self.len == self.capacity() {
            self.grow_for(1);
        }
        if index <= self.len - index {
            // shift the front part one to the left
            self.head = if self.head == 0 { self.capacity() - 1 } else { self.head - 1 };
            let mut i = 0;
            while i < index {
                unsafe { ptr::copy_nonoverlapping(self.slot(i + 1), self.slot(i), 1) };
                i += 1;
            }
        } else {
            let mut i = self.len;
            while i > index {
                unsafe { ptr::copy_nonoverlapping(self.slot(i - 1), self.slot(i), 1) };
                i -= 1;
            }
        }
        let slot = self.slot(index);
        unsafe { ptr::write(slot, value) };
        self.len += 1;
        unsafe { &mut *slot }
    }

    pub fn remove(&mut self, index: usize) -> Option<T> {
        if index >= self.len {
            return None;
        }
        let v = unsafe { ptr::read(self.slot(index)) };
        if index < self.len - 1 - index {
            // close the gap from the front
            let mut i = index;
            while i > 0 {
                unsafe { ptr::copy_nonoverlapping(self.slot(i - 1), self.slot(i), 1) };
                i -= 1;
            }
            self.head = self.phys(1);
        } else {
            let mut i = index;
            while i + 1 < self.len {
                unsafe { ptr::copy_nonoverlapping(self.slot(i + 1), self.slot(i), 1) };
                i += 1;
            }
        }
        self.len -= 1;
        Some(v)
    }

    /// Drops the elements past `len`, front to back (as real std's slice drops do).
    pub fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        let removed = self.len - len;
        self.len = len;
        if !crate::mem::needs_drop::<T>() {
            return;
        }
        let start = self.phys(len);
        let first = crate::cmp::min(removed, self.capacity() - start);
        let p = self.buf_or_dangling();
        // SAFETY: the two disjoint ranges are the old initialized suffix.
        // The guard owns the wrapped tail even if the first slice unwinds.
        unsafe {
            let _tail = DropTail(ptr::slice_from_raw_parts_mut(p, removed - first));
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(p.add(start), first));
        }
    }

    pub fn clear(&mut self) {
        self.truncate(0);
        self.head = 0;
    }

    pub fn contains(&self, x: &T) -> bool
    where
        T: PartialEq,
    {
        let (a, b) = self.as_slices();
        a.contains(x) || b.contains(x)
    }

    pub fn as_slices(&self) -> (&[T], &[T]) {
        let (a, b) = self.slice_ranges();
        unsafe {
            (
                crate::slice::from_raw_parts(self.buf_or_dangling().add(a.0), a.1 - a.0),
                crate::slice::from_raw_parts(self.buf_or_dangling().add(b.0), b.1 - b.0),
            )
        }
    }

    pub fn as_mut_slices(&mut self) -> (&mut [T], &mut [T]) {
        let (a, b) = self.slice_ranges();
        let p = self.buf_or_dangling();
        unsafe {
            (
                crate::slice::from_raw_parts_mut(p.add(a.0), a.1 - a.0),
                crate::slice::from_raw_parts_mut(p.add(b.0), b.1 - b.0),
            )
        }
    }

    fn buf_or_dangling(&self) -> *mut T {
        self.buf.ptr.as_ptr() as *mut T
    }

    pub fn make_contiguous(&mut self) -> &mut [T] {
        if !Self::is_zst() && self.head + self.len > self.capacity() {
            // read out in order, write back from the start of the buffer
            let mut tmp: Vec<T> = Vec::with_capacity(self.len);
            let mut i = 0;
            while i < self.len {
                tmp.push(unsafe { ptr::read(self.slot(i)) });
                i += 1;
            }
            unsafe {
                ptr::copy_nonoverlapping(tmp.as_ptr(), self.buf_or_dangling(), self.len);
                tmp.set_len(0);
            }
            self.head = 0;
        }
        let p = self.buf_or_dangling();
        unsafe { crate::slice::from_raw_parts_mut(p.add(if self.len == 0 { 0 } else { self.head }), self.len) }
    }

    pub fn rotate_left(&mut self, n: usize) {
        if !(n <= self.len) {
            crate::panicking::panic_str("assertion failed: n <= self.len()");
        }
        let mut i = 0;
        while i < n {
            let v = self.pop_front();
            if let Some(v) = v {
                self.push_back(v);
            }
            i += 1;
        }
    }

    pub fn rotate_right(&mut self, n: usize) {
        if !(n <= self.len) {
            crate::panicking::panic_str("assertion failed: n <= self.len()");
        }
        let mut i = 0;
        while i < n {
            let v = self.pop_back();
            if let Some(v) = v {
                self.push_front(v);
            }
            i += 1;
        }
    }

    pub fn iter(&self) -> Iter<'_, T> {
        let (a, b) = self.as_slices();
        Iter { a: crate::slice::Iter::new(a), b: crate::slice::Iter::new(b) }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        let (a, b) = self.as_mut_slices();
        IterMut { a: crate::slice::IterMut::new(a), b: crate::slice::IterMut::new(b) }
    }

    pub fn range<R: RangeBounds<usize>>(&self, range: R) -> Iter<'_, T> {
        let (start, end) = resolve_range(&range, self.len);
        let (a, b) = self.as_slices();
        let (a, b) = split_range(a, b, start, end);
        Iter { a: crate::slice::Iter::new(a), b: crate::slice::Iter::new(b) }
    }

    pub fn range_mut<R: RangeBounds<usize>>(&mut self, range: R) -> IterMut<'_, T> {
        let (start, end) = resolve_range(&range, self.len);
        let (a, b) = self.as_mut_slices();
        let alen = a.len();
        if end <= alen {
            let a = &mut a[start..end];
            IterMut { a: crate::slice::IterMut::new(a), b: crate::slice::IterMut::new(&mut []) }
        } else if start >= alen {
            let b = &mut b[start - alen..end - alen];
            IterMut { a: crate::slice::IterMut::new(b), b: crate::slice::IterMut::new(&mut []) }
        } else {
            let a = &mut a[start..];
            let b = &mut b[..end - alen];
            IterMut { a: crate::slice::IterMut::new(a), b: crate::slice::IterMut::new(b) }
        }
    }

    pub fn drain<R: RangeBounds<usize>>(&mut self, range: R) -> Drain<'_, T> {
        let (start, end) = resolve_range(&range, self.len);
        let orig_len = self.len;
        // until the Drain is dropped the deque only owns [0, start)
        self.len = start;
        Drain { deque: self as *mut VecDeque<T>, start, end, front: start, back: end, orig_len, _m: PhantomData }
    }

    pub fn append(&mut self, other: &mut VecDeque<T>) {
        self.reserve(other.len);
        while let Some(v) = other.pop_front() {
            self.push_back(v);
        }
    }

    pub fn retain<F: FnMut(&T) -> bool>(&mut self, f: F) {
        let mut f = f;
        self.retain_mut(|x| f(x));
    }

    pub fn retain_mut<F: FnMut(&mut T) -> bool>(&mut self, f: F) {
        let mut f = f;
        let len = self.len;
        let mut keep = 0;
        let mut i = 0;
        while i < len {
            let ok = f(unsafe { &mut *self.slot(i) });
            if ok {
                if i != keep {
                    unsafe { ptr::swap(self.slot(i), self.slot(keep)) };
                }
                keep += 1;
            }
            i += 1;
        }
        self.truncate(keep);
    }

    pub fn resize_with<F: FnMut() -> T>(&mut self, new_len: usize, generator: F) {
        if new_len > self.len {
            let n = new_len - self.len;
            self.reserve(n);
            // SAFETY: the reserve left n free slots.
            unsafe { self.append_with(n, generator) };
        } else {
            self.truncate(new_len);
        }
    }

    /// Writes `n` values of `make` behind the back; if one panics, those written stay.
    /// # Safety: the ring has at least `n` free slots.
    unsafe fn append_with<F: FnMut() -> T>(&mut self, n: usize, make: F) {
        let mut make = make;
        let cap = self.capacity();
        let buf = self.buf_or_dangling();
        let mut at = self.phys(self.len);
        let mut guard = vec::SetLenOnDrop { len: &mut self.len, local_len: 0 };
        while guard.local_len < n {
            let v = make();
            ptr::write(buf.add(at), v);
            guard.local_len += 1;
            at += 1;
            if at == cap {
                at = 0;
            }
        }
    }

    pub fn split_off(&mut self, at: usize) -> VecDeque<T> {
        if at > self.len {
            crate::panicking::panic_str("`at` out of bounds");
        }
        let other_len = self.len - at;
        let mut other = VecDeque::with_capacity(other_len);
        let mut i = at;
        while i < self.len {
            other.push_back(unsafe { ptr::read(self.slot(i)) });
            i += 1;
        }
        self.len = at;
        other
    }

    /// As real std: search the back slice if its first element is <= the target.
    pub fn binary_search_by<F: FnMut(&T) -> Ordering>(&self, f: F) -> Result<usize, usize> {
        let mut f = f;
        let (front, back) = self.as_slices();
        let cmp_back = match back.first() {
            Some(elem) => Some(f(elem)),
            None => None,
        };
        match cmp_back {
            Some(Ordering::Equal) => Ok(front.len()),
            Some(Ordering::Less) => match back.binary_search_by(f) {
                Ok(i) => Ok(i + front.len()),
                Err(i) => Err(i + front.len()),
            },
            _ => front.binary_search_by(f),
        }
    }

    pub fn binary_search(&self, x: &T) -> Result<usize, usize>
    where
        T: Ord,
    {
        self.binary_search_by(|e| e.cmp(x))
    }

    pub fn binary_search_by_key<B: Ord, F: FnMut(&T) -> B>(&self, b: &B, f: F) -> Result<usize, usize> {
        let mut f = f;
        self.binary_search_by(|k| f(k).cmp(b))
    }

    pub fn partition_point<P: FnMut(&T) -> bool>(&self, pred: P) -> usize {
        let mut pred = pred;
        let (front, back) = self.as_slices();
        if let Some(b) = back.first() {
            if pred(b) {
                return back.partition_point(pred) + front.len();
            }
        }
        front.partition_point(pred)
    }
}

impl<T: Clone> VecDeque<T> {
    pub fn resize(&mut self, new_len: usize, value: T) {
        if new_len > self.len {
            let n = new_len - self.len;
            self.reserve(n);
            // SAFETY: the reserve left n free slots.
            unsafe { self.append_with(n - 1, || value.clone()) };
            self.push_back(value);
        } else {
            self.truncate(new_len);
        }
    }
}

/// Sub-slices [start, end) of the logical concatenation a ++ b.
fn split_range<'a, T>(a: &'a [T], b: &'a [T], start: usize, end: usize) -> (&'a [T], &'a [T]) {
    let alen = a.len();
    if end <= alen {
        (&a[start..end], &b[..0])
    } else if start >= alen {
        (&b[start - alen..end - alen], &a[..0])
    } else {
        (&a[start..], &b[..end - alen])
    }
}

struct DropTail<T>(*mut [T]);

impl<T> Drop for DropTail<T> {
    fn drop(&mut self) {
        // SAFETY: truncate removed these elements from the deque before
        // giving the guard sole ownership of them.
        unsafe { ptr::drop_in_place(self.0) }
    }
}

unsafe impl<#[may_dangle] T> Drop for VecDeque<T> {
    fn drop(&mut self) {
        let _guard = self.buf.dealloc_guard(Layout::new::<T>());
        if crate::mem::needs_drop::<T>() {
            self.truncate(0);
        }
    }
}

impl<T: Clone> Clone for VecDeque<T> {
    fn clone(&self) -> VecDeque<T> {
        let mut d = VecDeque::with_capacity(self.len);
        for x in self.iter() {
            d.push_back(x.clone());
        }
        d
    }
}

impl<T> Default for VecDeque<T> {
    fn default() -> VecDeque<T> {
        VecDeque::new()
    }
}

impl<T: PartialEq> PartialEq for VecDeque<T> {
    fn eq(&self, other: &VecDeque<T>) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl<T: Eq> Eq for VecDeque<T> {}

// rustc alloc/src/collections/vec_deque/mod.rs: __impl_slice_eq1! over Vec, slices and arrays
impl<T, U> PartialEq<Vec<U>> for VecDeque<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &Vec<U>) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl<'a, T, U> PartialEq<&'a [U]> for VecDeque<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &&'a [U]) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl<'a, T, U> PartialEq<&'a mut [U]> for VecDeque<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &&'a mut [U]) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl<T, U, const N: usize> PartialEq<[U; N]> for VecDeque<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &[U; N]) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl<'a, T, U, const N: usize> PartialEq<&'a [U; N]> for VecDeque<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &&'a [U; N]) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl<'a, T, U, const N: usize> PartialEq<&'a mut [U; N]> for VecDeque<T>
where
    T: PartialEq<U>,
{
    fn eq(&self, other: &&'a mut [U; N]) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: PartialOrd> PartialOrd for VecDeque<T> {
    fn partial_cmp(&self, other: &VecDeque<T>) -> Option<Ordering> {
        self.iter().partial_cmp(other.iter())
    }
}

impl<T: Ord> Ord for VecDeque<T> {
    fn cmp(&self, other: &VecDeque<T>) -> Ordering {
        self.iter().cmp(other.iter())
    }
}

impl<T: Hash> Hash for VecDeque<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len);
        for x in self.iter() {
            x.hash(state);
        }
    }
}

impl<T> Index<usize> for VecDeque<T> {
    type Output = T;
    fn index(&self, index: usize) -> &T {
        match self.get(index) {
            Some(v) => v,
            None => crate::panicking::panic_str("out of bounds access"),
        }
    }
}

impl<T> IndexMut<usize> for VecDeque<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        match self.get_mut(index) {
            Some(v) => v,
            None => crate::panicking::panic_str("out of bounds access"),
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for VecDeque<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T> FromIterator<T> for VecDeque<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> VecDeque<T> {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        let mut d = VecDeque::with_capacity(lower);
        for x in iter {
            d.push_back(x);
        }
        d
    }
}

impl<T> Extend<T> for VecDeque<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        self.reserve(lower);
        for x in iter {
            self.push_back(x);
        }
    }
}

impl<'a, T: 'a + Copy> Extend<&'a T> for VecDeque<T> {
    fn extend<I: IntoIterator<Item = &'a T>>(&mut self, iter: I) {
        for x in iter {
            self.push_back(*x);
        }
    }
}

impl<T> From<Vec<T>> for VecDeque<T> {
    fn from(other: Vec<T>) -> VecDeque<T> {
        let (ptr, len, capacity) = other.into_parts();
        // SAFETY: Vec uses the same allocation and capacity invariant.
        let buf = RawDeque { ptr: ptr.cast::<u8>(), cap: unsafe { Cap::new::<T>(capacity) } };
        VecDeque { buf, head: 0, len, _m: PhantomData }
    }
}

impl<T> From<VecDeque<T>> for Vec<T> {
    fn from(mut other: VecDeque<T>) -> Vec<T> {
        other.make_contiguous();
        let other = crate::mem::ManuallyDrop::new(other);
        let p = other.buf_or_dangling();
        // SAFETY: the source is contiguous, ownership of both the elements
        // and the Global buffer passes to Vec, including aligned ZST pointers.
        unsafe {
            if other.head != 0 && !VecDeque::<T>::is_zst() {
                ptr::copy(p.add(other.head), p, other.len);
            }
            Vec::from_raw_parts(p, other.len, other.capacity())
        }
    }
}

// ---------------------------------------------------------------- iterators

pub struct Iter<'a, T: 'a> {
    a: crate::slice::Iter<'a, T>,
    b: crate::slice::Iter<'a, T>,
}

impl<'a, T> Clone for Iter<'a, T> {
    fn clone(&self) -> Iter<'a, T> {
        Iter { a: self.a.clone(), b: self.b.clone() }
    }
}

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = &'a T;
    fn next(&mut self) -> Option<&'a T> {
        match self.a.next() {
            Some(x) => Some(x),
            None => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.a.next()
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.a.len() + self.b.len();
        (n, Some(n))
    }
    // core vec_deque iter.rs: the front half, then the rest of `n` in the back one, each in O(1)
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        match self.a.advance_by(n) {
            Ok(()) => Ok(()),
            Err(k) => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.a.advance_by(k)
            }
        }
    }
    #[doc(hidden)]
    #[inline]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> &'a T {
        // SAFETY: TrustedRandomAccess callers pass an index below the items left, which are a's
        // and then b's
        unsafe {
            let a_len = self.a.len();
            if idx < a_len {
                self.a.__iterator_get_unchecked(idx)
            } else {
                self.b.__iterator_get_unchecked(idx - a_len)
            }
        }
    }
}

impl<'a, T> DoubleEndedIterator for Iter<'a, T> {
    fn next_back(&mut self) -> Option<&'a T> {
        match self.b.next_back() {
            Some(x) => Some(x),
            None => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.b.next_back()
            }
        }
    }
    // core vec_deque iter.rs: the back half from its end, then the rest of `n` in the front one
    fn advance_back_by(&mut self, n: usize) -> Result<(), usize> {
        match self.b.advance_back_by(n) {
            Ok(()) => Ok(()),
            Err(k) => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.b.advance_back_by(k)
            }
        }
    }
}

impl<'a, T> ExactSizeIterator for Iter<'a, T> {}
impl<'a, T> FusedIterator for Iter<'a, T> {}
unsafe impl<'a, T> crate::iter::TrustedRandomAccess for Iter<'a, T> {}
unsafe impl<'a, T> crate::iter::TrustedRandomAccessNoCoerce for Iter<'a, T> {
    const MAY_HAVE_SIDE_EFFECT: bool = false;
}

impl<'a, T: fmt::Debug> fmt::Debug for Iter<'a, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Iter").field(&self.a.as_slice()).field(&self.b.as_slice()).finish()
    }
}

pub struct IterMut<'a, T: 'a> {
    a: crate::slice::IterMut<'a, T>,
    b: crate::slice::IterMut<'a, T>,
}

impl<'a, T> Iterator for IterMut<'a, T> {
    type Item = &'a mut T;
    fn next(&mut self) -> Option<&'a mut T> {
        match self.a.next() {
            Some(x) => Some(x),
            None => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.a.next()
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.a.len() + self.b.len();
        (n, Some(n))
    }
    // core vec_deque iter.rs: the front half, then the rest of `n` in the back one, each in O(1)
    fn advance_by(&mut self, n: usize) -> Result<(), usize> {
        match self.a.advance_by(n) {
            Ok(()) => Ok(()),
            Err(k) => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.a.advance_by(k)
            }
        }
    }
    #[doc(hidden)]
    #[inline]
    unsafe fn __iterator_get_unchecked(&mut self, idx: usize) -> &'a mut T {
        // SAFETY: TrustedRandomAccess callers pass an index below the items left, which are a's
        // and then b's
        unsafe {
            let a_len = self.a.len();
            if idx < a_len {
                self.a.__iterator_get_unchecked(idx)
            } else {
                self.b.__iterator_get_unchecked(idx - a_len)
            }
        }
    }
}

impl<'a, T> DoubleEndedIterator for IterMut<'a, T> {
    fn next_back(&mut self) -> Option<&'a mut T> {
        match self.b.next_back() {
            Some(x) => Some(x),
            None => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.b.next_back()
            }
        }
    }
    // core vec_deque iter.rs: the back half from its end, then the rest of `n` in the front one
    fn advance_back_by(&mut self, n: usize) -> Result<(), usize> {
        match self.b.advance_back_by(n) {
            Ok(()) => Ok(()),
            Err(k) => {
                crate::mem::swap(&mut self.a, &mut self.b);
                self.b.advance_back_by(k)
            }
        }
    }
}

impl<'a, T> ExactSizeIterator for IterMut<'a, T> {}
impl<'a, T> FusedIterator for IterMut<'a, T> {}
unsafe impl<'a, T> crate::iter::TrustedRandomAccess for IterMut<'a, T> {}
unsafe impl<'a, T> crate::iter::TrustedRandomAccessNoCoerce for IterMut<'a, T> {
    const MAY_HAVE_SIDE_EFFECT: bool = false;
}

pub struct IntoIter<T> {
    inner: VecDeque<T>,
}

// alloc/src/collections/vec_deque/into_iter.rs (`cycle()` clones the IntoIter)
impl<T: Clone> Clone for IntoIter<T> {
    fn clone(&self) -> Self {
        IntoIter { inner: self.inner.clone() }
    }
}
impl<T: fmt::Debug> fmt::Debug for IntoIter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("IntoIter").field(&self.inner).finish()
    }
}

impl<T> Iterator for IntoIter<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.inner.pop_front()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.inner.len, Some(self.inner.len))
    }
}

impl<T> DoubleEndedIterator for IntoIter<T> {
    fn next_back(&mut self) -> Option<T> {
        self.inner.pop_back()
    }
}

impl<T> ExactSizeIterator for IntoIter<T> {}
impl<T> FusedIterator for IntoIter<T> {}

// library/alloc/src/collections/vec_deque/drain.rs
unsafe impl<T: Send> Send for Drain<'_, T> {}
unsafe impl<T: Sync> Sync for Drain<'_, T> {}
pub struct Drain<'a, T: 'a> {
    deque: *mut VecDeque<T>,
    start: usize,
    end: usize,
    front: usize,
    back: usize,
    orig_len: usize,
    _m: PhantomData<&'a mut VecDeque<T>>,
}

impl<'a, T> Iterator for Drain<'a, T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        if self.front == self.back {
            return None;
        }
        let d = unsafe { &*self.deque };
        let v = unsafe { ptr::read(d.slot(self.front)) };
        self.front += 1;
        Some(v)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.back - self.front;
        (n, Some(n))
    }
}

impl<'a, T> DoubleEndedIterator for Drain<'a, T> {
    fn next_back(&mut self) -> Option<T> {
        if self.front == self.back {
            return None;
        }
        self.back -= 1;
        let d = unsafe { &*self.deque };
        Some(unsafe { ptr::read(d.slot(self.back)) })
    }
}

impl<'a, T> ExactSizeIterator for Drain<'a, T> {}
impl<'a, T> FusedIterator for Drain<'a, T> {}

impl<'a, T> Drop for Drain<'a, T> {
    fn drop(&mut self) {
        // SAFETY: the drain holds the deque exclusively until Drop returns.
        let d = unsafe { &mut *self.deque };
        if self.start == self.end {
            d.len = self.orig_len;
            return;
        }
        if crate::mem::needs_drop::<T>() {
            while self.front < self.back {
                // SAFETY: only the unyielded interval still contains live elements.
                unsafe { ptr::drop_in_place(d.slot(self.front)) };
                self.front += 1;
            }
        }
        let tail = self.orig_len - self.end;
        if self.start == 0 {
            // A prefix leaves every surviving element in its original slot.
            d.head = if tail == 0 { 0 } else { d.phys(self.end) };
        } else if !VecDeque::<T>::is_zst() {
            let mut i = 0;
            while i < tail {
                // SAFETY: the gap is nonempty and each source precedes its reuse.
                unsafe { ptr::copy_nonoverlapping(d.slot(self.end + i), d.slot(self.start + i), 1) };
                i += 1;
            }
        }
        d.len = self.start + tail;
    }
}

impl<'a, T> IntoIterator for &'a VecDeque<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;
    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut VecDeque<T> {
    type Item = &'a mut T;
    type IntoIter = IterMut<'a, T>;
    fn into_iter(self) -> IterMut<'a, T> {
        self.iter_mut()
    }
}

impl<T> IntoIterator for VecDeque<T> {
    type Item = T;
    type IntoIter = IntoIter<T>;
    fn into_iter(self) -> IntoIter<T> {
        IntoIter { inner: self }
    }
}

impl<T, const N: usize> From<[T; N]> for VecDeque<T> {
    fn from(arr: [T; N]) -> VecDeque<T> {
        let mut d = VecDeque::with_capacity(N);
        for x in arr {
            d.push_back(x);
        }
        d
    }
}
