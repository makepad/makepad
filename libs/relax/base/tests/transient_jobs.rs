//! Exercise ordinary containers through the same address-based routing as the loader.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use relax_base::{pool, zone_alloc::{self as zone, ArenaStats, ZoneMemorySnapshot}};

#[global_allocator]
static ALLOC: zone::RelaxAlloc = zone::RelaxAlloc;

// Each measurement covers the entire process.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn snapshot() -> ZoneMemorySnapshot {
    let s = zone::memory_snapshot();
    assert!(s.mem_valid, "{s:?}");
    let arenas = [s.burst, s.compiler, s.slots];
    for a in arenas.into_iter().chain([s.total]) {
        assert!(a.mem_valid && a.resident_bytes.is_some(), "{a:?}");
        assert!(a.live_bytes <= a.committed_bytes && a.committed_bytes <= a.reserved_bytes);
        assert!(a.resident_bytes.unwrap() <= a.committed_bytes);
        assert_eq!(a.chunks_total, a.chunks_active + a.chunks_idle);
    }
    assert_eq!(s.total.live_bytes, arenas.iter().map(|a| a.live_bytes).sum::<usize>());
    assert_eq!(s.total.resident_bytes, arenas.iter().map(|a| a.resident_bytes).sum::<Option<usize>>());
    s
}

fn usage(a: ArenaStats) -> (usize, usize, usize) {
    (a.live_bytes, a.committed_bytes, a.resident_bytes.unwrap())
}

#[test]
fn transient_pages_return_on_exit_and_promoted_data_stays_live() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    zone::burst_trim();
    zone::compiler_trim();
    let before = snapshot();
    let (meta, slots, peak) = zone::with_transient_job("parse", true, || {
        let body = vec![0x51u8; 4 << 20];
        assert!(zone::burst_owns(body.as_ptr()));
        let meta = zone::compiler_with(|| body[..1024].to_vec());
        let slots = zone::slots_with(|| body[1024..1536].to_vec());
        assert!(zone::compiler_owns(meta.as_ptr()) && zone::slots_owns(slots.as_ptr()));
        let peak = snapshot();
        assert_eq!(body[body.len() - 1], 0x51);
        (meta, slots, peak)
    });
    let after = snapshot();
    eprintln!("burst (live, committed, resident) {:?} -> {:?} -> {:?}, compiler {:?}, slots {:?}",
        usage(before.burst), usage(peak.burst), usage(after.burst), usage(after.compiler), usage(after.slots));
    assert_eq!(peak.burst.live_bytes, before.burst.live_bytes + (4 << 20));
    assert!(peak.burst.committed_bytes >= before.burst.committed_bytes + (4 << 20));
    assert!(peak.burst.resident_bytes.unwrap() >= before.burst.resident_bytes.unwrap() + (4 << 20));
    assert_eq!(usage(after.burst), usage(before.burst));
    assert!(after.burst.decommit_calls > before.burst.decommit_calls);
    assert_eq!(after.burst.decommitted_bytes - before.burst.decommitted_bytes, 4 << 20);
    assert_eq!(after.compiler.live_bytes, before.compiler.live_bytes + meta.len());
    assert_eq!(after.slots.live_bytes, before.slots.live_bytes + slots.len());
    assert!(meta.iter().chain(&slots).all(|&b| b == 0x51));
    drop((meta, slots));
    zone::compiler_hand_back();
}

#[test]
fn same_class_temporary_blocks_do_not_scatter_metadata() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Each crate fills one 128 KiB sub-chunk when metadata and working
    // storage share a class. Hold the working sets until the batch ends.
    const CRATES: usize = 32;
    const SIZE: usize = 1024;
    let measure = |isolated| {
        zone::compiler_trim();
        zone::burst_trim();
        let before = snapshot();
        let mut survivors = Vec::with_capacity(CRATES);
        let mut scratch = Vec::with_capacity(127 * CRATES);
        let mut batch = || {
            for i in 0..CRATES {
                for _ in 0..127 {
                    let block = vec![i as u8; SIZE];
                    assert_eq!(zone::burst_owns(block.as_ptr()), isolated);
                    scratch.push(block);
                }
                let meta = zone::compiler_with(|| scratch.last().unwrap().clone());
                assert!(zone::compiler_owns(meta.as_ptr()));
                survivors.push(meta);
            }
            let peak = snapshot();
            scratch.clear();
            peak
        };
        let peak = zone::with_transient_job("batch", isolated, &mut batch);
        zone::compiler_trim();
        let after = snapshot();
        eprintln!("isolated={isolated} (live, committed, resident) compiler {:?} -> {:?} -> {:?}, burst {:?} -> {:?} -> {:?}",
            usage(before.compiler), usage(peak.compiler), usage(after.compiler),
            usage(before.burst), usage(peak.burst), usage(after.burst));
        assert_eq!(usage(after.burst), usage(before.burst));
        assert_eq!(after.compiler.live_bytes - before.compiler.live_bytes, CRATES * SIZE);
        for (i, body) in survivors.iter().enumerate() {
            assert!(body.iter().all(|&b| b == i as u8));
        }
        if isolated {
            assert_eq!(peak.compiler.live_bytes, after.compiler.live_bytes);
            assert_eq!(peak.burst.live_bytes - before.burst.live_bytes, 127 * CRATES * SIZE);
            assert_eq!(after.compiler.committed_bytes - before.compiler.committed_bytes, 128 << 10);
        }
        after.compiler.resident_bytes.unwrap() - before.compiler.resident_bytes.unwrap()
    };
    let mixed = measure(false);
    let isolated = measure(true);
    assert_eq!(isolated, CRATES * SIZE);
    assert!(mixed > isolated, "mixed {mixed}, isolated {isolated}");
}

#[test]
fn nested_workers_hand_back_empty_units_and_unwind_preserves_escaped_blocks() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    zone::burst_trim();
    let before = snapshot().burst;
    let result = zone::with_transient_job("lower", true, || pool::scope(|s| {
        // The worker, not a joiner, drops this result on its way back to idle.
        let (send, receive) = std::sync::mpsc::channel();
        drop(s.spawn(move || {
            receive.recv().unwrap();
            vec![1u8; 2048]
        }));
        send.send(()).unwrap();
        s.spawn(|| {
            let buffer = vec![0x42u8; 8192];
            assert!(zone::burst_owns(buffer.as_ptr()));
            pool::scope(|nested| nested.spawn(|| {
                let body = vec![buffer[0]; 1024];
                assert!(zone::burst_owns(body.as_ptr()));
                zone::compiler_with(|| body.clone())
            }).join().unwrap())
        }).join().unwrap()
    }));
    assert_eq!(usage(snapshot().burst), usage(before));
    assert!(zone::compiler_owns(result.as_ptr()) && result.iter().all(|&b| b == 0x42));
    let mut escaped = Vec::new();
    let payload = Box::new("promotion interrupted");
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        zone::with_transient_job("unwind", true, || {
            escaped = vec![0x29u8; 512];
            let _temp = vec![0x30u8; 16384];
            zone::compiler_with(|| std::panic::resume_unwind(payload));
        });
    }));
    assert!(failed.is_err() && !zone::in_compiler());
    assert!(zone::burst_owns(escaped.as_ptr()) && escaped.iter().all(|&b| b == 0x29));
    let during = snapshot().burst;
    assert_eq!(during.live_bytes - before.live_bytes, 512);
    assert_eq!(during.chunks_idle, before.chunks_idle);
    drop(escaped);
    zone::burst_trim();
    assert_eq!(usage(snapshot().burst), usage(before));
}
