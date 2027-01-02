//! `relax-bench-untuned <kernel> <calls>`: prints the least time, instructions and cycles of one
//! call (0 where the host has no counters) and the kernel's result.
#![cfg_attr(relax, relax(hot))]
mod contour;
mod draw;
mod fib;
mod json;
mod layout;
mod sort;
mod tokens;
mod tree;

/// Instructions and cycles of this thread so far.
#[cfg(target_os = "macos")]
fn counters() -> (u64, u64) {
    extern "C" {
        fn thread_selfcounts(kind: i32, buf: *mut u64, len: usize) -> i32;
    }
    let mut b = [0u64; 2];
    // SAFETY: THSC_CPI (1) fills two u64 values, the length passed.
    match unsafe { thread_selfcounts(1, b.as_mut_ptr(), 16) } {
        0 => (b[0], b[1]),
        _ => (0, 0),
    }
}

/// User-space instructions and cycles of this thread so far.
#[cfg(target_os = "linux")]
fn counters() -> (u64, u64) {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::sync::OnceLock;
    extern "C" {
        fn syscall(number: i64, ...) -> i64;
    }
    const PERF_EVENT_OPEN: i64 = if cfg!(target_arch = "aarch64") { 241 } else { 298 };
    static OPEN: OnceLock<Vec<std::fs::File>> = OnceLock::new();
    let files = OPEN.get_or_init(|| {
        // PERF_COUNT_HW_INSTRUCTIONS, PERF_COUNT_HW_CPU_CYCLES
        [1u64, 0].iter().filter_map(|&event| {
            // perf_event_attr, version 0: 64 bytes, type PERF_TYPE_HARDWARE (0)
            let mut attr = [0u64; 8];
            attr[0] = 64 << 32;
            attr[1] = event;
            attr[5] = 1 << 5 | 1 << 6; // exclude_kernel, exclude_hv
            // SAFETY: `attr` outlives the call; the kernel copies the 64 bytes its size field names.
            let fd = unsafe { syscall(PERF_EVENT_OPEN, attr.as_ptr(), 0i64, -1i64, -1i64, 0i64) };
            // SAFETY: a non-negative result is a new descriptor nothing else owns.
            (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd as i32) })
        }).collect()
    });
    let read = |mut f: &std::fs::File| {
        let mut b = [0u8; 8];
        f.read_exact(&mut b).map_or(0, |_| u64::from_ne_bytes(b))
    };
    match &files[..] {
        [instructions, cycles] => (read(instructions), read(cycles)),
        _ => (0, 0),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn counters() -> (u64, u64) {
    (0, 0)
}

const KERNELS: [(&str, fn() -> String); 8] = [
    ("fib", fib::run),
    ("tree", tree::run),
    ("tokens", tokens::run),
    ("layout", layout::run),
    ("draw", draw::run),
    ("json", json::run),
    ("sort", sort::run),
    ("contour", contour::run),
];

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().expect("a kernel name or --list");
    if name == "--list" {
        KERNELS.iter().for_each(|(name, _)| println!("{name}"));
        return;
    }
    let calls: usize = args.next().expect("a number of calls").parse().expect("a number of calls");
    let (_, run) = KERNELS.iter().find(|k| k.0 == name).expect("an unknown kernel");
    let (mut best, mut result) = ([u64::MAX; 3], String::new());
    for _ in 0..calls {
        let (start, before) = (std::time::Instant::now(), counters());
        let got = std::hint::black_box(run)();
        let (after, ns) = (counters(), start.elapsed().as_nanos() as u64);
        assert!(result.is_empty() || result == got, "{name}: {result}, then {got}");
        result = got;
        best = [best[0].min(ns), best[1].min(after.0 - before.0), best[2].min(after.1 - before.1)];
    }
    println!("UNTUNED {name} {} {} {} {result}", best[0], best[1], best[2]);
}
