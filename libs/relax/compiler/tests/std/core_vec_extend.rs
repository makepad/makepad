// Vec::extend paths: exact-size iterators (one reserve, local length), slice iterators of Copy
// items (one memcpy), iterators whose size_hint lies (short / long), collect, drops; retain_mut
// unwinding.
#![cfg_attr(relax, feature(step_trait))]
use std::alloc::{AllocError, Allocator, Global, Layout};
use std::cell::Cell;
use std::ptr::NonNull;

thread_local! { static DROPS: Cell<u32> = Cell::new(0); }
#[derive(Clone, Debug)]
struct D(u32);
impl Drop for D {
    fn drop(&mut self) { DROPS.with(|d| d.set(d.get() + 1)); }
}

/// Reports `hint` items exactly but yields `real` of them.
struct Liar { hint: usize, real: usize, i: usize }
impl Iterator for Liar {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        if self.i < self.real { self.i += 1; Some(self.i as u32) } else { None }
    }
    fn size_hint(&self) -> (usize, Option<usize>) { (self.hint, Some(self.hint)) }
}

#[test]
fn a01_exact_and_slices() {
    let a: Vec<u32> = (0..1000).collect();
    let mut v: Vec<u32> = vec![7, 8];
    v.extend(a.iter());
    v.extend(&a[10..20]);
    v.extend(a.iter().copied().map(|x| x * 2).take(5));
    v.extend(a.iter().rev().take(3));
    let mut it = a.iter();
    it.next();
    v.extend(it);
    println!("| len {} sum {} head {:?} tail {:?}", v.len(), v.iter().map(|x| *x as u64).sum::<u64>(), &v[..4], &v[v.len() - 3..]);
    let s: Vec<(u8, u16)> = vec![(1, 2), (3, 4)];
    let mut w: Vec<(u8, u16)> = Vec::new();
    w.extend(s.iter());
    w.extend([(5u8, 6u16)].iter());
    println!("| tuples {:?}", w);
    let c: Vec<String> = ["a", "bb", "ccc"].iter().map(|x| x.to_string()).collect();
    println!("| collect {:?}", c);
    let mut e: Vec<u32> = Vec::new();
    e.extend(std::iter::empty::<&u32>());
    e.extend([0u32; 0].iter());
    println!("| empty {}", e.len());
}

#[test]
fn a02_lying_hints() {
    let mut v: Vec<u32> = Vec::new();
    v.extend(Liar { hint: 10, real: 4, i: 0 });
    println!("| short {:?}", v);
    v.extend(Liar { hint: 2, real: 6, i: 0 });
    println!("| long {:?}", v);
    let refs: Vec<u32> = vec![9, 9, 9];
    let mut r: Vec<u32> = Vec::new();
    r.extend(refs.iter().chain(refs.iter()).filter(|x| **x == 9));
    println!("| filtered {:?} cap ok {}", r, r.capacity() >= r.len());
}

#[test]
fn a03_drops() {
    let before = DROPS.with(|d| d.get());
    let src = vec![D(1), D(2), D(3)];
    let mut v: Vec<D> = Vec::new();
    v.extend(src.into_iter());
    v.extend(vec![D(4); 2]);
    println!("| moved {:?} drops {}", v, DROPS.with(|d| d.get()) - before);
    drop(v);
    println!("| all {}", DROPS.with(|d| d.get()) - before);
}

#[test]
fn a04_trusted_iterator_unwind() {
    let before = DROPS.with(|d| d.get());
    let mut dst = vec![D(7)];
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dst.extend((0..8).map(|i| {
            if i == 3 { panic!("iterator"); }
            D(i)
        }));
    }));
    assert!(result.is_err());
    assert_eq!(dst.iter().map(|x| x.0).collect::<Vec<_>>(), [7, 0, 1, 2]);
    assert_eq!(DROPS.with(|d| d.get()) - before, 0);
    drop(dst);
    assert_eq!(DROPS.with(|d| d.get()) - before, 4);
    // collect drops what it made before the panic, with and without a trusted length
    for trusted in [true, false] {
        let before = DROPS.with(|d| d.get());
        let result = std::panic::catch_unwind(|| {
            let items = (0..8).map(|i| if i == 3 { panic!("iterator") } else { D(i) });
            if trusted { items.collect::<Vec<_>>() } else { items.filter(|_| true).collect() }
        });
        assert!(result.is_err());
        assert_eq!(DROPS.with(|d| d.get()) - before, 3);
    }
    println!("| trusted unwind {}", DROPS.with(|d| d.get()) - before);
}

#[test]
fn a05_unknown_length_growth() {
    // the first list's length is not in the iterator's hint before the first item
    let lists = [vec![1u32; 3], vec![], vec![2; 1000], vec![3; 5]];
    let mut v: Vec<u32> = vec![9];
    v.extend(lists.iter().flatten().copied());
    assert_eq!((v.len(), v[3], v[4], v[1003], v[1004]), (1009, 1, 2, 2, 3));
    // one list is one allocation of its length, not a series of doublings
    let one = [vec![5u32; 1000]];
    assert_eq!(one.iter().flatten().copied().collect::<Vec<u32>>().capacity(), 1000);
    let mut units: Vec<()> = Vec::new();
    units.extend((0..100).filter(|i| i % 3 == 0).map(|_| ()));
    assert_eq!(units.len(), 34);
    v.extend_from_within(1..4);
    assert_eq!(v[1009..], [1, 1, 1]);

    let before = DROPS.with(|d| d.get());
    let mut dst = vec![D(7)];
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dst.extend((0..40).filter(|i| i % 2 == 0).map(|i| {
            if i == 20 { panic!("iterator"); }
            D(i)
        }));
    }));
    assert!(result.is_err());
    assert_eq!(dst.iter().map(|x| x.0).collect::<Vec<_>>(), [7, 0, 2, 4, 6, 8, 10, 12, 14, 16, 18]);
    drop(dst);
    assert_eq!(DROPS.with(|d| d.get()) - before, 11);
    println!("| unknown length {}", v.len());
}

/// Counts the blocks taken and given back.
#[derive(Default)]
struct Counting { allocs: Cell<u32>, frees: Cell<u32> }
unsafe impl Allocator for Counting {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocs.set(self.allocs.get() + 1);
        Global.allocate(layout)
    }
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.frees.set(self.frees.get() + 1);
        unsafe { Global.deallocate(ptr, layout) }
    }
}

#[test]
fn a06_one_allocation() {
    let one = [vec![5u32; 1000]];
    let counting = Counting::default();
    let mut v = Vec::new_in(&counting);
    v.extend(one.iter().flatten().copied());
    assert_eq!((v.len(), counting.allocs.get(), counting.frees.get()), (1000, 1, 0));
    drop(v);
    assert_eq!((counting.allocs.get(), counting.frees.get()), (1, 1));
    println!("| one allocation");
}

thread_local! { static FUSE: Cell<u32> = Cell::new(0); }
/// Counts its drop, and panics in the drop that burns FUSE down.
struct Fused<T>(T);
impl<T> Drop for Fused<T> {
    fn drop(&mut self) {
        DROPS.with(|d| d.set(d.get() + 1));
        if FUSE.with(|f| { let left = f.get(); f.set(left.saturating_sub(1)); left == 1 }) { panic!("drop"); }
    }
}

/// Keeps the odd ones of ten items until item 6, whose predicate or destructor panics.
fn retain_unwinds<T>(item: fn(u32) -> T, in_drop: bool) -> Vec<Fused<T>> {
    let before = DROPS.with(|d| d.get());
    let mut v: Vec<Fused<T>> = (0..10).map(|i| Fused(item(i))).collect();
    FUSE.with(|f| f.set(if in_drop { 4 } else { 0 }));
    let mut calls = 0;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        v.retain_mut(|_| {
            calls += 1;
            if calls == 7 && !in_drop { panic!("predicate"); }
            calls % 2 == 0
        });
    }));
    assert!(result.is_err());
    assert_eq!((calls, DROPS.with(|d| d.get()) - before), (7, if in_drop { 4 } else { 3 }));
    v
}

#[test]
fn a07_retain_unwind() {
    let before = DROPS.with(|d| d.get());
    let ids = |v: Vec<Fused<u32>>| v.iter().map(|x| x.0).collect::<Vec<_>>();
    assert_eq!(ids(retain_unwinds(|i| i, false)), [1, 3, 5, 6, 7, 8, 9]);
    assert_eq!(ids(retain_unwinds(|i| i, true)), [1, 3, 5, 7, 8, 9]);
    assert_eq!(retain_unwinds(|_| (), false).len(), 7);
    assert_eq!(retain_unwinds(|_| (), true).len(), 6);
    assert_eq!(DROPS.with(|d| d.get()) - before, 40);
    println!("| retain unwinds");
}

/// Collects `it` and appends it to a full vector; both hold the items its loop yields.
fn exact<T: Clone + PartialEq + std::fmt::Debug>(it: impl Iterator<Item = T> + Clone) -> usize {
    let mut pushed = Vec::new();
    for x in it.clone() { pushed.push(x); }
    let collected: Vec<T> = it.clone().collect();
    assert_eq!(collected, pushed);
    let mut twice = collected;
    twice.shrink_to_fit();
    twice.extend(it);
    assert_eq!((&twice[..pushed.len()], &twice[pushed.len()..]), (&pushed[..], &pushed[..]));
    pushed.len()
}

#[test]
fn a08_trusted_lengths() {
    let v: Vec<u32> = (0..37).collect();
    let chars = ('\u{D7F0}'..='\u{E00F}', '\u{D7F0}'..'\u{E00F}', 'b'..'a');
    println!("| chars {} {} {}", exact(chars.0.clone()), exact(chars.1), exact(chars.2));
    println!("| ranges {} {} {} {}", exact(250u8..=255), exact(-128i8..127), exact(5u64..2), exact((3i128..=9).rev()));
    println!("| sides {} {}", exact(v.iter().zip(10..20u8)), exact((0..5u16).zip(v.iter().rev()).enumerate()));
    println!("| chain {} {}", exact(v.iter().copied().chain(7..9).chain(None)), exact(v.iter().chain(&v[..3]).take(38).cloned()));
    let mut used = v.clone().into_iter();
    used.nth(4);
    used.next_back();
    println!("| used {} {}", exact(used), exact([(); 6].into_iter().map(|_| ())));
    let mut done = 1..=3;
    while done.next().is_some() {}
    println!("| done {}", exact(done));
}

#[test]
fn a09_stops_at_the_length() {
    // once the right side is used up, the zip's next would take one more from the left
    let mut left = 0u8..3;
    let v: Vec<_> = left.by_ref().zip(0u8..1).collect();
    assert_eq!(v, vec![(0, 0)]);
    assert_eq!(left.next(), Some(1));
    let (src, mut w) = ([5u8, 6, 7], vec![4u8]);
    let mut left = src.iter();
    w.extend(left.by_ref().zip(0u8..1).map(|(x, _)| x));
    assert_eq!((w, left.next()), (vec![4, 5], Some(&6)));
    println!("| zip leaves the rest");
}

/// Steps like its number, but says every range holds two items.
#[cfg(relax)]
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
struct LyingStep(u32);
#[cfg(relax)]
impl std::iter::Step for LyingStep {
    fn steps_between(_: &Self, _: &Self) -> (usize, Option<usize>) { (2, Some(2)) }
    fn forward_checked(s: Self, n: usize) -> Option<Self> { Some(LyingStep(s.0 + n as u32)) }
    fn forward_overflowing(s: Self, n: usize) -> (Self, bool) { (LyingStep(s.0 + n as u32), false) }
    fn backward_checked(s: Self, n: usize) -> Option<Self> { Some(LyingStep(s.0 - n as u32)) }
    fn backward_overflowing(s: Self, n: usize) -> (Self, bool) { (LyingStep(s.0 - n as u32), false) }
}

// A trusted range would be cut off at the two items it promised.
#[cfg(relax)]
#[test]
fn a10_lying_step_is_not_trusted() {
    for end in [1, 2, 9] {
        let want: Vec<u32> = (0..end).collect();
        let v: Vec<LyingStep> = (LyingStep(0)..LyingStep(end)).collect();
        assert_eq!(v.iter().map(|x| x.0).collect::<Vec<_>>(), want);
        let mut w = Vec::new();
        w.extend(LyingStep(0)..=LyingStep(end - 1));
        assert_eq!(w, v);
    }
}
