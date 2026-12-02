//! Coverage from SanitizerCoverage's inline 8-bit counters, read by the campaign child.
//!
//! The instrumented build (`tools/fuzz/build.sh`) gives each compiled module a section of `u8`
//! counters, one per edge, which the code bumps as it runs, and calls
//! [`__sanitizer_cov_8bit_counters_init`] for that section from a module constructor before
//! `main`. An ordinary build calls nothing: there are no regions, [`merge_new`] is always false
//! and the engine runs blind, on the same code path.
//!
//! The counters are written by the instrumented code without synchronisation, as SanitizerCoverage
//! does everywhere; the child only reads and clears them between its own runs of the target, on the
//! thread that runs it.

use std::sync::atomic::{AtomicUsize, Ordering};

/// The most counter sections kept: one per instrumented module (codegen unit). The build keeps
/// the count well below it (`tools/fuzz/build.sh` sets 16 codegen units a crate); a section past
/// it is counted in [`dropped`] and runs uncovered.
const MAX_REGIONS: usize = 4096;

static STARTS: [AtomicUsize; MAX_REGIONS] = [const { AtomicUsize::new(0) }; MAX_REGIONS];
static LENS: [AtomicUsize; MAX_REGIONS] = [const { AtomicUsize::new(0) }; MAX_REGIONS];
static REGION_COUNT: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicUsize = AtomicUsize::new(0);

/// Records one module's counter section `[start, stop)`. It runs from module constructors before
/// `main`, so it allocates nothing; a section already recorded is ignored.
#[unsafe(no_mangle)]
pub extern "C" fn __sanitizer_cov_8bit_counters_init(start: *mut u8, stop: *mut u8) {
    register(start as usize, stop as usize);
}

fn register(start: usize, stop: usize) {
    if start == 0 || stop <= start {
        return;
    }
    let count = REGION_COUNT.load(Ordering::Acquire);
    if (0..count).any(|index| STARTS[index].load(Ordering::Relaxed) == start) {
        return;
    }
    if count == MAX_REGIONS {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    STARTS[count].store(start, Ordering::Relaxed);
    LENS[count].store(stop - start, Ordering::Relaxed);
    REGION_COUNT.store(count + 1, Ordering::Release);
}

/// How many counter sections were recorded.
pub fn regions() -> usize {
    REGION_COUNT.load(Ordering::Acquire)
}

/// How many counter sections did not fit.
pub fn dropped() -> usize {
    DROPPED.load(Ordering::Relaxed)
}

#[cfg(any(unix, test))] // used by the campaign (unix) and the tests
fn each_region(mut body: impl FnMut(*mut u8, usize)) {
    for index in 0..regions() {
        body(STARTS[index].load(Ordering::Relaxed) as *mut u8, LENS[index].load(Ordering::Relaxed));
    }
}

/// Zeroes every counter, before a run.
#[cfg(any(unix, test))] // used by the campaign (unix) and the tests
pub(crate) fn reset() {
    // SAFETY: each region is a counter section the instrumented code owns for the life of the
    // process, `len` bytes from `start`.
    each_region(|start, len| unsafe { std::ptr::write_bytes(start, 0, len) });
}

/// The bucket bit of a hit count: 1, 2, 3, 4-7, 8-15, 16-31, 32-127, 128 and more.
#[cfg(any(unix, test))] // used by the campaign (unix) and the tests
fn bucket(count: u8) -> u8 {
    match count {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        4..=7 => 8,
        8..=15 => 16,
        16..=31 => 32,
        32..=127 => 64,
        _ => 128,
    }
}

/// Folds the counters of the last run into `virgin`, one byte of bucket bits per counter, and says
/// whether any bit was new. `virgin` grows to the sum of the region lengths.
#[cfg(any(unix, test))] // used by the campaign (unix) and the tests
pub(crate) fn merge_new(virgin: &mut Vec<u8>) -> bool {
    let mut total = 0;
    each_region(|_, len| total += len);
    if virgin.len() < total {
        virgin.resize(total, 0);
    }
    let mut new = false;
    let mut offset = 0;
    each_region(|start, len| {
        let mut at = 0;
        while at < len {
            let n = (len - at).min(8);
            // SAFETY: `at + n <= len`, inside the region.
            if n == 8 && unsafe { (start.add(at) as *const u64).read_unaligned() } == 0 {
                at += 8;
                continue;
            }
            for index in at..at + n {
                // SAFETY: `index < len`, inside the region.
                let bit = bucket(unsafe { *start.add(index) });
                let seen = &mut virgin[offset + index];
                if bit & !*seen != 0 {
                    *seen |= bit;
                    new = true;
                }
            }
            at += n;
        }
        offset += len;
    });
    new
}

/// How many counters have been hit at all.
#[cfg(any(unix, test))] // used by the campaign (unix) and the tests
pub(crate) fn edges(virgin: &[u8]) -> usize {
    virgin.iter().filter(|&&bits| bits != 0).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The regions are process-wide: the tests that add some take turns.
    static TURN: Mutex<()> = Mutex::new(());

    /// A fake counter section that lives as long as the process, as a module's does.
    fn fake_region(len: usize) -> *mut u8 {
        Box::leak(vec![0u8; len].into_boxed_slice()).as_mut_ptr()
    }

    #[test]
    fn the_campaign_build_is_the_one_this_reads() {
        let script = include_str!("../../../tools/fuzz/build.sh");
        let exports = |name| script.lines().any(|line| line.trim().strip_prefix("export ") == Some(name));
        assert!(exports("CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16"), "codegen units determine how many counter regions each crate registers");
        assert!(exports("CARGO_INCREMENTAL=0"), "the campaign build must use fresh instrumented code rather than incremental artifacts");
        let flags = script.split_once("export RUSTFLAGS=\"").unwrap().1.split('"').next().unwrap();
        let words: Vec<_> = flags.split_whitespace().collect();
        let has = |option, value| words.windows(2).any(|pair| pair == [option, value]);
        assert!(has("-Z", "sanitizer=address"), "memory errors must reach AddressSanitizer");
        assert!(has("-C", "passes=sancov-module"), "the coverage pass must emit the counter sections");
        assert!(has("-C", "llvm-args=-sanitizer-coverage-level=3"), "the counters must describe edges");
        assert!(has("-C", "llvm-args=-sanitizer-coverage-inline-8bit-counters"), "merge_new reads one byte per counter");
    }

    #[test]
    fn a_new_bucket_is_new_once() {
        let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let counters = fake_region(20);
        // SAFETY: `counters` is 20 bytes that live for the rest of the process.
        __sanitizer_cov_8bit_counters_init(counters, unsafe { counters.add(20) });
        let mut virgin = Vec::new();
        let set = |index: usize, count: u8| unsafe { *counters.add(index) = count };
        assert!(!merge_new(&mut virgin), "untouched counters are nothing new");
        set(13, 1);
        assert!(merge_new(&mut virgin), "a first hit is new");
        assert!(!merge_new(&mut virgin), "the same hit again is not");
        set(13, 2);
        assert!(merge_new(&mut virgin), "two hits are a new bucket");
        set(13, 1);
        assert!(!merge_new(&mut virgin), "a lower bucket seen before is not new");
        set(13, 200);
        set(3, 5);
        assert!(merge_new(&mut virgin), "128 and more, and a new edge in the first word");
        assert_eq!(edges(&virgin), 2, "two edges hit");
        reset();
        assert!(!merge_new(&mut virgin), "after a reset nothing is new");
        // SAFETY: inside the 20 bytes.
        assert_eq!(unsafe { *counters.add(13) }, 0, "reset zeroes the counters");
    }

    #[test]
    fn a_region_registered_twice_counts_once() {
        let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let counters = fake_region(9);
        let before = regions();
        // SAFETY: `counters` is 9 bytes that live for the rest of the process.
        let stop = unsafe { counters.add(9) };
        __sanitizer_cov_8bit_counters_init(counters, stop);
        __sanitizer_cov_8bit_counters_init(counters, stop);
        assert_eq!(regions(), before + 1, "one region for two calls");
        __sanitizer_cov_8bit_counters_init(stop, stop);
        assert_eq!(regions(), before + 1, "an empty section is no region");
        assert_eq!(dropped(), 0);
    }
}
