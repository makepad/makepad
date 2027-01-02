#[cfg(test)]
mod tests {
    use super::*;
    use crate::zone_alloc::RelaxAlloc;
    use std::alloc::GlobalAlloc;
    use std::sync::{Arc, Barrier};


    /// A job-arena scope as compile jobs open it: the arena takes compiler-phase blocks only.
    fn test_scope() -> (crate::zone_alloc::PhaseGuard, ScratchGuard) {
        (crate::zone_alloc::compiler(), enter_scratch())
    }

    #[cfg(unix)]
    #[test]
    fn zero_init_arena_resident_under_64kb() {
        use crate::zone_alloc::compiler::{Arena, ArenaTables};
        extern "C" {
            fn getpagesize() -> i32;
            fn mincore(addr: *mut std::ffi::c_void, len: usize, vec: *mut u8) -> i32;
        }
        let _serial = crate::zone_alloc::test_serial();
        let a = Arena::create().unwrap();
        let page = unsafe { getpagesize() } as usize;
        let count = |start: usize, size: usize| {
            let lo = start & !(page - 1);
            let len = start - lo + size;
            let mut pages = vec![0; len.div_ceil(page)];
            // SAFETY: the live arena covers every page queried, with one result byte per page.
            assert_eq!(unsafe { mincore(lo as *mut std::ffi::c_void, len, pages.as_mut_ptr()) }, 0);
            pages.iter().filter(|&&b| b & 1 != 0).count() * page
        };
        let tables: &ArenaTables = &a;
        let resident = || {
            count(&*a as *const Arena as usize, std::mem::size_of::<Arena>())
                + count(tables as *const ArenaTables as usize, std::mem::size_of::<ArenaTables>())
        };
        let fresh = resident();
        let small = Layout::from_size_align(64, 16).unwrap();
        let large = Layout::from_size_align(CHUNK / 2, 16).unwrap();
        for _ in 0..100 {
            // SAFETY: both blocks are owned here until their matching frees.
            unsafe {
                let p = a.alloc(small);
                let q = a.alloc(large);
                assert!(!p.is_null() && !q.is_null());
                p.write(1);
                q.write(2);
                a.dealloc(q, large);
                a.dealloc(p, small);
            }
        }
        let used = resident();
        a.trim();
        assert_eq!(a.census(), [0; 11]);
        assert_eq!(a.stats(), (0, 0, 0));
        a.densify(0);
        let trimmed = resident();
        eprintln!("arena mincore bytes: page={page} fresh={fresh} used={used} trimmed={trimmed}");
        assert!(fresh.max(used).max(trimmed) < 128 * 1024);
    }

    #[test]
    fn buddy_split_and_coalesce_all_orders() {
        let _serial = crate::zone_alloc::test_serial();
        let a = Arena::create().unwrap();
        let mut pool = lock(&a.pool);
        for order in 0..MAX_ORDER {
            let step = 1 << order;
            for i in 0..N / step {
                assert_eq!(pool.take(order), Some(i * step));
            }
            assert_eq!(pool.take(0), None);
            // Free alternate blocks, then unlink buddies from inside the list too.
            for i in (0..N / step).step_by(2) {
                pool.release(i * step, order);
            }
            for start in [3, 1] {
                for i in (start..N / step).step_by(4) {
                    pool.release(i * step, order);
                }
            }
            assert_eq!(pool.take(MAX_ORDER), Some(0));
            assert_eq!(pool.take(0), None);
            pool.release(0, MAX_ORDER);
        }
    }

    #[test]
    fn remote_free_drains_on_reuse_and_handoff() {
        use crate::memstat::release_unused_heap_pages;
        use crate::zone_alloc::{compiler, compiler_fresh, memory_snapshot, slots};
        let _serial = crate::zone_alloc::test_serial();
        assert!(init() && compiler::init() && slots::init());
        let _fresh = compiler_fresh();
        release_unused_heap_pages();
        let before = memory_snapshot().total;
        let layout = Layout::from_size_align(8192, 16).unwrap();
        let batch = || (0..100).map(|_| {
            let p = unsafe { compiler::alloc(layout) };
            assert!(!p.is_null());
            p as usize
        }).collect::<Vec<_>>();
        let remote_free = |blocks: &[usize]| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    for &p in blocks {
                        // SAFETY: this worker owns the entire batch until the matching frees.
                        unsafe { compiler::dealloc(p as *mut u8, layout) };
                    }
                });
            });
        };
        let first = batch();
        remote_free(&first);
        assert_eq!(memory_snapshot().total.live_bytes, before.live_bytes);
        let next = batch();
        assert_eq!(next, first, "the owner drains the remote list before bumping");
        remote_free(&next);
        // Leave the second batch queued for handoff, plus idle sub-chunks in both other arenas.
        let small = Layout::from_size_align(64, 16).unwrap();
        unsafe {
            let p = slots::alloc(small);
            let q = alloc(small);
            assert!(!p.is_null() && !q.is_null());
            slots::dealloc(p, small);
            dealloc(q, small);
        }
        assert!(memory_snapshot().total.committed_bytes > before.committed_bytes);
        release_unused_heap_pages();
        let after = memory_snapshot().total;
        assert_eq!(after.committed_bytes, before.committed_bytes);
        assert_eq!(after.live_bytes, before.live_bytes);
    }

    #[test]
    fn unavailable_residency_invalidates_the_total() {
        use crate::zone_alloc::ZoneMemorySnapshot;
        let _serial = crate::zone_alloc::test_serial();
        // Linux mincore rejects an unaligned start even for an otherwise valid range.
        #[cfg(target_os = "linux")]
        assert_eq!(unsafe { os::resident(&DEFAULT.storage as *const ArenaTables as usize | 1, PAGE) }, None);
        trim();
        let before = scan_memory(|_, _| None);
        assert!(!before.mem_valid && before.resident_bytes.is_none());
        let _scope = test_scope();
        let blocks = unsafe { [checked(42, 8), checked(CHUNK, 8)] };
        let valid = scan_memory(|_, n| Some(n));
        let mut first = true;
        let missing = scan_memory(|_, n| std::mem::take(&mut first).then_some(n));
        for (p, l) in blocks { unsafe { RelaxAlloc.dealloc(p, l) }; }
        trim();
        assert!(valid.mem_valid && valid.resident_bytes == Some(valid.committed_bytes));
        assert!(!missing.mem_valid && missing.resident_bytes.is_none());
        let snapshot = ZoneMemorySnapshot::new(valid, missing, valid);
        assert!(!snapshot.mem_valid && !snapshot.total.mem_valid);
        assert_eq!(snapshot.total.resident_bytes, None);
        assert_eq!(snapshot.total.live_bytes, 3 * (before.live_bytes + CHUNK + 42));
        assert_eq!(snapshot.total.committed_bytes, 3 * valid.committed_bytes);
    }

    unsafe fn checked(size: usize, align: usize) -> (*mut u8, Layout) {
        let l = Layout::from_size_align(size, align).unwrap();
        let p = RelaxAlloc.alloc(l);
        assert!(!p.is_null());
        assert!(owns(p));
        assert_eq!(p as usize % align, 0);
        std::ptr::write_bytes(p, 0x5a, size);
        (p, l)
    }

    /// What holds a block of `size`: a 128 KB sub-chunk up to 4 KB, a whole chunk above.
    /// (its base address, the bytes its first block commits)
    fn unit_of(p: *mut u8, size: usize) -> (usize, usize) {
        if size <= SMALL_MAX { ((p as usize) & !(SUB_CHUNK - 1), SUB_CHUNK) } else { ((p as usize) & !(CHUNK - 1), FIRST_COMMIT) }
    }

    /// (generation, committed bytes, live blocks) of the sub-chunk or chunk that holds `p`.
    fn unit_state(p: *mut u8, size: usize) -> (u64, usize, usize) {
        let off = p as usize - DEFAULT.base.load(Ordering::Relaxed);
        if size <= SMALL_MAX {
            let h = DEFAULT.sub_hdr(off >> SUB_SHIFT);
            let s = lock(&h.shared.state);
            (s.generation, s.committed as usize, Arena::sub_carved_live(h, &s).1)
        } else {
            let h = &DEFAULT.headers[off / CHUNK];
            let s = lock(&h.shared.state);
            let live = if s.attached { h.owner.live.load(Ordering::Relaxed) } else { h.shared.live.load(Ordering::Relaxed) };
            (s.generation, s.committed, live)
        }
    }

    /// A 48-byte slot of the burst arena, which rounds its own requests to powers of two: the
    /// class is named, as the compiler arena's 48-byte class is (a stride that does not divide a
    /// granule).
    const CLASS_48: usize = 2;
    unsafe fn alloc_48() -> *mut u8 {
        assert!(init());
        let l = Layout::from_size_align(48, 16).unwrap();
        let p = DEFAULT.from_current(CLASS_48, 48);
        let p = if p.is_null() { DEFAULT.alloc_slow(l, true, CLASS_48, 48, false) } else { p };
        assert!(!p.is_null() && owns(p) && p as usize % 16 == 0);
        p
    }
    unsafe fn free_48(p: *mut u8) {
        let idx = (p as usize - DEFAULT.base.load(Ordering::Relaxed)) >> SUB_SHIFT;
        if DEFAULT.current_of(CLASS_48).index == idx {
            DEFAULT.push_sub_owned(idx, CLASS_48, p, 48);
        } else {
            DEFAULT.dealloc_sub_slow(p, 48, idx);
        }
    }

    #[test]
    fn class_table_matches_the_arithmetic() {
        // the domain fast paths index the table by size granule without raising to 16 first
        assert_eq!(SMALL_CLASS[0], 0);
        assert_eq!(SMALL_CLASS[1], 0);
        for need in 16..=1 << MAX_SHIFT {
            let c = class_for(need);
            assert_eq!(c, class_calc(need), "{need}");
            assert!(class_size(c) >= need && (c == 0 || class_size(c - 1) < need), "{need}");
            assert_eq!(DEFAULT.class_idx(need, 16), class_calc(need.next_power_of_two()), "{need}");
        }
    }

    #[test]
    fn sizes_alignment_zeroing_and_escape() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let mut blocks = Vec::new();
        {
            let _scope = test_scope();
            assert!(active());
            for size in [
                1,
                15,
                16,
                17,
                31,
                255,
                1024,
                2048,
                2049,
                8193,
                65536,
                262144,
                262145,
                CHUNK - 1,
                CHUNK,
                CHUNK + 1,
                3 * CHUNK,
            ] {
                for align in [1, 16, 64, 4096, CHUNK, 4 * CHUNK] {
                    unsafe {
                        blocks.push(checked(size, align));
                    }
                }
            }
        }
        assert!(!active());
        for (p, l) in blocks {
            unsafe {
                assert!(std::slice::from_raw_parts(p, l.size())
                    .iter()
                    .all(|&b| b == 0x5a));
                RelaxAlloc.dealloc(p, l);
            }
        }
        trim();
        assert_eq!(stats(), before);
        let _scope = test_scope();
        unsafe {
            for size in [16, 2048, 262145, CHUNK + 1] {
                let l = Layout::from_size_align(size, 64).unwrap();
                let p = RelaxAlloc.alloc_zeroed(l);
                assert!(!p.is_null() && owns(p));
                assert!(std::slice::from_raw_parts(p, size).iter().all(|&b| b == 0));
                RelaxAlloc.dealloc(p, l);
            }
        }
        trim();
        assert_eq!(stats(), before);
    }

    #[test]
    fn nested_scopes_unwind_and_realloc_between_heaps() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        unsafe {
            let l = Layout::from_size_align(97, 64).unwrap();
            let heap = RelaxAlloc.alloc(l);
            assert!(!heap.is_null() && !owns(heap));
            std::ptr::write_bytes(heap, 0x3c, l.size());
            let phase = crate::zone_alloc::compiler();
            let outer = enter_scratch();
            let inner = enter_scratch();
            drop(outer); // depth also tolerates guards dropped out of order
            assert!(active());
            // a block of another heap never moves into the job arena
            let grown = RelaxAlloc.realloc(heap, l, 3000);
            assert!(!grown.is_null() && !owns(grown));
            assert!(std::slice::from_raw_parts(grown, 97)
                .iter()
                .all(|&b| b == 0x3c));
            RelaxAlloc.dealloc(grown, Layout::from_size_align(3000, 64).unwrap());
            let arena = RelaxAlloc.alloc(Layout::from_size_align(3000, 64).unwrap());
            assert!(!arena.is_null() && owns(arena));
            let l2 = Layout::from_size_align(3000, 64).unwrap();
            std::ptr::write_bytes(arena, 0x6d, 3000);
            let big = RelaxAlloc.realloc(arena, l2, CHUNK + 7);
            assert!(!big.is_null() && owns(big));
            assert!(std::slice::from_raw_parts(big, 3000)
                .iter()
                .all(|&b| b == 0x6d));
            let l3 = Layout::from_size_align(CHUNK + 7, 64).unwrap();
            let small = RelaxAlloc.realloc(big, l3, 32);
            assert!(!small.is_null() && owns(small));
            drop(inner);
            let l4 = Layout::from_size_align(32, 64).unwrap();
            let heap = RelaxAlloc.realloc(small, l4, 200);
            assert!(!heap.is_null() && !owns(heap));
            assert!(std::slice::from_raw_parts(heap, 32)
                .iter()
                .all(|&b| b == 0x6d));
            RelaxAlloc.dealloc(heap, Layout::from_size_align(200, 64).unwrap());
            drop(phase);
        }
        let _ = std::panic::catch_unwind(|| {
            let _scope = test_scope();
            assert!(active());
            panic!("test scope unwind");
        });
        assert!(!active());
        trim();
        assert_eq!(stats(), before);
    }

    #[test]
    fn empty_current_chunk_decommits_and_stale_cache_is_safe() {
        let _serial = crate::zone_alloc::test_serial();
        // a sub-chunk (up to 4 KB) and a whole chunk (above) behave alike
        for size in [64usize, 8192] {
            trim();
            let before = stats();
            let _scope = test_scope();
            unsafe {
                let (p, l) = checked(size, 16);
                let (unit, commit) = unit_of(p, size);
                let generation = unit_state(p, size).0;
                assert_eq!(stats(), (before.0 + commit, before.1 + size, before.2 + 1), "size {size}");
                RelaxAlloc.dealloc(p, l);
                // emptied with one slot touched: kept warm (committed) until trim
                assert_eq!(unit_state(p, size), (generation, commit, 0), "size {size}");
                assert_eq!(stats(), (before.0 + commit, before.1, before.2 + 1), "size {size}");
                trim();
                assert_eq!(unit_state(p, size).1, 0, "size {size}");
                assert_eq!(stats(), before, "size {size}"); // scope still active; no TLS pin
                // A different thread reuses the exact unit while our TLS still caches it.
                let barrier = Arc::new(Barrier::new(2));
                let remote_barrier = barrier.clone();
                let old_address = p as usize;
                let remote = std::thread::spawn(move || {
                    let _scope = test_scope();
                    let (other, layout) = checked(size, 16);
                    assert_eq!(other as usize, old_address);
                    remote_barrier.wait();
                    remote_barrier.wait();
                    assert_eq!(*other, 0x5a);
                    RelaxAlloc.dealloc(other, layout);
                });
                barrier.wait();
                assert_ne!(unit_state(p, size).0, generation, "size {size}");
                let (next, layout) = checked(size, 16);
                assert_ne!(unit_of(next, size).0, unit, "size {size}: the stale cache served a unit that is another thread's");
                RelaxAlloc.dealloc(next, layout);
                barrier.wait();
                remote.join().unwrap();
            }
            drop(_scope);
            trim();
            assert_eq!(stats(), before, "size {size}");
        }
    }

    #[test]
    fn remote_frees_during_allocation_and_after_owner_exit() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let mut workers = Vec::new();
        for _ in 0..4 {
            workers.push(std::thread::spawn(|| {
                let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, Layout)>(128);
                let freer = std::thread::spawn(move || {
                    for (p, l) in rx {
                        unsafe {
                            assert_eq!(*(p as *const u8), 0x5a);
                            RelaxAlloc.dealloc(p as *mut u8, l);
                        }
                    }
                });
                let mut escaped = Vec::new();
                {
                    let _scope = test_scope();
                    for i in 0..12000 {
                        unsafe {
                            let (p, l) = checked(16 << (i % 9), 16);
                            if i % 127 == 0 {
                                escaped.push((p as usize, l));
                            } else {
                                tx.send((p as usize, l)).unwrap();
                            }
                        }
                    }
                }
                drop(tx);
                freer.join().unwrap();
                escaped
            }));
        }
        for worker in workers {
            for (p, l) in worker.join().unwrap() {
                unsafe {
                    assert!(std::slice::from_raw_parts(p as *const u8, l.size())
                        .iter()
                        .all(|&b| b == 0x5a));
                    RelaxAlloc.dealloc(p as *mut u8, l);
                }
            }
        }
        trim();
        assert_eq!(stats(), before);
    }

    #[test]
    fn warm_chunks_are_reused_without_commit_and_bounded() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let _scope = test_scope();
        unsafe {
            // a compile-like scope: a few classes, all freed at the end (four in sub-chunks, one
            // in a whole chunk)
            const SIZES: [usize; 5] = [16, 48, 200, 1000, 5000];
            let mut blocks = Vec::new();
            for size in SIZES {
                blocks.push(checked(size, 16));
            }
            let units: Vec<usize> = blocks.iter().map(|(p, l)| unit_of(*p, l.size()).0).collect();
            for (p, l) in blocks.drain(..) {
                RelaxAlloc.dealloc(p, l);
            }
            let warm = stats();
            assert_eq!(warm.0, before.0 + 4 * SUB_CHUNK + FIRST_COMMIT); // kept committed
            assert_eq!(warm.1, before.1);
            // the next scope's units come from the warm lists: nothing newly committed
            for size in SIZES {
                blocks.push(checked(size, 16));
            }
            assert_eq!(stats().0, warm.0);
            for (p, l) in &blocks {
                assert!(units.contains(&unit_of(*p, l.size()).0));
            }
            for (p, l) in blocks.drain(..) {
                RelaxAlloc.dealloc(p, l);
            }
            // Chunk and sub-chunk entries compete for one committed-byte budget.
            let mut shard = BurstWarm { limit: Some(CHUNK + SUB_CHUNK), ..BurstWarm::EMPTY };
            assert!(shard.put_chunk(9, CHUNK) && shard.put_sub(7));
            assert!(!shard.put_sub(8) && !shard.put_chunk(10, FIRST_COMMIT));
            assert_eq!(shard.take_sub(), Some(7));
            assert!(shard.put_sub(8));
            assert_eq!(shard.take_chunk(), Some(9));
            assert_eq!(shard.bytes, SUB_CHUNK);
        }
        trim();
        assert_eq!(stats(), before);
    }

    #[test]
    fn burst_reservoir_reuses_emptied_chunks_and_drains_on_trim() {
        let _serial = crate::zone_alloc::test_serial();
        for size in [8192, SMALL_MAX] {
            trim();
            let before = stats();
            let bytes = if size == SMALL_MAX { SUB_CHUNK } else { CHUNK };
            let warm = burst_warm_limit() >= bytes;
            let unit = std::thread::spawn(move || {
                let mut blocks = Vec::with_capacity(bytes / size);
                let mut unit = None;
                let decommits = events()[E_DECOMMIT];
                unsafe {
                    for round in 0..3 {
                        let scope = test_scope();
                        let commits = events()[E_COMMIT];
                        for _ in 0..bytes / size {
                            blocks.push(checked(size, 16));
                        }
                        let addr = unit_of(blocks[0].0, size).0;
                        assert!(blocks.iter().all(|&(p, _)| unit_of(p, size).0 == addr));
                        if warm && round != 0 {
                            assert_eq!(unit, Some(addr), "the worker reused its emptied unit");
                            assert_eq!(events()[E_COMMIT], commits, "warm reuse recommitted pages");
                        }
                        unit = Some(addr);
                        for (p, l) in blocks.drain(..) { RelaxAlloc.dealloc(p, l); }
                        assert_eq!(unit_state(addr as *mut u8, size).1, bytes, "the open scope keeps its unit");
                        drop(scope);
                        assert_eq!(unit_state(addr as *mut u8, size).1, if warm { bytes } else { 0 });
                    }
                }
                assert_eq!(events()[E_DECOMMIT] - decommits, if warm { 0 } else { 3 });
                unit.unwrap()
            }).join().unwrap();
            let decommits = events()[E_DECOMMIT];
            if size == SMALL_MAX { crate::zone_alloc::give_back(); } else { trim(); }
            assert_eq!(events()[E_DECOMMIT] - decommits, usize::from(warm));
            assert_eq!(unit_state(unit as *mut u8, size).1, 0, "trim drained the departed worker");
            assert_eq!(stats(), before);
        }
    }

    /// A block another thread frees while the job runs is the owner's next slot; the job's end hands
    /// the owner's units back, and one with a survivor goes when the survivor does.
    #[test]
    fn a_job_reuses_remote_frees_and_hands_its_units_back() {
        let _serial = crate::zone_alloc::test_serial();
        for size in [SMALL_MAX, 8192] {
            trim();
            let before = stats();
            let (p, l) = {
                let _phase = crate::zone_alloc::compiler();
                let _job = crate::zone_alloc::job("test", true);
                unsafe {
                    let unit = if size == SMALL_MAX { SUB_CHUNK } else { CHUNK };
                    let mut blocks: Vec<_> = (0..unit / size).map(|_| checked(size, 16)).collect();
                    let (gone, layout) = (blocks[3].0 as usize, blocks[3].1);
                    std::thread::scope(|s| { s.spawn(|| RelaxAlloc.dealloc(gone as *mut u8, layout)); });
                    blocks[3] = checked(size, 16);
                    assert_eq!(blocks[3].0 as usize, gone, "size {size}: the full unit had a freed slot");
                    for &(p, l) in &blocks[1..] { RelaxAlloc.dealloc(p, l); }
                    assert_eq!(unit_state(blocks[0].0, size).2, 1);
                    blocks[0]
                }
            };
            assert!(CURRENT.with(|c| c.get()).iter().all(|c| c.index == NONE), "a thread between jobs holds a unit");
            unsafe { RelaxAlloc.dealloc(p, l) };
            trim();
            assert_eq!(stats(), before, "size {size}");
        }
    }

    /// A job's block grows and shrinks where it is within its slot or its run, and the bytes a
    /// job's budget counts follow it.
    #[test]
    fn burst_blocks_resize_in_place() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        {
            let _scope = test_scope();
            let _watch = crate::zone_alloc::watch_passes(CHUNK, || {});
            let used = || crate::zone_alloc::burst_usage();
            unsafe {
                for (size, sizes) in [(33, [64, 40]), (5000, [8192, 4097]), ((256 << 10) + 1, [CHUNK, 300 << 10])] {
                    let (mut p, mut l) = checked(size, 16);
                    for n in sizes {
                        let at = p as usize;
                        p = RelaxAlloc.realloc(p, l, n);
                        assert_eq!(p as usize, at, "{size} -> {n}");
                        l = Layout::from_size_align(n, 16).unwrap();
                        assert_eq!((used(), stats().1), ((n, false), before.1 + n));
                        assert!(std::slice::from_raw_parts(p, size.min(n)).iter().all(|&b| b == 0x5a));
                        std::ptr::write_bytes(p, 0x5a, n);
                    }
                    RelaxAlloc.dealloc(p, l);
                }
                let (p, l) = checked(CHUNK + 1, 16);
                RelaxAlloc.dealloc(p, l);
                assert_eq!(used(), (CHUNK + 1, true));
            }
        }
        trim();
        assert_eq!(stats(), before);
    }

    /// A large block shrunk to a fraction of its run gives the rest back at once, so one that
    /// outlives its job holds what it uses.
    #[test]
    fn a_shrunk_large_burst_block_gives_its_tail_back() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let (p, l) = {
            let _scope = test_scope();
            unsafe {
                let (p, l) = checked(16 * CHUNK, 16);
                let q = RelaxAlloc.realloc(p, l, 300 << 10);
                (q, Layout::from_size_align(300 << 10, 16).unwrap())
            }
        };
        let held = (300usize << 10).next_multiple_of(PAGE);
        assert_eq!(stats(), (before.0 + held, before.1 + l.size(), before.2 + 1));
        unsafe {
            assert!(std::slice::from_raw_parts(p, l.size()).iter().all(|&b| b == 0x5a));
            RelaxAlloc.dealloc(p, l);
        }
        // its 16 chunks of address space do not wait on the warm list for the 300 KB
        assert_eq!(stats(), before);
        // a block that uses its whole run does wait there
        let (p, l) = {
            let _scope = test_scope();
            unsafe { checked(300 << 10, 16) }
        };
        unsafe { RelaxAlloc.dealloc(p, l) };
        assert_eq!(stats(), (before.0 + held, before.1, before.2 + 1));
        trim();
        assert_eq!(stats(), before);
    }

    /// A scope that ends inside a `copy_out` of itself is not counted again when that returns, and
    /// one opened there goes on routing after it.
    #[test]
    fn scopes_may_end_and_begin_inside_copy_out() {
        let _serial = crate::zone_alloc::test_serial();
        let _phase = crate::zone_alloc::compiler();
        let count = || (DEPTH.with(Cell::get), SUSPENDED.with(Cell::get));
        let job = crate::zone_alloc::job("test", true);
        assert!(active());
        copy_out(|| drop(job));
        assert_eq!(count(), (0, 0));
        assert!(CURRENT.with(|c| c.get()).iter().all(|c| c.index == NONE));
        let outer = enter_scratch();
        let inner = copy_out(|| {
            assert!(!active());
            let inner = enter_scratch();
            assert!(active());
            copy_out(|| assert_eq!(count(), (0, 2)));
            assert_eq!(count(), (1, 1));
            inner
        });
        assert_eq!(count(), (2, 0));
        drop(outer);
        assert!(active());
        let _ = std::panic::catch_unwind(|| copy_out(|| std::panic::resume_unwind(Box::new(()))));
        assert_eq!(count(), (1, 0));
        drop(inner);
        assert_eq!(count(), (0, 0));
    }

    /// A trim inside a scope takes the thread's units back only in the use it had them in.
    #[test]
    fn a_trim_reattaches_only_the_same_use_of_a_unit() {
        let _serial = crate::zone_alloc::test_serial();
        for size in [64usize, 8192] {
            trim();
            let before = stats();
            let _scope = test_scope();
            unsafe {
                let (p, l) = checked(size, 16);
                let class = DEFAULT.class_idx(size, 16);
                let index = DEFAULT.current_of(class).index;
                let generation = unit_state(p, size).0;
                trim();
                assert_eq!(DEFAULT.current_of(class).index, index, "size {size}: the unit in use left its thread");
                DEFAULT.detach_thread();
                DEFAULT.attach_again(class, index, generation.wrapping_sub(1));
                assert_eq!(DEFAULT.current_of(class).index, NONE, "size {size}: another use of the unit was taken");
                DEFAULT.attach_again(class, index, generation);
                assert_eq!(DEFAULT.current_of(class).index, index);
                RelaxAlloc.dealloc(p, l);
            }
            trim();
            assert_eq!(stats(), before);
        }
    }

    /// A trim while jobs run leaves them their warm units and returns the rest; the last job to end
    /// returns all of them, so an idle process holds none.
    #[test]
    fn a_trim_beside_running_jobs_waits_for_the_last_to_end() {
        let _serial = crate::zone_alloc::test_serial();
        // Prime the calling thread's burst slot before trimming so a subsequent worker cannot
        // collide on slot 0 and have its warm chunks evicted by the caller's `burst_trim()`.
        {
            let _scope = test_scope();
            unsafe { let (p, l) = checked(8192, 16); RelaxAlloc.dealloc(p, l); }
        }
        trim();
        let before = stats();
        let (parked, go) = (Barrier::new(3), Barrier::new(3));
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    let _phase = crate::zone_alloc::compiler();
                    let _job = crate::zone_alloc::job("test", true);
                    let fill = || unsafe {
                        let blocks: Vec<_> = [64, 8192, 3 << 20].map(|size| checked(size, 16)).into();
                        for (p, l) in blocks { RelaxAlloc.dealloc(p, l); }
                    };
                    fill();
                    parked.wait();
                    go.wait();
                    fill();
                });
            }
            parked.wait();
            let warm = stats();
            assert!(warm.0 >= before.0 + (3 << 20) && warm.1 == before.1, "{warm:?}");
            let decommits = events()[E_DECOMMIT];
            crate::zone_alloc::burst_trim();
            assert_eq!((stats(), events()[E_DECOMMIT]), (warm, decommits), "the trim took a running job's units");
            go.wait();
        });
        assert_eq!(stats(), before, "the last job left warm units behind");
        // with no job open a trim returns everything itself
        {
            let _scope = test_scope();
            unsafe { let (p, l) = checked(8192, 16); RelaxAlloc.dealloc(p, l); }
        }
        assert!(stats().0 > before.0);
        crate::zone_alloc::burst_trim();
        assert_eq!(stats(), before);
    }

    /// A freed large block's run serves the next one of as many chunks without a commit, and a
    /// zeroed block from it reads as zeros.
    #[test]
    fn large_burst_blocks_reuse_a_warm_run_and_zero_it() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let _scope = test_scope();
        unsafe {
            let (p, l) = checked(3 << 20, 16);
            std::ptr::write_bytes(p, 0xee, l.size());
            RelaxAlloc.dealloc(p, l);
            let commits = events()[E_COMMIT];
            for size in [(2 << 20) + 1, 3 << 20, 4 << 20] {
                let l = Layout::from_size_align(size, 16).unwrap();
                let q = RelaxAlloc.alloc_zeroed(l);
                assert_eq!(q, p, "size {size}: the warm run was not reused");
                assert!(std::slice::from_raw_parts(q, size).iter().all(|&b| b == 0), "size {size}: old bytes");
                std::ptr::write_bytes(q, 0xee, size);
                RelaxAlloc.dealloc(q, l);
            }
            assert_eq!(events()[E_COMMIT], commits);
            // past the bound for one run it goes back at once
            let warm = stats();
            let (p, l) = checked(WARM_LARGE_ONE_MAX + 1, 16);
            RelaxAlloc.dealloc(p, l);
            assert_eq!(stats(), warm);
        }
        trim();
        assert_eq!(stats(), before);
    }

    #[test]
    fn free_slots_reused_and_full_chunks_survive_escape() {
        let _serial = crate::zone_alloc::test_serial();
        // (slot size, the unit the class fills, the bytes its first block commits there)
        for (size, unit, commit) in [(2048usize, SUB_CHUNK, SUB_CHUNK), (8192, CHUNK, FIRST_COMMIT)] {
            trim();
            let before = stats();
            let mut blocks = Vec::new();
            {
                let _scope = test_scope();
                unsafe {
                    // a whole chunk's worth and a little more: every unit but the last is full
                    let n = CHUNK / size + 17;
                    for _ in 0..n {
                        blocks.push(checked(size, 16));
                    }
                    assert_eq!(stats().0, before.0 + (n - 1) * size / unit * unit + commit, "size {size}");
                    let (p, l) = blocks.pop().unwrap();
                    RelaxAlloc.dealloc(p, l);
                    let (reuse, layout) = checked(size, 16);
                    assert_eq!(reuse, p);
                    blocks.push((reuse, layout));
                }
            }
            for (p, l) in blocks {
                unsafe {
                    RelaxAlloc.dealloc(p, l);
                }
            }
            trim();
            assert_eq!(stats(), before, "size {size}");
        }
    }

    #[test]
    fn exhausted_reservation_falls_back_and_counting_wrapper_works() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let _scope = test_scope();
        // Requesting more than the reservation must fail without altering pool state.
        let huge = Layout::from_size_align(RESERVE + CHUNK, 16).unwrap();
        assert!(unsafe { alloc(huge) }.is_null());
        // Temporarily occupy the virtual free list without committing payload pages.
        let run = lock(&DEFAULT.pool).take(MAX_ORDER).unwrap();
        unsafe {
            let l = Layout::from_size_align(123, 16).unwrap();
            let p = RelaxAlloc.alloc(l);
            assert!(!p.is_null() && !owns(p));
            RelaxAlloc.dealloc(p, l);
        }
        lock(&DEFAULT.pool).release(run, MAX_ORDER);
        unsafe {
            use crate::memstat::Counting;
            for align in [16, 4096] {
                let l = Layout::from_size_align(123, align).unwrap();
                let p = Counting.alloc_zeroed(l);
                assert!(!p.is_null() && owns(p));
                assert!(std::slice::from_raw_parts(p, 123).iter().all(|&b| b == 0));
                std::ptr::write_bytes(p, 0x71, 123);
                let q = Counting.realloc(p, l, 262145);
                assert!(!q.is_null() && owns(q));
                assert!(std::slice::from_raw_parts(q, 123)
                    .iter()
                    .all(|&b| b == 0x71));
                Counting.dealloc(q, Layout::from_size_align(262145, align).unwrap());
            }
        }
        trim();
        assert_eq!(stats(), before);
    }

    #[test]
    fn chunk_owner_and_shared_are_on_distinct_cache_lines() {
        use std::mem::{align_of, offset_of};
        let line = align_of::<CachePadded<u8>>();
        for (name, alignment, owner, shared) in [
            ("Chunk", align_of::<Chunk>(), offset_of!(Chunk, owner), offset_of!(Chunk, shared)),
            ("SubChunk", align_of::<SubChunk>(), offset_of!(SubChunk, owner), offset_of!(SubChunk, shared)),
        ] {
            assert_eq!(alignment, line, "{name} table alignment");
            assert_eq!(owner % line, 0, "{name} owner alignment");
            assert_eq!(shared % line, 0, "{name} shared alignment");
            assert!(shared >= owner + line, "{name} owner and shared occupy the same line");
        }
    }

    #[test]
    fn arena_ro_and_hot_locks_are_on_distinct_cache_lines() {
        use std::mem::{align_of, offset_of, size_of};
        let line = align_of::<CachePadded<u8>>();
        assert_eq!(offset_of!(Arena, ro), 0);
        assert_eq!(align_of::<ArenaTables>(), line);
        assert_eq!(size_of::<CachePadded<ArenaRo>>(), line, "read-mostly fields fit on one line");
        for (name, offset) in [
            ("counts", offset_of!(Arena, counts)), ("init", offset_of!(Arena, init)),
            ("trim_epoch", offset_of!(Arena, trim_epoch)), ("next", offset_of!(Arena, next)),
            ("growing", offset_of!(Arena, growing)), ("inside", offset_of!(Arena, inside)), ("warm", offset_of!(ArenaTables, warm)),
            ("warm_large", offset_of!(ArenaTables, warm_large)), ("warm_sub", offset_of!(ArenaTables, warm_sub)),
            ("pool", offset_of!(ArenaTables, pool)), ("listed", offset_of!(ArenaTables, listed)), ("partial", offset_of!(ArenaTables, partial)), ("sub_free", offset_of!(ArenaTables, sub_free)),
            ("sub_pool", offset_of!(ArenaTables, sub_pool)), ("sub_refill", offset_of!(ArenaTables, sub_refill)), ("headers", offset_of!(ArenaTables, headers)),
        ] {
            assert!(offset >= line, "{name} shares the read-mostly line");
            assert_eq!(offset % line, 0, "{name} must start on its own line");
        }
    }

    #[test]
    fn subchunk_layout_and_granule_partition_invariants() {
        assert_eq!(std::mem::size_of::<SubChunk>(), 256);
        assert_eq!((SUB_CHUNK, SUB_GRANULE, SUB_GRANULES), (128 << 10, 16 << 10, 8));
        for class in 0..SUB_CLASSES {
            let stride = STRIDE[class];
            assert!(stride % 16 == 0 && stride <= SMALL_MAX, "class {class}");
            let nslots = SUB_CHUNK / stride;
            // the slots that start in granule g are k0(g) .. k0(g + 1): every slot in one granule
            let mut next = 0;
            for g in 0..SUB_GRANULES {
                let k0 = sub_k0_off(g, stride) / stride;
                assert_eq!(k0, next, "stride {stride}: granule {g} starts at the slot the one before ended at");
                let end = if g + 1 < SUB_GRANULES { sub_k0_off(g + 1, stride) / stride } else { nslots };
                for k in k0..end {
                    let home = k * stride >> SUB_GRANULE_SHIFT;
                    assert_eq!(home, g, "stride {stride}: slot {k}");
                    // both free-list links fit inside the home granule
                    assert!(k * stride + 8 <= (home + 1) * SUB_GRANULE, "stride {stride}: slot {k}");
                    // and a slot overlaps at most the next granule
                    assert!(((k + 1) * stride - 1) >> SUB_GRANULE_SHIFT <= g + 1, "stride {stride}: slot {k}");
                }
                next = end;
            }
            assert_eq!(next, nslots, "stride {stride}");
        }
    }

    #[test]
    fn straddling_slot_protects_both_16k_granules_from_decommit() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        unsafe {
            // slot 341 of a 48-byte class spans [16368, 16416): granules 0 and 1
            let blocks: Vec<*mut u8> = (0..600).map(|_| alloc_48()).collect();
            let base = blocks[0] as usize;
            assert_eq!(base & (SUB_CHUNK - 1), 0);
            for (k, p) in blocks.iter().enumerate() {
                assert_eq!(*p as usize, base + k * 48, "slot {k}");
            }
            let kept = blocks[341];
            assert_eq!((kept as usize - base, (kept as usize - base + 47) >> SUB_GRANULE_SHIFT), (16368, 1));
            std::ptr::write_bytes(kept, 0xA5, 48);
            for (k, p) in blocks.iter().enumerate() {
                if k != 341 {
                    free_48(*p);
                }
            }
            trim();
            let s = sub_probe(kept);
            assert_eq!((s.granule_live[0], s.granule_live[1]), (1, 1), "the slot counts in both granules");
            assert_eq!(s.released_mask & 0b11, 0, "a granule under a live slot was given back");
            assert!(std::slice::from_raw_parts(kept, 48).iter().all(|&b| b == 0xA5));
            assert_eq!(sub_check(kept), vec![kept as usize]);
            free_48(kept);
            // empty: it stays the thread's, and the trim takes it out of use and decommits it
            let s = sub_probe(kept);
            assert_eq!((s.live, s.attached, s.committed), (0, true, SUB_CHUNK));
            trim();
            let s = sub_probe(kept);
            assert_eq!((s.in_use, s.attached, s.committed), (false, false, 0));
        }
        assert_eq!(stats(), before);
    }

    #[test]
    fn top_granule_bump_rollback_over_previously_unlinked_granule() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        unsafe {
            // granules 0, 1 and 2 carved to the byte: 1024 slots of 48 bytes
            let blocks: Vec<*mut u8> = (0..1024).map(|_| alloc_48()).collect();
            let base = blocks[0] as usize;
            let (low, high) = (blocks[5], blocks[700]);
            assert_eq!(((low as usize - base) >> SUB_GRANULE_SHIFT, (high as usize - base) >> SUB_GRANULE_SHIFT), (0, 2));
            std::ptr::write_bytes(low, 0x11, 48);
            std::ptr::write_bytes(high, 0x22, 48);
            for (k, p) in blocks.iter().enumerate() {
                if k != 5 && k != 700 {
                    free_48(*p);
                }
            }
            // trim 1: granule 1 is empty under a live granule 2: unlinked and given back (plus uncarved 3..8)
            trim();
            let s = sub_probe(low);
            assert_eq!((s.unlinked_mask, s.released_mask, s.bump), (0b010, 0b1111_1010, 1024 * 48));
            assert_eq!(s.free_head[1], 0);
            assert_eq!(sub_check(low), vec![low as usize, high as usize]);
            // trim 2: granule 2 empties: the bump rolls back over it and over granule 1
            free_48(high);
            trim();
            let s = sub_probe(low);
            assert_eq!(s.bump, sub_k0_off(1, 48));
            assert_eq!(s.bump, 16416);
            assert_eq!((s.unlinked_mask, s.released_mask), (0, 0b1111_1110));
            assert_eq!(sub_check(low), vec![low as usize]);
            // the freed slots and the rolled-back part serve the next blocks, in this sub-chunk
            let again: Vec<*mut u8> = (0..1000).map(|_| alloc_48()).collect();
            let mut spans: Vec<usize> = again.iter().map(|p| *p as usize).chain([low as usize]).collect();
            spans.sort();
            assert!(spans.windows(2).all(|w| w[0] + 48 <= w[1]), "two blocks overlap");
            assert!(again.iter().all(|p| (*p as usize) & !(SUB_CHUNK - 1) == base));
            for p in &again {
                std::ptr::write_bytes(*p, 0x33, 48);
            }
            assert!(std::slice::from_raw_parts(low, 48).iter().all(|&b| b == 0x11));
            assert_eq!(sub_check(low).len(), 1001);
            assert_eq!(sub_probe(low).released_mask, 0b1111_1000, "carved granules in use again are counted again");
            for p in again {
                free_48(p);
            }
            free_48(low);
        }
        trim();
        assert_eq!(stats(), before);
    }

    /// Large zeroed runs past 64 MB (dozens of chunks, each with a history of its own) come out
    /// whole while other workers churn sub-chunks, warm chunks and runs, free each
    /// other's blocks, hand their shards back, and a trimmer drains everything under them. Every
    /// 16 KB page of a run reads zero and is written; every block keeps its pattern until freed.
    #[test]
    fn large_zeroed_runs_stay_whole_under_churn_handbacks_and_trims() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trimmer = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    trim();
                    std::thread::yield_now();
                }
            })
        };
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<(usize, Layout, u8)>>(4);
        let freer = std::thread::spawn(move || {
            for batch in rx {
                for (p, l, tag) in batch {
                    unsafe {
                        assert!(std::slice::from_raw_parts(p as *const u8, l.size()).iter().all(|&b| b == tag), "block {p:#x} damaged");
                        RelaxAlloc.dealloc(p as *mut u8, l);
                    }
                }
            }
        });
        let workers: Vec<_> = (0..4u64).map(|k| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _scope = test_scope();
                let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ (k + 1).wrapping_mul(0x2545_f491_4f6c_dd1d);
                let mut next = move |n: usize| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed % n as u64) as usize
                };
                let mut live: Vec<(usize, Layout, u8)> = Vec::new();
                let mut out = Vec::new();
                for i in 0..1500usize {
                    if i % 500 == 250 {
                        // a run of 65..69 chunks, as the faulting block was
                        let size = (64 << 20) + (1 << 20) + next(4 << 20);
                        let l = Layout::from_size_align(size, 16).unwrap();
                        unsafe {
                            let p = RelaxAlloc.alloc_zeroed(l);
                            assert!(!p.is_null() && owns(p), "a {size}-byte zeroed run");
                            for at in (0..size).step_by(16 << 10).chain([size - 1]) {
                                assert_eq!(*p.add(at), 0, "run {p:p} not zero at {at:#x}");
                                *p.add(at) = 0xa5;
                            }
                            RelaxAlloc.dealloc(p, l);
                        }
                    }
                    if live.len() < 300 && (live.is_empty() || next(100) < 55) {
                        let size = match next(100) {
                            0..=59 => 1 + next(SMALL_MAX),
                            60..=89 => SMALL_MAX + 1 + next(1 << MAX_SHIFT),
                            _ => (1 << MAX_SHIFT) + 1 + next(6 << 20),
                        };
                        let tag = (next(250) + 1) as u8;
                        let l = Layout::from_size_align(size, [8, 16, 64][next(3)]).unwrap();
                        unsafe {
                            let p = RelaxAlloc.alloc(l);
                            assert!(!p.is_null() && owns(p));
                            std::ptr::write_bytes(p, tag, size);
                            let b = (p as usize, l, tag);
                            if next(4) == 0 { out.push(b) } else { live.push(b) }
                        }
                        if out.len() == 32 {
                            tx.send(std::mem::take(&mut out)).unwrap();
                        }
                    } else {
                        let (p, l, tag) = live.swap_remove(next(live.len()));
                        unsafe {
                            assert!(std::slice::from_raw_parts(p as *const u8, l.size()).iter().all(|&b| b == tag), "block {p:#x} damaged");
                            RelaxAlloc.dealloc(p as *mut u8, l);
                        }
                    }
                    if i % 97 == 0 {
                        hand_back_burst();
                    }
                }
                for (p, l, tag) in live {
                    unsafe {
                        assert!(std::slice::from_raw_parts(p as *const u8, l.size()).iter().all(|&b| b == tag), "block {p:#x} damaged");
                        RelaxAlloc.dealloc(p as *mut u8, l);
                    }
                }
                tx.send(out).unwrap();
                hand_back_burst();
            })
        }).collect();
        drop(tx);
        for w in workers {
            w.join().unwrap();
        }
        freer.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        trimmer.join().unwrap();
        trim();
        assert_eq!(stats(), before);
    }

    /// Warm units fill every stripe from one thread, within the list's bounds, and any thread
    /// takes them all back.
    #[test]
    fn warm_stripes_share_one_bound_and_are_stolen_from() {
        // SAFETY: all-zero is an empty list.
        let warm: Box<Warm<WARM_SUB_BYTES_MAX>> = unsafe { Box::new_zeroed().assume_init() };
        for touched in [16, WARM_SUB_TOUCHED_MAX, SUB_CHUNK] {
            let mut put = 0;
            while warm.put(put, touched) {
                put += 1;
            }
            assert_eq!(put, WARM_MAX.min(WARM_SUB_BYTES_MAX / touched));
            assert_eq!((warm.stocked.get(), warm.full.get()), (u16::MAX, u16::MAX));
            let mut got: Vec<usize> = std::thread::scope(|s| {
                let takers: Vec<_> = (0..4).map(|_| s.spawn(|| std::iter::from_fn(|| warm.take()).collect::<Vec<_>>())).collect();
                takers.into_iter().flat_map(|t| t.join().unwrap()).collect()
            });
            got.sort();
            assert!(got.into_iter().eq(0..put), "each unit comes back once");
            assert_eq!((warm.stocked.get(), warm.full.get()), (0, 0));
        }
        // units of both sizes (a program heap's sub-chunks wait warm at any fill) keep the byte bound
        let size = |i: usize| [SUB_CHUNK, WARM_SUB_TOUCHED_MAX, WARM_SUB_TOUCHED_MAX][i % 3];
        let put = (0..).take_while(|&i| warm.put(i, size(i))).count();
        let bytes: usize = (0..put).map(size).sum();
        assert!(bytes <= WARM_SUB_BYTES_MAX && bytes > WARM_SUB_BYTES_MAX / 2, "{put} units, {bytes} bytes");
        assert_eq!(std::iter::from_fn(|| warm.take()).count(), put);
        assert_eq!((warm.stocked.get(), warm.full.get()), (0, 0));
        // four units of 124 KB leave 16 KB in each stripe, and a unit that size takes it
        let room = 16 << 10;
        assert!((0..4 * STRIPES).all(|i| warm.put(i, SUB_CHUNK - (4 << 10))));
        assert_eq!(warm.full.get(), 0);
        assert!((0..STRIPES).all(|i| warm.put(4 * STRIPES + i, room)), "a stripe with room refused a unit");
        assert!(!warm.put(5 * STRIPES, 16));
        assert_eq!(warm.full.get(), u16::MAX);
        assert_eq!(std::iter::from_fn(|| warm.take()).count(), 5 * STRIPES);
        assert_eq!((warm.stocked.get(), warm.full.get()), (0, 0));
        assert_eq!(stripes_from_own(u16::MAX).next(), Some(stripe()));
        let mut all: Vec<usize> = stripes_from_own(u16::MAX).collect();
        all.sort();
        assert!(all.into_iter().eq(0..STRIPES));
    }

    /// Threads that race for the sub-chunks of a region's last whole chunk never find the region full
    /// while one is free: not while another thread cuts the chunk, nor while it goes back whole.
    #[test]
    fn racing_threads_share_the_last_chunk_without_false_exhaustion() {
        let _serial = crate::zone_alloc::test_serial();
        SUBS_FOR_NEW_HEAPS.with(|s| s.set(true));
        let a = Arena::create();
        SUBS_FOR_NEW_HEAPS.with(|s| s.set(false));
        let a = &*a.unwrap();
        for order in (0..MAX_ORDER).rev() {
            assert!(lock(&a.pool).take_units(1 << order).is_some());
        }
        let last = {
            let mut pool = lock(&a.pool);
            let last = pool.take_units(1).unwrap();
            assert!(pool.take_units(1).is_none(), "one whole chunk is left");
            pool.release_units(last, 1);
            last
        };
        let mut got: Vec<usize> = std::thread::scope(|s| {
            // the first thread has the chunk out of the pool and cannot list its sub-chunks yet
            let stripe = lock(&a.sub_pool[cut_stripe(last)]);
            let mut takers = vec![s.spawn(|| a.take_sub())];
            while lock(&a.pool).heads[0] != 0 {
                std::thread::yield_now();
            }
            let started = Arc::new(Barrier::new(SUBS_PER_CHUNK));
            for _ in 1..SUBS_PER_CHUNK {
                let started = started.clone();
                takers.push(s.spawn(move || {
                    started.wait();
                    a.take_sub()
                }));
            }
            started.wait();
            std::thread::sleep(std::time::Duration::from_millis(20));
            drop(stripe);
            takers.into_iter().map(|t| t.join().unwrap().expect("a chunk being cut is not a full region")).collect()
        });
        got.sort();
        assert!(got.iter().copied().eq((0..SUBS_PER_CHUNK).map(|j| last * SUBS_PER_CHUNK + j)), "each sub-chunk once");
        assert_eq!(a.take_sub(), Err(3), "the region is full");
        for i in got {
            a.sub_give_back(i);
        }
        // each thread holds one at most, so one is free whenever a thread asks
        std::thread::scope(|s| {
            for _ in 0..SUBS_PER_CHUNK {
                s.spawn(|| for _ in 0..1000 {
                    a.sub_give_back(a.take_sub().expect("a sub-chunk is free"));
                });
            }
        });
        assert_eq!(a.sub_free.get(), 0);
        assert_eq!(lock(&a.pool).take_units(1), Some(last), "the chunk is whole again");
    }

    #[test]
    fn subdivided_superchunk_returns_to_buddy_pool_when_all_16_empty() {
        let _serial = crate::zone_alloc::test_serial();
        trim();
        let before = stats();
        let per_sub = SUB_CHUNK / 64;
        // two chunks' worth of sub-chunks: at least one chunk is cut for this test alone
        let mut blocks: Vec<(*mut u8, Layout)> = Vec::with_capacity(2 * SUBS_PER_CHUNK * per_sub);
        let _scope = test_scope();
        unsafe {
            for _ in 0..2 * SUBS_PER_CHUNK * per_sub {
                blocks.push(checked(64, 16));
            }
            let base = DEFAULT.base.load(Ordering::Relaxed);
            let mut subs: Vec<usize> = blocks.iter().map(|(p, _)| (*p as usize - base) >> SUB_SHIFT).collect();
            subs.dedup();
            assert_eq!(subs.len(), 2 * SUBS_PER_CHUNK, "each sub-chunk is filled before the next is taken");
            let mut chunks: Vec<usize> = subs.iter().map(|i| i / SUBS_PER_CHUNK).collect();
            chunks.dedup();
            let whole = *chunks.iter().find(|&&c| subs.iter().filter(|&&i| i / SUBS_PER_CHUNK == c).count() == SUBS_PER_CHUNK).expect("a chunk whose sub-chunks are all this test's");
            assert!(DEFAULT.headers[whole].shared.subdivided.load(Ordering::Acquire));
            assert_eq!(lock(&DEFAULT.headers[whole].shared.state).committed, 0, "a cut chunk commits through its sub-chunks only");
            assert_eq!(stats().0, before.0 + 2 * CHUNK);
            for (p, l) in blocks.drain(..) {
                RelaxAlloc.dealloc(p, l);
            }
            trim();
            assert_eq!(stats(), before);
            for &c in &chunks {
                assert!(!DEFAULT.headers[c].shared.subdivided.load(Ordering::Acquire), "chunk {c} is still cut");
                assert_eq!(sub_probe((base + c * CHUNK) as *const u8).free_mask, 0);
            }
            assert_eq!(DEFAULT.sub_free.get(), 0, "no cut chunk is left with a free sub-chunk");
            // back in the pool whole: a 2 MB block takes one of them, and reads as zeros
            let l = Layout::from_size_align(CHUNK, 16).unwrap();
            let big = RelaxAlloc.alloc_zeroed(l);
            assert!(!big.is_null() && owns(big));
            assert!(chunks.contains(&((big as usize - base) / CHUNK)), "the pool did not hand the freed chunk out again");
            assert!(std::slice::from_raw_parts(big, CHUNK).iter().all(|&b| b == 0));
            RelaxAlloc.dealloc(big, l);
        }
        drop(_scope);
        trim();
        assert_eq!(stats(), before);
    }
}
