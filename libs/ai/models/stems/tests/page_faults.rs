//! The transforms' working memory is in place before the first chunk and stays there.
//!
//! One test in a binary of its own: macOS counts page faults per process only.
#![cfg(all(unix, target_pointer_width = "64"))]

use makepad_ai_common::resident::resident_zeros;
use makepad_ai_stems::{stft::Stft, ChunkGeometry};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::{Duration, Instant},
};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call goes to the system allocator as it came
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn minor_faults() -> i64 {
    extern "C" {
        fn getrusage(who: i32, usage: *mut [i64; 18]) -> i32;
    }
    // RUSAGE_THREAD where there is one, else RUSAGE_SELF
    let who = if cfg!(target_os = "linux") { 1 } else { 0 };
    let mut usage = [0; 18];
    // SAFETY: on 64-bit Unix `struct rusage` is two 16-byte times and fourteen longs
    assert_eq!(unsafe { getrusage(who, &mut usage) }, 0);
    usage[8]
}

#[derive(Clone, Copy, Debug)]
struct Cost {
    faults: i64,
    allocations: usize,
    time: Duration,
}

fn cost(f: impl FnOnce()) -> Cost {
    let (faults, allocations, start) = (minor_faults(), ALLOCATIONS.get(), Instant::now());
    f();
    let time = start.elapsed();
    Cost { time, faults: minor_faults() - faults, allocations: ALLOCATIONS.get() - allocations }
}

/// The run with the fewest faults: the kernel can move a page at any time.
fn least(mut run: impl FnMut() -> Cost) -> Cost {
    (0..5).map(|_| run()).min_by_key(|c| (c.faults, c.time)).unwrap()
}

#[test]
fn working_buffers_fault_nothing_in_where_they_are_used() {
    // 8 MiB, one value written in every page.
    const LEN: usize = 2 << 20;
    let touch = |buffer: &mut [f32]| buffer.iter_mut().step_by(1024).for_each(|v| *v += 1.0);
    // Every buffer is kept: an allocator hands a freed one out again with its pages in place.
    let mut kept = Vec::new();
    let mut first_touch = |make: fn(usize) -> Vec<f32>| {
        least(|| {
            let mut buffer = make(LEN);
            let cost = cost(|| touch(&mut buffer));
            assert!(buffer.iter().step_by(1024).all(|&v| v == 1.0));
            kept.push(buffer);
            cost
        })
    };
    let lazy = first_touch(|len| vec![0.0; len]);
    let resident = first_touch(resident_zeros);
    eprintln!("first touch of 8 MiB: zeroed {lazy:?}, resident {resident:?}");
    assert!(lazy.faults > 0);
    assert_eq!(resident.faults, 0);

    let stft = Stft::bs_roformer();
    let geometry = ChunkGeometry::BRIDGE;
    let signal: Vec<f32> = (0..geometry.samples).map(|i| (i as f32 * 0.021).sin()).collect();
    let bins = stft.bins() * geometry.frames * 2;
    let mut kept = Vec::new();
    let mut chunk = |fresh: fn(usize) -> Vec<f32>| {
        let mut scratch = stft.scratch(geometry.samples);
        let (mut spec, mut back) = (fresh(bins), fresh(geometry.samples));
        let cost = cost(|| {
            stft.forward_into(&signal, &mut scratch, &mut spec);
            stft.inverse_into(&spec, geometry.frames, &mut scratch, &mut back);
        });
        kept.push((scratch, spec, back));
        cost
    };
    let first = least(|| chunk(resident_zeros));
    let zeroed = least(|| chunk(|len| vec![0.0; len]));
    eprintln!("first chunk: outputs zeroed {zeroed:?}, all resident {first:?}");
    assert_eq!((first.faults, first.allocations), (0, 0));
}
