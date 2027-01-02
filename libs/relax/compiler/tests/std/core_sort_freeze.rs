// std's sort picks its small-sort by `T: Freeze` (real core's specialization; Relax's
// is_freeze intrinsic per instance): comparison counts follow the same algorithm as rustc for
// Freeze non-Copy types (String), types with a Cell inside, and Copy types.
use std::cell::Cell;

fn count<T: Clone, F: Fn(&T, &T) -> std::cmp::Ordering>(v: &[T], f: F) -> usize {
    let n = Cell::new(0usize);
    let mut w = v.to_vec();
    w.sort_by(|a, b| {
        n.set(n.get() + 1);
        f(a, b)
    });
    let mut u = v.to_vec();
    u.sort_unstable_by(|a, b| {
        n.set(n.get() + 1000);
        f(a, b)
    });
    n.get()
}

#[derive(Clone)]
struct C(Cell<u32>, u32);

#[test]
fn f01_freeze_dispatch() {
    let mut seed = 12345u32;
    let mut next = || {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        (seed >> 8) % 1000
    };
    for len in [5usize, 17, 20, 33, 64] {
        let nums: Vec<u32> = (0..len).map(|_| next()).collect();
        let strs: Vec<String> = nums.iter().map(|x| format!("{:04}", x)).collect();
        let cells: Vec<C> = nums.iter().map(|x| C(Cell::new(0), *x)).collect();
        println!(
            "| {} {} {} {}",
            len,
            count(&nums, |a, b| a.cmp(b)),
            count(&strs, |a, b| a.cmp(b)),
            count(&cells, |a, b| {
                a.0.set(a.0.get() + 1);
                a.1.cmp(&b.1)
            })
        );
    }
}

/// Counts this thread's allocations, and its live bytes in blocks as large as the scratch of a
/// long sort.
struct Counting;
thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}
const LARGE: usize = 64 << 10;
fn track(size: usize, sign: isize) {
    if size >= LARGE { let _ = LIVE.try_with(|l| l.set(l.get() + sign * size as isize)); }
}
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        track(l.size(), 1);
        let _ = ALLOCS.try_with(|a| a.set(a.get() + 1));
        unsafe { std::alloc::System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        track(l.size(), -1);
        unsafe { std::alloc::System.dealloc(p, l) }
    }
}
#[global_allocator]
static COUNTING: Counting = Counting;

/// Sorts descending on the heap: with a comparator panic early and late, then to the end.
fn scratch_is_freed<T: Ord>(mut v: Vec<T>) {
    let before = LIVE.with(|l| l.get());
    for fail_at in [1, 30_000, usize::MAX] {
        let (mut calls, mut held) = (0, 0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            v.sort_by(|a, b| {
                calls += 1;
                held = LIVE.with(|l| l.get());
                if calls == fail_at { panic!("comparator"); }
                b.cmp(a)
            })
        }));
        assert_eq!(result.is_err(), fail_at != usize::MAX);
        assert!(held > before, "the sort had no heap scratch");
        assert_eq!(LIVE.with(|l| l.get()), before);
    }
    assert!(v.is_sorted_by(|a, b| a >= b));
    println!("| scratch freed {}", v.len());
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
#[repr(align(64))]
struct A64(u64);
#[derive(PartialEq, Eq, PartialOrd, Ord)]
#[repr(align(128))]
struct A128(u64);

#[test]
fn f02_scratch_is_freed() {
    let keys = || (0..20_000u64).map(|i| i * 7919 % 20_011);
    scratch_is_freed(keys().collect());
    scratch_is_freed(keys().map(A128).collect());
}

#[test]
fn f03_short_over_aligned_sort_stays_on_the_stack() {
    let mut v: Vec<A64> = (0..32).map(|i| A64(i * 7 % 32)).collect();
    let before = ALLOCS.with(|a| a.get());
    let mut misaligned = 0;
    v.sort_by(|a, b| {
        for x in [a, b] { misaligned += std::hint::black_box(x as *const A64 as usize) % 64; }
        a.cmp(b)
    });
    assert_eq!((ALLOCS.with(|a| a.get()) - before, misaligned), (0, 0));
    assert!(v.iter().map(|x| x.0).eq(0..32));
    println!("| short over-aligned sort {}", v.len());
}
