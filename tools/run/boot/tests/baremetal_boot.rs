//! Integration tests for `relax-boot::baremetal` that exercise the process-wide
//! `relax_base::boot_stats` log in isolation from desktop `field::tests`.

use relax_base::boot_stats as stats;
use relax_boot::baremetal::{
    BootProgressChannel, BootStage, GalaxyStarField, STATUS_TEXT_CAP,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

// Serialize tests within this binary that mutate the process-wide `boot_stats` log.
static BOOT_STATS_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn boot_progress_channel_seqlock_concurrent_stress() {
    let _guard = BOOT_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ch = Arc::new(BootProgressChannel::new());
    let done_flag = Arc::new(AtomicBool::new(false));

    let stages = [
        BootStage::ProbeCache,
        BootStage::MountSource,
        BootStage::ResolveGraph,
        BootStage::ParseFront,
        BootStage::CompileCrates,
        BootStage::PrelinkCode,
        BootStage::LaunchApp,
    ];

    // 4 concurrent writer threads updating stages, UTF-8 status lines (including multi-byte
    // UTF-8 characters), and lock-free `boot_stats::fn_installed`.
    let started = Arc::new(AtomicUsize::new(0));
    let mut writers = Vec::new();
    for tid in 0..4u32 {
        let ch = Arc::clone(&ch);
        let done_flag = Arc::clone(&done_flag);
        let started = Arc::clone(&started);
        writers.push(thread::spawn(move || {
            let mut i = 0u32;
            while !done_flag.load(Ordering::Relaxed) && i < 20_000 {
                let stage = stages[((i as usize) / 2_800).min(stages.len() - 1)];
                let msg = format!(
                    "T{tid}:stage={}:iter={i:05} · compiling crate_{tid}|END{tid}",
                    stage as u32
                );
                ch.set_stage(stage, i, 20_000, &msg);
                if i == 0 {
                    started.fetch_add(1, Ordering::Release);
                }
                if i % 16 == 0 {
                    stats::fn_installed(
                        tid * 100_000 + i,
                        false,
                        64 + ((i as usize * 37) & 4095),
                    );
                }
                i += 1;
            }
        }));
    }

    // Wait until all writers have published at least once so a fast reader loop exercises
    // live multi-writer seqlock contention rather than draining before OS thread startup.
    while started.load(Ordering::Acquire) < 4 {
        thread::yield_now();
    }

    // 1 foreground reader thread sampling 100,000 lock-free snapshots.
    let mut buf = [0u8; STATUS_TEXT_CAP];
    let mut prev_stage = BootStage::ProbeCache;
    let mut non_empty = 0usize;
    for _ in 0..100_000 {
        let snap = ch.snapshot(&mut buf);
        assert!(
            snap.stage >= prev_stage,
            "stage regressed from {:?} to {:?}",
            prev_stage,
            snap.stage
        );
        prev_stage = snap.stage;
        let text = std::str::from_utf8(&buf[..snap.text_len])
            .expect("seqlock snapshot produced invalid UTF-8");
        if !text.is_empty() {
            non_empty += 1;
            // Verify zero torn reads: prefix `T<k>` must match suffix `|END<k>`.
            let first = text.as_bytes().get(1).copied();
            let last = text.as_bytes().last().copied();
            assert!(
                text.starts_with('T') && text.contains("|END") && first == last,
                "torn seqlock read detected: {text:?}"
            );
        }
    }
    done_flag.store(true, Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    assert!(non_empty > 0, "expected at least one non-empty status snapshot");

    // Verify notify_app_first_frame sets timestamp & advances stage monotonically.
    ch.notify_app_first_frame(123_456_789);
    let snap = ch.snapshot(&mut buf);
    assert_eq!(snap.app_first_frame_ns, 123_456_789);
    assert_eq!(snap.stage, BootStage::AppFirstFrame);

    // Verify set_failed advances to Failed and bumps error_count.
    ch.set_failed("error[E0308]: mismatched types");
    let snap = ch.snapshot(&mut buf);
    assert_eq!(snap.stage, BootStage::Failed);
    assert_eq!(ch.error_count(), 1);
    assert_eq!(
        std::str::from_utf8(&buf[..snap.text_len]).unwrap(),
        "error[E0308]: mismatched types"
    );
}

#[test]
fn galaxy_cpu_star_step_under_budget() {
    let _guard = BOOT_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut field = GalaxyStarField::new(1536);
    let viewport = [1024.0_f32, 600.0_f32];

    let initial_spawned = field.spawned_installs();
    let base_slot = 0x7000_0000u32;
    for i in 0..1600u32 {
        if i % 11 == 0 {
            stats::o3_installed(base_slot + i, false, 128 + ((i as usize * 97) & 8191));
        } else {
            stats::fn_installed(base_slot + i, false, 48 + ((i as usize * 53) & 4095));
        }
    }
    let data_len = field.step(1.0 / 97.41, 0.02, viewport, false).len();
    assert_eq!(data_len, 1536 * 8);
    assert_eq!(field.star_count(), 1536);
    assert!(
        field.spawned_installs() >= initial_spawned + 1600,
        "new boot_stats::installs() did not spawn stars"
    );

    // Step 1,536 stars for 100 frames and assert finite NDC + `< 0.5 ms` release budget.
    let start = Instant::now();
    let mut t = 0.05_f32;
    let dt = 1.0 / 97.41;
    for frame in 0..100 {
        if frame % 10 == 0 {
            stats::fn_installed(base_slot + 10_000 + frame, false, 512);
        }
        t += dt;
        let inst = field.step(dt, t, viewport, false);
        assert_eq!(inst.len(), 1536 * 8);
        for chunk in inst.chunks_exact(8) {
            let ndc_x = chunk[0] / viewport[0] * 2.0 - 1.0;
            let ndc_y = 1.0 - chunk[1] / viewport[1] * 2.0;
            assert!(
                ndc_x.is_finite()
                    && ndc_y.is_finite()
                    && chunk[2].is_finite()
                    && chunk[3].is_finite()
                    && chunk[4].is_finite()
                    && chunk[5].is_finite()
                    && chunk[6].is_finite()
                    && chunk[7].is_finite(),
                "non-finite star instance: {chunk:?}"
            );
        }
    }
    let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / 100.0;
    let budget_ms = if cfg!(debug_assertions) { 5.0 } else { 0.5 };
    eprintln!("[galaxy-cpu] 1536 stars x 100 frames avg = {avg_ms:.4} ms/frame (budget < {budget_ms:.2} ms)");
    assert!(
        avg_ms < budget_ms,
        "galaxy CPU star step took {avg_ms:.4} ms/frame (budget < {budget_ms:.2} ms)"
    );
}
