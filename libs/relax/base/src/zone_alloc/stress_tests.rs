// Stress tests of the compiler arena's thread-owned fast paths (included in `routing_tests`):
// threads allocating and freeing their own and each other's blocks, chunk handoff when a chunk
// fills, threads ending with live blocks, and accounting that must return to where it started.

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    /// Mostly small sizes of every class, now and then a block of several hundred KB or MB.
    fn size(&mut self) -> usize {
        match self.below(1000) {
            0 => (256 << 10) + 1 + self.below(3 << 20),
            1..=20 => (1 << 12) + self.below(250 << 10),
            21..=300 => 1 + self.below(4096),
            _ => 1 + self.below(600),
        }
    }
}

/// A block with the pattern it must still hold when it is freed.
#[derive(Clone, Copy)]
struct Block {
    p: usize,
    size: usize,
    align: usize,
    tag: u8,
}
impl Block {
    unsafe fn make(size: usize, align: usize, tag: u8) -> Block {
        let (p, _) = put(size, align, tag);
        assert!(compiler::owns(p), "a compiler-phase block must be in the arena");
        assert_eq!(p as usize % align, 0);
        Block { p: p as usize, size, align, tag }
    }
    /// The pattern is checked at both ends and a few places inside: a block overlapping another
    /// one, or a slot handed out twice, shows as a changed byte.
    unsafe fn check(&self) {
        let p = self.p as *mut u8;
        let n = self.size;
        let probes = [0, n / 3, n / 2, (2 * n) / 3, n - 1];
        for &i in &probes {
            assert_eq!(*p.add(i), self.tag, "block {:#x} (size {}) damaged at {}", self.p, n, i);
        }
        if n <= 4096 {
            assert!(all_eq(p, n, self.tag), "block {:#x} (size {}) damaged", self.p, n);
        }
    }
    unsafe fn free(self) {
        self.check();
        RelaxAlloc.dealloc(self.p as *mut u8, Layout::from_size_align(self.size, self.align).unwrap());
    }
}

fn live_bytes() -> usize {
    compiler_stats().1
}

/// The state every test must leave behind: nothing live, no chunk this test committed still held.
fn assert_back_to(live: usize, chunks: usize) {
    compiler_trim();
    assert_eq!(live_bytes(), live, "live bytes after every block was freed");
    let exits = |i: usize| compiler::EXIT_COUNTS[i].load(Ordering::Relaxed);
    assert!(compiler_stats().2 <= chunks, "chunks {} > {chunks} after the trim (thread exits so far: {} armed, {} run; chunk states {:?})", compiler_stats().2, exits(0), exits(1), compiler::states());
}

#[test]
fn threads_alloc_and_free_random_blocks_and_the_accounting_returns() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    let workers: Vec<_> = (0..8u64)
        .map(|k| {
            std::thread::spawn(move || {
                let _g = compiler_thread();
                let mut rng = Rng(0x9e3779b97f4a7c15 ^ (k + 1).wrapping_mul(0x1234567));
                let mut live: Vec<Block> = Vec::new();
                for i in 0..120_000usize {
                    if live.len() < 400 && (live.is_empty() || rng.below(100) < 55) {
                        let size = rng.size();
                        let align = [8, 8, 8, 16, 64][rng.below(5)];
                        live.push(unsafe { Block::make(size, align, (rng.below(250) + 1) as u8) });
                    } else {
                        let b = live.swap_remove(rng.below(live.len()));
                        unsafe { b.free() };
                    }
                    if i % 20_000 == 0 {
                        for b in &live {
                            unsafe { b.check() };
                        }
                    }
                }
                for b in live {
                    unsafe { b.free() };
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    assert_back_to(live0, chunks0);
}

#[test]
fn blocks_freed_by_other_threads_are_reused_and_accounted() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    const ROUNDS: usize = 60;
    // allocators allocate a batch per round and send it to a freer; the freers free other
    // threads' blocks; the allocators keep allocating into the slots those frees return
    let (txs, rxs): (Vec<_>, Vec<_>) = (0..4).map(|_| std::sync::mpsc::sync_channel::<Vec<Block>>(4)).unzip();
    let freers: Vec<_> = rxs
        .into_iter()
        .map(|rx| {
            std::thread::spawn(move || {
                let _g = compiler_thread();
                for batch in rx {
                    for b in batch {
                        unsafe { b.free() };
                    }
                }
            })
        })
        .collect();
    let allocators: Vec<_> = (0..4usize)
        .map(|k| {
            let txs = txs.clone();
            std::thread::spawn(move || {
                let _g = compiler_thread();
                let mut rng = Rng(0xabcdef12345 + k as u64 * 7919);
                for round in 0..ROUNDS {
                    let batch: Vec<Block> = (0..2500)
                        .map(|_| unsafe { Block::make(1 + rng.below(900), 8, (k * 50 + round % 50 + 1) as u8) })
                        .collect();
                    txs[(k + round) % 4].send(batch).unwrap();
                }
            })
        })
        .collect();
    drop(txs);
    for a in allocators {
        a.join().unwrap();
    }
    for f in freers {
        f.join().unwrap();
    }
    assert_back_to(live0, chunks0);
    // the committed memory stays bounded: 4 x 60 x 2500 x ~450 B = 270 MB allocated in all, but the
    // freed slots were taken back (drained from the remote lists / the partial list) and reused
    let peak = compiler_stats().2;
    assert!(peak <= chunks0 + 2, "chunks after: {peak}");
}

#[test]
fn a_full_chunk_is_handed_off_and_its_slots_come_back_without_overlap() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    let _g = compiler();
    let mut rng = Rng(77);
    let mut blocks: Vec<Block> = Vec::new();
    // a few classes, several chunks each
    for round in 0..6 {
        for _ in 0..40_000 {
            let size = [24usize, 100, 300, 1000][rng.below(4)];
            blocks.push(unsafe { Block::make(size, 8, (round * 40 + 1) as u8) });
        }
        // free a random third: the chunks that are full now get listed, the current ones keep their slots
        let mut kept = Vec::new();
        for b in blocks.drain(..) {
            if rng.below(3) == 0 {
                unsafe { b.free() };
            } else {
                kept.push(b);
            }
        }
        blocks = kept;
    }
    // no two live blocks overlap
    let mut spans: Vec<(usize, usize)> = blocks.iter().map(|b| (b.p, b.p + b.size)).collect();
    spans.sort();
    for w in spans.windows(2) {
        assert!(w[0].1 <= w[1].0, "blocks overlap: {:x?} {:x?}", w[0], w[1]);
    }
    for b in &blocks {
        unsafe { b.check() };
    }
    for b in blocks {
        unsafe { b.free() };
    }
    assert_back_to(live0, chunks0);
}

#[test]
fn threads_that_end_with_live_blocks_hand_their_chunks_back() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    let mut kept: Vec<Block> = Vec::new();
    for round in 0..120u64 {
        // no compiler_thread(): the thread's destructor hands its chunks back
        let blocks = std::thread::spawn(move || {
            let _g = compiler();
            let mut rng = Rng(round * 31 + 5);
            let mut mine = Vec::new();
            let mut ours = Vec::new();
            for _ in 0..300 {
                let b = unsafe { Block::make(1 + rng.below(3000), 8, (round % 200 + 1) as u8) };
                if rng.below(4) == 0 { ours.push(b) } else { mine.push(b) }
            }
            for b in ours {
                unsafe { b.free() };
            }
            mine
        })
        .join()
        .unwrap();
        kept.extend(blocks);
        // free some of the earlier threads' blocks from here, the rest later
        if round % 3 == 2 {
            let half = kept.len() / 2;
            for b in kept.drain(..half) {
                unsafe { b.free() };
            }
        }
    }
    // the dead threads' chunks carry live blocks only; nothing leaked beyond them
    for b in &kept {
        unsafe { b.check() };
    }
    // fresh allocations must not land on a live block
    let _g = compiler();
    let fresh: Vec<Block> = (0..20_000).map(|i| unsafe { Block::make(1 + i % 2000, 8, 0xEE) }).collect();
    for b in &kept {
        unsafe { b.check() };
    }
    for b in fresh {
        unsafe { b.free() };
    }
    for b in kept {
        unsafe { b.free() };
    }
    drop(_g);
    assert_back_to(live0, chunks0);
}

#[test]
fn frees_racing_with_the_owner_ending_lose_nothing() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    for round in 0..150u64 {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<Block>>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let freers: Vec<_> = (0..3)
            .map(|_| {
                let rx = rx.clone();
                std::thread::spawn(move || loop {
                    let batch = match rx.lock().unwrap().recv() {
                        Ok(b) => b,
                        Err(_) => return,
                    };
                    for b in batch {
                        unsafe { b.free() };
                    }
                })
            })
            .collect();
        let owner = std::thread::spawn(move || {
            let _g = compiler();
            let mut rng = Rng(round + 99);
            for _ in 0..8 {
                let batch: Vec<Block> = (0..300).map(|_| unsafe { Block::make(1 + rng.below(700), 8, 0x5a) }).collect();
                tx.send(batch).unwrap();
            }
            // ends at once: its chunks are handed back while the freers are still freeing into them
        });
        owner.join().unwrap();
        for f in freers {
            f.join().unwrap();
        }
    }
    // everything freed: allocate again over the same chunks, nothing may overlap or be lost
    let _g = compiler();
    let fresh: Vec<Block> = (0..30_000).map(|i| unsafe { Block::make(1 + i % 700, 8, 0xA7) }).collect();
    let mut spans: Vec<(usize, usize)> = fresh.iter().map(|b| (b.p, b.p + b.size)).collect();
    spans.sort();
    for w in spans.windows(2) {
        assert!(w[0].1 <= w[1].0, "blocks overlap: {:x?} {:x?}", w[0], w[1]);
    }
    for b in fresh {
        unsafe { b.free() };
    }
    drop(_g);
    assert_back_to(live0, chunks0);
}

thread_local! {
    static LATE: Late = const { Late };
}
/// Allocates in the compiler phase from its destructor, which runs after the allocator's own
/// thread-exit hook (registered later, so destroyed earlier... this one is touched first and so
/// runs last): the thread has handed its chunks back and takes no new ones.
struct Late;
impl Drop for Late {
    fn drop(&mut self) {
        let _g = compiler();
        let mut v = Vec::new();
        for i in 0..2000usize {
            v.push(unsafe { Block::make(16 + i % 700, 16, 0x3c) });
        }
        for b in v.drain(..1000) {
            unsafe { b.free() };
        }
        // handed to the main thread through a static: freed by it
        LEFT.lock().unwrap().extend(v.into_iter().map(|b| (b.p, b.size, b.align, b.tag)));
    }
}
static LEFT: relax_session::sync::Mutex<Vec<(usize, usize, usize, u8)>> = relax_session::sync::Mutex::new(Vec::new());

#[test]
fn a_thread_allocating_after_its_exit_hook_still_works() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    for _ in 0..20 {
        std::thread::spawn(|| {
            LATE.with(|_| {});
            let _g = compiler();
            let b = unsafe { Block::make(100, 8, 1) }; // arms the exit hook
            unsafe { b.free() };
        })
        .join()
        .unwrap();
    }
    let left: Vec<_> = std::mem::take(&mut *LEFT.lock().unwrap());
    assert_eq!(left.len(), 20 * 1000);
    for (p, size, align, tag) in left {
        unsafe { Block { p, size, align, tag }.free() };
    }
    assert_back_to(live0, chunks0);
}


#[test]
fn a_chunk_is_committed_as_it_is_carved() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    let committed0 = compiler_stats().0;
    let _g = compiler();
    // another thread starts a chunk and leaves it, with its block in it, for this one to carve on
    let left = std::thread::spawn(|| {
        let _g = compiler();
        unsafe { Block::make(3000, 8, 1) }
    }).join().unwrap();
    if cfg!(windows) {
        assert!(compiler_stats().0 <= committed0 + (256 << 10), "one block commits the start of a chunk");
    }
    // past the commit a write faults, and `make` writes every block: 3000-byte blocks sit in 3072-byte slots
    let n = 2 * compiler::CHUNK / 3072;
    let blocks: Vec<Block> = (0..n).map(|i| unsafe { Block::make(3000, 8, (i % 200 + 1) as u8) }).collect();
    assert!(compiler_stats().0 >= committed0 + n * 3072);
    for b in blocks {
        unsafe { b.free() };
    }
    unsafe { left.free() };
    drop(_g);
    assert_back_to(live0, chunks0);
}

#[test]
fn an_emptied_chunk_is_released_when_it_was_carved_far_and_kept_when_it_was_not() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    let committed0 = compiler_stats().0;
    let _g = compiler();
    // 100-byte blocks sit in 112-byte slots: 6,500 of them carve 728 KB, five sub-chunks and
    // more than half of a sixth (a thread keeps an emptied one carved under 32 KB)
    let big: Vec<Block> = (0..6_500).map(|i| unsafe { Block::make(100, 8, (i % 200 + 1) as u8) }).collect();
    assert!(compiler_stats().0 >= committed0 + (672 << 10));
    for b in big {
        unsafe { b.free() };
    }
    assert_eq!(compiler_stats().0, committed0, "the emptied, far-carved chunk went back without a trim");
    // a few blocks of another class: the chunk stays the thread's after they are freed
    let small: Vec<Block> = (0..50).map(|i| unsafe { Block::make(200, 8, (i % 200 + 1) as u8) }).collect();
    let held = compiler_stats().0;
    assert!(held > committed0);
    for b in small {
        unsafe { b.free() };
    }
    assert_eq!(compiler_stats().0, held, "a lightly carved chunk is kept for the next block");
    drop(_g);
    assert_back_to(live0, chunks0);
}

#[test]
fn subchunk_multithreaded_alloc_free_trim_stress() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    // a thread that trims and marks everything old every 2 ms, under the allocators' feet
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let trimmer = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                compiler_trim();
                compiler_mark_old();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })
    };
    let (txs, rxs): (Vec<_>, Vec<_>) = (0..4).map(|_| std::sync::mpsc::sync_channel::<Vec<Block>>(8)).unzip();
    let freers: Vec<_> = rxs
        .into_iter()
        .map(|rx| {
            std::thread::spawn(move || {
                let _g = compiler_thread();
                for batch in rx {
                    for b in batch {
                        unsafe { b.free() };
                    }
                }
            })
        })
        .collect();
    // 8 x 25,000 operations: mostly small blocks of every sub-chunk class, fine and aligned, now
    // and then a medium or large one; a third of the blocks is freed by another thread
    let allocators: Vec<_> = (0..8usize)
        .map(|k| {
            let txs = txs.clone();
            std::thread::spawn(move || {
                let _g = compiler_thread();
                let mut rng = Rng(0x51ab_c0de_1234_5678 ^ (k as u64 + 1).wrapping_mul(0x9e37_79b9));
                let mut live: Vec<Block> = Vec::new();
                let mut out: Vec<Block> = Vec::new();
                for i in 0..25_000usize {
                    if live.len() < 600 && (live.is_empty() || rng.below(100) < 58) {
                        let (size, align) = match rng.below(20) {
                            0 => (rng.size(), 8),
                            1..=3 => (1 + rng.below(4096), [32, 64, 256, 4096][rng.below(4)]),
                            _ => (1 + rng.below(4096), 8),
                        };
                        let b = unsafe { Block::make(size, align, (rng.below(250) + 1) as u8) };
                        if rng.below(3) == 0 {
                            out.push(b);
                            if out.len() == 64 {
                                txs[(k + i) % 4].send(std::mem::take(&mut out)).unwrap();
                            }
                        } else {
                            live.push(b);
                        }
                    } else {
                        let b = live.swap_remove(rng.below(live.len()));
                        unsafe { b.free() };
                    }
                    if i % 5_000 == 0 {
                        for b in &live {
                            unsafe { b.check() };
                        }
                    }
                }
                // no two of the thread's live blocks overlap
                let mut spans: Vec<(usize, usize)> = live.iter().map(|b| (b.p, b.p + b.size)).collect();
                spans.sort();
                for w in spans.windows(2) {
                    assert!(w[0].1 <= w[1].0, "blocks overlap: {:x?} {:x?}", w[0], w[1]);
                }
                for b in live {
                    unsafe { b.free() };
                }
                txs[k % 4].send(out).unwrap();
            })
        })
        .collect();
    drop(txs);
    for a in allocators {
        a.join().unwrap();
    }
    for f in freers {
        f.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    trimmer.join().unwrap();
    assert_back_to(live0, chunks0);

    // A thread that only frees hands its chunks back after another thread's trim, at a tick of its
    // frees: it never reaches the allocation slow path that would.
    let _g = compiler();
    let per_sub = compiler::SUB_CHUNK / 64;
    let mut blocks: Vec<Block> = (0..per_sub + per_sub / 2).map(|i| unsafe { Block::make(64, 8, (i % 200 + 1) as u8) }).collect();
    let current = blocks[per_sub + 1].p as *const u8;
    for b in blocks.drain(per_sub + 1 + 100..) {
        unsafe { b.free() };
    }
    assert!(compiler::sub_probe(current).attached, "the thread's current sub-chunk stays its own between trims");
    std::thread::spawn(compiler_trim).join().unwrap();
    for b in blocks.drain(per_sub + 1 + 10..) {
        unsafe { b.free() };
    }
    let s = compiler::sub_probe(current);
    assert!(!s.attached && s.listed, "a busy thread kept its sub-chunk past a trim (attached {}, listed {})", s.attached, s.listed);
    for b in blocks {
        unsafe { b.free() };
    }
    drop(_g);
    assert_back_to(live0, chunks0);
}

/// Free slots one thread leaves listed serve every other thread, whichever stripe they are on,
/// before the arena commits anything: the stripes add no memory.
#[test]
fn listed_units_of_every_stripe_are_taken_before_fresh_pages() {
    let _s = serial();
    compiler_trim();
    let (live0, chunks0) = (live_bytes(), compiler_stats().2);
    const UNITS: usize = 48;
    let per_sub = compiler::SUB_CHUNK / 64;
    // every other slot of UNITS sub-chunks free, all of them listed when the thread ends
    let mut kept = std::thread::spawn(move || {
        let _g = compiler_thread();
        let blocks: Vec<Block> = (0..UNITS * per_sub).map(|i| unsafe { Block::make(64, 8, (i % 200 + 1) as u8) }).collect();
        let (kept, freed): (Vec<_>, Vec<_>) = blocks.into_iter().enumerate().partition(|(i, _)| i % 2 == 0);
        for (_, b) in freed {
            unsafe { b.free() };
        }
        kept.into_iter().map(|(_, b)| b).collect::<Vec<_>>()
    }).join().unwrap();
    let unit = |b: &Block| b.p & !(compiler::SUB_CHUNK - 1);
    let units: std::collections::BTreeSet<usize> = kept.iter().map(unit).collect();
    assert_eq!(units.len(), UNITS);
    let committed = compiler_stats().0;
    // the threads fill the free slots exactly: a stripe left out would show as fresh sub-chunks
    let start = std::sync::Arc::new(std::sync::Barrier::new(8));
    let takers: Vec<_> = (0..8u8).map(|k| {
        let start = start.clone();
        std::thread::spawn(move || {
            let _g = compiler_thread();
            start.wait();
            (0..UNITS / 8 * per_sub / 2).map(|_| unsafe { Block::make(64, 8, k + 201) }).collect::<Vec<_>>()
        })
    }).collect();
    for t in takers {
        let taken = t.join().unwrap();
        assert!(taken.iter().all(|b| units.contains(&unit(b))), "a fresh sub-chunk was taken beside {UNITS} half-empty ones");
        kept.extend(taken);
    }
    assert!(compiler_stats().0 <= committed, "fresh pages beside {UNITS} half-empty sub-chunks");
    let mut spans: Vec<usize> = kept.iter().map(|b| b.p).collect();
    spans.sort();
    assert!(spans.windows(2).all(|w| w[0] + 64 <= w[1]), "a slot was handed out twice");
    for b in kept {
        unsafe { b.free() };
    }
    assert_back_to(live0, chunks0);
}

/// Reallocates a block, checking that what it held moved with it.
unsafe fn resized(b: Block, size: usize) -> Block {
    b.check();
    let q = RelaxAlloc.realloc(b.p as *mut u8, Layout::from_size_align(b.size, b.align).unwrap(), size);
    assert!(!q.is_null() && q as usize % b.align == 0);
    assert!(all_eq(q, b.size.min(size), b.tag), "{} -> {size} bytes lost their contents", b.size);
    std::ptr::write_bytes(q, b.tag, size);
    Block { p: q as usize, size, ..b }
}

/// A job reallocates another thread's blocks while that thread's job still carves in their units (the
/// old blocks go on the remote lists), and again once that job has handed the units back.
#[test]
fn a_job_reallocates_foreign_blocks_before_and_after_their_handoff() {
    let _s = serial();
    burst_trim();
    let before = burst_stats();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<Block>>();
    let (resume, resumed) = std::sync::mpsc::channel::<()>();
    std::thread::scope(move |s| {
        s.spawn(move || {
            let _g = compiler_thread();
            let _job = job("owner", true);
            let make = |tag| unsafe { Block { p: put(64, 8, tag).0 as usize, size: 64, align: 8, tag } };
            let blocks: Vec<Block> = copy_out(|| Vec::with_capacity(200));
            let blocks = (1..=200).fold(blocks, |mut v, tag| { v.push(make(tag)); v });
            copy_out(|| tx.send(blocks).unwrap());
            resumed.recv().unwrap();
            // the freed slots are the owner's again: the same unit serves the next blocks
            let again: Vec<Block> = (1..=200).map(make).collect();
            for b in again { unsafe { b.free() } }
        });
        let _g = compiler_thread();
        let _job = job("receiver", true);
        let mut blocks = rx.recv().unwrap();
        let attached = |b: &Block| burst::sub_probe(b.p as *const u8).attached;
        // grown into this job's own units, or out of the arena
        let resize = |blocks: Vec<Block>| for (i, b) in blocks.into_iter().enumerate() {
            unsafe {
                let b = if i % 2 == 0 { resized(b, 200) } else { copy_out(|| resized(b, 200)) };
                assert_eq!(burst_owns(b.p as *const u8), i % 2 == 0);
                b.free();
            }
        };
        let late = blocks.split_off(100);
        assert!(blocks.iter().chain(&late).all(attached), "the owner's job still holds the units");
        resize(blocks);
        assert!(late.iter().all(attached));
        resume.send(()).unwrap();
        // the owner's end of the channel goes with its thread's closure, after its job
        assert!(rx.recv().is_err());
        assert!(!late.iter().any(attached), "the owner's job handed the units back");
        resize(late);
    });
    burst_trim();
    assert_eq!(burst_stats(), before);
}

/// Jobs on many threads allocate, grow, shrink and free in the burst arena, free and reallocate each
/// other's blocks while the owner allocates and after its job ended, and unwind, beside a thread
/// that trims and one that reads the arena's states.
#[test]
fn burst_jobs_share_frees_reallocs_and_unwinds_beside_trims() {
    /// Ends the helper threads, also when a worker failed: the scope waits for them.
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _s = serial();
    burst_trim();
    let before = burst_stats();
    let (txs, rxs): (Vec<_>, Vec<_>) = (0..6).map(|_| std::sync::mpsc::channel::<Vec<Block>>()).unzip();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&done);
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                burst_trim();
                std::thread::yield_now();
            }
        });
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let st = arena_states().1;
                assert_eq!((st[24], st[27]), (0, 0), "the lists of other threads' units were read");
                std::thread::yield_now();
            }
        });
        let workers: Vec<_> = rxs.into_iter().enumerate().map(|(k, rx)| {
            let txs = txs.clone();
            s.spawn(move || {
                let _g = compiler_thread();
                let mut rng = Rng(0x51_7cc1_b727_220a ^ (k as u64 + 1) * 0x9e37_79b9);
                for n in 0..60 {
                    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _job = job("stress", true);
                        let mut live: Vec<Block> = copy_out(|| Vec::with_capacity(600));
                        for _ in 0..1500 {
                            match rng.below(100) {
                                0..=49 if live.len() < 500 => unsafe {
                                    let (size, align, tag) = (rng.size(), [8, 16, 64][rng.below(3)], rng.below(250) as u8 + 1);
                                    let (p, _) = put(size, align, tag);
                                    assert!(burst_owns(p) && p as usize % align == 0);
                                    live.push(Block { p: p as usize, size, align, tag });
                                },
                                50..=69 if !live.is_empty() => unsafe {
                                    let i = rng.below(live.len());
                                    let b = live[i];
                                    let size = if rng.below(2) == 0 { b.size * 2 } else { b.size / 2 + 1 };
                                    live[i] = resized(b, size);
                                    assert!(burst_owns(live[i].p as *const u8));
                                },
                                _ if !live.is_empty() => unsafe { live.swap_remove(rng.below(live.len())).free() },
                                _ => {}
                            }
                        }
                        // half of what is left goes to another thread, now or once this job ended
                        let rest = live.split_off(live.len() / 2);
                        copy_out(|| txs[(k + 1 + n % 5) % 6].send(rest).unwrap());
                        for b in live { unsafe { b.free() } }
                        // the receiver resizes some first: in its own job, or out of the arena
                        for (i, b) in rx.try_iter().flatten().enumerate() {
                            unsafe {
                                match i % 4 {
                                    0 => resized(b, b.size + b.size / 2 + 1).free(),
                                    1 => {
                                        let b = copy_out(|| resized(b, b.size / 2 + 1));
                                        assert!(!burst_owns(b.p as *const u8));
                                        b.free();
                                    }
                                    _ => b.free(),
                                }
                            }
                        }
                        if n % 7 == 0 { copy_out(|| std::panic::resume_unwind(Box::new(()))); }
                    }));
                    assert_eq!(run.is_err(), n % 7 == 0);
                    assert!(!burst::active());
                }
                rx
            })
        }).collect();
        let rxs: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        // their owners' jobs have ended, and with them their units' owners
        for b in rxs.iter().flat_map(|rx| rx.try_iter()).flatten() { unsafe { resized(b, b.size * 2).free() } }
    });
    burst_trim();
    assert_eq!(burst_stats(), before);
}

// ---- program heaps whose small classes live in sub-chunks (MakepadOS's, `Arena::domain_subs`)

mod domain_subs {
    use super::*;
    use compiler::{domain_alloc, domain_free, domain_wait, domain_wait_done, enter_domain, Arena, SUB_CHUNK, SUB_GRANULE};
    #[cfg(unix)]
    use compiler::CHUNK;
    use std::sync::{atomic::AtomicBool, Arc, Barrier};

    fn heap(subs: bool) -> Box<Arena> {
        compiler::bind_program_tls();
        compiler::SUBS_FOR_NEW_HEAPS.with(|s| s.set(subs));
        let a = Arena::create();
        compiler::SUBS_FOR_NEW_HEAPS.with(|s| s.set(false));
        a.unwrap()
    }
    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size, align).unwrap()
    }
    unsafe extern "C" fn no_heap(_: usize, _: usize) -> *mut u8 {
        std::process::abort()
    }
    unsafe extern "C" fn not_ours(_: *mut u8, _: usize, _: usize) {
        std::process::abort()
    }
    /// The program allocator's entries, on a thread inside the heap.
    unsafe fn get(size: usize, align: usize, tag: u8) -> Block {
        let p = domain_alloc(layout(size, align), no_heap);
        assert!(!p.is_null() && p as usize % align == 0);
        std::ptr::write_bytes(p, tag, size);
        Block { p: p as usize, size, align, tag }
    }
    unsafe fn put_back(b: Block) {
        b.check();
        domain_free(b.p as *mut u8, layout(b.size, b.align), not_ours);
    }
    /// The free of a thread that is not inside the heap.
    unsafe fn put_back_outside(a: &Arena, b: Block) {
        b.check();
        a.region_of(b.p as *mut u8).unwrap().dealloc(b.p as *mut u8, layout(b.size, b.align));
    }
    /// This thread inside `a`, until the guard drops (also when a test fails).
    struct Inside;
    impl Drop for Inside {
        fn drop(&mut self) {
            unsafe { enter_domain(std::ptr::null()) };
        }
    }
    fn inside(a: &Arena) -> Inside {
        unsafe { enter_domain(a) };
        Inside
    }
    /// Pages the current and detached units hold: resident bytes of every row of `states`.
    fn resident(a: &Arena) -> usize {
        let c = a.states();
        c[3] + c[7] + c[11] + c[15]
    }

    /// The fast paths' own read of the thread's record names the record on every thread.
    #[test]
    fn the_fast_thread_local_read_agrees_on_every_thread() {
        compiler::bind_program_tls();
        let all = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8).map(|_| {
            let all = all.clone();
            std::thread::spawn(move || {
                all.wait();
                assert!(compiler::program_tls_agrees());
                let a = heap(true);
                let _in = inside(&a);
                assert!(compiler::program_tls_agrees());
                assert!(std::ptr::eq(compiler::domain_here().unwrap(), &*a));
            })
        }).collect();
        for t in threads { t.join().unwrap(); }
        assert!(compiler::program_tls_agrees());
    }

    /// 64 threads with a block in each of 20 small classes commit 128 KB per thread and class, not
    /// 2 MB. All of it goes back once they are freed, half of them by another thread.
    #[test]
    fn many_threads_commit_a_sixteenth() {
        const THREADS: usize = 64;
        const SIZES: [usize; 20] = [16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 1024, 2048, 4096];
        let run = |subs: bool| {
            let a = heap(subs);
            let (up, down) = (Barrier::new(THREADS + 1), Barrier::new(THREADS + 1));
            let (tx, rx) = std::sync::mpsc::channel::<Vec<Block>>();
            let held = std::thread::scope(|s| {
                for k in 0..THREADS {
                    let (a, up, down, tx) = (&*a, &up, &down, tx.clone());
                    s.spawn(move || unsafe {
                        let _in = inside(a);
                        let mut mine: Vec<Block> = SIZES.iter().map(|&n| get(n, 8, k as u8 + 1)).collect();
                        up.wait();
                        down.wait();
                        tx.send(mine.split_off(SIZES.len() / 2)).unwrap();
                        for b in mine { put_back(b); }
                    });
                }
                up.wait();
                let (held, requested) = ((a.committed(), resident(&a)), a.requested_bytes());
                // (the threads go on before the assert: a failed one would leave the scope waiting for them)
                down.wait();
                assert_eq!(requested, THREADS * SIZES.iter().sum::<usize>());
                for b in rx.iter().take(THREADS).flatten() { unsafe { put_back_outside(&a, b) } }
                held
            });
            assert_eq!(a.requested_bytes(), 0);
            a.trim();
            assert_eq!((a.stats(), a.census()), ((0, 0, 0), [0; 11]), "the heap holds nothing once its blocks are freed");
            held
        };
        let (whole, cut) = (run(false), run(true));
        eprintln!("{THREADS} threads x {} classes (committed, resident): 2 MB chunks {whole:?}, 128 KB sub-chunks {cut:?}", SIZES.len());
        assert_eq!(cut.0, THREADS * SIZES.len() * SUB_CHUNK);
        assert!(cut.1 <= whole.1, "sub-chunks touch no more pages: {cut:?} {whole:?}");
        #[cfg(unix)]
        assert_eq!(whole.0, CHUNK / SUB_CHUNK * cut.0);
    }

    /// Threads that carved 96 KB of each class in a burst, kept one block of each and then wait give
    /// the rest of the pages back at the monitor's passes. (A 2 MB chunk carved under 256 KB keeps
    /// them for as long as its thread has it.)
    #[test]
    fn waiting_threads_give_a_burst_back() {
        const THREADS: usize = 16;
        const SIZES: [usize; 10] = [16, 48, 96, 128, 224, 320, 512, 1024, 2048, 4096];
        const CARVED: usize = 96 << 10;
        let run = |subs: bool| {
            let a = heap(subs);
            let (up, down) = (Barrier::new(THREADS + 1), Barrier::new(THREADS + 1));
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| unsafe {
                        let _in = inside(&a);
                        let mut kept = Vec::new();
                        for n in SIZES {
                            let mut burst: Vec<Block> = (0..CARVED / n).map(|_| get(n, 8, 7)).collect();
                            kept.push(burst.swap_remove(0));
                            for b in burst { put_back(b); }
                        }
                        domain_wait();
                        up.wait();
                        down.wait();
                        domain_wait_done();
                        for b in kept { put_back(b); }
                    });
                }
                up.wait();
                let before = resident(&a);
                for _ in 0..3 { a.densify(0); }
                let after = resident(&a);
                down.wait();
                (before, after)
            })
        };
        let (whole, cut) = (run(false), run(true));
        eprintln!("{THREADS} threads x {} classes after a burst (resident, after 3 passes): 2 MB chunks {whole:?}, 128 KB sub-chunks {cut:?}", SIZES.len());
        assert!(cut.1 <= THREADS * SIZES.len() * (16 << 10), "a waiting thread keeps the granule of its live block: {cut:?}");
        assert!(cut.1 * 4 <= whole.1, "{cut:?} {whole:?}");
    }

    /// A heap that ends with live blocks, some in the current sub-chunks of threads that ended,
    /// gives its addresses back with its sub-chunk headers.
    #[test]
    fn a_heap_dropped_with_live_blocks_unmaps_everything() {
        let gone = |_: usize| {
            let a = heap(true);
            std::thread::scope(|s| {
                let owners: Vec<_> = (0..4).map(|_| s.spawn(|| unsafe {
                    enter_domain(&*a);
                    for i in 0..2000 { get(16 + i % 4000, 8, 1); }
                    // (no leave: the thread's destructors hand its sub-chunks back)
                })).collect();
                for t in owners { t.join().unwrap(); }
            });
            assert!(a.committed() > 0 && a.states()[0] == 0, "no ended thread keeps a current sub-chunk");
            let at = [a.range().0, a.sub_table()];
            assert!(at.iter().all(|&p| p != 0));
            drop(a);
            at.iter().all(|&p| unsafe { mapped_pages::unmapped(p) })
        };
        // (a test beside this one may map a freed address before the look: again then)
        assert!((0..5).any(gone), "a dropped heap stays mapped");
    }

    /// Threads allocate, resize and free random blocks, their own and each other's, announce waits
    /// and end, beside one that trims, settles and reads the heap: every block keeps its bytes, and
    /// nothing is left at the end.
    #[test]
    fn threads_share_frees_beside_trims_and_waits() {
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); }
        }
        let a = heap(true);
        let done = AtomicBool::new(false);
        let (txs, rxs): (Vec<_>, Vec<_>) = (0..6).map(|_| std::sync::mpsc::channel::<Vec<Block>>()).unzip();
        std::thread::scope(|s| {
            let _stop = Stop(&done);
            s.spawn(|| while !done.load(Ordering::Relaxed) {
                a.densify(4);
                a.trim();
                a.states();
                std::thread::yield_now();
            });
            let workers: Vec<_> = rxs.into_iter().enumerate().map(|(k, rx)| {
                let (a, txs) = (&*a, txs.clone());
                s.spawn(move || unsafe {
                    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (k as u64 + 1) * 0x51_7cc1_b727);
                    for round in 0..30 {
                        let _in = inside(a);
                        let mut live: Vec<Block> = Vec::new();
                        for _ in 0..1500 {
                            match rng.below(100) {
                                0..=54 if live.len() < 500 => {
                                    live.push(get(rng.size(), [8, 16, 64][rng.below(3)], rng.below(250) as u8 + 1));
                                }
                                55..=64 if !live.is_empty() => {
                                    let i = rng.below(live.len());
                                    let b = &mut live[i];
                                    b.check();
                                    let size = b.size + rng.below(64);
                                    if a.region_of(b.p as *mut u8).unwrap().resize_in_place(b.p as *mut u8, layout(b.size, b.align), size) {
                                        std::ptr::write_bytes(b.p as *mut u8, b.tag, size);
                                        b.size = size;
                                    }
                                }
                                _ if !live.is_empty() => put_back(live.swap_remove(rng.below(live.len()))),
                                _ => {}
                            }
                        }
                        txs[(k + 1 + round % 5) % 6].send(live.split_off(live.len() / 2)).unwrap();
                        domain_wait();
                        std::thread::yield_now();
                        domain_wait_done();
                        for b in live { put_back(b); }
                        for (i, b) in rx.try_iter().flatten().enumerate() {
                            if i % 2 == 0 { put_back(b) } else { put_back_outside(a, b) }
                        }
                    }
                    rx
                })
            }).collect();
            let rxs: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            for b in rxs.iter().flat_map(|rx| rx.try_iter()).flatten() { unsafe { put_back_outside(&a, b) } }
        });
        a.trim();
        assert_eq!((a.stats(), a.census()), ((0, 0, 0), [0; 11]));
    }

    /// What other threads free into a waiting owner's current sub-chunk is settled by the monitor,
    /// and one that sat through an epoch gives its empty granules back; the owner goes on in it.
    #[test]
    fn the_monitor_settles_a_waiting_owners_sub_chunk() {
        let a = heap(true);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<Block>>();
        std::thread::scope(|s| {
            // (dropped here by a failed assert: that ends the thread's wait, and the scope's)
            let (a, go) = (&*a, go);
            s.spawn(move || unsafe {
                let _in = inside(a);
                // 224-byte slots, all in one sub-chunk; the first stays
                let mut blocks: Vec<Block> = (0..500).map(|_| get(200, 8, 5)).collect();
                let rest = blocks.split_off(1);
                a.densify(0);
                domain_wait();
                tx.send(rest).unwrap();
                let _ = wait.recv();
                domain_wait_done();
                blocks.extend((0..500).map(|_| get(200, 8, 6)));
                for b in blocks { put_back(b); }
            });
            let blocks = rx.recv().unwrap();
            let full = resident(a);
            for b in blocks { unsafe { put_back_outside(a, b) } }
            assert_eq!(a.states()[27], 499 * 224, "the frees wait on the owner's remote list");
            a.densify(0);
            let c = a.states();
            assert_eq!((c[0], c[2], c[24], c[27]), (1, 224, 0, 0), "settled: one live slot, no empty granule kept");
            assert!(resident(a) + (64 << 10) <= full, "the empty granules went back: {full} -> {}", resident(a));
            go.send(()).unwrap();
        });
        assert_eq!(a.requested_bytes(), 0);
    }

    /// A waiting owner's sub-chunk that is half live, so not sparse, gives its empty granules back
    /// once it sat through a whole epoch unchanged, not at the monitor's first pass.
    #[test]
    fn an_idle_epoch_takes_the_empty_granules_of_a_half_live_sub_chunk() {
        const LIVE: usize = SUB_CHUNK / 2;
        let a = heap(true);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            // (dropped here by a failed assert, as above)
            let (a, go) = (&*a, go);
            s.spawn(move || unsafe {
                let _in = inside(a);
                // one sub-chunk full of 1 KB slots; its upper half is freed
                let mut blocks: Vec<Block> = (0..SUB_CHUNK / 1024).map(|_| get(1024, 8, 5)).collect();
                for b in blocks.split_off(LIVE / 1024) { put_back(b); }
                domain_wait();
                tx.send(()).unwrap();
                let _ = wait.recv();
                domain_wait_done();
                blocks.extend((0..LIVE / 1024).map(|_| get(1024, 8, 6)));
                for b in blocks { put_back(b); }
            });
            rx.recv().unwrap();
            for pass in 0..2 {
                let c = a.states();
                assert_eq!((c[0], c[2], c[3], c[24]), (1, LIVE, SUB_CHUNK, SUB_CHUNK - LIVE), "kept until an epoch passed (pass {pass})");
                a.densify(0);
            }
            let c = a.states();
            assert_eq!((c[0], c[2], c[3], c[24]), (1, LIVE, LIVE, 0), "an idle epoch gives the empty half back");
            go.send(()).unwrap();
        });
        assert_eq!(a.requested_bytes(), 0);
    }

    /// A running owner gives a sparse current sub-chunk's empty granules back once per epoch, and a
    /// detached one gives them back as it is freed, with no trim.
    #[test]
    fn sparse_sub_chunks_give_their_granules_back() {
        let a = heap(true);
        let _in = inside(&a);
        unsafe {
            // ten sub-chunks of 1 KB slots: nine full and left behind, the tenth this thread's
            let blocks: Vec<Block> = (0..1280).map(|i| get(1024, 8, (i % 250) as u8 + 1)).collect();
            a.densify(0);
            let full = resident(&a);
            let (keep, free): (Vec<_>, Vec<_>) = blocks.into_iter().enumerate().partition(|(i, _)| i % 128 == 0);
            for (_, b) in free { put_back(b); }
            let (left, c) = (resident(&a), a.states());
            assert!(left * 4 <= full, "a survivor keeps a granule or two of its sub-chunk: {full} -> {left}");
            // (the sum hides an untrimmed tenth. Its trim came with 16 blocks live, in two granules)
            assert_eq!(c[0], 1);
            assert!(c[3] <= 2 * SUB_GRANULE, "the running owner's sub-chunk gave its empty granules back: {} resident", c[3]);
            for (_, b) in keep { put_back(b); }
        }
        assert_eq!(a.requested_bytes(), 0);
    }

    /// A small block of a heap whose region is full comes from a new region.
    #[cfg(unix)]
    #[test]
    fn a_full_region_grows_for_a_small_block() {
        let a = heap(true);
        let (base, size) = a.range();
        let large = layout(size / 64, 8);
        let _in = inside(&a);
        unsafe {
            // (never touched: no memory is used)
            let run: Vec<*mut u8> = (0..64).map(|_| domain_alloc(large, no_heap)).collect();
            assert!(run.iter().all(|&p| (p as usize).wrapping_sub(base) < size));
            let b = get(100, 8, 3);
            assert!(b.p.wrapping_sub(base) >= size && a.regions().count() == 2);
            put_back(b);
            for p in run { domain_free(p, large, not_ours); }
        }
        assert_eq!(a.regions().map(|r| r.requested_bytes()).sum::<usize>(), 0);
    }

    /// RELAX_HEAP_CHECK sees the blocks of sub-chunks (the check is read once per process: a child).
    #[test]
    fn the_heap_check_covers_sub_chunks() {
        const MODE: &str = "RELAX_SUB_HEAP_CHECK_CHILD";
        if let Ok(mode) = std::env::var(MODE) {
            assert!(compiler::heap_check_on());
            let a = heap(true);
            let _in = inside(&a);
            unsafe {
                let blocks: Vec<Block> = (0..3000).map(|i| get(1 + i % 4096, 8, 9)).collect();
                let b = blocks[7];
                for b in blocks { put_back(b); }
                assert_eq!(a.requested_bytes(), 0);
                println!("sub heap check: clean");
                if mode == "double" {
                    let _stay = get(b.size, 8, 1);
                    let twice = get(b.size, 8, 1);
                    put_back(twice);
                    domain_free(twice.p as *mut u8, layout(twice.size, 8), not_ours);
                }
            }
            return;
        }
        for mode in ["clean", "double"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "zone_alloc::routing_tests::domain_subs::the_heap_check_covers_sub_chunks", "--nocapture", "--test-threads=1"])
                .env("RELAX_HEAP_CHECK", "1")
                .env(MODE, mode)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
            assert!(text.contains("sub heap check: clean"), "{mode}: {text}");
            assert_eq!(out.status.success(), mode == "clean", "{mode}: {text}");
            assert_eq!(text.contains("free of a block that is not live"), mode == "double", "{mode}: {text}");
        }
    }
}
