// Static-TLS reserve & thread-local isolation: zero-initialized, non-zero-initialized, and
// 64-byte aligned `const` thread_local! cells across multiple threads (exercises Linux
// `Inst::TlsStatic` / `mod fixed` reserve and macOS / block TLS fallback identically to rustc).
use std::cell::Cell;

#[repr(C, align(64))]
struct Aligned64 {
    tag: Cell<u64>,
    tail: Cell<u64>,
}

thread_local! {
    static ZERO_CELL: Cell<u64> = const { Cell::new(0) };
    static NONZERO_CELL: Cell<u64> = const { Cell::new(0x1357_2468_9abc_def0) };
    static ALIGNED_CELL: Aligned64 = const {
        Aligned64 {
            tag: Cell::new(0x55aa_0001),
            tail: Cell::new(0),
        }
    };
}

fn check_thread_values(id: u64) -> (u64, u64, u64, u64) {
    assert_eq!(ZERO_CELL.with(|c| c.get()), 0);
    assert_eq!(NONZERO_CELL.with(|c| c.get()), 0x1357_2468_9abc_def0);
    ALIGNED_CELL.with(|a| {
        let addr = a as *const Aligned64 as usize;
        assert_eq!(addr % 16, 0, "aligned thread_local not 16-byte aligned: {addr:#x}");
        #[cfg(target_os = "linux")]
        assert_eq!(addr % 64, 0, "64-byte aligned thread_local not 64-byte aligned on Linux: {addr:#x}");
        assert_eq!(a.tag.get(), 0x55aa_0001);
        assert_eq!(a.tail.get(), 0);
    });

    ZERO_CELL.with(|c| c.set(id * 17 + 3));
    NONZERO_CELL.with(|c| c.set(c.get().wrapping_add(id)));
    ALIGNED_CELL.with(|a| {
        a.tag.set(a.tag.get() ^ id);
        a.tail.set(id.wrapping_mul(0x101));
    });

    (
        ZERO_CELL.with(|c| c.get()),
        NONZERO_CELL.with(|c| c.get()),
        ALIGNED_CELL.with(|a| a.tag.get()),
        ALIGNED_CELL.with(|a| a.tail.get()),
    )
}

#[test]
fn static_tls_const_cells_align_and_isolate_threads() {
    let main_vals = check_thread_values(1);
    let mut handles = Vec::new();
    for id in 2..=9u64 {
        handles.push(std::thread::spawn(move || (id, check_thread_values(id))));
    }
    for h in handles {
        let (id, got) = h.join().unwrap();
        assert_eq!(
            got,
            (
                id * 17 + 3,
                0x1357_2468_9abc_def0u64.wrapping_add(id),
                0x55aa_0001u64 ^ id,
                id.wrapping_mul(0x101),
            )
        );
    }
    // Main thread's cells are untouched by worker threads' writes and exits.
    assert_eq!(
        (
            ZERO_CELL.with(|c| c.get()),
            NONZERO_CELL.with(|c| c.get()),
            ALIGNED_CELL.with(|a| a.tag.get()),
            ALIGNED_CELL.with(|a| a.tail.get()),
        ),
        main_vals
    );
}
