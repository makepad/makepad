//! A few blocks that outlive their scratch scope pin the burst chunks they were carved in; a trim
//! gives the free granules around them back, and the arena keeps working afterwards.
use relax_base::{memstat, zone_alloc};

#[global_allocator]
static ALLOC: memstat::Counting = memstat::Counting;

fn rss_of_burst() -> Option<usize> {
    // Linux: the burst arena's resident bytes from smaps (its mapping is named)
    if !cfg!(target_os = "linux") { return None; }
    let text = std::fs::read_to_string("/proc/self/smaps").expect("read burst mapping residency");
    let mut on = false;
    let mut found = false;
    let mut kb = 0usize;
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if first.contains('-') && first.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            on = line.contains("relax-burst");
            found |= on;
        } else if on {
            if let Some(v) = line.strip_prefix("Rss:") {
                kb += v.split_whitespace().next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(0);
            }
        }
    }
    // An unsupported mapping label is not a measurement of zero resident bytes.
    found.then_some(kb << 10)
}

/// The tests read the burst arena's process-wide counters: one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn burst_on() -> bool {
    relax_base::options::RuntimeOptions::from_env().burst_arena && cfg!(any(target_os = "macos", target_os = "linux", windows))
}

/// The burst arena's resident bytes as its chunk states count them (`arena_states`).
fn burst_resident() -> usize {
    let st = zone_alloc::arena_states().1;
    st[3] + st[7] + st[11] + st[15] + st[18]
}

const RESIDENT_COUNTED: bool = cfg!(any(target_os = "macos", target_os = "linux"));

#[test]
fn survivors_keep_their_bytes_and_the_rest_goes_back() {
    let _serial = serial();
    let runtime = relax_base::options::RuntimeOptions::from_env();
    if !runtime.burst_arena || !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return;
    }
    let before = zone_alloc::burst_stats();
    let mut kept: Vec<Box<[u64; 8]>> = Vec::new();
    for round in 0..3u64 {
        let survivors = {
            let _phase = zone_alloc::compiler();
            let _scope = zone_alloc::job("test", runtime.burst_arena);
            let mut all: Vec<Box<[u64; 8]>> = Vec::with_capacity(1);
            for i in 0..200_000u64 {
                all.push(Box::new([i ^ round; 8]));
            }
            // one in 2000 outlives the scope (moved out); the rest is freed in it
            let mut s = Vec::new();
            for (i, b) in all.into_iter().enumerate() {
                if i % 2000 == 0 {
                    s.push(b);
                }
            }
            zone_alloc::copy_out(|| s.into_iter().collect::<Vec<_>>())
        };
        let r0 = rss_of_burst();
        zone_alloc::burst_trim();
        let r1 = rss_of_burst();
        if cfg!(target_os = "linux") {
            match (r0, r1) {
                (Some(r0), Some(r1)) => assert!(r1 + (4 << 20) < r0, "round {round}: burst rss {r0} -> {r1}"),
                (None, None) => {
                    if round == 0 {
                        eprintln!("burst RSS assertion unavailable: no named burst mappings (Linux may lack CONFIG_ANON_VMA_NAME); survivor bytes and allocator accounting are still checked");
                    }
                }
                _ => panic!("round {round}: burst mapping attribution changed during trim: {r0:?} -> {r1:?}"),
            }
        }
        kept.extend(survivors);
        // the survivors' bytes are intact, and freeing them later works
        for (k, b) in kept.iter().enumerate() {
            let round_of = k as u64 / 100;
            let i = (k as u64 % 100) * 2000;
            assert!(b.iter().all(|&v| v == i ^ round_of), "survivor {k}");
        }
    }
    drop(kept);
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats().0, before.0);
}

/// One 64-byte block outlives a job that filled 2 MB with such blocks: it holds one 128 KB
/// sub-chunk of address space, and after a trim one 16 KB granule of memory.
#[test]
fn subchunk_single_survivor_releases_15_of_16_subchunks() {
    let _serial = serial();
    if !burst_on() {
        return;
    }
    zone_alloc::burst_trim();
    let before = zone_alloc::burst_stats();
    let resident0 = burst_resident();
    let _phase = zone_alloc::compiler();
    let survivor: Box<[u8; 64]> = {
        let _scope = zone_alloc::job("single-survivor", true);
        let mut all: Vec<Box<[u8; 64]>> = Vec::with_capacity(32_768);
        for _ in 0..32_768 {
            all.push(Box::new([0x5a; 64]));
        }
        assert!(zone_alloc::burst_stats().0 >= before.0 + (2 << 20));
        let keep = all.swap_remove(5);
        drop(all);
        keep
    };
    assert!(zone_alloc::burst_owns(survivor.as_ptr()));
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats().0, before.0 + (128 << 10), "one survivor holds one sub-chunk");
    if RESIDENT_COUNTED {
        assert!(burst_resident() <= resident0 + (16 << 10), "resident {} -> {}", resident0, burst_resident());
    }
    assert!(survivor.iter().all(|&b| b == 0x5a));
    drop(survivor);
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats(), before);
}

/// A job that leaves one block behind gives its thread's chunks up as it ends: the pages around
/// the survivor go back at once, without a trim, and the thread's next jobs never carve there.
#[test]
fn burst_job_scope_quarantines_single_survivor_immediately() {
    quarantines_single_survivor(|work| {
        let _scope = zone_alloc::job("quarantine-test", true);
        work();
    });
}

/// The same for a transient job, which also returns its thread's warm units.
#[test]
fn transient_job_quarantines_single_survivor_immediately() {
    quarantines_single_survivor(|work| zone_alloc::with_transient_job("quarantine-test", true, work));
}

fn quarantines_single_survivor(job: impl Fn(&mut dyn FnMut())) {
    let _serial = serial();
    if !burst_on() {
        return;
    }
    zone_alloc::burst_trim();
    let before = zone_alloc::burst_stats();
    let (resident0, states0) = (burst_resident(), zone_alloc::arena_states().1);
    let jobs0 = zone_alloc::job_stats();
    let _phase = zone_alloc::compiler();
    // job 0: 100 KB of 64-byte blocks, one of them kept
    let mut survivor: Option<Box<[u64; 8]>> = None;
    job(&mut || {
        let mut all: Vec<Box<[u64; 8]>> = Vec::with_capacity(1600);
        for i in 0..1600u64 {
            all.push(Box::new([i; 8]));
        }
        survivor = Some(all.swap_remove(0));
    });
    let survivor = survivor.unwrap();
    assert_eq!(zone_alloc::job_stats().1, jobs0.1 + 1, "job 0 left a survivor");
    // no trim yet: the survivor's sub-chunk is nobody's current one, carved back to its granule
    let st = zone_alloc::arena_states().1;
    assert_eq!(st[0], states0[0], "the thread still holds the survivor's sub-chunk");
    assert_eq!((st[12], st[13]), (states0[12] + 1, states0[13] + (16 << 10)), "the survivor's sub-chunk kept more than its granule");
    if RESIDENT_COUNTED {
        assert!(st[15] <= states0[15] + (16 << 10), "resident {} -> {}", states0[15], st[15]);
    }
    // jobs 1..20: 200 KB each, all freed in the job
    for round in 1..=20u64 {
        job(&mut || {
            let mut all: Vec<Box<[u64; 8]>> = Vec::with_capacity(3200);
            for i in 0..3200u64 {
                all.push(Box::new([i ^ round; 8]));
            }
            assert!(all.iter().enumerate().all(|(i, b)| b[7] == i as u64 ^ round));
        });
    }
    assert_eq!(zone_alloc::job_stats().1, jobs0.1 + 1, "the clean jobs left nothing");
    let st = zone_alloc::arena_states().1;
    assert_eq!((st[12], st[13]), (states0[12] + 1, states0[13] + (16 << 10)), "a later job carved in the survivor's sub-chunk");
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats().0, before.0 + (128 << 10), "one survivor holds one sub-chunk, never a whole chunk");
    if RESIDENT_COUNTED {
        assert!(burst_resident() <= resident0 + (16 << 10));
    }
    assert!(survivor.iter().all(|&v| v == 0));
    drop(survivor);
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats(), before);
}

/// A job that frees as many bytes of another thread's as it leaves behind comes out even by its byte
/// count: its survivor's pages still go back as it ends.
#[test]
fn a_survivor_offset_by_a_foreign_free_is_quarantined() {
    let _serial = serial();
    if !burst_on() {
        return;
    }
    zone_alloc::burst_trim();
    let before = zone_alloc::burst_stats();
    let states0 = zone_alloc::arena_states().1;
    let foreign = std::thread::spawn(|| {
        let _phase = zone_alloc::compiler();
        let _scope = zone_alloc::job("foreign", true);
        Box::new([7u64; 8])
    }).join().unwrap();
    assert!(zone_alloc::burst_owns(foreign.as_ptr().cast()));
    let jobs0 = zone_alloc::job_stats();
    let _phase = zone_alloc::compiler();
    let survivor = zone_alloc::with_transient_job("offset-survivor", true, || {
        let mut all: Vec<Box<[u64; 8]>> = Vec::with_capacity(1600);
        for i in 0..1600u64 {
            all.push(Box::new([i; 8]));
        }
        drop(foreign);
        all.swap_remove(0)
    });
    let jobs = zone_alloc::job_stats();
    assert_eq!((jobs.1 - jobs0.1, jobs.2 - jobs0.2), (1, 0), "one job with a survivor, even by its bytes");
    // no trim yet
    let st = zone_alloc::arena_states().1;
    assert_eq!((st[0], st[12], st[13]), (states0[0], states0[12] + 1, states0[13] + (16 << 10)), "the survivor's sub-chunk kept more than its granule");
    if RESIDENT_COUNTED {
        assert!(st[15] <= states0[15] + (16 << 10), "resident {} -> {}", states0[15], st[15]);
    }
    assert!(survivor.iter().all(|&v| v == 0));
    drop(survivor);
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats(), before);
}

/// Compile-like jobs that copy their results out leave the burst arena as they found it.
#[test]
fn burst_arena_zero_survivors_after_compile_and_settle() {
    let _serial = serial();
    if !burst_on() {
        return;
    }
    zone_alloc::burst_trim();
    let before = zone_alloc::burst_stats();
    let resident0 = burst_resident();
    let jobs0 = zone_alloc::job_stats();
    let _phase = zone_alloc::compiler();
    let mut outputs: Vec<Vec<u64>> = Vec::new();
    for round in 0..4u64 {
        let out = {
            let _scope = zone_alloc::job("compile-sim", true);
            // the job's working set: small blocks of many classes and a few larger buffers
            let scratch: Vec<Box<[u64; 8]>> = (0..5000u64).map(|i| Box::new([i ^ round; 8])).collect();
            let buffers: Vec<Vec<u8>> = (0..300usize).map(|i| vec![round as u8; 16 + i * 37]).collect();
            assert!(zone_alloc::burst_owns(scratch[0].as_ptr().cast()) && zone_alloc::burst_owns(buffers[299].as_ptr()));
            let result: Vec<u64> = scratch.iter().map(|b| b[0]).chain(buffers.iter().map(|b| b.len() as u64)).collect();
            // the result leaves the job arena; the rest dies with the job
            zone_alloc::copy_out(|| result.clone())
        };
        assert!(!zone_alloc::burst_owns(out.as_ptr().cast()));
        assert_eq!((out.len(), out[4999], out[5299]), (5300, 4999 ^ round, 16 + 299 * 37));
        outputs.push(out);
    }
    let jobs = zone_alloc::job_stats();
    assert_eq!((jobs.0 - jobs0.0, jobs.1 - jobs0.1), (4, 0), "a job left survivors in its job arena");
    zone_alloc::burst_trim();
    assert_eq!(zone_alloc::burst_stats(), before);
    if RESIDENT_COUNTED {
        assert_eq!(burst_resident(), resident0);
    }
    drop(outputs);
}
