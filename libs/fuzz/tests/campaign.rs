//! Campaign deaths and hangs. The parent re-executes this test binary for each toy target.
//! In a plain test run the toys have no seeds or smoke budget and return on the empty input.

#![cfg(unix)]

use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use makepad_fuzz::campaign::{classify_death, parent, CampaignConfig, HANG_FLOOR};
use makepad_fuzz::{stage, Class, Finding, Stage, Target};

fn recurse(depth: u64) -> u64 {
    let mut frame = [0u8; 256];
    frame[(depth % 256) as usize] = depth as u8;
    black_box(&mut frame);
    if black_box(depth) < u64::MAX {
        recurse(black_box(depth + 1)).wrapping_add(frame[0] as u64)
    } else {
        0
    }
}

fn deep(input: &[u8]) {
    if input.windows(4).any(|window| window == b"deep") {
        black_box(recurse(0));
    }
}

fn abort(input: &[u8]) {
    if input.windows(4).any(|window| window == b"abrt") {
        std::process::abort();
    }
}

static TOY_DEEP: Target = Target { name: "toy_deep", run: deep, dict: &[b"deep"], max_len: 8, stack_bytes: 256 << 10, smoke_execs: 0, ..Target::BASE };
static TOY_ABORT: Target = Target { name: "toy_abort", run: abort, dict: &[b"abrt"], max_len: 8, stack_bytes: 256 << 10, smoke_execs: 0, ..Target::BASE };

static READ: Stage = Stage("read");
static WAIT: Stage = Stage("wait");

fn sleep_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hang(input: &[u8]) {
    if input.is_empty() {
        return;
    }
    stage(&READ, input.len() as u64);
    if input.windows(4).any(|window| window == b"hang") {
        stage(&WAIT, 7);
        sleep_forever();
    }
}

fn spin(input: &[u8]) {
    if input.is_empty() {
        return;
    }
    if input.windows(4).any(|window| window == b"spin") {
        sleep_forever();
    }
    stage(&READ, input.len() as u64);
}

static TOY_HANG: Target = Target { name: "toy_hang", run: hang, dict: &[b"hang"], max_len: 8, stack_bytes: 256 << 10, smoke_execs: 0, ..Target::BASE };
static TOY_SPIN: Target = Target { name: "toy_spin", run: spin, dict: &[b"spin"], max_len: 8, stack_bytes: 256 << 10, smoke_execs: 0, ..Target::BASE };

#[test]
fn fuzz_toy_deep() {
    makepad_fuzz::run(&TOY_DEEP, &[]);
}

#[test]
fn fuzz_toy_abort() {
    makepad_fuzz::run(&TOY_ABORT, &[]);
}

#[test]
fn fuzz_toy_hang() {
    makepad_fuzz::run(&TOY_HANG, &[]);
}

#[test]
fn fuzz_toy_spin() {
    makepad_fuzz::run(&TOY_SPIN, &[]);
}

fn campaign(target: &Target, test: &str, hang_floor: Duration) -> Vec<Finding> {
    let root = option_env!("CARGO_TARGET_TMPDIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = root.join(format!("makepad-fuzz-campaign-{}-{}", target.name, std::process::id()));
    let config = CampaignConfig { seconds: 20.0, seed: 1, dir: dir.clone(), test_name: test.to_string(), stop_after_findings: Some(1), hang_floor };
    let findings = parent(target, &[], &config);
    std::fs::remove_dir_all(&dir).unwrap_or_else(|error| panic!("remove {}: {error}", dir.display()));
    findings
}

#[test]
fn a_child_death_is_classified_and_its_input_kept() {
    let started = Instant::now();
    let deep = campaign(&TOY_DEEP, "fuzz_toy_deep", HANG_FLOOR);
    assert_eq!(deep.len(), 1, "one finding from the deep toy: {deep:?}");
    assert_eq!(deep[0].class, Class::StackOverflow, "{:?}", deep[0]);
    assert_eq!(deep[0].input, b"deep", "minimised to the marker");
    assert!(!deep[0].flaky, "a stack overflow happens again on replay");

    let abort = campaign(&TOY_ABORT, "fuzz_toy_abort", HANG_FLOOR);
    assert_eq!(abort.len(), 1, "one finding from the abort toy: {abort:?}");
    assert_eq!(abort[0].class, Class::Abort, "{:?}", abort[0]);
    assert_eq!(abort[0].signature, "abort:SIGABRT");
    assert_eq!(abort[0].input, b"abrt", "minimised to the marker");
    eprintln!("two campaign deaths found and minimised in {:?}", started.elapsed());
}

#[test]
fn a_hang_names_the_stage_it_stopped_in() {
    let floor = Duration::from_millis(500);
    let started = Instant::now();
    let hang = campaign(&TOY_HANG, "fuzz_toy_hang", floor);
    let elapsed = started.elapsed();
    assert_eq!(hang.len(), 1, "one finding from the hang toy: {hang:?}");
    assert_eq!(hang[0].class, Class::Hang, "the wait in the named stage is a hang");
    let report = hang[0].stage.as_ref().expect("the hang has a stage report");
    assert_eq!((&*report.name, report.n), ("wait", 7), "the last stage and number survive the hang");
    assert!(hang[0].message.contains("wait 7"), "the hang message names the stage and number: {}", hang[0].message);
    assert!(report.for_ms >= 250, "unchanged samples must retain the entry time: {report:?}");
    assert!(u128::from(report.for_ms) <= elapsed.as_millis(), "time in the stage fits within the campaign's {elapsed:?}: {report:?}");

    let spin = campaign(&TOY_SPIN, "fuzz_toy_spin", floor);
    assert_eq!(spin.len(), 1, "one finding from the spin toy: {spin:?}");
    assert_eq!(spin[0].class, Class::Hang, "the wait before the first stage is a hang");
    assert_eq!(spin[0].stage, None, "the current exec cannot inherit the previous exec's read stage");
    assert_eq!(spin[0].message, "no progress, no stage reached in this exec", "the message distinguishes an exec with no stage");
    eprintln!("two campaign hangs reported in {:?}", started.elapsed());
}

#[test]
fn death_classification_reads_stderr() {
    let asan = "=================================================================\n\
        ==4242==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x602000000011 at pc 0x55d0 bp 0x7ffd sp 0x7ffc\n\
        WRITE of size 16 at 0x602000000011 thread T1\n\
        \x20   #0 0x55d0 in __asan_memcpy (/bin/x+0x1)\n\
        \x20   #1 0x55d1 in core::ptr::write::h0123456789abcdef /rustc/abc/library/core/src/ptr/mod.rs:1\n\
        \x20   #2 0x55d2 in makepad_zune_jpeg::color_convert::neon64::ycbcr_to_rgb::h0123456789abcdef libs/zune/zune-jpeg/src/color_convert/neon64.rs:132:9\n\
        \x20   #3 0x55d3 in makepad_zune_jpeg::worker::color_convert::h0123456789abcdef libs/zune/zune-jpeg/src/worker.rs:340:5\n\
        \n\
        SUMMARY: AddressSanitizer: heap-buffer-overflow libs/zune/zune-jpeg/src/color_convert/neon64.rs:132:9 in ycbcr_to_rgb\n";
    assert_eq!(classify_death(None, Some(6), asan), (Class::Asan, String::from("asan:heap-buffer-overflow:ycbcr_to_rgb")), "an ASan report names its first frame of ours");

    let unsymbolized = "==7==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x6020 at pc 0x55d0 bp 0x7ffd sp 0x7ffc\n\
        WRITE of size 16 at 0x6020 thread T1\n\
        \x20   #0 0x7f01  (/usr/lib/clang/libclang_rt.asan_osx_dynamic.dylib+0x4a10)\n\
        \x20   #1 0x55d1  (/x/target/fuzz/release/deps/fuzz-0c18356acd377e2c+0x1a2b3c) (BuildId: 9f0e)\n\
        \n\
        SUMMARY: AddressSanitizer: heap-buffer-overflow (/x/target/fuzz/release/deps/fuzz-0c18356acd377e2c+0x1a2b3c)\n";
    assert_eq!(classify_death(None, Some(6), unsymbolized).1, "asan:heap-buffer-overflow:fuzz-0c18356acd377e2c+0x1a2b3c", "an unsymbolized report names its first frame of ours by module and offset");
    let v0 = "==9==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x1\n\
        \x20   #0 0x1 in _RNvNtNtCshhrMpow6okG_17makepad_zune_jpeg13color_convert6neon6417ycbcr_to_rgb_neon+0x40 (fuzz-a30b:arm64+0x10)\n\
        \nSUMMARY: AddressSanitizer: heap-buffer-overflow\n";
    assert_eq!(classify_death(None, Some(6), v0).1, "asan:heap-buffer-overflow:ycbcr_to_rgb_neon", "a v0 symbol is named by its last identifier");

    let too_big = "==1==ERROR: AddressSanitizer: requested allocation size 0x10000000000 exceeds maximum supported size of 0x40000000\n\
        SUMMARY: AddressSanitizer: allocation-size-too-big in malloc\n";
    assert_eq!(classify_death(None, Some(6), too_big).0, Class::Oom, "a refused huge allocation is an Oom");

    let overflow = "\nthread 'fuzz' has overflowed its stack\nfatal runtime error: stack overflow, aborting\n";
    assert_eq!(classify_death(None, Some(6), overflow), (Class::StackOverflow, String::from("stack-overflow")));

    assert_eq!(classify_death(None, Some(6), ""), (Class::Abort, String::from("abort:SIGABRT")), "a bare abort");
    assert_eq!(classify_death(None, Some(11), "").1, "abort:SIGSEGV", "a segfault without ASan");

    let panic = "thread 'fuzz' (1234) panicked at libs/x/src/lib.rs:12:5:\nattempt to add with overflow\nnote: run with `RUST_BACKTRACE=1`\n";
    assert_eq!(classify_death(Some(101), None, panic), (Class::Overflow, String::from("panic:libs/x/src/lib.rs:12")), "a replayed panic keeps its location");
}
